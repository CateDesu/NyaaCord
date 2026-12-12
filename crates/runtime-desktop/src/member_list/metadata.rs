//! Refresh the channel when Phoenix's watch cannot find its member list.

use std::{
   arch::{asm, naked_asm},
   collections::HashMap,
   sync::{LazyLock, Mutex, OnceLock, PoisonError, mpsc},
   time::{Duration, Instant},
};

use phoenix_hook::image::Image;
use phoenix_runtime::{discord, fetch::Response, gateway, store};
use phoenix_sigs::{desktop::MemberListMetadata, registry::EventId};
use serde::Deserialize;

const VIEW_CHANNEL: u64 = 1 << 10;
const REQUEST_INTERVAL: Duration = Duration::from_secs(2);
const RETRY_DELAY: Duration = Duration::from_secs(30);
const JOB_LIFETIME: Duration = Duration::from_mins(1);
const ATTEMPTS: u8 = 3;
const HISTORY_SIZE: usize = 2048;

type Lookup = unsafe extern "C" fn(*const u8, u64) -> *const u8;
type ChannelLocation = unsafe extern "C" fn(*const u8, &u64) -> *const u8;

static SITES: OnceLock<MemberListMetadata> = OnceLock::new();
static ORIGINAL: OnceLock<Lookup> = OnceLock::new();
static WORKER: OnceLock<mpsc::SyncSender<Job>> = OnceLock::new();
static RECOVERY: LazyLock<Mutex<Recovery>> =
   LazyLock::new(|| Mutex::new(Recovery::new(Instant::now())));

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Channel {
   account: u64,
   guild: u64,
   id: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Job {
   store: usize,
   channel: Channel,
   session: u64,
   deadline: Instant,
}

impl Job {
   const fn history_key(self) -> (usize, u64, Channel) {
      (self.store, self.session, self.channel)
   }
}

enum Pending {
   Fetching,
   Stale,
   Ready(String),
}

struct History {
   attempts: u8,
   next: Instant,
}

struct Recovery {
   pending: Option<(Job, Pending)>,
   history: HashMap<(usize, u64, Channel), History>,
   next: Instant,
}

impl Recovery {
   fn new(now: Instant) -> Self {
      Self {
         pending: None,
         history: HashMap::new(),
         next: now,
      }
   }

   fn start(&mut self, job: Job, now: Instant, submit: impl FnOnce(Job) -> bool) {
      if self.pending.as_ref().is_some_and(|(old, pending)| {
         matches!(pending, Pending::Ready(_)) && (old.deadline <= now || old.session < job.session)
      }) {
         self.pending = None;
      }
      let key = job.history_key();
      if self.pending.is_some()
         || now < self.next
         || self
            .history
            .get(&key)
            .is_some_and(|entry| entry.attempts >= ATTEMPTS || now < entry.next)
         || !submit(job)
      {
         return;
      }
      if self.history.len() == HISTORY_SIZE
         && !self.history.contains_key(&key)
         && let Some((&oldest, _)) = self.history.iter().min_by_key(|(_, entry)| entry.next)
      {
         self.history.remove(&oldest);
      }
      let entry = self.history.entry(key).or_insert(History {
         attempts: 0,
         next: now,
      });
      entry.attempts += 1;
      entry.next = now + RETRY_DELAY * u32::from(entry.attempts);
      self.next = now + REQUEST_INTERVAL;
      self.pending = Some((job, Pending::Fetching));
   }

   fn finish(&mut self, job: Job, result: Refresh, now: Instant) {
      if let Refresh::Limited(delay) = result {
         self.next = now.checked_add(delay).unwrap_or(now + RETRY_DELAY);
      }
      let Some((active, pending)) = self.pending.take() else {
         return;
      };
      if active != job {
         self.pending = Some((active, pending));
         return;
      }
      if matches!(result, Refresh::Limited(_))
         && let Some(entry) = self.history.get_mut(&job.history_key())
      {
         // The server deferred this request. Preserve the budget for an actual repair.
         entry.attempts = entry.attempts.saturating_sub(1);
         entry.next = self.next;
      }
      if matches!(result, Refresh::Done) && matches!(pending, Pending::Fetching) {
         self.complete(job);
      }
      if let Refresh::Channel(data) = result
         && matches!(pending, Pending::Fetching)
         && job.deadline > now
      {
         self.pending = Some((job, Pending::Ready(data)));
      }
   }

   fn complete(&mut self, job: Job) {
      if let Some(entry) = self.history.get_mut(&job.history_key()) {
         entry.attempts = ATTEMPTS;
      }
   }

   fn take(
      &mut self,
      store: usize,
      name: &str,
      data: &str,
      now: Instant,
      session: u64,
   ) -> Option<(Job, String)> {
      let update = MetadataUpdate::parse(name, data);
      if let Some(update) = update {
         self.history.retain(|&(owner, generation, channel), _| {
            owner != store || generation != session || !update.matches(channel)
         });
      }
      let (job, pending) = self.pending.as_mut()?;
      let stale = job.deadline <= now
         || job.session != session
         || (job.store == store && update.is_some_and(|update| update.matches(job.channel)));
      if stale {
         if matches!(pending, Pending::Ready(_)) {
            self.pending = None;
         } else {
            *pending = Pending::Stale;
         }
         return None;
      }
      if job.store != store || !matches!(pending, Pending::Ready(_)) {
         return None;
      }
      let (job, Pending::Ready(data)) = self.pending.take()? else {
         return None;
      };
      Some((job, data))
   }
}

#[derive(Deserialize)]
struct Id<'a> {
   id: &'a str,
}

#[derive(Clone, Copy)]
enum MetadataUpdate {
   Channel(u64),
   Guild(u64),
   Store,
}

impl MetadataUpdate {
   fn parse(name: &str, data: &str) -> Option<Self> {
      let id = || serde_json::from_str::<Id<'_>>(data).ok()?.id.parse().ok();
      match name {
         "CHANNEL_CREATE" | "CHANNEL_UPDATE" | "CHANNEL_DELETE" => id().map(Self::Channel),
         "GUILD_CREATE" | "GUILD_UPDATE" | "GUILD_DELETE" => id().map(Self::Guild),
         "READY" | "READY_SUPPLEMENTAL" => Some(Self::Store),
         _ => None,
      }
   }

   const fn matches(self, channel: Channel) -> bool {
      match self {
         Self::Channel(id) => id == channel.id,
         Self::Guild(id) => id == channel.guild,
         Self::Store => true,
      }
   }
}

/// # Safety
/// `image` is the live host and its threads have yet to start.
pub unsafe fn install(image: &Image<'static>) {
   let Ok(sites) = phoenix_sigs::desktop::member_list_metadata(image)
      .inspect_err(|err| log::warn!("member list metadata: {err}"))
   else {
      return;
   };
   if gateway::event("CHANNEL_UPDATE").is_none() || SITES.set(sites).is_err() {
      return;
   }
   // SAFETY: the locator verified the original call, function start and prologue.
   let original = unsafe {
      image.hook_entry(
         sites.lookup,
         sites.prologue.pattern,
         sites.prologue.len,
         lookup_entry as *const () as usize,
      )
   };
   let Ok(original) = original.inspect_err(|err| log::warn!("member list metadata: {err}")) else {
      return;
   };
   // SAFETY: the trampoline takes the original arguments and returns its pointer.
   let original: Lookup = unsafe { std::mem::transmute(original) };
   let _ = ORIGINAL.set(original);
   #[cfg(windows)]
   super::flush_code();
   let (sender, receiver) = mpsc::sync_channel(1);
   if std::thread::Builder::new()
      .name("member-list-metadata".to_owned())
      .spawn(move || worker(&receiver))
      .is_ok()
   {
      let _ = WORKER.set(sender);
      log::info!("member list metadata: missing SYNC watch installed");
   }
}

#[unsafe(naked)]
unsafe extern "C" fn lookup_entry(_store: *const u8, _channel: u64) -> *const u8 {
   #[cfg(windows)]
   naked_asm!("mov r8, [rsp]", "jmp {}", sym lookup);
   #[cfg(target_os = "linux")]
   naked_asm!("mov rdx, [rsp]", "jmp {}", sym lookup);
}

unsafe extern "C" fn lookup(store: *const u8, id: u64, caller: usize) -> *const u8 {
   let Some(original) = ORIGINAL.get() else {
      return std::ptr::null();
   };
   // SAFETY: the detour receives the native lookup's original arguments.
   let list = unsafe { original(store, id) };
   let Some(sites) = SITES.get().filter(|sites| sites.watch_return == caller) else {
      return list;
   };
   // SAFETY: the watch reads the same field before it retries.
   if unsafe { has_sync(list, sites.sync_len_offset) } || phoenix_runtime::state().is_none() {
      return list;
   }
   let Some(sender) = WORKER.get() else {
      return list;
   };
   let session = discord::authorization_generation();
   if session == 0 {
      return list;
   }
   // SAFETY: the watch holds Phoenix's StoreState read guard across this call.
   let Some(channel) = (unsafe { missing_overwrites(sites, store, id) }) else {
      return list;
   };
   if let Ok(mut recovery) = RECOVERY.try_lock() {
      let now = Instant::now();
      let job = Job {
         store: store as usize,
         channel,
         session,
         deadline: now + JOB_LIFETIME,
      };
      recovery.start(job, now, |job| sender.try_send(job).is_ok());
   }
   list
}

/// # Safety
/// `list` is null or the result of the validated lookup under its store guard.
const unsafe fn has_sync(list: *const u8, offset: usize) -> bool {
   // SAFETY: the locator verifies the field read on the lookup result.
   !list.is_null() && unsafe { list.add(offset).cast::<usize>().read_unaligned() != 0 }
}

/// # Safety
/// `sites` describes the guarded `store` and the native helpers reading it.
unsafe fn missing_overwrites(
   sites: &MemberListMetadata,
   store: *const u8,
   id: u64,
) -> Option<Channel> {
   if store.is_null() || id == 0 {
      return None;
   }
   // SAFETY: the offsets and calls come from the same lookup in this image.
   unsafe {
      if store.add(sites.account_tag).cast::<u32>().read_unaligned() == 2 {
         return None;
      }
      let account = store.add(sites.account_id).cast::<u64>().read_unaligned();
      let location: ChannelLocation = std::mem::transmute(sites.channel_location);
      let location = location(store.add(sites.channel_index), &id);
      if account == 0 || location.is_null() || location.cast::<u64>().read_unaligned() != 1 {
         return None;
      }
      let guild = location
         .add(sites.guild_offset)
         .cast::<u64>()
         .read_unaligned();
      if guild == 0 {
         return None;
      }
      let (ptr, len) = overwrite_slice(sites, store.add(sites.overwrites_base), guild, id);
      if !ptr.is_null() && len > 1000 {
         return None;
      }
      if !ptr.is_null()
         && (0..len).any(|index| {
            let entry = ptr.add(index * 32);
            let allow = entry.add(8).cast::<u64>().read_unaligned();
            let deny = entry.add(16).cast::<u64>().read_unaligned();
            (allow | deny) & VIEW_CHANNEL != 0
         })
      {
         return None;
      }
      Some(Channel { account, guild, id })
   }
}

/// # Safety
/// `base` is the store field used as the first argument in the matched call.
unsafe fn overwrite_slice(
   sites: &MemberListMetadata,
   base: *const u8,
   guild: u64,
   id: u64,
) -> (*const u8, usize) {
   let ptr;
   let len;
   // SAFETY: the locator verifies the native call arguments and the two-register return.
   #[cfg(windows)]
   unsafe {
      asm!(
         "sub rsp, 32", "call r10", "add rsp, 32",
         in("r10") sites.overwrites, in("rcx") base, inlateout("rdx") 1u64 => len,
         in("r8") guild, in("r9") id, lateout("rax") ptr, clobber_abi("C"),
      );
   }
   #[cfg(target_os = "linux")]
   unsafe {
      asm!(
         "call r10", in("r10") sites.overwrites, in("rdi") base, in("rsi") 1u64,
         inlateout("rdx") guild => len, in("rcx") id, lateout("rax") ptr, clobber_abi("C"),
      );
   }
   (ptr, len)
}

enum Refresh {
   Channel(String),
   Done,
   Retry,
   Limited(Duration),
}

#[derive(Deserialize)]
struct ChannelMetadata<'a> {
   id: &'a str,
   guild_id: &'a str,
   #[serde(rename = "type")]
   kind: u8,
   #[serde(borrow)]
   permission_overwrites: Vec<Overwrite<'a>>,
}

#[derive(Deserialize)]
struct Overwrite<'a> {
   id: &'a str,
   #[serde(rename = "type")]
   kind: u8,
   allow: &'a str,
   deny: &'a str,
}

fn verify_channel(data: &str, channel: Channel) -> Option<bool> {
   let metadata: ChannelMetadata<'_> = serde_json::from_str(data).ok()?;
   if metadata.id.parse() != Ok(channel.id) || metadata.guild_id.parse() != Ok(channel.guild) {
      return None;
   }
   if !matches!(metadata.kind, 0 | 5) {
      return Some(false);
   }
   let mut visible = false;
   for overwrite in metadata.permission_overwrites {
      if overwrite.id.parse::<u64>().ok()? == 0 || !matches!(overwrite.kind, 0 | 1) {
         return None;
      }
      let allow = overwrite.allow.parse::<u64>().ok()?;
      let deny = overwrite.deny.parse::<u64>().ok()?;
      visible |= (allow | deny) & VIEW_CHANNEL != 0;
   }
   Some(visible)
}

fn body(response: Option<Response>) -> Result<Vec<u8>, Refresh> {
   #[derive(Deserialize)]
   struct Limit {
      retry_after: f64,
   }
   match response {
      Some(Response { status: 200, body }) => Ok(body),
      Some(Response { status: 429, body }) => {
         let delay = serde_json::from_slice::<Limit>(&body)
            .ok()
            .and_then(|limit| Duration::try_from_secs_f64(limit.retry_after).ok())
            .unwrap_or(RETRY_DELAY)
            .max(REQUEST_INTERVAL);
         Err(Refresh::Limited(delay))
      },
      Some(Response {
         status: 401 | 403 | 404,
         ..
      }) => Err(Refresh::Done),
      _ => Err(Refresh::Retry),
   }
}

fn refresh(
   job: Job,
   verified: &mut Option<(u64, u64)>,
   current: impl Fn() -> bool,
   mut send: impl FnMut(&str) -> Option<Response>,
) -> Refresh {
   if !current() {
      return Refresh::Retry;
   }
   if *verified != Some((job.session, job.channel.account)) {
      let me = match body(send("/users/@me")) {
         Ok(body) => body,
         Err(result) => return result,
      };
      if !serde_json::from_slice::<Id<'_>>(&me)
         .is_ok_and(|me| me.id.parse() == Ok(job.channel.account))
         || !current()
      {
         return Refresh::Retry;
      }
      *verified = Some((job.session, job.channel.account));
   }
   let response = body(send(&format!("/channels/{}", job.channel.id)));
   if !current() && !matches!(response, Err(Refresh::Limited(_))) {
      return Refresh::Retry;
   }
   match response {
      Ok(data) => {
         let Ok(data) = String::from_utf8(data) else {
            return Refresh::Retry;
         };
         match verify_channel(&data, job.channel) {
            Some(true) => Refresh::Channel(data),
            Some(false) => Refresh::Done,
            None => Refresh::Retry,
         }
      },
      Err(result) => result,
   }
}

fn worker(receiver: &mpsc::Receiver<Job>) {
   let mut verified = None;
   while let Ok(job) = receiver.recv() {
      let current = || {
         discord::authorization_generation() == job.session
            && Instant::now() < job.deadline
            && phoenix_runtime::state()
               .and_then(|state| store::main_account(&state.files_dir()))
               .is_some_and(|account| account.parse() == Ok(job.channel.account))
            && RECOVERY
               .lock()
               .unwrap_or_else(PoisonError::into_inner)
               .pending
               .as_ref()
               .is_some_and(|(active, stage)| *active == job && matches!(stage, Pending::Fetching))
      };
      let result = refresh(job, &mut verified, current, |path| {
         crate::discord::get_at(path, job.session).ok()
      });
      RECOVERY
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .finish(job, result, Instant::now());
   }
}

/// # Safety
/// The store is valid and exclusively guarded by the gateway.
pub unsafe fn gateway_applied(
   store: *const u8,
   name: &str,
   data: &str,
   dispatch: &mut dyn FnMut(EventId, &str) -> bool,
) {
   if WORKER.get().is_none() {
      return;
   }
   let mut recovery = if matches!(
      name,
      "CHANNEL_CREATE"
         | "CHANNEL_UPDATE"
         | "CHANNEL_DELETE"
         | "GUILD_CREATE"
         | "GUILD_UPDATE"
         | "GUILD_DELETE"
         | "READY"
         | "READY_SUPPLEMENTAL"
   ) {
      // Finish publishing the worker result before checking a newer channel event.
      RECOVERY.lock().unwrap_or_else(PoisonError::into_inner)
   } else if let Ok(recovery) = RECOVERY.try_lock() {
      recovery
   } else {
      return;
   };
   let Some((job, data)) = recovery.take(
      store as usize,
      name,
      data,
      Instant::now(),
      discord::authorization_generation(),
   ) else {
      return;
   };
   drop(recovery);
   let Some(id) = gateway::event("CHANNEL_UPDATE") else {
      return;
   };
   let (Some(original), Some(sites)) = (ORIGINAL.get(), SITES.get()) else {
      return;
   };
   // SAFETY: Phoenix is still applying events under the live store's exclusive guard.
   let still_missing = unsafe {
      missing_overwrites(sites, store, job.channel.id) == Some(job.channel)
         && !has_sync(original(store, job.channel.id), sites.sync_len_offset)
   };
   if still_missing && discord::authorization_generation() == job.session && dispatch(id, &data) {
      if let Ok(mut recovery) = RECOVERY.try_lock() {
         recovery.complete(job);
      }
      log::info!("member list metadata: refreshed channel permissions");
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   const CHANNEL: Channel = Channel {
      account: 1,
      guild: 2,
      id: 3,
   };
   const METADATA: &str = r#"{"id":"3","guild_id":"2","type":0,"permission_overwrites":[{"id":"2","type":0,"allow":"0","deny":"1024"}]}"#;

   fn job(now: Instant) -> Job {
      Job {
         store: 4,
         channel: CHANNEL,
         session: 5,
         deadline: now + JOB_LIFETIME,
      }
   }

   fn reply(status: i32, data: &str) -> Response {
      Response {
         status,
         body: data.as_bytes().to_vec(),
      }
   }

   #[test]
   fn repair_reaches_the_matching_store_once() {
      let now = Instant::now();
      let job = job(now);
      let mut state = Recovery::new(now);
      let mut paths = Vec::new();
      state.start(job, now, |_| true);
      state.start(job, now, |_| panic!("duplicate request"));
      let result = refresh(
         job,
         &mut None,
         || true,
         |path| {
            paths.push(path.to_owned());
            match path {
               "/users/@me" => Some(reply(200, r#"{"id":"1"}"#)),
               "/channels/3" => Some(reply(200, METADATA)),
               _ => None,
            }
         },
      );
      assert_eq!(paths, ["/users/@me", "/channels/3"]);
      state.finish(job, result, now);
      assert!(
         state
            .take(job.store + 1, "TYPING_START", "{}", now, job.session)
            .is_none()
      );
      assert_eq!(
         state.take(job.store, "TYPING_START", "{}", now, job.session),
         Some((job, METADATA.to_owned()))
      );
      assert!(
         state
            .take(job.store, "TYPING_START", "{}", now, job.session)
            .is_none()
      );
   }

   #[test]
   fn authoritative_empty_overwrites_finish_without_retry() {
      let now = Instant::now();
      let mut state = Recovery::new(now);
      let job = job(now);
      state.start(job, now, |_| true);
      let result = refresh(
         job,
         &mut Some((job.session, CHANNEL.account)),
         || true,
         |path| {
            assert_eq!(path, "/channels/3");
            Some(reply(
               200,
               r#"{"id":"3","guild_id":"2","type":0,"permission_overwrites":[]}"#,
            ))
         },
      );
      assert!(matches!(result, Refresh::Done));
      state.finish(job, result, now);
      assert!(
         state
            .take(job.store, "TYPING_START", "{}", now, job.session)
            .is_none()
      );
      state.start(job, now + RETRY_DELAY, |_| {
         panic!("empty channel fetched again")
      });
   }

   #[test]
   fn new_authorization_gets_its_own_attempts() {
      let now = Instant::now();
      for status in [401, 503] {
         let mut state = Recovery::new(now);
         let mut attempts = Vec::new();
         for elapsed in [0, 30, 90] {
            let now = now + Duration::from_secs(elapsed);
            let job = job(now);
            let mut result = None;
            state.start(job, now, |submitted| {
               result = Some(refresh(
                  submitted,
                  &mut Some((job.session, CHANNEL.account)),
                  || true,
                  |path| {
                     assert_eq!(path, "/channels/3");
                     attempts.push(elapsed);
                     Some(reply(status, "{}"))
                  },
               ));
               true
            });
            if let Some(result) = result {
               state.finish(job, result, now);
            }
         }
         let expected: &[u64] = if status == 401 { &[0] } else { &[0, 30, 90] };
         assert_eq!(attempts, expected, "HTTP {status}");
         let now = now + Duration::from_mins(3);
         let job = job(now);
         state.start(job, now, |_| panic!("retried an exhausted authorization"));
         let mut started = false;
         state.start(
            Job {
               session: job.session + 1,
               ..job
            },
            now,
            |_| {
               started = true;
               true
            },
         );
         assert!(started, "new authorization blocked after HTTP {status}");
      }
   }

   #[test]
   fn newer_metadata_reopens_completed_history_in_the_matching_store() {
      let now = Instant::now();
      let job = job(now);
      let mut state = Recovery::new(now);
      state.start(job, now, |_| true);
      state.finish(job, Refresh::Done, now);
      let now = now + REQUEST_INTERVAL;
      for (store, name, data) in [
         (job.store + 1, "CHANNEL_UPDATE", r#"{"id":"3"}"#),
         (job.store, "CHANNEL_UPDATE", r#"{"id":"4"}"#),
      ] {
         assert!(state.take(store, name, data, now, job.session).is_none());
         state.start(job, now, |_| {
            panic!("unrelated event reopened completed history")
         });
      }
      assert!(
         state
            .take(
               job.store,
               "CHANNEL_UPDATE",
               r#"{"id":"3"}"#,
               now,
               job.session
            )
            .is_none()
      );
      let mut started = false;
      state.start(job, now, |_| {
         started = true;
         true
      });
      assert!(started);
   }

   #[test]
   fn ready_result_from_an_old_authorization_does_not_block_repair() {
      let now = Instant::now();
      let job = job(now);
      let mut state = Recovery::new(now);
      state.start(job, now, |_| true);
      state.finish(job, Refresh::Channel(METADATA.to_owned()), now);
      state.start(
         Job {
            session: job.session - 1,
            ..job
         },
         now + REQUEST_INTERVAL,
         |_| panic!("stale lookup displaced a newer result"),
      );

      let mut started = false;
      state.start(
         Job {
            session: job.session + 1,
            ..job
         },
         now + REQUEST_INTERVAL,
         |_| {
            started = true;
            true
         },
      );
      assert!(started);
   }

   #[test]
   fn retry_cooldown_and_attempt_limit() {
      let mut now = Instant::now();
      let mut state = Recovery::new(now);
      for cooldown in [RETRY_DELAY, RETRY_DELAY * 2, RETRY_DELAY * 3] {
         let job = job(now);
         let mut submitted = None;
         state.start(job, now, |job| {
            submitted = Some(job);
            true
         });
         assert_eq!(submitted, Some(job));
         state.finish(job, Refresh::Retry, now);

         now += cooldown;
         let before = now.checked_sub(Duration::from_nanos(1)).unwrap();
         state.start(job, before, |_| {
            panic!("retried before the channel cooldown elapsed")
         });
      }
      state.start(job(now), now, |_| panic!("retried an exhausted channel"));
   }

   #[test]
   fn discards_updates_after_channel_or_session_changes() {
      let now = Instant::now();
      let job = job(now);
      for (name, data, session) in [
         ("CHANNEL_UPDATE", r#"{"id":"3"}"#, job.session),
         ("CHANNEL_DELETE", r#"{"id":"3"}"#, job.session),
         ("READY", "{}", job.session),
         ("TYPING_START", "{}", job.session + 1),
      ] {
         let mut state = Recovery::new(now);
         state.start(job, now, |_| true);
         assert!(state.take(job.store, name, data, now, session).is_none());
         state.finish(job, Refresh::Channel(METADATA.to_owned()), now);
         assert!(
            state
               .take(job.store, "TYPING_START", "{}", now, job.session)
               .is_none()
         );
      }
   }

   #[test]
   fn account_mismatch_stops_before_the_channel_request() {
      let job = job(Instant::now());
      let mut verified = None;
      let mut requests = 0;
      let result = refresh(
         job,
         &mut verified,
         || true,
         |path| {
            requests += 1;
            assert_eq!(path, "/users/@me");
            Some(reply(200, r#"{"id":"99"}"#))
         },
      );
      assert_eq!(requests, 1);
      assert!(matches!(result, Refresh::Retry));
      assert_eq!(verified, None);
   }

   #[test]
   fn channel_payloads_determine_refresh_outcome() {
      enum Expected {
         Channel,
         Done,
         Retry,
      }

      use Expected::{Channel as Payload, Done, Retry};
      let job = job(Instant::now());
      for (name, data, expected) in [
         ("text channel", METADATA.to_owned(), Payload),
         (
            "announcement channel",
            METADATA.replacen(r#""type":0"#, r#""type":5"#, 1),
            Payload,
         ),
         (
            "voice channel",
            METADATA.replacen(r#""type":0"#, r#""type":2"#, 1),
            Done,
         ),
         ("no visibility bits", METADATA.replace("1024", "512"), Done),
         ("malformed JSON", "{".to_owned(), Retry),
         (
            "missing overwrites",
            r#"{"id":"3","guild_id":"2","type":0}"#.to_owned(),
            Retry,
         ),
         (
            "wrong channel",
            METADATA.replace(r#""id":"3""#, r#""id":"8""#),
            Retry,
         ),
         (
            "wrong guild",
            METADATA.replace(r#""guild_id":"2""#, r#""guild_id":"8""#),
            Retry,
         ),
         (
            "invalid permission",
            METADATA.replace("1024", "invalid"),
            Retry,
         ),
      ] {
         let result = refresh(
            job,
            &mut Some((job.session, CHANNEL.account)),
            || true,
            |path| {
               assert_eq!(path, "/channels/3", "{name}");
               Some(reply(200, &data))
            },
         );
         match (expected, result) {
            (Payload, Refresh::Channel(actual)) => assert_eq!(actual, data, "{name}"),
            (Done, Refresh::Done) | (Retry, Refresh::Retry) => {},
            _ => panic!("unexpected refresh result for {name}"),
         }
      }
   }

   #[test]
   fn rate_limit_blocks_other_channels_until_the_deadline() {
      let now = Instant::now();
      let job = job(now);
      let other = Job {
         channel: Channel { id: 8, ..CHANNEL },
         ..job
      };
      let limited = refresh(
         job,
         &mut None,
         || true,
         |path| {
            assert_eq!(path, "/users/@me");
            Some(reply(429, r#"{"retry_after":41.5}"#))
         },
      );
      let retry_after = Duration::from_millis(41_500);
      assert!(matches!(limited, Refresh::Limited(delay) if delay == retry_after));
      for (name, result, delay) in [
         ("41.5-second 429", limited, retry_after),
         (
            "Duration::MAX overflow",
            Refresh::Limited(Duration::MAX),
            RETRY_DELAY,
         ),
      ] {
         let mut state = Recovery::new(now);
         state.start(job, now, |_| true);
         state.finish(job, result, now);
         let deadline = now + delay;
         let before = deadline.checked_sub(Duration::from_nanos(1)).unwrap();
         state.start(other, before, |_| {
            panic!("{name} allowed a different channel before the deadline")
         });
         state.start(other, deadline, |_| true);
         assert!(
            matches!(state.pending, Some((started, Pending::Fetching)) if started == other),
            "{name} blocked a different channel at the deadline"
         );
      }
   }

   #[test]
   fn rate_limits_defer_the_same_channel_without_exhausting_its_repairs() {
      let mut now = Instant::now();
      let mut state = Recovery::new(now);
      let delay = Duration::from_secs(4);
      for _ in 0..ATTEMPTS {
         let job = job(now);
         state.start(job, now, |_| true);
         assert!(matches!(state.pending, Some((active, Pending::Fetching)) if active == job));
         state.finish(job, Refresh::Limited(delay), now);
         state.start(job, now + delay / 2, |_| panic!("retried too soon"));
         now += delay;
      }
      let job = job(now);
      state.start(job, now, |_| true);
      state.finish(job, Refresh::Channel(METADATA.into()), now);
      assert!(
         state
            .take(job.store, "TYPING_START", "{}", now, job.session)
            .is_some()
      );
   }

   #[test]
   fn sync_length_reports_whether_the_list_has_synced() {
      let synced = [1usize];
      let empty = [0usize];
      // SAFETY: both synthetic lists hold the requested field at offset zero.
      unsafe {
         assert!(has_sync(synced.as_ptr().cast(), 0));
         assert!(!has_sync(empty.as_ptr().cast(), 0));
         assert!(!has_sync(std::ptr::null(), 0));
      }
   }

   #[test]
   fn native_lookup_reads_visibility_overwrites_on_this_abi() {
      #[repr(C)]
      struct Store {
         tag: u64,
         user: u64,
         location: [u64; 2],
         overwrites: [u64; 4],
         size: usize,
      }

      unsafe extern "C" fn locate(base: *const u8, id: &u64) -> *const u8 {
         if *id == CHANNEL.id {
            base
         } else {
            std::ptr::null()
         }
      }

      #[unsafe(naked)]
      unsafe extern "C" fn overwrites() {
         #[cfg(windows)]
         naked_asm!("mov rax, rcx", "mov rdx, [rcx + 32]", "ret");
         #[cfg(target_os = "linux")]
         naked_asm!("mov rax, rdi", "mov rdx, [rdi + 32]", "ret");
      }

      let mut store = Store {
         tag: 1,
         user: CHANNEL.account,
         location: [1, CHANNEL.guild],
         overwrites: [CHANNEL.guild, 0, 0, 0],
         size: 1,
      };
      let sites = MemberListMetadata {
         lookup: 0,
         watch_return: 0,
         prologue: phoenix_sigs::desktop::Prologue {
            pattern: phoenix_hook::pattern::Pattern::new("90"),
            len: 1,
         },
         channel_location: locate as *const () as usize,
         channel_index: std::mem::offset_of!(Store, location),
         guild_offset: size_of::<u64>(),
         overwrites: overwrites as *const () as usize,
         overwrites_base: std::mem::offset_of!(Store, overwrites),
         account_tag: std::mem::offset_of!(Store, tag),
         account_id: std::mem::offset_of!(Store, user),
         sync_len_offset: 0,
      };
      let inspect = |store: &Store| {
         // SAFETY: the offsets describe Store and both fixtures borrow their arguments.
         unsafe { missing_overwrites(&sites, std::ptr::from_ref(store).cast(), CHANNEL.id) }
      };
      assert_eq!(inspect(&store), Some(CHANNEL));
      store.overwrites[2] = VIEW_CHANNEL;
      assert_eq!(inspect(&store), None);
      store.size = 0;
      assert_eq!(inspect(&store), Some(CHANNEL));
      store.location[0] = 0;
      assert_eq!(inspect(&store), None);
   }
}
