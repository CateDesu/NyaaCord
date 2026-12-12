//! `phoenix.discord.onRequest` and `onResponse`, hooks on Phoenix's own API
//! traffic.

use std::{
   cell::{Cell, RefCell},
   rc::{Rc, Weak},
   sync::{Arc, mpsc::Sender},
};

use rquickjs::{CatchResultExt, Ctx, Exception, Function, Object, Value};

use crate::{
   discord,
   js::{Engine, Registry, restart_budget},
};

#[cfg(test)]
static RESPONSE_JSON_PARSES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Shared body text and invalid-JSON marker across hooks inspecting the same
/// body version. Each `json()` call parses an isolated JS object so in-place
/// mutations or throws in one plugin never leak into another.
struct BodyState<'js> {
   original: Arc<Vec<u8>>,
   modified: Option<Vec<u8>>,
   text: Option<Rc<String>>,
   js_text: Option<rquickjs::String<'js>>,
   invalid_json: Rc<Cell<bool>>,
}

impl<'js> BodyState<'js> {
   fn new(original: Arc<Vec<u8>>) -> Self {
      Self {
         original,
         modified: None,
         text: None,
         js_text: None,
         invalid_json: Rc::new(Cell::new(false)),
      }
   }

   fn bytes(&self) -> &[u8] {
      self.modified.as_deref().unwrap_or(self.original.as_slice())
   }

   fn text(&mut self) -> Rc<String> {
      if let Some(text) = &self.text {
         return Rc::clone(text);
      }
      let owned = String::from_utf8_lossy(self.bytes()).into_owned();
      let shared = Rc::new(owned);
      self.text = Some(Rc::clone(&shared));
      shared
   }

   fn js_text(&mut self, ctx: &Ctx<'js>) -> rquickjs::Result<rquickjs::String<'js>> {
      if let Some(text) = &self.js_text {
         return Ok(text.clone());
      }
      let text = self.text();
      let js = rquickjs::String::from_str(ctx.clone(), text.as_str())?;
      self.js_text = Some(js.clone());
      Ok(js)
   }

   fn replace(&mut self, next_body: Vec<u8>) {
      self.clear_js_refs();
      self.invalid_json = Rc::new(Cell::new(false));
      self.text = None;
      self.modified = Some(next_body);
   }

   fn clear_js_refs(&mut self) {
      self.js_text = None;
   }

   fn into_outcome(mut self) -> discord::ResponseBody {
      self.clear_js_refs();
      self
         .modified
         .map_or(discord::ResponseBody::Unchanged, discord::ResponseBody::Replaced)
   }
}

impl Engine {
   /// Runs matching `phoenix.discord.onRequest` hooks on an outgoing Discord
   /// API request.
   #[must_use]
   pub fn intercept_request(
      &self,
      matched: &[u64],
      method: &str,
      path: &str,
      body: &[u8],
   ) -> discord::RequestAction {
      self.with(|ctx| {
         let Some(registry) = ctx.userdata::<Registry<'_>>() else {
            return discord::RequestAction::Pass;
         };
         let hooks = {
            let map = registry.request_hooks.borrow();
            matched
               .iter()
               .filter_map(|id| {
                  let (plugin, function) = map.get(id)?;
                  Some((plugin.clone(), function.clone()))
               })
               .collect::<Vec<_>>()
         };
         drop(registry);
         if hooks.is_empty() {
            return discord::RequestAction::Pass;
         }
         let mut current_body = Rc::new(String::from_utf8_lossy(body).into_owned());
         let mut cached_js = rquickjs::String::from_str(ctx.clone(), current_body.as_str())
            .catch(&ctx)
            .ok();
         let mut invalid_json = Rc::new(Cell::new(false));
         let mut changed = false;
         for (plugin, function) in hooks {
            restart_budget(&ctx);
            let Ok(req) = Object::new(ctx.clone()).catch(&ctx) else {
               break;
            };
            let _ = req.set("method", method).catch(&ctx);
            let _ = req.set("path", path).catch(&ctx);
            if let Some(js) = &cached_js {
               let _ = req.set("body", js.clone()).catch(&ctx);
            } else {
               let _ = req.set("body", current_body.as_str()).catch(&ctx);
            }
            if let Ok(json_fn) =
               json_parser_fn(&ctx, Rc::clone(&current_body), Rc::clone(&invalid_json), false)
                  .catch(&ctx)
            {
               let _ = req.set("json", json_fn).catch(&ctx);
            }
            match function.call::<_, Value<'_>>((req,)).catch(&ctx) {
               Ok(result) if result.as_bool() == Some(false) => {
                  return discord::RequestAction::Drop;
               },
               Ok(ref result) => {
                  if let Some(text) = extract_hook_body_text(&ctx, result) {
                     invalid_json = Rc::new(Cell::new(false));
                     cached_js = rquickjs::String::from_str(ctx.clone(), &text)
                        .catch(&ctx)
                        .ok();
                     current_body = Rc::new(text);
                     changed = true;
                  }
               },
               Err(err) => log::error!("[{plugin}] onRequest: {err}"),
            }
         }
         if changed {
            let owned = Rc::try_unwrap(current_body).unwrap_or_else(|shared| (*shared).clone());
            discord::RequestAction::Replace(owned.into_bytes())
         } else {
            discord::RequestAction::Pass
         }
      })
   }

   /// Runs matching `phoenix.discord.onResponse` hooks (sync or async) on an
   /// incoming Discord API reply, sending the final body through `done`.
   pub fn intercept_response(
      &self,
      matched: Vec<u64>,
      method: String,
      path: String,
      status: i32,
      body: Vec<u8>,
      done: Sender<(i32, Vec<u8>)>,
   ) {
      let shared = Arc::new(body);
      let original = Arc::clone(&shared);
      let responder = discord::ResponseResponder::new(status, move |new_status, outcome| {
         let bytes = match outcome {
            discord::ResponseBody::Replaced(replaced) => replaced,
            discord::ResponseBody::Unchanged => {
               Arc::try_unwrap(original).unwrap_or_else(|arc| (*arc).clone())
            },
         };
         let _ = done.send((new_status, bytes));
      });
      self.intercept_response_shared(matched, method, path, status, shared, responder);
   }

   /// Runs matching `phoenix.discord.onResponse` hooks without eagerly cloning
   /// `body`, invoking `responder` once the hook chain completes.
   pub fn intercept_response_shared(
      &self,
      matched: Vec<u64>,
      method: String,
      path: String,
      status: i32,
      body: Arc<Vec<u8>>,
      responder: discord::ResponseResponder,
   ) {
      self.with(|ctx| {
         let pending = Pending {
            remaining: matched,
            method,
            path,
            status,
            body: BodyState::new(body),
            responder,
         };
         run_response_chain(&ctx, pending);
      });
   }
}

fn json_parser_fn<'js>(
   ctx: &Ctx<'js>,
   source: Rc<String>,
   invalid_json: Rc<Cell<bool>>,
   #[cfg_attr(not(test), allow(unused_variables))] count_response_parse: bool,
) -> rquickjs::Result<Function<'js>> {
   Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      if source.is_empty() || invalid_json.get() {
         return Value::new_null(ctx);
      }
      #[cfg(test)]
      if count_response_parse {
         RESPONSE_JSON_PARSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
      }
      ctx.json_parse(source.as_str())
         .catch(&ctx)
         .unwrap_or_else(|_| {
            invalid_json.set(true);
            Value::new_null(ctx)
         })
   })
}

/// Extracts replacement body text from `{ body: string | object }` returned by
/// `onRequest` / `onResponse`, clearing any JS exception thrown while reading
/// or stringifying it.
fn extract_hook_body_text<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Option<String> {
   let obj = value.as_object()?;
   let new_body = obj.get::<_, Value<'js>>("body").catch(ctx).ok()?;
   if new_body.is_undefined() || new_body.is_null() {
      return None;
   }
   if let Some(text) = new_body.as_string() {
      return text.to_string().catch(ctx).ok();
   }
   ctx.json_stringify(new_body)
      .catch(ctx)
      .ok()
      .flatten()
      .and_then(|json| json.to_string().catch(ctx).ok())
}

/// Extracts replacement body bytes from `{ body: string | object }` returned by
/// `onResponse`.
fn extract_hook_body<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Option<Vec<u8>> {
   extract_hook_body_text(ctx, value).map(String::into_bytes)
}

/// Extracts a replacement status from `{ status: number }` returned by
/// `onResponse`: lets a hook turn a Discord 404 into a 200 with a body of its
/// own. Out-of-range values leave the reply's status alone.
fn extract_hook_status(ctx: &Ctx<'_>, value: &Value<'_>) -> Option<i32> {
   let status = value
      .as_object()?
      .get::<_, Value<'_>>("status")
      .catch(ctx)
      .ok()?;
   let status = status.as_int()?;
   (100..=599).contains(&status).then_some(status)
}

/// What the rest of a response chain needs. A promise's fulfil and reject
/// handlers share one, and whichever runs first takes it.
pub(super) struct Pending<'js> {
   remaining: Vec<u64>,
   method: String,
   path: String,
   status: i32,
   body: BodyState<'js>,
   responder: discord::ResponseResponder,
}

pub(super) type WaitingResponse<'js> = Weak<RefCell<Option<Pending<'js>>>>;

pub(super) fn resume_after_unload<'js>(ctx: &Ctx<'js>, registry: &Registry<'js>, plugin: &str) {
   let waiting = registry
      .waiting_responses
      .borrow_mut()
      .remove(plugin)
      .unwrap_or_default();
   for response in waiting {
      if let Some(shared) = response.upgrade()
         && let Some(mut pending) = take_pending(&shared)
      {
         let hooks = registry.response_hooks.borrow();
         pending
            .remaining
            .retain(|id| hooks.get(id).is_some_and(|(owner, _)| owner != plugin));
         drop(hooks);
         run_response_chain(ctx, pending);
      }
   }
}

fn take_pending<'js>(shared: &RefCell<Option<Pending<'js>>>) -> Option<Pending<'js>> {
   shared.borrow_mut().take()
}

/// Chains matching `onResponse` hooks sequentially, supporting both synchronous
/// and Promise-returning handlers without blocking Phoenix's `wasm-guest`
/// thread.
fn run_response_chain<'js>(ctx: &Ctx<'js>, mut pending: Pending<'js>) {
   while !pending.remaining.is_empty() {
      let hook_id = pending.remaining.remove(0);
      let hook = ctx.userdata::<Registry<'js>>().and_then(|registry| {
         let map = registry.response_hooks.borrow();
         let (plugin, function) = map.get(&hook_id)?;
         Some((plugin.clone(), function.clone()))
      });
      let Some((plugin, function)) = hook else {
         continue;
      };
      let Ok(res_obj) = Object::new(ctx.clone()).catch(ctx) else {
         break;
      };
      let _ = res_obj.set("method", pending.method.as_str()).catch(ctx);
      let _ = res_obj.set("path", pending.path.as_str()).catch(ctx);
      let _ = res_obj.set("status", pending.status).catch(ctx);
      let body_text = pending.body.text();
      if let Ok(js_text) = pending.body.js_text(ctx).catch(ctx) {
         let _ = res_obj.set("body", js_text).catch(ctx);
      } else {
         let _ = res_obj.set("body", body_text.as_str()).catch(ctx);
      }
      if let Ok(json_fn) =
         json_parser_fn(ctx, body_text, Rc::clone(&pending.body.invalid_json), true).catch(ctx)
      {
         let _ = res_obj.set("json", json_fn).catch(ctx);
      }
      restart_budget(ctx);
      let result = match function.call::<_, Value<'js>>((res_obj,)).catch(ctx) {
         Ok(result) => result,
         Err(err) => {
            log::error!("[{plugin}] onResponse: {err}");
            continue;
         },
      };
      let Some(promise) = result.as_promise() else {
         if let Some(next_body) = extract_hook_body(ctx, &result) {
            pending.body.replace(next_body);
         }
         if let Some(next_status) = extract_hook_status(ctx, &result) {
            pending.status = next_status;
         }
         continue;
      };

      // Release JS string refs before suspending across a Promise so untraced
      // Rust closures hold no JS values during waits or Engine::drop.
      pending.body.clear_js_refs();
      let shared = Rc::new(RefCell::new(Some(pending)));
      if let Some(registry) = ctx.userdata::<Registry<'js>>() {
         let mut waiting = registry.waiting_responses.borrow_mut();
         let responses = waiting.entry(plugin.clone()).or_default();
         responses.retain(|response| response.strong_count() != 0);
         responses.push(Rc::downgrade(&shared));
      }
      let ok_shared = Rc::clone(&shared);
      let ok = Function::new(ctx.clone(), move |value: Value<'js>| {
         let Some(mut rest) = take_pending(&ok_shared) else {
            return;
         };
         if let Some(next_body) = extract_hook_body(value.ctx(), &value) {
            rest.body.replace(next_body);
         }
         if let Some(next_status) = extract_hook_status(value.ctx(), &value) {
            rest.status = next_status;
         }
         run_response_chain(value.ctx(), rest);
      });
      let err_shared = Rc::clone(&shared);
      let err_plugin = plugin.clone();
      let err_fn = Function::new(ctx.clone(), move |reason: Value<'js>| {
         log::error!("[{err_plugin}] onResponse: {reason:?}");
         if let Some(rest) = take_pending(&err_shared) {
            run_response_chain(reason.ctx(), rest);
         }
      });
      let attach = (|| -> rquickjs::Result<()> {
         let then = promise.then()?;
         then.call::<_, ()>((rquickjs::function::This(promise.clone()), ok?, err_fn?))
      })();
      if let Err(err) = attach.catch(ctx) {
         log::error!("[{plugin}] onResponse promise: {err}");
         // Dropping the responder delivers the original response immediately.
         if let Some(mut rest) = take_pending(&shared) {
            rest.body.clear_js_refs();
            drop(rest);
         }
      }
      return;
   }
   let Pending {
      status,
      body,
      responder,
      ..
   } = pending;
   let outcome = body.into_outcome();
   // Drop `body` before calling `responder` so unchanged `Arc<Vec<u8>>` can unwrap cleanly.
   responder.finish(status, outcome);
}

pub fn add_discord_hooks<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   object: &Object<'js>,
) -> rquickjs::Result<()> {
   let owner = plugin.to_owned();
   object.set(
      "onRequest",
      Function::new(
         ctx.clone(),
         move |ctx: Ctx<'js>, filter: Object<'js>, handler: Function<'js>| {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let parsed = discord::RequestFilter {
               method: filter.get::<_, Option<String>>("method")?,
               path_prefix: filter.get::<_, Option<String>>("pathPrefix")?,
               path_suffix: filter.get::<_, Option<String>>("pathSuffix")?,
               path_includes: filter.get::<_, Option<String>>("pathIncludes")?,
            };
            ctx.userdata::<Registry<'js>>()
               .ok_or_else(|| Exception::throw_internal(&ctx, "no registry"))?
               .request_hooks
               .borrow_mut()
               .insert(id, (owner.clone(), handler));
            discord::add_request_hook(id, owner.clone(), parsed);
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
               if let Some(registry) = ctx.userdata::<Registry<'js>>() {
                  registry.request_hooks.borrow_mut().remove(&id);
               }
               discord::remove_request_hook(id);
            })
         },
      )?,
   )?;
   let owner_res = plugin.to_owned();
   object.set(
      "onResponse",
      Function::new(
         ctx.clone(),
         move |ctx: Ctx<'js>, filter: Object<'js>, handler: Function<'js>| {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let parsed = discord::RequestFilter {
               method: filter.get::<_, Option<String>>("method")?,
               path_prefix: filter.get::<_, Option<String>>("pathPrefix")?,
               path_suffix: filter.get::<_, Option<String>>("pathSuffix")?,
               path_includes: filter.get::<_, Option<String>>("pathIncludes")?,
            };
            ctx.userdata::<Registry<'js>>()
               .ok_or_else(|| Exception::throw_internal(&ctx, "no registry"))?
               .response_hooks
               .borrow_mut()
               .insert(id, (owner_res.clone(), handler));
            discord::add_response_hook(id, owner_res.clone(), parsed);
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
               if let Some(registry) = ctx.userdata::<Registry<'js>>() {
                  registry.response_hooks.borrow_mut().remove(&id);
               }
               discord::remove_response_hook(id);
            })
         },
      )?,
   )?;
   Ok(())
}

#[cfg(test)]
mod tests {
   use std::sync::{
      Mutex, PoisonError,
      atomic::Ordering,
      mpsc,
   };

   use phoenix_sigs::registry::GatewayRegistry;

   use super::*;

   static PARSE_TEST_LOCK: Mutex<()> = Mutex::new(());

   #[test]
   fn response_json_isolates_plugins_from_in_place_mutations_and_throws() {
      let _guard = PARSE_TEST_LOCK
         .lock()
         .unwrap_or_else(PoisonError::into_inner);
      let mut engine = Engine::new(&GatewayRegistry::default()).expect("engine");
      engine.install(
         "iso-test",
         r#"
            const state = phoenix.settings.define({
               isolatedAfterMutate: { type: "switch", title: "IsolatedAfterMutate", default: false },
               isolatedAfterThrow: { type: "switch", title: "IsolatedAfterThrow", default: false },
               seesRewrite: { type: "switch", title: "SeesRewrite", default: false },
               isolatedAfterRewrite: { type: "switch", title: "IsolatedAfterRewrite", default: false },
            });
            let firstObj = null;
            let rewrittenObj = null;
            phoenix.discord.onResponse(
               { method: "GET", pathPrefix: "/channels/", pathSuffix: "/messages" },
               (res) => {
                  firstObj = res.json();
                  firstObj.n = 999;
                  firstObj.poison = true;
               },
            );
            phoenix.discord.onResponse(
               { method: "GET", pathPrefix: "/channels/", pathSuffix: "/messages" },
               (res) => {
                  const secondObj = res.json();
                  state.isolatedAfterMutate =
                     secondObj !== firstObj && secondObj.n === 1 && secondObj.poison === undefined;
                  secondObj.n = 777;
                  throw new Error("midway failure");
               },
            );
            phoenix.discord.onResponse(
               { method: "GET", pathPrefix: "/channels/", pathSuffix: "/messages" },
               (res) => {
                  const thirdObj = res.json();
                  state.isolatedAfterThrow = thirdObj !== firstObj && thirdObj.n === 1;
                  return { body: JSON.stringify({ n: 2 }) };
               },
            );
            phoenix.discord.onResponse(
               { method: "GET", pathPrefix: "/channels/", pathSuffix: "/messages" },
               (res) => {
                  rewrittenObj = res.json();
                  state.seesRewrite = rewrittenObj !== firstObj && rewrittenObj.n === 2;
                  rewrittenObj.n = 888;
               },
            );
            phoenix.discord.onResponse(
               { method: "GET", pathPrefix: "/channels/", pathSuffix: "/messages" },
               (res) => {
                  const fifthObj = res.json();
                  state.isolatedAfterRewrite = fifthObj !== rewrittenObj && fifthObj.n === 2;
               },
            );
         "#
         .to_owned(),
      );

      let matched = discord::matching_response_hooks("GET", "/channels/123/messages");
      assert_eq!(matched.len(), 5);

      let (tx, rx) = mpsc::channel();
      let shared = Arc::new(br#"{"n":1}"#.to_vec());
      engine.intercept_response_shared(
         matched,
         "GET".to_owned(),
         "/channels/123/messages".to_owned(),
         200,
         shared,
         discord::ResponseResponder::new(200, move |status, body| {
            let _ = tx.send((status, body));
         }),
      );

      let (status, outcome) = rx.recv().expect("response chain finished");
      assert_eq!(status, 200);
      assert_eq!(outcome, discord::ResponseBody::Replaced(br#"{"n":2}"#.to_vec()));

      let info = engine
         .plugins()
         .into_iter()
         .find(|plugin| plugin.name == "iso-test")
         .expect("plugin info");
      assert!(info.error.is_none(), "plugin error: {:?}", info.error);
      let flag = |key: &str| {
         info
            .settings
            .iter()
            .find(|setting| setting.key == key)
            .map(|setting| setting.control.clone())
      };
      assert_eq!(flag("isolatedAfterMutate"), Some(crate::Control::Switch(true)));
      assert_eq!(flag("isolatedAfterThrow"), Some(crate::Control::Switch(true)));
      assert_eq!(flag("seesRewrite"), Some(crate::Control::Switch(true)));
      assert_eq!(flag("isolatedAfterRewrite"), Some(crate::Control::Switch(true)));

      discord::forget_response_hooks("iso-test");
   }

   #[test]
   fn request_and_async_response_json_isolate_plugins() {
      let _guard = PARSE_TEST_LOCK
         .lock()
         .unwrap_or_else(PoisonError::into_inner);
      let mut engine = Engine::new(&GatewayRegistry::default()).expect("engine");
      engine.install(
         "async-iso-test",
         r#"
            const state = phoenix.settings.define({
               reqIsolated: { type: "switch", title: "ReqIsolated", default: false },
               asyncIsolated: { type: "switch", title: "AsyncIsolated", default: false },
               rewritten: { type: "switch", title: "Rewritten", default: false },
            });
            phoenix.discord.onRequest(
               { method: "PATCH", pathPrefix: "/req-iso" },
               (req) => {
                  const data = req.json();
                  data.content = "corrupted";
               },
            );
            phoenix.discord.onRequest(
               { method: "PATCH", pathPrefix: "/req-iso" },
               (req) => {
                  const data = req.json();
                  state.reqIsolated = data.content === "clean";
               },
            );

            let firstObj = null;
            phoenix.discord.onResponse(
               { method: "GET", pathPrefix: "/async-iso" },
               async (res) => {
                  await Promise.resolve();
                  firstObj = res.json();
                  firstObj.v = "mutated";
               },
            );
            phoenix.discord.onResponse(
               { method: "GET", pathPrefix: "/async-iso" },
               async (res) => {
                  const secondObj = res.json();
                  state.asyncIsolated = secondObj !== firstObj && secondObj.v === "old";
                  await Promise.resolve();
                  return { body: { v: "new" } };
               },
            );
            phoenix.discord.onResponse(
               { method: "GET", pathPrefix: "/async-iso" },
               (res) => {
                  const thirdObj = res.json();
                  state.rewritten = thirdObj !== firstObj && thirdObj.v === "new";
               },
            );
         "#
         .to_owned(),
      );

      let req_matched = discord::matching_request_hooks("PATCH", "/req-iso");
      let req_action =
         engine.intercept_request(&req_matched, "PATCH", "/req-iso", br#"{"content":"clean"}"#);
      assert!(matches!(req_action, discord::RequestAction::Pass));

      let matched = discord::matching_response_hooks("GET", "/async-iso");
      let (tx, rx) = mpsc::channel();
      engine.intercept_response_shared(
         matched,
         "GET".to_owned(),
         "/async-iso".to_owned(),
         200,
         Arc::new(br#"{"v":"old"}"#.to_vec()),
         discord::ResponseResponder::new(200, move |status, body| {
            let _ = tx.send((status, body));
         }),
      );
      let (status, outcome) = rx.recv().expect("async chain finished");
      assert_eq!(status, 200);
      assert_eq!(
         outcome,
         discord::ResponseBody::Replaced(br#"{"v":"new"}"#.to_vec())
      );

      let info = engine
         .plugins()
         .into_iter()
         .find(|plugin| plugin.name == "async-iso-test")
         .expect("plugin info");
      assert!(info.error.is_none(), "plugin error: {:?}", info.error);
      let flag = |key: &str| {
         info
            .settings
            .iter()
            .find(|setting| setting.key == key)
            .map(|setting| setting.control.clone())
      };
      assert_eq!(flag("reqIsolated"), Some(crate::Control::Switch(true)));
      assert_eq!(flag("asyncIsolated"), Some(crate::Control::Switch(true)));
      assert_eq!(flag("rewritten"), Some(crate::Control::Switch(true)));

      discord::forget_request_hooks("async-iso-test");
      discord::forget_response_hooks("async-iso-test");
   }

   #[test]
   fn invalid_json_caches_failure_until_body_is_rewritten() {
      let _guard = PARSE_TEST_LOCK
         .lock()
         .unwrap_or_else(PoisonError::into_inner);
      let mut engine = Engine::new(&GatewayRegistry::default()).expect("engine");
      engine.install(
         "bad-json-test",
         r#"
            phoenix.discord.onResponse(
               { method: "GET", pathPrefix: "/bad-json" },
               (res) => {
                  if (res.json() !== null) throw new Error("expected null 1");
               },
            );
            phoenix.discord.onResponse(
               { method: "GET", pathPrefix: "/bad-json" },
               (res) => {
                  if (res.json() !== null) throw new Error("expected null 2");
                  return { body: JSON.stringify({ fixed: true }) };
               },
            );
            phoenix.discord.onResponse(
               { method: "GET", pathPrefix: "/bad-json" },
               (res) => {
                  if (res.json()?.fixed !== true) throw new Error("expected valid json after rewrite");
               },
            );
         "#
         .to_owned(),
      );

      RESPONSE_JSON_PARSES.store(0, Ordering::Relaxed);
      let bad_matched = discord::matching_response_hooks("GET", "/bad-json");
      let (tx, rx) = mpsc::channel();
      engine.intercept_response_shared(
         bad_matched,
         "GET".to_owned(),
         "/bad-json".to_owned(),
         200,
         Arc::new(b"not-json".to_vec()),
         discord::ResponseResponder::new(200, move |status, body| {
            let _ = tx.send((status, body));
         }),
      );
      let (_, bad_outcome) = rx.recv().expect("bad json chain finished");
      assert_eq!(
         bad_outcome,
         discord::ResponseBody::Replaced(br#"{"fixed":true}"#.to_vec())
      );
      assert_eq!(RESPONSE_JSON_PARSES.load(Ordering::Relaxed), 2);

      discord::forget_response_hooks("bad-json-test");
   }

   #[test]
   fn unchanged_response_releases_arc_for_zero_copy_unwrap() {
      let _guard = PARSE_TEST_LOCK
         .lock()
         .unwrap_or_else(PoisonError::into_inner);
      let mut engine = Engine::new(&GatewayRegistry::default()).expect("engine");
      engine.install(
         "readonly-hook",
         r#"
            phoenix.discord.onResponse(
               { method: "GET", pathPrefix: "/readonly" },
               (res) => {
                  const data = res.json();
                  if (!data) return;
               },
            );
         "#
         .to_owned(),
      );

      let matched = discord::matching_response_hooks("GET", "/readonly");
      let shared = Arc::new(br#"{"ok":true}"#.to_vec());
      let (tx, rx) = mpsc::channel();
      engine.intercept_response_shared(
         matched,
         "GET".to_owned(),
         "/readonly".to_owned(),
         200,
         Arc::clone(&shared),
         discord::ResponseResponder::new(200, move |status, body| {
            let _ = tx.send((status, body));
         }),
      );

      let (status, outcome) = rx.recv().expect("readonly chain finished");
      assert_eq!(status, 200);
      assert_eq!(outcome, discord::ResponseBody::Unchanged);
      let unwrapped = Arc::try_unwrap(shared).expect("original Arc must have strong count 1");
      assert_eq!(unwrapped, br#"{"ok":true}"#);

      discord::forget_response_hooks("readonly-hook");
   }

   #[test]
   fn invalid_json_and_throwing_getters_leave_no_dangling_js_exception() {
      let _guard = PARSE_TEST_LOCK
         .lock()
         .unwrap_or_else(PoisonError::into_inner);
      let mut engine = Engine::new(&GatewayRegistry::default()).expect("engine");
      engine.install(
         "exc-clean",
         r#"
            const state = phoenix.settings.define({
               reqOk: { type: "switch", title: "ReqOk", default: false },
               resOk: { type: "switch", title: "ResOk", default: false },
            });
            phoenix.discord.onRequest(
               { method: "POST", pathPrefix: "/exc-clean" },
               (req) => {
                  if (req.json() !== null) throw new Error("expected null");
                  const circular = {};
                  circular.self = circular;
                  return { body: circular };
               },
            );
            phoenix.discord.onRequest(
               { method: "POST", pathPrefix: "/exc-clean" },
               () => ({
                  get body() {
                     throw new Error("getter boom");
                  },
               }),
            );
            phoenix.discord.onRequest(
               { method: "POST", pathPrefix: "/exc-clean" },
               () => {
                  state.reqOk = true;
                  return { body: '{"ok":true}' };
               },
            );

            phoenix.discord.onResponse(
               { method: "GET", pathPrefix: "/exc-clean" },
               (res) => {
                  if (res.json() !== null) throw new Error("expected null");
                  return {
                     get body() {
                        throw new Error("res body boom");
                     },
                     get status() {
                        throw new Error("res status boom");
                     },
                  };
               },
            );
            phoenix.discord.onResponse(
               { method: "GET", pathPrefix: "/exc-clean" },
               () => {
                  state.resOk = true;
                  return { status: 201, body: { done: true } };
               },
            );
         "#
         .to_owned(),
      );

      let request_hooks = discord::matching_request_hooks("POST", "/exc-clean");
      let req_action = engine.intercept_request(&request_hooks, "POST", "/exc-clean", b"not-json");
      assert!(matches!(req_action, discord::RequestAction::Replace(ref b) if b == br#"{"ok":true}"#));

      let response_hooks = discord::matching_response_hooks("GET", "/exc-clean");
      let (tx, rx) = mpsc::channel();
      engine.intercept_response_shared(
         response_hooks,
         "GET".to_owned(),
         "/exc-clean".to_owned(),
         200,
         Arc::new(b"not-json".to_vec()),
         discord::ResponseResponder::new(200, move |status, body| {
            let _ = tx.send((status, body));
         }),
      );
      let (status, outcome) = rx.recv().expect("response chain finished");
      assert_eq!(status, 201);
      assert_eq!(
         outcome,
         discord::ResponseBody::Replaced(br#"{"done":true}"#.to_vec())
      );

      let info = engine
         .plugins()
         .into_iter()
         .find(|plugin| plugin.name == "exc-clean")
         .expect("plugin info");
      assert!(info.error.is_none(), "plugin error: {:?}", info.error);
      let flag = |key: &str| {
         info
            .settings
            .iter()
            .find(|setting| setting.key == key)
            .map(|setting| setting.control.clone())
      };
      assert_eq!(flag("reqOk"), Some(crate::Control::Switch(true)));
      assert_eq!(flag("resOk"), Some(crate::Control::Switch(true)));

      discord::forget_request_hooks("exc-clean");
      discord::forget_response_hooks("exc-clean");
   }

   #[test]
   fn unloading_a_waiting_plugin_resumes_other_hooks_and_discards_its_late_job() {
      let mut engine = Engine::new(&GatewayRegistry::default()).unwrap();
      let old = r"
         const s = phoenix.settings.define({count: {type:'number', title:'Count', default:0}});
         phoenix.discord.onResponse({pathPrefix:'/fixture-wait'}, async () => {
            await phoenix.fetch('fixture');
            s.count++;
            return {body: 'stale'};
         });
      ";
      engine.install("waiting-fixture", old.to_owned());
      engine.install(
         "next-fixture",
         r"
         phoenix.discord.onResponse({pathPrefix:'/fixture-wait'}, () => ({body:'continued'}));
      "
         .to_owned(),
      );
      let matched = discord::matching_response_hooks("GET", "/fixture-wait");
      let (tx, rx) = mpsc::channel();
      engine.intercept_response(
         matched,
         "GET".into(),
         "/fixture-wait".into(),
         200,
         vec![],
         tx,
      );
      assert!(rx.try_recv().is_err());
      let job = engine.with(|ctx| {
         *ctx
            .userdata::<Registry<'_>>()
            .unwrap()
            .pending
            .borrow()
            .keys()
            .next()
            .unwrap()
      });
      engine.reload("waiting-fixture");
      assert_eq!(rx.try_recv().unwrap(), (200, b"continued".to_vec()));
      engine.settle(job, crate::js::background::Settlement::Int(Ok(0)));
      let plugin = engine
         .plugins()
         .into_iter()
         .find(|info| info.name == "waiting-fixture")
         .unwrap();
      assert_eq!(plugin.settings[0].control, crate::Control::Number(0.0));
      engine.set_enabled("next-fixture", false);
      engine.set_enabled("waiting-fixture", false);
   }

   #[test]
   fn unloading_a_hook_discards_a_response_resolved_by_cleanup() {
      let mut engine = Engine::new(&GatewayRegistry::default()).unwrap();
      engine.install("cleanup-fixture", r"
         let finish;
         phoenix.discord.onResponse({pathPrefix:'/fixture-cleanup'}, () => new Promise(resolve => { finish = resolve; }));
         phoenix.discord.onResponse({pathPrefix:'/fixture-cleanup'}, () => ({status: 203}));
         phoenix.onUnload(() => finish({status: 201}));
      ".to_owned());
      engine.install(
         "other-cleanup-fixture",
         r"
         phoenix.discord.onResponse({pathPrefix:'/fixture-cleanup'}, () => ({body:'next'}));
      "
         .to_owned(),
      );
      let (tx, rx) = mpsc::channel();
      engine.intercept_response(
         discord::matching_response_hooks("GET", "/fixture-cleanup"),
         "GET".into(),
         "/fixture-cleanup".into(),
         200,
         vec![],
         tx,
      );
      assert!(rx.try_recv().is_err());
      engine.set_enabled("cleanup-fixture", false);
      assert_eq!(rx.try_recv().unwrap(), (200, b"next".to_vec()));
      engine.set_enabled("other-cleanup-fixture", false);
   }

   #[test]
   fn unsettled_async_response_hook_drops_cleanly_with_engine() {
      let _guard = PARSE_TEST_LOCK
         .lock()
         .unwrap_or_else(PoisonError::into_inner);
      let mut engine = Engine::new(&GatewayRegistry::default()).expect("engine");
      engine.install(
         "never-settle",
         r#"
            phoenix.discord.onResponse(
               { method: "GET", pathPrefix: "/never-settle" },
               (res) => {
                  void res.body;
                  return new Promise(() => {});
               },
            );
         "#
         .to_owned(),
      );

      let matched = discord::matching_response_hooks("GET", "/never-settle");
      let (tx, rx) = mpsc::channel();
      engine.intercept_response_shared(
         matched,
         "GET".to_owned(),
         "/never-settle".to_owned(),
         200,
         Arc::new(br#"{"pending":true}"#.to_vec()),
         discord::ResponseResponder::new(200, move |status, body| {
            let _ = tx.send((status, body));
         }),
      );
      drop(engine);
      let (status, outcome) = rx.recv().expect("responder falls back on engine drop");
      assert_eq!(status, 200);
      assert_eq!(outcome, discord::ResponseBody::Unchanged);

      discord::forget_response_hooks("never-settle");
   }
}
