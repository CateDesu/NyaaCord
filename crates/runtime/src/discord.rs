//! Discord's HTTP API hooks and client requests.
//!
//! Everything but the transport lives here for every platform: the session
//! Discord's own requests carry, `onRequest` filters and hooks, the requests
//! whose responses `onResponse` hooks wait for, and a plugin request's URL and
//! headers. A platform reads Discord's requests and responses, hands them to
//! [`observe_request`], [`watch_response`], [`track_response`] and
//! [`take_response`], and sends plugin requests through [`crate::Platform`].

use std::{
   collections::HashMap,
   ops::Range,
   sync::{
      Arc, LazyLock, Mutex, PoisonError,
      atomic::{AtomicU64, AtomicUsize, Ordering},
      mpsc,
   },
   time::{Duration, Instant},
};

use crate::fetch::Response;

pub const TIMEOUT: Duration = Duration::from_secs(30);
pub const AUTHORIZE_TIMEOUT: Duration = Duration::from_mins(10);

#[derive(Debug, flub::Error)]
pub enum DiscordError {
   #[error("Phoenix has not made an API request yet, so there is no session")]
   NoSession,
   #[error("{path}: not a path under the API base")]
   Path { path: String },
   #[error("Phoenix's bridge is not up yet")]
   NoBridge,
   #[error("this platform cannot reach Phoenix's session yet")]
   Unsupported,
   #[error("Phoenix's host names are not read yet")]
   NoHostNames,
   #[error("{path}: no answer in {} seconds", TIMEOUT.as_secs())]
   Timeout { path: String },
   #[error("{path}: {message}")]
   Network { path: String, message: String },
   #[error("authorize: could not open Phoenix's authorize screen: {message}")]
   Open { message: String },
   #[error("authorize: the user did not authorize in {} minutes", AUTHORIZE_TIMEOUT.as_secs() / 60)]
   NotAuthorized,
   #[error("phoenix has not started")]
   NotStarted,
}

/// Rust-side filter for `phoenix.discord.onRequest` and `onResponse` so
/// non-matching API calls never enter `QuickJS`.
#[derive(Clone, Default)]
pub struct RequestFilter {
   pub method: Option<String>,
   pub path_prefix: Option<String>,
   pub path_suffix: Option<String>,
   pub path_includes: Option<String>,
}

impl RequestFilter {
   #[must_use]
   pub fn matches(&self, method: &str, path: &str) -> bool {
      if let Some(expected) = &self.method
         && !method.eq_ignore_ascii_case(expected)
      {
         return false;
      }
      let clean = path.split(['?', '#']).next().unwrap_or(path);
      if let Some(prefix) = &self.path_prefix
         && !clean.starts_with(prefix.as_str())
      {
         return false;
      }
      if let Some(suffix) = &self.path_suffix
         && !clean.ends_with(suffix.as_str())
      {
         return false;
      }
      if let Some(needle) = &self.path_includes
         && !path.contains(needle.as_str())
      {
         return false;
      }
      true
   }
}

struct RequestHook {
   pub id: u64,
   pub plugin: String,
   pub filter: RequestFilter,
}

static REQUEST_HOOKS: LazyLock<Mutex<Vec<RequestHook>>> = LazyLock::new(Mutex::default);
static REQUEST_HOOK_COUNT: AtomicUsize = AtomicUsize::new(0);
static RESPONSE_HOOKS: LazyLock<Mutex<Vec<RequestHook>>> = LazyLock::new(Mutex::default);
static RESPONSE_HOOK_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Outcome of running matching `phoenix.discord.onRequest` hooks.
pub enum RequestAction {
   Pass,
   Drop,
   Replace(Vec<u8>),
}

/// Body produced by an `onResponse` hook chain.
#[derive(Debug, PartialEq, Eq)]
pub enum ResponseBody {
   Unchanged,
   Replaced(Vec<u8>),
}

/// One-shot completion callback for an `onResponse` hook chain. Dropping it
/// without calling [`Self::finish`] delivers the original body unchanged.
pub struct ResponseResponder {
   fallback_status: i32,
   callback: Option<Box<dyn FnOnce(i32, ResponseBody) + Send>>,
}

impl ResponseResponder {
   pub fn new(
      fallback_status: i32,
      callback: impl FnOnce(i32, ResponseBody) + Send + 'static,
   ) -> Self {
      Self {
         fallback_status,
         callback: Some(Box::new(callback)),
      }
   }

   pub fn finish(mut self, status: i32, body: ResponseBody) {
      if let Some(callback) = self.callback.take() {
         callback(status, body);
      }
   }
}

impl Drop for ResponseResponder {
   fn drop(&mut self) {
      if let Some(callback) = self.callback.take() {
         callback(self.fallback_status, ResponseBody::Unchanged);
      }
   }
}

/// Headers Discord sets per request, or the transport sets itself, which a
/// plugin's request must not inherit.
const PER_REQUEST: [&str; 8] = [
   "accept-encoding",
   "connection",
   "content-length",
   "content-type",
   "host",
   "transfer-encoding",
   "x-audit-log-reason",
   "x-context-properties",
];

/// What Discord's own API requests carry, in memory only.
#[derive(Clone)]
struct Session {
   /// Up to and including the version, like `https://discord.com/api/v9`.
   base: String,
   headers: Vec<(String, String)>,
}

static SESSION: Mutex<Option<Session>> = Mutex::new(None);
static SESSION_GEN: AtomicU64 = AtomicU64::new(0);
static AUTHORIZATION_GEN: AtomicU64 = AtomicU64::new(0);

/// Monotonic counter bumped whenever the captured Discord API session changes.
#[must_use]
pub fn session_generation() -> u64 {
   SESSION_GEN.load(Ordering::Acquire)
}

/// Changes when the API origin or the captured authorization changes.
#[must_use]
pub fn authorization_generation() -> u64 {
   AUTHORIZATION_GEN.load(Ordering::Acquire)
}

/// A request whose response `onResponse` hooks wait for.
pub struct InFlight {
   method: String,
   path: String,
   hooks: Vec<u64>,
   at: Instant,
}

impl InFlight {
   #[must_use]
   pub fn method(&self) -> &str {
      &self.method
   }

   #[must_use]
   pub fn path(&self) -> &str {
      &self.path
   }

   /// Whether at least one hook tracked for this request is still registered.
   #[must_use]
   pub fn has_live_hooks(&self) -> bool {
      if RESPONSE_HOOK_COUNT.load(Ordering::Acquire) == 0 {
         return false;
      }
      let hooks = RESPONSE_HOOKS
         .lock()
         .unwrap_or_else(PoisonError::into_inner);
      self
         .hooks
         .iter()
         .any(|id| hooks.iter().any(|hook| hook.id == *id))
   }
}

/// By the platform's id for the request.
static IN_FLIGHT: LazyLock<Mutex<HashMap<u64, InFlight>>> = LazyLock::new(Mutex::default);
static IN_FLIGHT_COUNT: AtomicUsize = AtomicUsize::new(0);

fn is_per_request_header(name: &str) -> bool {
   PER_REQUEST
      .iter()
      .any(|blocked| name.eq_ignore_ascii_case(blocked))
}

fn headers_same<'a>(
   existing: &[(String, String)],
   incoming: &(impl IntoIterator<Item = (&'a str, &'a str)> + Clone),
   incoming_len: usize,
) -> bool {
   if existing.len() != incoming_len {
      return false;
   }
   let filtered = || {
      incoming
         .clone()
         .into_iter()
         .filter(|(name, _)| !is_per_request_header(name))
   };
   if existing
      .iter()
      .zip(filtered())
      .all(|((en, ev), (n, v))| en == n && ev == v)
   {
      return true;
   }
   existing.iter().all(|(en, ev)| {
      let expected = existing
         .iter()
         .filter(|(n, v)| n == en && v == ev)
         .count();
      let actual = filtered()
         .filter(|(n, v)| *n == en.as_str() && *v == ev.as_str())
         .count();
      expected == actual
   })
}

/// Keeps the base and session headers of one of Discord's own API requests
/// without allocating when the cached session snapshot is already identical.
/// Never logs them.
pub fn record_session_refs<'a>(
   url: &str,
   headers: impl IntoIterator<Item = (&'a str, &'a str)> + Clone,
) {
   let Some(base) = api_base(url) else {
      return;
   };
   let mut authorization = None;
   let mut filtered_count = 0usize;
   for (name, value) in headers.clone() {
      if !is_per_request_header(name) {
         filtered_count += 1;
         if name.eq_ignore_ascii_case("authorization") {
            authorization = Some(value);
         }
      }
   }
   let Some(authorization) = authorization else {
      return;
   };
   let mut session = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
   if let Some(existing) = session.as_ref()
      && existing.base == base
      && headers_same(&existing.headers, &headers, filtered_count)
   {
      return;
   }
   if session.is_none() {
      log::info!("discord: API session found at {base}");
   }
   let authorization_changed = session.as_ref().is_none_or(|existing| {
      existing.base != base
         || !existing.headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("authorization") && value == authorization
         })
   });
   let owned = headers
      .into_iter()
      .filter(|(name, _)| !is_per_request_header(name))
      .map(|(name, value)| (name.to_owned(), value.to_owned()))
      .collect::<Vec<_>>();
   *session = Some(Session {
      base: base.to_owned(),
      headers: owned,
   });
   SESSION_GEN.fetch_add(1, Ordering::AcqRel);
   if authorization_changed {
      AUTHORIZATION_GEN.fetch_add(1, Ordering::AcqRel);
   }
   drop(session);
}

/// Keeps the base and session headers of one of Discord's own API requests.
/// Never logs them.
fn record_session(url: &str, headers: &[(String, String)]) {
   record_session_refs(
      url,
      headers.iter().map(|(name, value)| (name.as_str(), value.as_str())),
   );
}

/// Keeps the session of one of Discord's own API requests and runs matching
/// `phoenix.discord.onRequest` hooks on it, filtered here so other requests
/// never enter `QuickJS`. Session headers never reach JS.
#[must_use]
pub fn observe_request(
   method: &str,
   url: &str,
   headers: &[(String, String)],
   body: &[u8],
) -> RequestAction {
   record_session(url, headers);
   let Some(path) = api_path(url) else {
      return RequestAction::Pass;
   };
   // The query can hold search terms, so the trace keeps the path only.
   crate::remote::record_http(method, path.split('?').next().unwrap_or(path), body.len());
   let matched = matching_request_hooks(method, path);
   if matched.is_empty() {
      return RequestAction::Pass;
   }
   crate::intercept_request(&matched, method, path, body)
}

/// The `onResponse` hooks waiting for the response to `method url`, if any.
#[must_use]
pub fn watch_response(method: &str, url: &str) -> Option<InFlight> {
   let path = api_path(url)?;
   let hooks = matching_response_hooks(method, path);
   (!hooks.is_empty()).then(|| InFlight {
      method: method.to_owned(),
      path: path.to_owned(),
      hooks,
      at: Instant::now(),
   })
}

/// Holds `in_flight` until [`take_response`] asks for request `id`.
pub fn track_response(id: u64, in_flight: InFlight) {
   let mut tracked = IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner);
   if tracked.len() >= 64 {
      tracked.retain(|_, entry| entry.at.elapsed() < Duration::from_mins(1));
   }
   tracked.insert(id, in_flight);
   IN_FLIGHT_COUNT.store(tracked.len(), Ordering::Release);
}

/// Whether any request waits for [`take_response`].
pub fn responses_pending() -> bool {
   IN_FLIGHT_COUNT.load(Ordering::Acquire) > 0
}

/// The hooks tracked for request `id`, once its response arrives.
pub fn take_response(id: u64) -> Option<InFlight> {
   if !responses_pending() {
      return None;
   }
   let mut tracked = IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner);
   let in_flight = tracked.remove(&id);
   IN_FLIGHT_COUNT.store(tracked.len(), Ordering::Release);
   in_flight
}

/// Starts `in_flight`'s `onResponse` hooks on `body` and invokes `responder`
/// once the chain completes, returning without waiting on async promises.
pub fn dispatch_response_hooks(
   in_flight: InFlight,
   status: i32,
   body: Arc<Vec<u8>>,
   responder: ResponseResponder,
) {
   if let Some(engine) = crate::engine() {
      engine.intercept_response_shared(
         in_flight.hooks,
         in_flight.method,
         in_flight.path,
         status,
         body,
         responder,
      );
   } else {
      responder.finish(status, ResponseBody::Unchanged);
   }
}

/// Runs `in_flight`'s `onResponse` hooks on shared `body` and returns the
/// resulting status and body outcome, falling back to `Unchanged` after 4
/// seconds. Blocks.
#[must_use]
pub fn run_response_hooks_shared(
   in_flight: InFlight,
   status: i32,
   body: Arc<Vec<u8>>,
) -> (i32, ResponseBody) {
   let method = in_flight.method.clone();
   let path = in_flight.path.clone();
   let (sender, receiver) = mpsc::channel::<(i32, ResponseBody)>();
   dispatch_response_hooks(
      in_flight,
      status,
      body,
      ResponseResponder::new(status, move |new_status, outcome| {
         let _ = sender.send((new_status, outcome));
      }),
   );
   receiver
      .recv_timeout(Duration::from_secs(4))
      .unwrap_or_else(|_| {
         log::warn!("discord onResponse: {method} {path} timed out, delivering original");
         (status, ResponseBody::Unchanged)
      })
}

/// Runs `in_flight`'s `onResponse` hooks on `body` and returns the status and
/// body to deliver, the originals when they take longer than 4 seconds. Blocks.
#[must_use]
pub fn run_response_hooks(in_flight: InFlight, status: i32, body: Vec<u8>) -> (i32, Vec<u8>) {
   let shared = Arc::new(body);
   let (new_status, outcome) = run_response_hooks_shared(in_flight, status, Arc::clone(&shared));
   let final_body = match outcome {
      ResponseBody::Replaced(new_body) => new_body,
      ResponseBody::Unchanged => Arc::try_unwrap(shared).unwrap_or_else(|arc| (*arc).clone()),
   };
   (new_status, final_body)
}

/// Locates the `payload_json` part inside a multipart/form-data request body
/// using SIMD substring search.
#[must_use]
pub fn multipart_payload(body: &[u8]) -> Option<Range<usize>> {
   let opening = body.get(..body.len().min(256))?;
   let boundary_end = memchr::memmem::find(opening, b"\r\n")?;
   let boundary = opening[..boundary_end].strip_prefix(b"--")?;
   if boundary.is_empty() || !boundary.iter().all(u8::is_ascii_graphic) {
      return None;
   }
   let mut marker = Vec::with_capacity(4 + boundary.len());
   marker.extend_from_slice(b"\r\n--");
   marker.extend_from_slice(boundary);
   let marker_finder = memchr::memmem::Finder::new(&marker);
   let header_end_finder = memchr::memmem::Finder::new(b"\r\n\r\n");
   let mut start = boundary_end + 2;
   loop {
      let header_window = body
         .get(start..)?
         .get(..(body.len() - start).min(8192))?;
      let header_end = start + header_end_finder.find(header_window)?;
      let payload_start = header_end + 4;
      let tail = body.get(payload_start..)?;
      let delimiter = marker_finder.find_iter(tail).find(|&offset| {
         matches!(
            tail.get(offset + marker.len()..offset + marker.len() + 2),
            Some(b"--" | b"\r\n")
         )
      })?;
      let header = String::from_utf8_lossy(body.get(start..header_end)?);
      let is_payload = header.lines().any(|line| {
         line.split_once(':').is_some_and(|(name, value)| {
            name.eq_ignore_ascii_case("content-disposition")
               && value.split(';').skip(1).any(|field| {
                  field.split_once('=').is_some_and(|(key, val)| {
                     key.trim().eq_ignore_ascii_case("name")
                        && matches!(val.trim(), "\"payload_json\"" | "payload_json")
                  })
               })
         })
      });
      if is_payload {
         return Some(payload_start..payload_start + delimiter);
      }
      let after_marker = payload_start + delimiter + marker.len();
      if body.get(after_marker..after_marker + 2)? != b"\r\n" {
         return None;
      }
      start = after_marker + 2;
   }
}

/// The URL and headers of a plugin's request to `path`: Discord's session
/// headers, any of them replaced by `headers`.
pub fn session_request(
   path: &str,
   headers: Vec<(String, String)>,
) -> Result<(String, Vec<(String, String)>), DiscordError> {
   session_request_with(path, headers, None)
}

/// Takes a request snapshot for the expected authorization under the session lock.
pub fn session_request_at(
   path: &str,
   generation: u64,
) -> Result<(String, Vec<(String, String)>), DiscordError> {
   session_request_with(path, Vec::new(), Some(generation))
}

fn session_request_with(
   path: &str,
   headers: Vec<(String, String)>,
   generation: Option<u64>,
) -> Result<(String, Vec<(String, String)>), DiscordError> {
   if !path.starts_with('/') {
      return Err(DiscordError::Path {
         path: path.to_owned(),
      });
   }
   let Session {
      base,
      headers: mut merged,
   } = {
      let session = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
      if generation.is_some_and(|expected| expected != authorization_generation()) {
         return Err(DiscordError::NoSession);
      }
      session.clone().ok_or(DiscordError::NoSession)?
   };
   merged.retain(|(name, _)| {
      !headers
         .iter()
         .any(|(own, _)| own.eq_ignore_ascii_case(name))
   });
   merged.extend(headers);
   Ok((format!("{base}{path}"), merged))
}

/// What [`authorize`] asks Discord for.
pub struct Authorization {
   pub client_id: String,
   pub redirect_uri: String,
   pub scopes: Vec<String>,
   pub response_type: String,
}

pub fn add_request_hook(id: u64, plugin: String, filter: RequestFilter) {
   let mut hooks = REQUEST_HOOKS.lock().unwrap_or_else(PoisonError::into_inner);
   hooks.push(RequestHook { id, plugin, filter });
   REQUEST_HOOK_COUNT.store(hooks.len(), Ordering::Release);
}

pub fn remove_request_hook(id: u64) {
   let mut hooks = REQUEST_HOOKS.lock().unwrap_or_else(PoisonError::into_inner);
   hooks.retain(|hook| hook.id != id);
   REQUEST_HOOK_COUNT.store(hooks.len(), Ordering::Release);
}

pub fn forget_request_hooks(plugin: &str) {
   let mut hooks = REQUEST_HOOKS.lock().unwrap_or_else(PoisonError::into_inner);
   hooks.retain(|hook| hook.plugin != plugin);
   REQUEST_HOOK_COUNT.store(hooks.len(), Ordering::Release);
}

pub fn add_response_hook(id: u64, plugin: String, filter: RequestFilter) {
   let mut hooks = RESPONSE_HOOKS
      .lock()
      .unwrap_or_else(PoisonError::into_inner);
   hooks.push(RequestHook { id, plugin, filter });
   RESPONSE_HOOK_COUNT.store(hooks.len(), Ordering::Release);
}

pub fn remove_response_hook(id: u64) {
   let mut hooks = RESPONSE_HOOKS
      .lock()
      .unwrap_or_else(PoisonError::into_inner);
   hooks.retain(|hook| hook.id != id);
   RESPONSE_HOOK_COUNT.store(hooks.len(), Ordering::Release);
}

pub fn forget_response_hooks(plugin: &str) {
   let mut hooks = RESPONSE_HOOKS
      .lock()
      .unwrap_or_else(PoisonError::into_inner);
   hooks.retain(|hook| hook.plugin != plugin);
   RESPONSE_HOOK_COUNT.store(hooks.len(), Ordering::Release);
}

/// Returns the registered `onRequest` hook ids matching `(method, path)`.
#[must_use]
pub fn matching_request_hooks(method: &str, path: &str) -> Vec<u64> {
   if REQUEST_HOOK_COUNT.load(Ordering::Acquire) == 0 {
      return Vec::new();
   }
   let hooks = REQUEST_HOOKS.lock().unwrap_or_else(PoisonError::into_inner);
   hooks
      .iter()
      .filter(|hook| hook.filter.matches(method, path))
      .map(|hook| hook.id)
      .collect()
}

/// Returns the registered `onResponse` hook ids matching `(method, path)`.
#[must_use]
pub fn matching_response_hooks(method: &str, path: &str) -> Vec<u64> {
   if RESPONSE_HOOK_COUNT.load(Ordering::Acquire) == 0 {
      return Vec::new();
   }
   let hooks = RESPONSE_HOOKS
      .lock()
      .unwrap_or_else(PoisonError::into_inner);
   hooks
      .iter()
      .filter(|hook| hook.filter.matches(method, path))
      .map(|hook| hook.id)
      .collect()
}

/// `https://host/api/v9` out of an API URL.
#[must_use]
pub fn api_base(url: &str) -> Option<&str> {
   let after = url.find("/api/v")? + "/api/v".len();
   let digits = url[after..]
      .find(|char: char| !char.is_ascii_digit())
      .unwrap_or(url.len() - after);
   (url.starts_with("https://") && digits > 0).then(|| &url[..after + digits])
}

/// Relative path under the API base (e.g. `https://discord.com/api/v9/foo` -> `/foo`).
#[must_use]
pub fn api_path(url: &str) -> Option<&str> {
   let base = api_base(url)?;
   let rest = &url[base.len()..];
   rest.starts_with('/').then_some(rest)
}

/// Sends `method path` with Phoenix's session headers and waits for the answer.
pub fn send(
   method: &str,
   path: &str,
   headers: Vec<(String, String)>,
   body: Vec<u8>,
) -> Result<Response, DiscordError> {
   crate::platform()
      .ok_or(DiscordError::NotStarted)?
      .discord(method, path, headers, body)
}

/// Opens Phoenix's `OAuth2` authorize flow for `request` and returns the
/// redirect URL.
pub fn authorize(request: &Authorization) -> Result<String, DiscordError> {
   crate::platform()
      .ok_or(DiscordError::NotStarted)?
      .authorize(request)
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn parses_api_base_and_path() {
      assert_eq!(
         api_base("https://discord.com/api/v9/users/@me/badges"),
         Some("https://discord.com/api/v9")
      );
      assert_eq!(
         api_path("https://discord.com/api/v9/users/@me/badges"),
         Some("/users/@me/badges")
      );
      assert_eq!(api_path("https://example.com/users/1/badges"), None);
   }

   #[test]
   fn matches_request_filter() {
      let filter = RequestFilter {
         method: Some("GET".to_owned()),
         path_prefix: Some("/users/".to_owned()),
         path_suffix: Some("/badges".to_owned()),
         path_includes: None,
      };
      assert!(filter.matches("get", "/users/@me/badges?with_hidden=true"));
      assert!(!filter.matches("POST", "/users/@me/badges"));
      assert!(!filter.matches("GET", "/users/@me/profile"));
   }

   #[test]
   fn record_session_refs_skips_redundant_writes_and_updates_on_change() {
      let url = "https://discord.com/api/v9/channels/1/messages";
      let initial = [
         ("authorization", "tok-1"),
         ("user-agent", "ua-1"),
         ("content-length", "12"),
      ];
      record_session_refs(url, initial);
      let original_authorization = authorization_generation();
      let (base, header_len, first_ptr) = SESSION
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .as_ref()
         .map(|session| {
            (
               session.base.clone(),
               session.headers.len(),
               session.headers.as_ptr(),
            )
         })
         .expect("session cached");
      assert_eq!(base, "https://discord.com/api/v9");
      assert_eq!(header_len, 2);

      // Identical session headers with different per-request header must not reallocate SESSION.
      let unchanged = [
         ("user-agent", "ua-1"),
         ("authorization", "tok-1"),
         ("content-length", "99"),
      ];
      record_session_refs(url, unchanged);
      let second_ptr = SESSION
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .as_ref()
         .expect("session still cached")
         .headers
         .as_ptr();
      assert_eq!(first_ptr, second_ptr);
      record_session_refs(url, [("authorization", "tok-1"), ("user-agent", "ua-2")]);
      assert_eq!(authorization_generation(), original_authorization);
      assert!(session_request_at("/users/@me", original_authorization).is_ok());

      // Changed token must update SESSION.
      let updated = [("authorization", "tok-2"), ("user-agent", "ua-1")];
      record_session_refs(url, updated);
      assert!(session_request_at("/users/@me", original_authorization).is_err());
      let (_, merged) = session_request("/users/@me", Vec::new()).expect("session request");
      assert!(
         merged
            .iter()
            .any(|(name, value)| name == "authorization" && value == "tok-2")
      );
   }

   #[test]
   fn simd_multipart_payload_handles_large_binary_attachments_and_partial_boundaries() {
      let mut body = Vec::new();
      body.extend_from_slice(
         b"--bnd123\r\nContent-Disposition: form-data; name=\"files[0]\"; filename=\"bin.dat\"\r\n\r\n",
      );
      body.extend(std::iter::repeat_n(0xFF_u8, 128 * 1024));
      body.extend_from_slice(b"\r\n--bnd123-not-end\r\n");
      body.extend(std::iter::repeat_n(0xAA_u8, 64 * 1024));
      body.extend_from_slice(
         b"\r\n--bnd123\r\ncontent-disposition: form-data; name=\"payload_json\"\r\n\r\n{\"content\":\"hi\"}\r\n--bnd123--\r\n",
      );
      let range = multipart_payload(&body).expect("payload_json found");
      assert_eq!(&body[range], br#"{"content":"hi"}"#);
   }
}
