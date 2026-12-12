//! Desktop `phoenix.ui` bindings backed by [`phoenix_ui_desktop`] and native
//! GPUI message accessories ([`crate::accessories`]).
//!
//! Native clipboard, toasts, notifications, and `addMessageAccessory` run live
//! on Desktop Phoenix. Unsupported UI-op slot hooks return harmless
//! no-op removers so cross-platform plugins load cleanly without throwing.

use std::{
   cell::RefCell,
   path::{Path, PathBuf},
   rc::Rc,
   sync::{
      Arc, Mutex, PoisonError,
      atomic::{AtomicU64, Ordering},
   },
   time::{Duration, Instant},
};

use phoenix_runtime::{
   discord::RequestAction,
   js::{
      Engine, Registry,
      background::{Settlement, in_background_interactive},
      messages as runtime_messages, restart_budget,
   },
   local,
   store::{self, Cell},
};
use rquickjs::{
   Array, CatchResultExt, Ctx, Exception, Function, Object, Value,
   function::{Opt, This},
};
use serde_json::value::RawValue;

use crate::{
   accessories::{self, RenderedAccessory},
   composer::{self, ComposerButtonMeta},
   context_menu::{self, ActionMeta},
   emoji,
   js::Desktop,
   modal::{self, ModalButton, ModalSection, PageModalSpec},
   typing,
};

#[derive(Clone)]
pub struct DesktopAccessory<'js> {
   pub id: u64,
   pub plugin: String,
   pub priority: i32,
   pub render: Function<'js>,
}

#[derive(Clone)]
pub struct DesktopAction<'js> {
   pub id: u64,
   pub plugin: String,
   pub label: String,
   pub icon: Option<String>,
   pub danger: bool,
   pub priority: i32,
   pub visible: Option<Function<'js>>,
   pub on_press: Function<'js>,
}

impl DesktopAction<'_> {
   pub fn meta(&self) -> ActionMeta {
      ActionMeta {
         id: self.id,
         label: self.label.clone(),
         icon: self.icon.clone(),
         danger: self.danger,
         priority: self.priority,
         has_visible: self.visible.is_some(),
      }
   }
}

#[derive(Clone)]
pub struct DesktopComposerButton<'js> {
   pub id: u64,
   pub plugin: String,
   pub icon: String,
   pub label: String,
   pub tooltip: Option<String>,
   pub tint: Option<u32>,
   pub priority: i32,
   pub on_press: Function<'js>,
}

impl DesktopComposerButton<'_> {
   pub fn meta(&self) -> ComposerButtonMeta {
      ComposerButtonMeta {
         id: self.id,
         icon: self.icon.clone(),
         label: self.label.clone(),
         tooltip: self.tooltip.clone(),
         tint: self.tint,
         priority: self.priority,
      }
   }
}

fn noop_handle<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
   let remove = Function::new(ctx.clone(), || {})?;
   remove.set("update", Function::new(ctx.clone(), || {})?)?;
   remove.set("close", Function::new(ctx.clone(), || {})?)?;
   Ok(remove)
}

fn parse_rendered(ctx: &Ctx<'_>, value: &Value<'_>, priority: i32) -> Option<RenderedAccessory> {
   if value.is_null() || value.is_undefined() || value.as_bool() == Some(false) {
      return None;
   }
   if let Some(s) = value.as_string() {
      let text = s.to_string().catch(ctx).ok()?;
      if text.is_empty() {
         return None;
      }
      return Some(RenderedAccessory {
         priority,
         text,
         color: None,
         tint: None,
      });
   }
   if let Some(obj) = value.as_object() {
      let text = obj
         .get::<_, Option<String>>("text")
         .catch(ctx)
         .ok()
         .flatten()
         .unwrap_or_default();
      let color = obj
         .get::<_, Option<f64>>("color")
         .catch(ctx)
         .ok()
         .flatten()
         .map(to_argb);
      let tint = obj
         .get::<_, Option<f64>>("tint")
         .catch(ctx)
         .ok()
         .flatten()
         .map(to_argb);
      if text.is_empty() && tint.is_none() {
         return None;
      }
      return Some(RenderedAccessory {
         priority,
         text,
         color,
         tint,
      });
   }
   None
}

fn evaluate_accessories_in_ctx<'js>(
   ctx: &Ctx<'js>,
   message_id: u64,
   epoch: u64,
) -> Vec<RenderedAccessory> {
   let Some(registry) = ctx.userdata::<Desktop<'js>>() else {
      return Vec::new();
   };
   let snapshot: Vec<DesktopAccessory<'js>> = registry.accessories.borrow().clone();
   drop(registry);
   if snapshot.is_empty() {
      return Vec::new();
   }

   let id_str = message_id.to_string();
   let Ok(arg) = Object::new(ctx.clone()).catch(ctx) else {
      return Vec::new();
   };
   let _ = arg.set("messageId", id_str.as_str()).catch(ctx);
   let _ = arg.set("channelId", Value::new_null(ctx.clone())).catch(ctx);
   let _ = arg
      .set("currentUserId", Value::new_null(ctx.clone()))
      .catch(ctx);
   if let Ok(reply) = Function::new(ctx.clone(), String::new).catch(ctx) {
      let _ = arg.set("reply", reply).catch(ctx);
   }

   let slots = Rc::new(RefCell::new(vec![None; snapshot.len()]));
   for (index, acc) in snapshot.into_iter().enumerate() {
      restart_budget(ctx);
      match acc.render.call::<_, Value<'_>>((arg.clone(),)).catch(ctx) {
         Ok(val) if val.is_promise() => {
            if let Some(promise) = val.as_object()
               && let Ok(then) = promise.get::<_, Function<'_>>("then").catch(ctx)
            {
               let mid = message_id;
               let resolved_slots = Rc::clone(&slots);
               let prio = acc.priority;
               let err_plugin = acc.plugin.clone();
               let on_resolve =
                  Function::new(ctx.clone(), move |ctx: Ctx<'js>, resolved: Value<'js>| {
                     if accessories::is_current_render(mid, epoch)
                        && let Some(item) = parse_rendered(&ctx, &resolved, prio)
                     {
                        let mut slots = resolved_slots.borrow_mut();
                        slots[index] = Some(item);
                        let items = slots.iter().flatten().cloned().collect();
                        drop(slots);
                        accessories::set_rendered(mid, epoch, items);
                     }
                  })
                  .catch(ctx);
               let on_reject = Function::new(ctx.clone(), move |reason: Value<'js>| {
                  log::error!("[{err_plugin}] addMessageAccessory promise: {reason:?}");
               })
               .catch(ctx);
               if let (Ok(on_resolve), Ok(on_reject)) = (on_resolve, on_reject)
                  && let Err(err) = then
                     .call::<_, Value<'_>>((This(promise.clone()), on_resolve, on_reject))
                     .catch(ctx)
               {
                  log::error!("[{}] addMessageAccessory promise: {err}", acc.plugin);
               }
            }
         },
         Ok(val) => {
            if let Some(rendered) = parse_rendered(ctx, &val, acc.priority) {
               slots.borrow_mut()[index] = Some(rendered);
            }
         },
         Err(err) => {
            log::error!("[{}] addMessageAccessory render: {err}", acc.plugin);
         },
      }
   }
   match Rc::try_unwrap(slots) {
      Ok(slots) => slots.into_inner().into_iter().flatten().collect(),
      Err(slots) => slots.borrow().iter().flatten().cloned().collect(),
   }
}

/// Evaluates every registered desktop `addMessageAccessory` for `message_id`.
#[cfg(test)]
pub fn render_accessories(engine: &Engine, message_id: u64, epoch: u64) -> Vec<RenderedAccessory> {
   engine.with(|ctx| evaluate_accessories_in_ctx(&ctx, message_id, epoch))
}

/// Evaluates a batch of pending `(message_id, epoch)` requests inside a single
/// `engine.with(...)` entry so the worker acquires `STATE.js` and drains
/// promise jobs once per batch instead of once per message ID.
pub fn render_accessories_batch(
   engine: &Engine,
   requests: &[(u64, u64)],
) -> Vec<(u64, u64, Vec<RenderedAccessory>)> {
   if requests.is_empty() {
      return Vec::new();
   }
   engine.with(|ctx| {
      let mut out = Vec::with_capacity(requests.len());
      for &(message_id, epoch) in requests {
         // An explicit refresh can finish while this worker waits for the engine.
         if accessories::is_pending_render(message_id, epoch) {
            let items = evaluate_accessories_in_ctx(&ctx, message_id, epoch);
            out.push((message_id, epoch, items));
         }
      }
      out
   })
}

#[expect(
   clippy::cast_possible_truncation,
   clippy::cast_sign_loss,
   reason = "ARGB colors are 0..=0xFFFFFFFF, and `as` saturates the rest"
)]
const fn to_argb(color: f64) -> u32 {
   color as u32
}

fn add_message_accessory<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   options: &Object<'js>,
) -> rquickjs::Result<Function<'js>> {
   static NEXT_ID: AtomicU64 = AtomicU64::new(1);

   let render = options.get::<_, Function<'js>>("render")?;
   let priority = options.get::<_, Option<i32>>("priority")?.unwrap_or(0);
   let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);

   let count = {
      let registry = ctx
         .userdata::<Desktop<'js>>()
         .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?;
      let mut list = registry.accessories.borrow_mut();
      list.push(DesktopAccessory {
         id,
         plugin: plugin.to_owned(),
         priority,
         render,
      });
      list.len()
   };
   accessories::set_active_count(count);
   accessories::clear_cache();

   let remove = Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      if let Some(registry) = ctx.userdata::<Desktop<'js>>() {
         let mut list = registry.accessories.borrow_mut();
         let before = list.len();
         list.retain(|entry| entry.id != id);
         if list.len() != before {
            accessories::set_active_count(list.len());
            accessories::clear_cache();
            accessories::invalidate_discord_windows();
         }
      }
   })?;
   remove.set(
      "update",
      Function::new(
         ctx.clone(),
         move |ctx: Ctx<'js>, message_id: Opt<String>| {
            let active = ctx.userdata::<Desktop<'js>>().is_some_and(|registry| {
               registry
                  .accessories
                  .borrow()
                  .iter()
                  .any(|entry| entry.id == id)
            });
            if !active {
               return;
            }
            if let Some(mid) = message_id.0.and_then(|s| s.parse::<u64>().ok()) {
               let epoch = accessories::begin_render(mid);
               let items = evaluate_accessories_in_ctx(&ctx, mid, epoch);
               accessories::set_rendered(mid, epoch, items);
            } else {
               accessories::clear_cache();
               accessories::invalidate_discord_windows();
            }
         },
      )?,
   )?;
   Ok(remove)
}

struct CachedMeId {
   db_path: PathBuf,
   session_gen: u64,
   me_id: Arc<str>,
   fetched_at: Instant,
}

const ME_CACHE_TTL: Duration = Duration::from_secs(30);
static ME_ID_CACHE: Mutex<Option<CachedMeId>> = Mutex::new(None);

/// Whether any `phoenix.messages.onSend` interceptor is currently registered.
#[must_use]
pub fn has_send_interceptors() -> bool {
   runtime_messages::has_send_interceptors()
}

fn fetch_me_id(db: &Path) -> Option<String> {
   store::meta(db, "me")
      .ok()
      .flatten()
      .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
      .and_then(|val| {
         val.get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
      })
}

fn cached_me_id_for_db_with(
   db: &Path,
   session_gen: u64,
   now: Instant,
   fetch: impl FnOnce(&Path) -> Option<String>,
) -> Option<Arc<str>> {
   let cached = ME_ID_CACHE
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .as_ref()
      .filter(|entry| {
         entry.db_path == db
            && entry.session_gen == session_gen
            && now.saturating_duration_since(entry.fetched_at) < ME_CACHE_TTL
      })
      .map(|entry| Arc::clone(&entry.me_id));
   if cached.is_some() {
      return cached;
   }

   let resolved = fetch(db);
   if let Some(id) = resolved {
      let me_id: Arc<str> = Arc::from(id);
      let mut guard = ME_ID_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
      if guard
         .as_ref()
         .is_none_or(|entry| entry.session_gen <= session_gen)
      {
         *guard = Some(CachedMeId {
            db_path: db.to_path_buf(),
            session_gen,
            me_id: Arc::clone(&me_id),
            fetched_at: now,
         });
      }
      drop(guard);
      return Some(me_id);
   }

   let mut guard = ME_ID_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
   if guard.as_ref().is_some_and(|entry| {
      entry.db_path != db
         || entry.session_gen != session_gen
         || now.saturating_duration_since(entry.fetched_at) >= ME_CACHE_TTL
   }) {
      *guard = None;
   }
   None
}

fn cached_me_id_for_db(db: &Path) -> Option<Arc<str>> {
   cached_me_id_for_db_with(
      db,
      phoenix_runtime::discord::session_generation(),
      Instant::now(),
      fetch_me_id,
   )
}

fn cached_me_id() -> Option<Arc<str>> {
   let state = phoenix_runtime::state()?;
   let db = store::database(&state.files_dir()).ok()?;
   cached_me_id_for_db(&db)
}

fn cached_message_and_me(channel_id: u64, message_id: u64) -> (Option<Arc<str>>, Option<Arc<str>>) {
   let Some(state) = phoenix_runtime::state() else {
      return (None, None);
   };
   let Ok(db) = store::database(&state.files_dir()) else {
      return (None, None);
   };
   // Phoenix keys messages `<channel>:<message>`, each zero-padded to 20 digits.
   // Use direct primary-key lookup when `channel_id` is known, keeping the
   // wildcard scan only as a fallback when `channel_id == 0`.
   let rows = if channel_id != 0 {
      store::query(
         &db,
         "SELECT v FROM messages WHERE k = ?",
         &[format!("{channel_id:020}:{message_id:020}")],
      )
   } else {
      store::query(
         &db,
         "SELECT v FROM messages WHERE k LIKE ? LIMIT 1",
         &[format!("%:{message_id:020}")],
      )
   };
   let msg_json = rows
      .ok()
      .and_then(|rows| rows.first("v").and_then(Cell::text).map(Arc::from));
   let me_id = cached_me_id_for_db(&db);
   (msg_json, me_id)
}

fn resolve_message_and_me(channel_id: u64, message_id: u64) -> (Option<Arc<str>>, Option<Arc<str>>) {
   if let Some(memory) = context_menu::menu_message(message_id) {
      return (Some(memory), cached_me_id());
   }
   cached_message_and_me(channel_id, message_id)
}

fn build_message_context_from<'js>(
   ctx: &Ctx<'js>,
   message_id: u64,
   channel_id: u64,
   msg_json: Option<&str>,
   me_id: Option<&str>,
) -> rquickjs::Result<Object<'js>> {
   let arg = Object::new(ctx.clone())?;
   let id_str = message_id.to_string();
   arg.set("messageId", id_str.as_str())?;
   if channel_id != 0 {
      let ch_str = channel_id.to_string();
      arg.set("channelId", ch_str.as_str())?;
   } else {
      arg.set("channelId", Value::new_null(ctx.clone()))?;
   }
   if let Some(json) = msg_json
      && let Ok(parsed) = ctx.json_parse(json).catch(ctx)
   {
      arg.set("message", parsed)?;
   } else {
      arg.set("message", Value::new_null(ctx.clone()))?;
   }
   if let Some(me) = me_id {
      arg.set("currentUserId", me)?;
   } else {
      arg.set("currentUserId", Value::new_null(ctx.clone()))?;
   }
   if let Ok(reply) = Function::new(ctx.clone(), String::new) {
      arg.set("reply", reply)?;
   }
   Ok(arg)
}

fn build_message_context<'js>(
   ctx: &Ctx<'js>,
   message_id: u64,
   channel_id: u64,
   include_message: bool,
) -> rquickjs::Result<Object<'js>> {
   let (msg_json, me_id) = if include_message {
      resolve_message_and_me(channel_id, message_id)
   } else {
      (None, None)
   };
   build_message_context_from(
      ctx,
      message_id,
      channel_id,
      msg_json.as_deref(),
      me_id.as_deref(),
   )
}

/// Evaluates a batch of `addMessageAction` synchronous `visible(ctx)`
/// predicates inside one `engine.with(...)` call, resolving the message JSON
/// and cached `me` user ID at most once for the batch.
pub fn check_actions_visible(
   engine: &Engine,
   action_ids: &[u64],
   message_id: u64,
   channel_id: u64,
) -> Vec<bool> {
   if action_ids.is_empty() {
      return Vec::new();
   }
   let (msg_json, me_id) = resolve_message_and_me(channel_id, message_id);
   engine.with(|ctx| {
      let predicates: Vec<Option<(String, Function<'_>)>> = ctx
         .userdata::<Desktop<'_>>()
         .map_or_else(
            || vec![None; action_ids.len()],
            |registry| {
               let list = registry.actions.borrow();
               action_ids
                  .iter()
                  .map(|&action_id| {
                     let entry = list.iter().find(|e| e.id == action_id)?;
                     Some((entry.plugin.clone(), entry.visible.clone()?))
                  })
                  .collect()
            },
         );
      let mut out = Vec::with_capacity(predicates.len());
      for predicate in predicates {
         let Some((plugin, visible)) = predicate else {
            out.push(true);
            continue;
         };
         let Ok(arg) = build_message_context_from(
            &ctx,
            message_id,
            channel_id,
            msg_json.as_deref(),
            me_id.as_deref(),
         ) else {
            out.push(true);
            continue;
         };
         restart_budget(&ctx);
         let shown = match visible.call::<_, Value<'_>>((arg,)).catch(&ctx) {
            Ok(val) if val.is_promise() => true,
            Ok(val) => val.as_bool().unwrap_or(true),
            Err(err) => {
               log::error!("[{plugin}] addMessageAction visible: {err}");
               false
            },
         };
         out.push(shown);
      }
      out
   })
}

/// Invokes a registered `addMessageAction`'s `onPress(ctx)` callback.
pub fn invoke_message_action(engine: &Engine, action_id: u64, message_id: u64, channel_id: u64) {
   engine.with(|ctx| {
      let Some((plugin, on_press)) = ctx.userdata::<Desktop<'_>>().and_then(|registry| {
         let list = registry.actions.borrow();
         let entry = list.iter().find(|e| e.id == action_id)?;
         Some((entry.plugin.clone(), entry.on_press.clone()))
      }) else {
         return;
      };
      let Ok(arg) = build_message_context(&ctx, message_id, channel_id, true) else {
         return;
      };
      restart_budget(&ctx);
      if let Err(err) = on_press.call::<_, Value<'_>>((arg,)).catch(&ctx) {
         log::error!("[{plugin}] addMessageAction onPress: {err}");
      }
   });
   crate::gpui::invalidate_plugins_cache();
}

fn add_message_action<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   options: &Object<'js>,
) -> rquickjs::Result<Function<'js>> {
   static NEXT_ID: AtomicU64 = AtomicU64::new(1);

   let label = options.get::<_, String>("label")?;
   let icon = options.get::<_, Option<String>>("icon")?;
   let danger = options.get::<_, Option<bool>>("danger")?.unwrap_or(false);
   let priority = options.get::<_, Option<i32>>("priority")?.unwrap_or(0);
   let visible = options.get::<_, Option<Function<'js>>>("visible")?;
   let on_press = options.get::<_, Function<'js>>("onPress")?;
   let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);

   let meta = {
      let registry = ctx
         .userdata::<Desktop<'js>>()
         .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?;
      let mut list = registry.actions.borrow_mut();
      list.push(DesktopAction {
         id,
         plugin: plugin.to_owned(),
         label,
         icon,
         danger,
         priority,
         visible,
         on_press,
      });
      list.iter().map(DesktopAction::meta).collect()
   };
   context_menu::sync_actions(meta);

   let remove = Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      if let Some(registry) = ctx.userdata::<Desktop<'js>>() {
         let mut list = registry.actions.borrow_mut();
         let before = list.len();
         list.retain(|entry| entry.id != id);
         if list.len() != before {
            let meta = list.iter().map(DesktopAction::meta).collect();
            context_menu::sync_actions(meta);
         }
      }
   })?;
   remove.set("update", Function::new(ctx.clone(), || {})?)?;
   Ok(remove)
}

fn build_ui_context<'js>(ctx: &Ctx<'js>, channel_id: u64) -> rquickjs::Result<Object<'js>> {
   let arg = Object::new(ctx.clone())?;
   let ch_opt = (channel_id != 0).then(|| channel_id.to_string());
   if let Some(ch) = &ch_opt {
      arg.set("channelId", ch.as_str())?;
   } else {
      arg.set("channelId", Value::new_null(ctx.clone()))?;
   }
   if let Some(me) = cached_me_id() {
      arg.set("currentUserId", me.as_ref())?;
   } else {
      arg.set("currentUserId", Value::new_null(ctx.clone()))?;
   }
   let reply_channel = ch_opt;
   let reply = Function::new(ctx.clone(), move |text: String| -> String {
      let Some(ch) = reply_channel.as_deref() else {
         return String::new();
      };
      let Ok(embeds) = RawValue::from_string("[]".to_owned()) else {
         return String::new();
      };
      let options = local::Options {
         author: "NyaaCord",
         guild_id: None,
         embeds: &embeds,
      };
      local::add(ch, &text, &options).unwrap_or_default()
   })?;
   arg.set("reply", reply)?;
   Ok(arg)
}

/// Invokes a registered `addComposerButton`'s `onPress(ctx)` callback on the
/// `QuickJS` worker thread.
pub fn invoke_composer_button(engine: &Engine, button_id: u64, channel_id: u64) {
   engine.with(|ctx| {
      let Some((plugin, on_press)) = ctx.userdata::<Desktop<'_>>().and_then(|registry| {
         let list = registry.composer_buttons.borrow();
         let entry = list.iter().find(|e| e.id == button_id)?;
         Some((entry.plugin.clone(), entry.on_press.clone()))
      }) else {
         return;
      };
      let Ok(arg) = build_ui_context(&ctx, channel_id) else {
         return;
      };
      restart_budget(&ctx);
      if let Err(err) = on_press.call::<_, Value<'_>>((arg,)).catch(&ctx) {
         log::error!("[{plugin}] addComposerButton onPress: {err}");
      }
   });
   crate::gpui::invalidate_plugins_cache();
}

fn add_composer_button<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   options: &Object<'js>,
) -> rquickjs::Result<Function<'js>> {
   static NEXT_ID: AtomicU64 = AtomicU64::new(1);

   let icon = options.get::<_, String>("icon")?;
   let label = options.get::<_, String>("label")?;
   let tooltip = options.get::<_, Option<String>>("tooltip")?;
   let tint = options.get::<_, Option<f64>>("tint")?.map(to_argb);
   let priority = options.get::<_, Option<i32>>("priority")?.unwrap_or(0);
   let on_press = options.get::<_, Function<'js>>("onPress")?;
   let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);

   let meta = {
      let registry = ctx
         .userdata::<Desktop<'js>>()
         .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?;
      let mut list = registry.composer_buttons.borrow_mut();
      list.push(DesktopComposerButton {
         id,
         plugin: plugin.to_owned(),
         icon,
         label,
         tooltip,
         tint,
         priority,
         on_press,
      });
      list.iter().map(DesktopComposerButton::meta).collect()
   };
   composer::sync_buttons(meta);

   let remove = Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      if let Some(registry) = ctx.userdata::<Desktop<'js>>() {
         let mut list = registry.composer_buttons.borrow_mut();
         let before = list.len();
         list.retain(|entry| entry.id != id);
         if list.len() != before {
            let meta = list.iter().map(DesktopComposerButton::meta).collect();
            composer::sync_buttons(meta);
         }
      }
   })?;
   remove.set(
      "update",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, patch: Opt<Value<'js>>| {
         let Some(object) = patch.0.as_ref().and_then(Value::as_object) else {
            return;
         };
         let Some(registry) = ctx.userdata::<Desktop<'js>>() else {
            return;
         };
         let mut list = registry.composer_buttons.borrow_mut();
         let Some(entry) = list.iter_mut().find(|entry| entry.id == id) else {
            return;
         };
         if let Ok(Some(icon)) = object.get::<_, Option<String>>("icon").catch(&ctx) {
            entry.icon = icon;
         }
         if let Ok(Some(label)) = object.get::<_, Option<String>>("label").catch(&ctx) {
            entry.label = label;
         }
         if let Ok(value) = object.get::<_, Value<'_>>("tooltip").catch(&ctx) {
            if value.is_null() {
               entry.tooltip = None;
            } else if let Some(text) = value.as_string().and_then(|s| s.to_string().catch(&ctx).ok()) {
               entry.tooltip = Some(text);
            }
         }
         if let Ok(value) = object.get::<_, Value<'_>>("tint").catch(&ctx) {
            if value.is_null() {
               entry.tint = None;
            } else if let Some(color) = value.as_number() {
               entry.tint = Some(to_argb(color));
            }
         }
         let meta = list.iter().map(DesktopComposerButton::meta).collect();
         drop(list);
         composer::sync_buttons(meta);
      })?,
   )?;
   Ok(remove)
}

/// Hides supported Desktop Phoenix UI elements (`"composer.gift"`) until the
/// returned remover runs or the plugin unloads. Unknown ids return a no-op.
fn hide_element<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   accessibility_id: &str,
) -> rquickjs::Result<Function<'js>> {
   static NEXT_ID: AtomicU64 = AtomicU64::new(1);

   if accessibility_id != "composer.gift" {
      return noop_handle(ctx);
   }

   let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
   {
      let registry = ctx
         .userdata::<Desktop<'js>>()
         .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?;
      registry
         .gift_hiders
         .borrow_mut()
         .push((id, plugin.to_owned()));
   }
   composer::set_gift_hidden(true);

   let remove = Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      if let Some(registry) = ctx.userdata::<Desktop<'js>>() {
         let mut hiders = registry.gift_hiders.borrow_mut();
         let before = hiders.len();
         hiders.retain(|(existing, _)| *existing != id);
         if hiders.len() != before {
            let keep_hidden = !hiders.is_empty();
            drop(hiders);
            composer::set_gift_hidden(keep_hidden);
         }
      }
   })?;
   remove.set("update", Function::new(ctx.clone(), || {})?)?;
   Ok(remove)
}

fn invoke_page_button(button_id: u64) {
   let Some(engine) = phoenix_runtime::engine() else {
      return;
   };
   engine.with(|ctx| {
      let Some((plugin, on_press)) = ctx.userdata::<Desktop<'_>>().and_then(|registry| {
         let page = registry.page.borrow();
         let page = page.as_ref()?;
         if !modal::page_is_open(page.id) {
            return None;
         }
         Some((page.plugin.clone(), page.buttons.get(&button_id)?.clone()))
      }) else {
         return;
      };
      if let Err(err) = on_press.call::<_, Value<'_>>(()).catch(&ctx) {
         log::error!("[{plugin}] openPage button onPress: {err}");
      }
   });
}

fn open_page<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   options: &Object<'js>,
) -> rquickjs::Result<Object<'js>> {
   static NEXT_BTN: AtomicU64 = AtomicU64::new(1);

   let title = options
      .get::<_, Option<String>>("title")?
      .unwrap_or_else(|| "NyaaCord".to_owned());
   let sections_js = options.get::<_, Option<Array<'js>>>("sections")?;

   let mut sections = Vec::new();
   let mut new_buttons = Vec::new();
   if let Some(arr) = sections_js {
      for entry in arr.iter::<Object<'js>>() {
         let Ok(sec) = entry else {
            continue;
         };
         let kind = sec.get::<_, Option<String>>("type")?.unwrap_or_default();
         let sec_title = sec.get::<_, Option<String>>("title")?;
         match kind.as_str() {
            "buttons" => {
               let mut buttons = Vec::new();
               if let Some(btns) = sec.get::<_, Option<Array<'js>>>("buttons")? {
                  for item in btns.iter::<Object<'js>>() {
                     let Ok(btn) = item else {
                        continue;
                     };
                     let Ok(label) = btn.get::<_, String>("label") else {
                        continue;
                     };
                     let danger = btn.get::<_, Option<bool>>("danger")?.unwrap_or(false);
                     let on_press = btn.get::<_, Option<Function<'js>>>("onPress")?;
                     let btn_id = NEXT_BTN.fetch_add(1, Ordering::Relaxed);
                     if let Some(func) = on_press {
                        new_buttons.push((btn_id, func));
                     }
                     buttons.push(ModalButton {
                        label,
                        danger,
                        on_press: Arc::new(move || invoke_page_button(btn_id)),
                     });
                  }
               }
               sections.push(ModalSection::Buttons {
                  title: sec_title,
                  buttons,
               });
            },
            "code" => {
               let text = sec.get::<_, Option<String>>("text")?.unwrap_or_default();
               let monospace = sec.get::<_, Option<bool>>("monospace")?.unwrap_or(true);
               let highlight = sec.get::<_, Option<bool>>("highlight")?.unwrap_or(false);
               sections.push(ModalSection::Code {
                  title: sec_title,
                  text,
                  monospace,
                  highlight,
               });
            },
            "text" => {
               let text = sec.get::<_, Option<String>>("text")?.unwrap_or_default();
               sections.push(ModalSection::Text {
                  title: sec_title,
                  text,
               });
            },
            _ => {},
         }
      }
   }

   let modal_id = modal::open_page(PageModalSpec { title, sections });
   if let Some(registry) = ctx.userdata::<Desktop<'js>>() {
      *registry.choice.borrow_mut() = None;
      *registry.page.borrow_mut() = Some(super::PluginPage {
         id: modal_id,
         plugin: plugin.to_owned(),
         buttons: new_buttons.into_iter().collect(),
      });
   }
   let obj = Object::new(ctx.clone())?;
   obj.set(
      "close",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
         modal::close_page(modal_id);
         if let Some(registry) = ctx.userdata::<Desktop<'js>>() {
            registry
               .page
               .borrow_mut()
               .take_if(|page| page.id == modal_id);
         }
      })?,
   )?;
   Ok(obj)
}

/// Wires desktop `phoenix.ui`, `phoenix.messages.onSend` / `onEmojiPick`, and
/// `phoenix.commands` onto the plugin's API objects.
pub fn desktop_patch_api<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   api: &Object<'js>,
   messages: &Object<'js>,
) -> rquickjs::Result<()> {
   let name = plugin.to_owned();
   messages.set(
      "onSend",
      Function::new(
         ctx.clone(),
         move |ctx: Ctx<'js>, function: Function<'js>| on_send(&ctx, &name, function),
      )?,
   )?;
   let name = plugin.to_owned();
   messages.set(
      "onEmojiPick",
      Function::new(
         ctx.clone(),
         move |ctx: Ctx<'js>, _function: Opt<Value<'js>>| on_emoji_pick(&ctx, &name),
      )?,
   )?;
   let name = plugin.to_owned();
   messages.set(
      "suppressTyping",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
         suppress_typing(&ctx, &name)
      })?,
   )?;
   let commands = Object::new(ctx.clone())?;
   commands.set(
      "register",
      Function::new(ctx.clone(), |ctx: Ctx<'js>, _options: Opt<Value<'js>>| {
         noop_handle(&ctx)
      })?,
   )?;
   commands.set(
      "list",
      Function::new(ctx.clone(), |ctx: Ctx<'js>| rquickjs::Array::new(ctx))?,
   )?;
   api.set("commands", commands)?;
   api.set("ui", desktop_ui_object(ctx, plugin)?)
}

pub fn desktop_ui_object<'js>(ctx: &Ctx<'js>, plugin: &str) -> rquickjs::Result<Object<'js>> {
   let ui = Object::new(ctx.clone())?;
   ui.set(
      "toast",
      Function::new(ctx.clone(), |message: String| {
         phoenix_ui_desktop::toast(&message);
      })?,
   )?;
   ui.set(
      "copy",
      Function::new(ctx.clone(), |ctx: Ctx<'js>, text: String| {
         phoenix_ui_desktop::copy(&text)
            .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))
      })?,
   )?;
   ui.set(
      "notify",
      Function::new(ctx.clone(), |ctx: Ctx<'js>, options: Object<'js>| {
         let title = options
            .get::<_, Option<String>>("title")?
            .unwrap_or_default();
         let body = options.get::<_, Option<String>>("body")?;
         phoenix_ui_desktop::notify(&title, body.as_deref());
         noop_handle(&ctx)
      })?,
   )?;

   let owner = plugin.to_owned();
   ui.set(
      "addMessageAccessory",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         add_message_accessory(&ctx, &owner, &options)
      })?,
   )?;

   let action_owner = plugin.to_owned();
   ui.set(
      "addMessageAction",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         add_message_action(&ctx, &action_owner, &options)
      })?,
   )?;

   let composer_owner = plugin.to_owned();
   ui.set(
      "addComposerButton",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         add_composer_button(&ctx, &composer_owner, &options)
      })?,
   )?;

   let page_owner = plugin.to_owned();
   ui.set(
      "openPage",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         open_page(&ctx, &page_owner, &options)
      })?,
   )?;

   let hide_owner = plugin.to_owned();
   ui.set(
      "hide",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, id: Opt<String>| {
         hide_element(&ctx, &hide_owner, id.0.as_deref().unwrap_or_default())
      })?,
   )?;

   install_noop_ui_shims(ctx, &ui)?;
   let owner = plugin.to_owned();
   ui.set(
      "choose",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         choose_dialog(&ctx, &owner, &options)
      })?,
   )?;
   let owner = plugin.to_owned();
   ui.set(
      "showSheet",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         sheet_dialog(&ctx, &owner, &options)
      })?,
   )?;
   Ok(ui)
}

fn install_noop_ui_shims<'js>(ctx: &Ctx<'js>, ui: &Object<'js>) -> rquickjs::Result<()> {
   for slot_fn in [
      "addHeaderButton",
      "addProfileSection",
      "addProfileTab",
      "patchProps",
      "onEvent",
      "onNode",
      "mount",
      "dispatch",
      "update",
   ] {
      ui.set(
         slot_fn,
         Function::new(ctx.clone(), |ctx: Ctx<'js>| noop_handle(&ctx))?,
      )?;
   }
   for query_fn in ["find", "findDown"] {
      ui.set(
         query_fn,
         Function::new(ctx.clone(), |ctx: Ctx<'js>| rquickjs::Array::new(ctx))?,
      )?;
   }
   for nullable_fn in ["node", "root"] {
      ui.set(
         nullable_fn,
         Function::new(ctx.clone(), |ctx: Ctx<'js>| Value::new_null(ctx))?,
      )?;
   }
   Ok(())
}

/// `phoenix.ui.choose` as a native Mana modal; the picked index, or -1 when it
/// was dismissed.
fn choose_dialog<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   options: &Object<'js>,
) -> rquickjs::Result<rquickjs::Promise<'js>> {
   let title = options.get::<_, Option<String>>("title")?;
   let message = options.get::<_, Option<String>>("message")?;
   let items = parse_choice_options(ctx, options)?;
   if message.is_none() && items.is_empty() {
      return Err(Exception::throw_type(
         ctx,
         "choose needs options or a message",
      ));
   }
   let body = message.map(|text| ModalSection::Text { title: None, text });
   let title = title.unwrap_or_else(|| "NyaaCord".to_owned());
   ask_dialog(ctx, plugin, title, body, items)
}

/// `phoenix.ui.showSheet` as a native Mana modal with the code viewer.
fn sheet_dialog<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   options: &Object<'js>,
) -> rquickjs::Result<rquickjs::Promise<'js>> {
   let title = options.get::<_, Option<String>>("title")?;
   let text = options.get::<_, String>("text")?;
   let monospace = options
      .get::<_, Option<bool>>("monospace")?
      .unwrap_or_default();
   let highlight = options
      .get::<_, Option<bool>>("highlight")?
      .unwrap_or_default();
   let items = parse_choice_options(ctx, options)?;
   let body = ModalSection::Code {
      title: None,
      text,
      monospace,
      highlight,
   };
   let title = title.unwrap_or_else(|| "NyaaCord".to_owned());
   ask_dialog(ctx, plugin, title, Some(body), items)
}

fn ask_dialog<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   title: String,
   body: Option<ModalSection>,
   items: Vec<modal::ChoiceOption>,
) -> rquickjs::Result<rquickjs::Promise<'js>> {
   let registry = ctx
      .userdata::<Desktop<'js>>()
      .ok_or_else(|| Exception::throw_internal(ctx, "no desktop registry"))?;
   let choice = Arc::new(modal::Choice::new());
   let waiting = Arc::clone(&choice);
   let promise = in_background_interactive(ctx, plugin, move || {
      Settlement::Int(Ok(waiting.answer(Duration::from_mins(10))))
   })?;
   // Open in call order, after reserving a worker and before this plugin can unload.
   if promise.state() == rquickjs::promise::PromiseState::Pending {
      if modal::show_choice(&choice, title, body, items) {
         *registry.page.borrow_mut() = None;
      }
      *registry.choice.borrow_mut() = Some((plugin.to_owned(), choice));
   }
   Ok(promise)
}

fn parse_choice_options<'js>(
   ctx: &Ctx<'js>,
   options: &Object<'js>,
) -> rquickjs::Result<Vec<modal::ChoiceOption>> {
   Ok(options
      .get::<_, Option<Vec<Value<'js>>>>("options")?
      .unwrap_or_default()
      .into_iter()
      .filter_map(|option| {
         if let Some(label) = option.as_string() {
            return Some(modal::ChoiceOption {
               label: label.to_string().catch(ctx).ok()?,
               danger: false,
            });
         }
         let option = option.as_object()?;
         Some(modal::ChoiceOption {
            label: option
               .get::<_, Option<String>>("label")
               .catch(ctx)
               .ok()
               .flatten()?,
            danger: option
               .get::<_, Option<bool>>("danger")
               .catch(ctx)
               .ok()
               .flatten()
               .unwrap_or_default(),
         })
      })
      .collect())
}

/// Runs registered `phoenix.messages.onSend` hooks against the JSON payload
/// of an outgoing `POST /channels/<channel_id>/messages` request on desktop.
pub fn intercept_send_body(engine: &Engine, channel_id: &str, body: &[u8]) -> RequestAction {
   if !has_send_interceptors() {
      return RequestAction::Pass;
   }
   engine.with(|ctx| {
      let Some(registry) = ctx.userdata::<Registry<'_>>() else {
         runtime_messages::set_send_interceptor_count(0);
         return RequestAction::Pass;
      };
      let interceptors = registry
         .interceptors
         .borrow()
         .iter()
         .map(|(_, plugin, function)| (plugin.clone(), function.clone()))
         .collect::<Vec<_>>();
      drop(registry);
      runtime_messages::set_send_interceptor_count(interceptors.len());
      if interceptors.is_empty() {
         return RequestAction::Pass;
      }
      let Ok(mut payload) = serde_json::from_slice::<serde_json::Value>(body) else {
         return RequestAction::Pass;
      };
      let Some(original) = payload
         .get("content")
         .and_then(serde_json::Value::as_str)
         .map(str::to_owned)
      else {
         return RequestAction::Pass;
      };
      let Ok(argument) = Object::new(ctx.clone()).catch(&ctx) else {
         return RequestAction::Pass;
      };
      let _ = argument.set("channelId", channel_id).catch(&ctx);

      let mut value = original.clone();
      for (plugin, function) in interceptors {
         restart_budget(&ctx);
         match function
            .call::<_, Value<'_>>((value.clone(), argument.clone()))
            .catch(&ctx)
         {
            Ok(result) if result.as_bool() == Some(false) => {
               return RequestAction::Drop;
            },
            Ok(result) => {
               if let Some(text) = result
                  .as_string()
                  .and_then(|text| text.to_string().catch(&ctx).ok())
               {
                  value = text;
               }
            },
            Err(err) => log::error!("[{plugin}] onSend: {err}"),
         }
      }
      if value == original {
         return RequestAction::Pass;
      }
      if let Some(obj) = payload.as_object_mut() {
         obj.insert("content".to_owned(), serde_json::Value::String(value));
      }
      serde_json::to_vec(&payload).map_or(RequestAction::Pass, RequestAction::Replace)
   })
}

/// Counts the handler toward the emoji unlock. Desktop has no picker presses
/// to give it: the unlocked picker inserts the emoji itself.
fn on_emoji_pick<'js>(ctx: &Ctx<'js>, plugin: &str) -> rquickjs::Result<Function<'js>> {
   static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

   let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
   let registry = ctx
      .userdata::<Desktop<'js>>()
      .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?;
   registry
      .emoji_pickers
      .borrow_mut()
      .push((id, plugin.to_owned()));
   emoji::unlock(true);
   drop(registry);
   Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      if let Some(registry) = ctx.userdata::<Desktop<'js>>() {
         let mut pickers = registry.emoji_pickers.borrow_mut();
         pickers.retain(|(existing, _)| *existing != id);
         emoji::unlock(!pickers.is_empty());
      }
   })
}

/// Suppresses Desktop Phoenix's local typing-start trigger until the returned
/// remover is called or the plugin unloads.
fn suppress_typing<'js>(ctx: &Ctx<'js>, plugin: &str) -> rquickjs::Result<Function<'js>> {
   static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

   let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
   let registry = ctx
      .userdata::<Desktop<'js>>()
      .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?;
   registry
      .typing_suppressors
      .borrow_mut()
      .push((id, plugin.to_owned()));
   typing::suppress(true);
   drop(registry);
   Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      if let Some(registry) = ctx.userdata::<Desktop<'js>>() {
         let mut suppressors = registry.typing_suppressors.borrow_mut();
         suppressors.retain(|(existing, _)| *existing != id);
         typing::suppress(!suppressors.is_empty());
      }
   })
}

pub fn on_send<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   function: Function<'js>,
) -> rquickjs::Result<Function<'js>> {
   static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

   let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
   let registry = ctx
      .userdata::<Registry<'js>>()
      .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?;
   let count = {
      let mut list = registry.interceptors.borrow_mut();
      list.push((id, plugin.to_owned(), function));
      list.len()
   };
   runtime_messages::set_send_interceptor_count(count);
   drop(registry);
   Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      if let Some(registry) = ctx.userdata::<Registry<'js>>() {
         let mut list = registry.interceptors.borrow_mut();
         list.retain(|(existing, ..)| *existing != id);
         runtime_messages::set_send_interceptor_count(list.len());
      }
   })
}

#[cfg(test)]
mod tests {
   use phoenix_runtime::{
      Chosen,
      discord::RequestAction,
      js::{Engine, compile, settings_object},
   };
   use phoenix_sigs::registry::GatewayRegistry;
   use rquickjs::{CatchResultExt, Object};

   use super::*;

   fn desktop_engine() -> Engine {
      let engine = Engine::new(&GatewayRegistry::default()).expect("engine");
      engine.with(|ctx| {
         ctx.store_userdata(Desktop::default())
            .expect("store Desktop userdata");
      });
      engine
   }

   fn eval_desktop_plugin(engine: &Engine, name: &str, source: &str) {
      let err = engine.with(|ctx| {
         let run = || -> rquickjs::Result<()> {
            let api = Object::new(ctx.clone())?;
            let messages = Object::new(ctx.clone())?;
            desktop_patch_api(&ctx, name, &api, &messages)?;
            api.set("messages", messages)?;
            api.set("settings", settings_object(&ctx, name)?)?;
            compile(&ctx, source)?.call((api,))
         };
         run().catch(&ctx).err().map(|err| err.to_string())
      });
      assert!(err.is_none(), "plugin {name} failed: {err:?}");
   }

   fn drop_desktop_engine(engine: Engine) {
      engine.with(|ctx| {
         let _ = ctx.remove_userdata::<Desktop<'_>>();
      });
      runtime_messages::set_send_interceptor_count(0);
      composer::sync_buttons(Vec::new());
      composer::set_gift_hidden(false);
      drop(engine);
   }

   static ACC_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

   #[test]
   fn unloading_a_dialog_owner_wakes_its_worker_and_leaves_other_modals_open() {
      let _modal = modal::MODAL_TEST_LOCK
         .lock()
         .unwrap_or_else(PoisonError::into_inner);
      let _desktop = ACC_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
      let engine = desktop_engine();
      eval_desktop_plugin(
         &engine,
         "dialog-owner",
         "phoenix.ui.choose({options:['OK']});",
      );
      engine.with(|ctx| {
         let registry = ctx.userdata::<Desktop<'_>>().unwrap();
         let choices = registry.choice.borrow();
         let (owner, choice) = choices.as_ref().unwrap();
         assert_eq!(owner, "dialog-owner");
         assert_eq!(choice.wait(Duration::ZERO), Some(-1));
      });
      let choice = Arc::new(modal::Choice::new());
      let id = modal::open_page(PageModalSpec {
         title: "Another page".to_owned(),
         sections: vec![],
      });
      engine.with(|ctx| {
         let registry = ctx.userdata::<Desktop<'_>>().unwrap();
         *registry.choice.borrow_mut() = Some(("dialog-owner".to_owned(), Arc::clone(&choice)));
         crate::js::unload(&ctx, "unrelated");
         assert_eq!(choice.wait(Duration::ZERO), None);
         crate::js::unload(&ctx, "dialog-owner");
         assert_eq!(choice.wait(Duration::ZERO), Some(-1));
         assert!(modal::page_is_open(id));
      });
      modal::close_page(id);
      drop_desktop_engine(engine);
   }

   #[test]
   fn replacing_plugin_pages_drops_previous_buttons_and_unload_closes_only_the_owner() {
      let _modal = modal::MODAL_TEST_LOCK
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let _desktop = ACC_TEST_LOCK
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let engine = desktop_engine();
      let open = r"phoenix.ui.openPage({sections:[{type:'buttons', buttons:[{label:'OK', onPress(){}}]}]});";
      eval_desktop_plugin(&engine, "old-page", open);
      eval_desktop_plugin(&engine, "new-page", open);
      engine.with(|ctx| {
         let registry = ctx.userdata::<Desktop<'_>>().unwrap();
         let page = registry.page.borrow();
         let active = page.as_ref().unwrap();
         assert_eq!(active.plugin, "new-page");
         assert_eq!(active.buttons.len(), 1);
         let id = active.id;
         drop(page);
         crate::js::unload(&ctx, "old-page");
         assert!(modal::page_is_open(id));
         crate::js::unload(&ctx, "new-page");
         assert!(!modal::page_is_open(id));
         assert!(registry.page.borrow().is_none());
      });
      drop_desktop_engine(engine);
   }

   #[test]
   fn async_message_accessory_resolves_and_sync_render_stays_healthy() {
      let _serial = ACC_TEST_LOCK
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let engine = desktop_engine();
      eval_desktop_plugin(
         &engine,
         "async-acc",
         r#"
            let calls = 0;
            phoenix.ui.addMessageAccessory({
               priority: 1,
               render: () => Promise.resolve("from-promise"),
            });
            phoenix.ui.addMessageAccessory({
               priority: 2,
               render: () => {
                  calls += 1;
                  return "sync-" + calls;
               },
            });
         "#,
      );
      let epoch = accessories::begin_render(123_456);
      let first = render_accessories(&engine, 123_456, epoch);
      assert_eq!(first.len(), 1);
      assert_eq!(first[0].text, "sync-1");
      // The worker finishing after drain must not clobber the async entry already
      // stored by the promise.
      assert!(!accessories::finish_pending(123_456, epoch, first));
      let cached = accessories::cached_for_test(123_456).expect("cached async+sync accessories");
      assert_eq!(
         cached
            .iter()
            .map(|item| item.text.as_str())
            .collect::<Vec<_>>(),
         vec!["from-promise", "sync-1"]
      );
      let second = render_accessories(&engine, 123_457, accessories::begin_render(123_457));
      assert_eq!(second.len(), 1);
      assert_eq!(second[0].text, "sync-2");
      drop_desktop_engine(engine);
   }

   #[test]
   fn current_render_keeps_both_resolutions_and_ignores_the_previous_render() {
      let _serial = ACC_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
      let engine = desktop_engine();
      eval_desktop_plugin(
         &engine,
         "two-accessories",
         r"
         const first = [], second = [];
         const handle = phoenix.ui.addMessageAccessory({
            render: () => new Promise(resolve => first.push(resolve)),
         });
         phoenix.ui.addMessageAccessory({
            render: () => new Promise(resolve => second.push(resolve)),
         });
         phoenix.settings.define({
            refresh: {type:'button', title:'Refresh', onPress() { handle.update('123456'); }},
            resolve: {type:'button', title:'Resolve', onPress() {
               second[1]('second');
               first[1]('first');
               first[0]({ get text() { handle(); return 'stale first'; } });
               second[0]('stale second');
            }},
         });
      ",
      );
      let epoch = accessories::begin_render(123_456);
      assert_eq!(render_accessories(&engine, 123_456, epoch), []);
      engine.press("two-accessories", "refresh");
      engine.press("two-accessories", "resolve");
      let items = accessories::cached_for_test(123_456).unwrap();
      assert_eq!(
         items
            .iter()
            .map(|item| item.text.as_str())
            .collect::<Vec<_>>(),
         ["first", "second"]
      );
      drop_desktop_engine(engine);
   }

   #[test]
   fn stale_async_accessory_after_remove_does_not_repopulate_cache() {
      let _serial = ACC_TEST_LOCK
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let engine = desktop_engine();
      eval_desktop_plugin(
         &engine,
         "async-unload",
         r#"
            let resolvePending;
            const remove = phoenix.ui.addMessageAccessory({
               priority: 1,
               render: () => new Promise((resolve) => { resolvePending = resolve; }),
            });
            phoenix.settings.define({
               finish: {
                  type: "button",
                  title: "Finish",
                  onPress() {
                     remove();
                     resolvePending("stale-after-remove");
                  }
               }
            });
         "#,
      );
      let epoch = accessories::begin_render(999_001);
      let initial = render_accessories(&engine, 999_001, epoch);
      assert_eq!(initial, Vec::new());
      assert!(!accessories::finish_pending(999_001, epoch, initial));

      // Removing the accessory clears the cache and bumps the epoch; resolving
      // the older promise afterward must not resurrect the removed accessory.
      engine.press("async-unload", "finish");
      assert_eq!(accessories::cached_for_test(999_001), None);
      drop_desktop_engine(engine);
   }

   #[test]
   fn stale_accessory_handle_after_reload_cannot_flush_active_cache() {
      let _serial = ACC_TEST_LOCK
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let engine = desktop_engine();
      eval_desktop_plugin(
         &engine,
         "reloader",
         r#"
            const handle = phoenix.ui.addMessageAccessory({
               priority: 1,
               render: () => "v1",
            });
            phoenix.settings.define({
               callOld: {
                  type: "button",
                  title: "Call old",
                  onPress() {
                     handle();
                     handle.update();
                     handle.update("777001");
                  },
               },
            });
         "#,
      );
      // Unload desktop registrations for reloader, then register a survivor and cache a message.
      engine.with(|ctx| crate::js::unload(&ctx, "reloader"));
      eval_desktop_plugin(
         &engine,
         "survivor",
         r#"
            phoenix.ui.addMessageAccessory({
               priority: 1,
               render: () => "alive",
            });
         "#,
      );
      let epoch = accessories::begin_render(777_001);
      let items = render_accessories(&engine, 777_001, epoch);
      assert!(accessories::finish_pending(777_001, epoch, items));
      assert_eq!(
         accessories::cached_for_test(777_001).unwrap()[0].text,
         "alive"
      );

      // Stale remover and update calls on an already-unloaded handle must not
      // clear the cache or invalidate survivor's rendered accessories.
      let before_epoch = accessories::cache_epoch();
      engine.press("reloader", "callOld");
      assert_eq!(accessories::cache_epoch(), before_epoch);
      assert_eq!(
         accessories::cached_for_test(777_001).unwrap()[0].text,
         "alive"
      );

      drop_desktop_engine(engine);
   }

   #[test]
   fn open_page_clears_previous_choice_ownership() {
      let _modal = modal::MODAL_TEST_LOCK
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let _desktop = ACC_TEST_LOCK
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let engine = desktop_engine();
      eval_desktop_plugin(
         &engine,
         "dialog-owner",
         "phoenix.ui.choose({options:['OK']});",
      );
      eval_desktop_plugin(
         &engine,
         "page-owner",
         "phoenix.ui.openPage({title:'Page', sections:[]});",
      );
      engine.with(|ctx| {
         let registry = ctx.userdata::<Desktop<'_>>().unwrap();
         assert!(registry.choice.borrow().is_none());
         let page = registry.page.borrow();
         assert_eq!(page.as_ref().unwrap().plugin, "page-owner");
         let id = page.as_ref().unwrap().id;
         drop(page);
         crate::js::unload(&ctx, "page-owner");
         assert!(!modal::page_is_open(id));
      });
      drop_desktop_engine(engine);
   }

   #[test]
   fn send_interceptors_isolate_budget_between_plugins() {
      let _serial = ACC_TEST_LOCK
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let engine = desktop_engine();
      eval_desktop_plugin(
         &engine,
         "spinner",
         "phoenix.messages.onSend(() => { while (true) {} });",
      );
      eval_desktop_plugin(
         &engine,
         "rewriter",
         "phoenix.messages.onSend((text) => text + '!');",
      );
      let action = intercept_send_body(&engine, "42", br#"{"content":"hi"}"#);
      let RequestAction::Replace(bytes) = action else {
         panic!("expected healthy plugin after spinner to rewrite content");
      };
      let json: serde_json::Value = serde_json::from_slice(&bytes).expect("valid json");
      assert_eq!(json["content"], "hi!");
      drop_desktop_engine(engine);
   }

   #[test]
   fn on_send_atomic_fast_path_skips_when_zero_and_tracks_remove_and_unload() {
      let _serial = ACC_TEST_LOCK
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      runtime_messages::set_send_interceptor_count(0);
      let engine = desktop_engine();

      // Zero registered onSend hooks: fast path returns Pass immediately.
      assert!(!has_send_interceptors());
      assert!(matches!(
         intercept_send_body(&engine, "42", br#"{"content":"hello"}"#),
         RequestAction::Pass
      ));

      eval_desktop_plugin(
         &engine,
         "tagger",
         r#"
            const remove = phoenix.messages.onSend((text) => text + " [ok]");
            phoenix.settings.define({
               off: {
                  type: "button",
                  title: "Off",
                  onPress() { remove(); }
               }
            });
         "#,
      );
      assert!(has_send_interceptors());
      let RequestAction::Replace(bytes) =
         intercept_send_body(&engine, "42", br#"{"content":"hello"}"#)
      else {
         panic!("expected active onSend hook to rewrite body");
      };
      let json: serde_json::Value = serde_json::from_slice(&bytes).expect("valid json");
      assert_eq!(json["content"], "hello [ok]");

      // Calling the remover drops ON_SEND_COUNT back to 0 immediately.
      engine.press("tagger", "off");
      assert!(!has_send_interceptors());
      assert!(matches!(
         intercept_send_body(&engine, "42", br#"{"content":"hello"}"#),
         RequestAction::Pass
      ));

      // If a plugin unloads outside the remover, intercept_send_body self-heals to 0.
      eval_desktop_plugin(
         &engine,
         "ephemeral",
         "phoenix.messages.onSend((text) => text + '?');",
      );
      assert!(has_send_interceptors());
      engine.with(|ctx| {
         if let Some(registry) = ctx.userdata::<Registry<'_>>() {
            registry
               .interceptors
               .borrow_mut()
               .retain(|(_, plugin, _)| plugin != "ephemeral");
         }
      });
      assert!(matches!(
         intercept_send_body(&engine, "42", br#"{"content":"hello"}"#),
         RequestAction::Pass
      ));
      assert!(!has_send_interceptors());

      drop_desktop_engine(engine);
   }

   #[test]
   fn render_accessories_batch_evaluates_multiple_messages_in_one_engine_call() {
      let _serial = ACC_TEST_LOCK
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let engine = desktop_engine();
      eval_desktop_plugin(
         &engine,
         "batch-acc",
         r#"
            phoenix.ui.addMessageAccessory({
               priority: 1,
               render: (ctx) => "id:" + ctx.messageId,
            });
         "#,
      );
      let requests = [
         (101, accessories::begin_render(101)),
         (202, accessories::begin_render(202)),
      ];
      let results = render_accessories_batch(&engine, &requests);
      assert_eq!(results.len(), 2);
      assert_eq!(results[0].0, 101);
      assert_eq!(results[0].2[0].text, "id:101");
      assert_eq!(results[1].0, 202);
      assert_eq!(results[1].2[0].text, "id:202");
      for (mid, render, items) in results {
         accessories::set_rendered(mid, render, items);
      }
      assert_eq!(render_accessories_batch(&engine, &requests), []);
      drop_desktop_engine(engine);
   }

   #[test]
   fn me_id_cache_reuses_within_ttl_and_invalidates_on_db_change_or_expiry() {
      let _serial = ACC_TEST_LOCK
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      *ME_ID_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;

      let db_a = Path::new("/tmp/account-a/cache.sqlite");
      let db_b = Path::new("/tmp/account-b/cache.sqlite");
      let t0 = Instant::now();
      let mut fetches = 0usize;

      // None is never cached so first-login sync is observed immediately.
      assert_eq!(
         cached_me_id_for_db_with(db_a, 1, t0, |_| {
            fetches += 1;
            None
         }),
         None
      );
      assert_eq!(fetches, 1);

      let first = cached_me_id_for_db_with(db_a, 1, t0, |_| {
         fetches += 1;
         Some("111".to_owned())
      })
      .expect("resolved me id");
      assert_eq!(first.as_ref(), "111");
      assert_eq!(fetches, 2);

      // Same DB and session within TTL hits memory cache with zero SQLite query.
      let cached = cached_me_id_for_db_with(db_a, 1, t0 + Duration::from_secs(5), |_| {
         fetches += 1;
         Some("999".to_owned())
      })
      .expect("cached me id");
      assert!(Arc::ptr_eq(&first, &cached));
      assert_eq!(fetches, 2);

      // Session change invalidates immediately even when db path stays identical.
      let resession = cached_me_id_for_db_with(db_a, 2, t0 + Duration::from_secs(5), |_| {
         fetches += 1;
         Some("112".to_owned())
      })
      .expect("new session me id");
      assert_eq!(resession.as_ref(), "112");
      assert_eq!(fetches, 3);

      // Switching DB path invalidates immediately.
      let switched = cached_me_id_for_db_with(db_b, 2, t0 + Duration::from_secs(6), |_| {
         fetches += 1;
         Some("222".to_owned())
      })
      .expect("account b me id");
      assert_eq!(switched.as_ref(), "222");
      assert_eq!(fetches, 4);

      // Expiry past TTL refreshes updated me ID.
      let refreshed =
         cached_me_id_for_db_with(db_b, 2, t0 + Duration::from_secs(6) + ME_CACHE_TTL, |_| {
            fetches += 1;
            Some("333".to_owned())
         })
         .expect("refreshed me id");
      assert_eq!(refreshed.as_ref(), "333");
      assert_eq!(fetches, 5);

      *ME_ID_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
   }

   #[test]
   fn composer_button_settings_write_flushes_to_plugins_json() {
      let dir = std::env::temp_dir().join(format!(
         "nyaacord-composer-flush-{}",
         std::process::id()
      ));
      let choices_path = dir.join("plugins.json");
      let _ = std::fs::remove_dir_all(&dir);

      let mut engine = desktop_engine();
      engine.set_choices_path(choices_path.clone());
      eval_desktop_plugin(
         &engine,
         "silent-typing",
         r#"
            const settings = phoenix.settings.define({
               enabled: { type: "switch", title: "Silent typing", default: true }
            });
            phoenix.ui.addComposerButton({
               icon: "res://ic_mana_chat_eye",
               label: "Silent Typing",
               onPress() {
                  settings.enabled = !settings.enabled;
               }
            });
         "#,
      );

      // Seed plugins.json with an existing saved settings entry first.
      engine.set_setting("silent-typing", "enabled", Chosen::Switch(true));
      let initial: serde_json::Value = serde_json::from_slice(
         &std::fs::read(&choices_path).expect("plugins.json after set_setting"),
      )
      .expect("valid initial plugins.json");
      assert_eq!(initial["settings"]["silent-typing"]["enabled"], true);

      let button_id = engine.with(|ctx| {
         ctx.userdata::<Desktop<'_>>()
            .and_then(|registry| {
               registry
                  .composer_buttons
                  .borrow()
                  .iter()
                  .find(|entry| entry.plugin == "silent-typing")
                  .map(|entry| entry.id)
            })
            .expect("registered composer button")
      });

      invoke_composer_button(&engine, button_id, 0);
      let after_off: serde_json::Value = serde_json::from_slice(
         &std::fs::read(&choices_path).expect("plugins.json after first composer press"),
      )
      .expect("valid plugins.json after first press");
      assert_eq!(after_off["settings"]["silent-typing"]["enabled"], false);

      invoke_composer_button(&engine, button_id, 0);
      let after_on: serde_json::Value = serde_json::from_slice(
         &std::fs::read(&choices_path).expect("plugins.json after second composer press"),
      )
      .expect("valid plugins.json after second press");
      assert_eq!(after_on["settings"]["silent-typing"]["enabled"], true);

      drop_desktop_engine(engine);
      let _ = std::fs::remove_dir_all(&dir);
   }

   #[test]
   fn hide_composer_gift_tracks_plugins_and_restores_on_remove_or_unload() {
      let _serial = ACC_TEST_LOCK
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let engine = desktop_engine();
      assert!(!composer::is_gift_hidden());

      eval_desktop_plugin(
         &engine,
         "ignored",
         r#"
            const rm = phoenix.ui.hide("Record Voice Message");
            rm();
         "#,
      );
      assert!(!composer::is_gift_hidden());

      eval_desktop_plugin(
         &engine,
         "no-gift-button",
         r#"
            const remove = phoenix.ui.hide("composer.gift");
            phoenix.settings.define({
               restore: {
                  type: "button",
                  title: "Restore",
                  onPress() { remove(); }
               }
            });
         "#,
      );
      assert!(composer::is_gift_hidden());

      // A second plugin holding composer.gift keeps it hidden after the first removes.
      eval_desktop_plugin(
         &engine,
         "second-hider",
         r#"
            phoenix.ui.hide("composer.gift");
         "#,
      );
      engine.press("no-gift-button", "restore");
      assert!(composer::is_gift_hidden());

      // Unloading the second plugin restores the Nitro Gift button.
      engine.with(|ctx| crate::js::unload(&ctx, "second-hider"));
      assert!(!composer::is_gift_hidden());

      drop_desktop_engine(engine);
   }

   #[test]
   fn composer_button_tooltip_tracks_silent_typing_on_off_state() {
      let _serial = ACC_TEST_LOCK
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let engine = desktop_engine();
      eval_desktop_plugin(
         &engine,
         "silent-typing",
         r#"
            let enabled = true;
            const buttonLabel = (on) => (on ? "Silent Typing: On" : "Silent Typing: Off");
            const settings = phoenix.settings.define({
               enabled: {
                  type: "switch",
                  title: "Silent typing",
                  default: enabled,
                  onChange(value) {
                     enabled = value;
                     button.update({
                        label: buttonLabel(enabled),
                        tooltip: buttonLabel(enabled),
                        tint: enabled ? 0xff5865f2 : null,
                     });
                  }
               }
            });
            const button = phoenix.ui.addComposerButton({
               icon: "res://ic_mana_chat_eye",
               label: buttonLabel(enabled),
               tooltip: buttonLabel(enabled),
               tint: 0xff5865f2,
               onPress() {
                  enabled = !enabled;
                  settings.enabled = enabled;
                  button.update({
                     label: buttonLabel(enabled),
                     tooltip: buttonLabel(enabled),
                     tint: enabled ? 0xff5865f2 : null,
                  });
               }
            });
         "#,
      );

      let initial = composer::snapshot_buttons();
      assert_eq!(initial.len(), 1);
      assert_eq!(initial[0].tooltip_text(), "Silent Typing: On");
      let button_id = initial[0].id;

      // Clicking the composer button flips hover text to Off.
      invoke_composer_button(&engine, button_id, 0);
      let after_click = composer::snapshot_buttons();
      assert_eq!(after_click[0].tooltip_text(), "Silent Typing: Off");

      // Toggling the Settings switch flips hover text back to On.
      engine.set_setting("silent-typing", "enabled", Chosen::Switch(true));
      let after_setting = composer::snapshot_buttons();
      assert_eq!(after_setting[0].tooltip_text(), "Silent Typing: On");

      drop_desktop_engine(engine);
   }
}
