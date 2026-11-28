//! Gateway hooks: `phoenix.on`, `hook`, `dispatch` and `enqueue`, and the
//! `before` and `after` phases that run them.

use phoenix_sigs::registry::EventId;
use rquickjs::{CatchResultExt, Ctx, Exception, Function, Object, Value};

use crate::{
   Error, gateway,
   js::{Before, Engine, Registry, js_error, restart_budget},
};

#[derive(Clone)]
pub struct Hook<'js> {
   pub plugin: String,
   pub before: Option<Function<'js>>,
   pub after: Option<Function<'js>>,
}

impl Engine {
   /// Runs the `before` hooks for `event`. Each sees the previous hook's
   /// payload. Hooks that return `phoenix.unchanged` leave the payload untouched
   /// so `JSON.stringify` is skipped when no hook modified it.
   pub fn before(&self, event: EventId, name: &str, json: &str) -> Result<Before, Error> {
      self.with(|ctx| {
         let (hooks, unchanged) = {
            let Some(registry) = ctx.userdata::<Registry<'_>>() else {
               return Ok(Before::Keep);
            };
            let hooks = registry
               .hooks
               .borrow()
               .get(&event)
               .into_iter()
               .flatten()
               .filter_map(|hook| Some((hook.plugin.clone(), hook.before.as_ref()?.clone())))
               .collect::<Vec<_>>();
            (hooks, registry.unchanged.clone())
         };
         if hooks.is_empty() {
            return Ok(Before::Keep);
         }
         let mut payload = ctx.json_parse(json).catch(&ctx).map_err(js_error)?;
         let mut dirty = false;
         for (index, (plugin, before)) in hooks.into_iter().enumerate() {
            if index > 0 {
               restart_budget(&ctx);
            }
            match before.call::<_, Value<'_>>((payload.clone(),)).catch(&ctx) {
               Ok(result) if result.as_bool() == Some(false) => return Ok(Before::Drop),
               Ok(result) if result == unchanged => {},
               Ok(result) if result.is_undefined() => {
                  dirty = true;
               },
               Ok(result) => {
                  payload = result;
                  dirty = true;
               },
               Err(err) => {
                  log::error!("[{plugin}] before {name}: {err}");
                  dirty = true;
               },
            }
         }
         if !dirty {
            return Ok(Before::Keep);
         }
         let json = ctx
            .json_stringify(payload)
            .catch(&ctx)
            .map_err(js_error)?
            .ok_or_else(|| Error::Js(format!("a before {name} hook returned no JSON value")))?;
         Ok(Before::Replace(
            json.to_string().map_err(|err| Error::Js(err.to_string()))?,
         ))
      })
   }

   pub fn after(&self, event: EventId, name: &str, json: &str, ok: bool) -> Result<(), Error> {
      self.with(|ctx| {
         let hooks = registered(&ctx, event, |hook| hook.after.as_ref());
         if hooks.is_empty() {
            return Ok(());
         }
         let payload = ctx.json_parse(json).catch(&ctx).map_err(js_error)?;
         for (index, (plugin, after)) in hooks.into_iter().enumerate() {
            if index > 0 {
               restart_budget(&ctx);
            }
            if let Err(err) = after.call::<_, ()>((payload.clone(), ok)).catch(&ctx) {
               log::error!("[{plugin}] after {name}: {err}");
            }
         }
         Ok(())
      })
   }
}

/// Snapshot of one phase's callbacks, so a callback that registers a hook does
/// not run into the borrow held while iterating.
fn registered<'js>(
   ctx: &Ctx<'js>,
   event: EventId,
   phase: impl for<'hook> Fn(&'hook Hook<'js>) -> Option<&'hook Function<'js>>,
) -> Vec<(String, Function<'js>)> {
   let Some(registry) = ctx.userdata::<Registry<'js>>() else {
      return Vec::new();
   };
   let hooks = registry.hooks.borrow();
   hooks
      .get(&event)
      .into_iter()
      .flatten()
      .filter_map(|hook| Some((hook.plugin.clone(), phase(hook)?.clone())))
      .collect()
}

fn event_of<'js>(ctx: &Ctx<'js>, sig: &Value<'js>) -> rquickjs::Result<EventId> {
   ctx.userdata::<Registry<'js>>()
      .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?
      .handles
      .iter()
      .find(|(_, handle)| handle.as_value() == sig)
      .map(|(event, _)| *event)
      .ok_or_else(|| Exception::throw_type(ctx, "expected a hook point from phoenix.gateway"))
}

fn register<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   sig: &Value<'js>,
   before: Option<Function<'js>>,
   after: Option<Function<'js>>,
) -> rquickjs::Result<()> {
   let event = event_of(ctx, sig)?;
   if before.is_none() && after.is_none() {
      return Ok(());
   }
   let (has_before, has_after) = {
      let registry = ctx
         .userdata::<Registry<'js>>()
         .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?;
      let mut hooks = registry.hooks.borrow_mut();
      let list = hooks.entry(event).or_default();
      list.push(Hook {
         plugin: plugin.to_owned(),
         before,
         after,
      });
      (
         list.iter().any(|hook| hook.before.is_some()),
         list.iter().any(|hook| hook.after.is_some()),
      )
   };
   gateway::sync_hooks(event, has_before, has_after);
   Ok(())
}

pub fn add_gateway_api<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   api: &Object<'js>,
) -> rquickjs::Result<()> {
   let name = plugin.to_owned();
   api.set(
      "on",
      Function::new(
         ctx.clone(),
         move |ctx: Ctx<'js>, sig: Value<'js>, listener: Function<'js>| {
            register(&ctx, &name, &sig, None, Some(listener))
         },
      )?,
   )?;
   let name = plugin.to_owned();
   api.set(
      "hook",
      Function::new(
         ctx.clone(),
         move |ctx: Ctx<'js>, sig: Value<'js>, hooks: Object<'js>| {
            register(&ctx, &name, &sig, hooks.get("before")?, hooks.get("after")?)
         },
      )?,
   )?;
   api.set(
      "dispatch",
      Function::new(
         ctx.clone(),
         |ctx: Ctx<'js>, sig: Value<'js>, payload: Value<'js>| {
            let event = event_of(&ctx, &sig)?;
            let json = ctx
               .json_stringify(payload)?
               .ok_or_else(|| Exception::throw_type(&ctx, "dispatch needs a JSON payload"))?
               .to_string()?;
            gateway::dispatch(event, &json).ok_or_else(|| {
               Exception::throw_message(&ctx, "dispatch runs only inside a gateway hook")
            })
         },
      )?,
   )?;

   api.set(
      "enqueue",
      Function::new(
         ctx.clone(),
         |ctx: Ctx<'js>, sig: Value<'js>, payload: Value<'js>| {
            let event = event_of(&ctx, &sig)?;
            let json = ctx
               .json_stringify(payload)?
               .ok_or_else(|| Exception::throw_type(&ctx, "enqueue needs a JSON payload"))?
               .to_string()?;
            gateway::enqueue(event, json);
            Ok::<_, rquickjs::Error>(())
         },
      )?,
   )?;
   Ok(())
}

#[cfg(test)]
mod tests {
   use std::borrow::Cow;

   use phoenix_hook::image::{Image, Segment};
   use phoenix_sigs::registry::GatewayRegistry;

   use super::*;

   fn synthetic_registry() -> GatewayRegistry {
      const CODE_ADDR: usize = 0x1000;
      const DATA_ADDR: usize = 0x2000;
      const TABLE_OFF: usize = 0x100;

      let ptr_size = size_of::<usize>();
      let mut data = vec![0u8; 0x300];
      let write_word = |buf: &mut [u8], off: usize, val: usize| {
         buf[off..off + ptr_size].copy_from_slice(&val.to_ne_bytes());
      };

      let names: [(&[u8], usize, usize); 2] = [
         (b"MESSAGE_CREATE", 0x00, CODE_ADDR),
         (b"PRESENCE_UPDATE", 0x40, CODE_ADDR + 0x10),
      ];
      let stride = 3 * ptr_size;
      for (index, (name, str_off, handler)) in names.iter().enumerate() {
         data[*str_off..*str_off + name.len()].copy_from_slice(name);
         let entry_off = TABLE_OFF + index * stride;
         write_word(&mut data, entry_off, DATA_ADDR + *str_off);
         write_word(&mut data, entry_off + ptr_size, name.len());
         write_word(&mut data, entry_off + 2 * ptr_size, *handler);
      }

      let image = Image {
         path: "synthetic".to_owned(),
         build_id: None,
         segments: vec![
            Segment {
               addr: CODE_ADDR,
               bytes: Cow::Owned(vec![0xC3; 0x40]),
               executable: true,
               writable: false,
            },
            Segment {
               addr: DATA_ADDR,
               bytes: Cow::Owned(data),
               executable: false,
               writable: false,
            },
         ],
         eh_frame_hdr: None,
         arm_exidx: None,
         pdata: None,
         pointer_width: ptr_size,
      };
      GatewayRegistry::locate(&image).expect("synthetic gateway registry")
   }

   #[test]
   fn before_unchanged_marker_skips_stringify_while_preserving_legacy_contracts() {
      let registry = synthetic_registry();
      let msg_id = registry.id("MESSAGE_CREATE").expect("MESSAGE_CREATE");
      let presence_id = registry.id("PRESENCE_UPDATE").expect("PRESENCE_UPDATE");

      let mut engine = Engine::new(&registry).expect("engine");
      engine.install(
         "observer",
         r#"
            "use strict";
            if (phoenix.unchanged !== Symbol.for("phoenix.unchanged")) {
               throw new Error("missing unchanged symbol");
            }
            let frozen = false;
            try { phoenix.unchanged = 1; } catch (_) { frozen = true; }
            if (!frozen) throw new Error("phoenix.unchanged must not be writable");
            phoenix.hook(phoenix.gateway.presenceUpdate, {
               before(payload) {
                  if (payload.strip) {
                     delete payload.strip;
                     return;
                  }
                  return phoenix.unchanged;
               }
            });
         "#
         .to_owned(),
      );
      let observer = engine
         .plugins()
         .into_iter()
         .find(|plugin| plugin.name == "observer")
         .expect("observer loaded");
      assert!(observer.error.is_none(), "observer error: {:?}", observer.error);

      // Unmodified payload returns Before::Keep without running JSON.stringify.
      let untouched = engine
         .before(
            presence_id,
            "PRESENCE_UPDATE",
            r#"{"id":"1","big":9007199254740993}"#,
         )
         .expect("before keep");
      assert_eq!(untouched, Before::Keep);

      // Legacy in-place mutation returning undefined still serializes.
      let mutated = engine
         .before(
            presence_id,
            "PRESENCE_UPDATE",
            r#"{"id":"1","strip":true}"#,
         )
         .expect("before replace");
      assert_eq!(mutated, Before::Replace(r#"{"id":"1"}"#.to_owned()));

      // A later hook returning phoenix.unchanged keeps an earlier mutation dirty.
      engine.install(
         "legacy",
         r#"
            phoenix.hook(phoenix.gateway.messageCreate, {
               before(payload) {
                  if (payload.drop) return false;
                  if (payload.replace) return { content: "replaced" };
                  payload.content = "mutated";
               }
            });
         "#
         .to_owned(),
      );
      engine.install(
         "noop",
         r#"
            phoenix.hook(phoenix.gateway.messageCreate, {
               before() {
                  return Symbol.for("phoenix.unchanged");
               }
            });
         "#
         .to_owned(),
      );

      let in_place = engine
         .before(msg_id, "MESSAGE_CREATE", r#"{"content":"orig"}"#)
         .expect("in place");
      assert_eq!(in_place, Before::Replace(r#"{"content":"mutated"}"#.to_owned()));

      let replaced = engine
         .before(msg_id, "MESSAGE_CREATE", r#"{"replace":true}"#)
         .expect("explicit replace");
      assert_eq!(
         replaced,
         Before::Replace(r#"{"content":"replaced"}"#.to_owned())
      );

      let dropped = engine
         .before(msg_id, "MESSAGE_CREATE", r#"{"drop":true}"#)
         .expect("drop");
      assert_eq!(dropped, Before::Drop);
   }
}
