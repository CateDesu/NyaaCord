//! Native GPUI message context menu (`phoenix.ui.addMessageAction`) for
//! Desktop Phoenix.
//!
//! Hooks Discord's `MessageContextMenu` item builder (called by both the
//! right-click context menu and the `...` message action popover), reads
//! `message_id` and `channel_id` from the input before Discord consumes it,
//! and appends a native `MenuItem::Separator` plus each visible plugin
//! `MenuItem::Action` with a native `Rc<dyn Fn>` click callback.

use std::{
   collections::{
      HashMap,
      VecDeque,
   },
   ffi::c_void,
   ptr,
   sync::{
      Arc,
      LazyLock,
      Mutex,
      OnceLock,
      PoisonError,
      RwLock,
      atomic::{
         AtomicU64,
         AtomicUsize,
         Ordering,
      },
      mpsc,
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::desktop::{
   self,
   MenuLayout,
   layout,
};

use crate::gpui::{
   self,
   RcFnVtbl,
   Scratch,
   SharedString,
};

/// `Vec<MenuItem>` in Discord's Rust ABI (`[cap, ptr, len]`).
#[repr(C)]
pub struct RawMenuVec {
   cap: usize,
   ptr: *mut c_void,
   len: usize,
}

type RawMenuItem = Scratch<{ layout::SCRATCH_CAP }>;

type BuildMenuFn = unsafe extern "C" fn(
   sret: *mut RawMenuVec,
   input: *const c_void,
   a2: usize,
   a3: usize,
   s0: u64,
   s1: u64,
   s2: u64,
   s3: u64,
) -> *mut RawMenuVec;

type PropsNewFn = unsafe extern "C" fn(*mut u8, *const SharedString, u8, u8) -> *mut u8;
type WithIdFn =
   unsafe extern "C" fn(*mut RawMenuItem, *mut RawMenuItem, *const u8, usize) -> *mut RawMenuItem;
type WithIconFn = unsafe extern "C" fn(*mut RawMenuItem, *mut RawMenuItem, u16) -> *mut RawMenuItem;
type WithColorFn = unsafe extern "C" fn(*mut RawMenuItem, *mut RawMenuItem, u8) -> *mut RawMenuItem;
type VecPushFn = unsafe extern "C" fn(*mut RawMenuVec, *mut RawMenuItem);

struct MenuSymbols {
   orig_build:        BuildMenuFn,
   msg_ptr_offset:    usize,
   msg_id_offset:     usize,
   channel_id_offset: usize,
   props_new:         PropsNewFn,
   with_id:           WithIdFn,
   with_icon:         WithIconFn,
   with_color:        WithColorFn,
   vec_push:          VecPushFn,
   layout:            MenuLayout,
}

// SAFETY: function pointers and plain struct offsets into `Discord.exe`.
unsafe impl Send for MenuSymbols {}
unsafe impl Sync for MenuSymbols {}

static MENU_SYMS: OnceLock<MenuSymbols> = OnceLock::new();

/// Snapshot of one registered `phoenix.ui.addMessageAction` item, read on the
/// GPUI thread when a message context menu opens.
#[derive(Clone, Debug)]
pub struct ActionMeta {
   pub id:          u64,
   pub label:       String,
   pub icon:        Option<String>,
   pub danger:      bool,
   pub priority:    i32,
   pub has_visible: bool,
}

/// Precomputed menu action snapshot stored in an `Arc` slice so per-frame
/// menu rebuilds avoid cloning `Vec`/`String`s, recomputing icons, or locking
/// `INTERNED`.
struct PreparedAction {
   id:          u64,
   label:       String,
   icon_id:     Option<u16>,
   danger:      bool,
   has_visible: bool,
   element_id:  &'static str,
}

static ACTIVE_COUNT: AtomicUsize = AtomicUsize::new(0);
static ACTIONS: LazyLock<RwLock<Arc<[PreparedAction]>>> =
   LazyLock::new(|| RwLock::new(Arc::from([])));

/// Maps an opaque click token stored inside `RcInner::action_id` to the
/// `(action_id, message_id, channel_id)` to invoke when the user clicks it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct PendingClick {
   action:  u64,
   message: u64,
   channel: u64,
}

const MAX_PENDING_CLICKS: usize = 512;

#[derive(Default)]
struct ClickTable {
   order:    VecDeque<(u64, PendingClick)>,
   map:      HashMap<u64, PendingClick>,
   by_click: HashMap<PendingClick, u64>,
}

impl ClickTable {
   fn register(&mut self, click: PendingClick, max_entries: usize) -> u64 {
      if let Some(&existing) = self.by_click.get(&click) {
         return existing;
      }
      let token = NEXT_CLICK_TOKEN.fetch_add(1, Ordering::Relaxed);
      while self.order.len() >= max_entries {
         if let Some((old_token, old_click)) = self.order.pop_front() {
            self.map.remove(&old_token);
            if self.by_click.get(&old_click) == Some(&old_token) {
               self.by_click.remove(&old_click);
            }
         }
      }
      self.order.push_back((token, click));
      self.map.insert(token, click);
      self.by_click.insert(click, token);
      token
   }
}

static NEXT_CLICK_TOKEN: AtomicU64 = AtomicU64::new(1);
static CLICKS: LazyLock<Mutex<ClickTable>> = LazyLock::new(|| Mutex::new(ClickTable::default()));
static WORKER_TX: OnceLock<mpsc::Sender<PendingClick>> = OnceLock::new();

static MENU_ACTION_VTBL: RcFnVtbl = RcFnVtbl {
   drop_in_place: ptr::null(),
   size:          size_of::<u64>(),
   align:         align_of::<u64>(),
   call_once:     menu_action_callback as *const c_void,
   call_mut:      menu_action_callback as *const c_void,
   call:          menu_action_callback as *const c_void,
   extra:         ptr::null(),
};

fn prepare_actions(mut items: Vec<ActionMeta>) -> Arc<[PreparedAction]> {
   items.sort_by_key(|item| (item.priority, item.id));
   items
      .into_iter()
      .enumerate()
      .map(|(slot, item)| PreparedAction {
         id:          item.id,
         label:       item.label,
         icon_id:     map_icon(item.icon.as_deref()),
         danger:      item.danger,
         has_visible: item.has_visible,
         element_id:  gpui::intern_str(&format!("sunbird-msg-action-{slot}")),
      })
      .collect::<Vec<_>>()
      .into()
}

/// Updates the menu-thread snapshot of registered `addMessageAction` entries.
pub fn sync_actions(items: Vec<ActionMeta>) {
   let prepared = prepare_actions(items);
   let len = prepared.len();
   *ACTIONS.write().unwrap_or_else(PoisonError::into_inner) = prepared;
   ACTIVE_COUNT.store(len, Ordering::Release);
   if len > 0 {
      ensure_worker();
   }
}

fn ensure_worker() -> &'static mpsc::Sender<PendingClick> {
   WORKER_TX.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<PendingClick>();
      let _ = std::thread::Builder::new()
         .name("sunbird-msg-act".to_owned())
         .spawn(move || {
            while let Ok(click) = rx.recv() {
               if std::panic::catch_unwind(|| {
                  if let Some(engine) = phoenix_runtime::engine() {
                     crate::js::ui::invoke_message_action(
                        &engine,
                        click.action,
                        click.message,
                        click.channel,
                     );
                  }
               })
               .is_err()
               {
                  log::error!("desktop context menu: action worker panicked");
               }
            }
         });
      tx
   })
}

fn register_clicks_batch(
   actions: &[&PreparedAction],
   message_id: u64,
   channel_id: u64,
) -> Vec<u64> {
   let mut table = CLICKS.lock().unwrap_or_else(PoisonError::into_inner);
   let mut tokens = Vec::with_capacity(actions.len());
   for action in actions {
      let token = table.register(
         PendingClick {
            action:  action.id,
            message: message_id,
            channel: channel_id,
         },
         MAX_PENDING_CLICKS,
      );
      tokens.push(token);
   }
   drop(table);
   tokens
}

unsafe extern "C" fn menu_action_callback(
   data: *const u64,
   _event: *const c_void,
   _window: *mut c_void,
   _app: *mut c_void,
) {
   if data.is_null() {
      return;
   }
   let _ = std::panic::catch_unwind(|| {
      // SAFETY: `data` points to `RcInner::action_id` allocated by `alloc_rc_u64`.
      let token = unsafe { ptr::read_unaligned(data) };
      let click = CLICKS
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .map
         .get(&token)
         .copied();
      if let Some(click) = click {
         let _ = ensure_worker().send(click);
      }
   });
}

/// Maps well-known mobile/plugin icon names to Desktop Phoenix's verified
/// Mana icon enum values (observed in `MessageContextMenu`).
fn map_icon(icon: Option<&str>) -> Option<u16> {
   let icon = icon?;
   if icon.contains("delete") || icon.contains("trash") {
      Some(0x280)
   } else if icon.contains("copy_id") || icon.contains("id") {
      Some(0x15B)
   } else if icon.contains("link") {
      Some(0x177)
   } else if icon.contains("copy") || icon.contains("angle_brackets") || icon.contains("code") {
      Some(0x099)
   } else {
      None
   }
}

/// Locates and hooks `MessageContextMenu` during [`crate::prepare`].
pub fn install(image: &Image<'static>) {
   let menu = match desktop::message_context_menu(image) {
      Ok(menu) => menu,
      Err(err) => {
         log::warn!("desktop context menu: {err}, skipping");
         return;
      },
   };

   let pro = desktop::Prologues::of(phoenix_hook::x86::Abi::of(image)).row;
   // SAFETY: runs from `prepare` before Discord threads execute;
   // `build_context_menu_detour` matches `MessageContextMenu`'s 8-arg sret ABI.
   let trampoline = match unsafe {
      image.hook_entry(
         menu.build_fn,
         pro.pattern,
         pro.len,
         build_context_menu_detour as *const () as usize,
      )
   } {
      Ok(trampoline) => trampoline,
      Err(err) => {
         log::warn!("desktop context menu: hook failed: {err}");
         return;
      },
   };

   // SAFETY: every address was validated by `desktop::message_context_menu`.
   let syms = unsafe {
      MenuSymbols {
         orig_build:        std::mem::transmute::<usize, BuildMenuFn>(trampoline),
         msg_ptr_offset:    menu.msg_ptr_offset,
         msg_id_offset:     menu.msg_id_offset,
         channel_id_offset: menu.channel_id_offset,
         props_new:         std::mem::transmute::<usize, PropsNewFn>(menu.props_new),
         with_id:           std::mem::transmute::<usize, WithIdFn>(menu.with_id),
         with_icon:         std::mem::transmute::<usize, WithIconFn>(menu.with_icon),
         with_color:        std::mem::transmute::<usize, WithColorFn>(menu.with_color),
         vec_push:          std::mem::transmute::<usize, VecPushFn>(menu.vec_push),
         layout:            menu.layout,
      }
   };
   let _ = MENU_SYMS.set(syms);
   log::info!(
      "desktop context menu: hooked MessageContextMenu @ {:#x} (msg +{:#x}, id +{:#x}, ch +{:#x}) \
       {:x?}",
      menu.build_fn,
      menu.msg_ptr_offset,
      menu.msg_id_offset,
      menu.channel_id_offset,
      menu.layout,
   );
}

#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn build_context_menu_detour(
   sret: *mut RawMenuVec,
   input: *const c_void,
   a2: usize,
   a3: usize,
   s0: u64,
   s1: u64,
   s2: u64,
   s3: u64,
) -> *mut RawMenuVec {
   let Some(syms) = MENU_SYMS.get() else {
      return sret;
   };

   // Read `message_id` and `channel_id` BEFORE calling `orig_build`, because
   // `MessageContextMenu` takes `input` by value and drops it before returning.
   let (message_id, channel_id) = if ACTIVE_COUNT.load(Ordering::Acquire) > 0 && !input.is_null() {
      // SAFETY: `input` is a live `MessageContextMenuInput`; offsets were
      // decoded from `MessageContextMenu` and its permission check callee.
      unsafe {
         let bytes = input.cast::<u8>();
         let mid = bytes.add(syms.msg_id_offset).cast::<u64>().read_unaligned();
         let msg_ptr = bytes
            .add(syms.msg_ptr_offset)
            .cast::<*const u8>()
            .read_unaligned();
         let cid = if msg_ptr.is_null() {
            0
         } else {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
               remember_message(msg_ptr, mid);
            }));
            msg_ptr
               .add(syms.channel_id_offset)
               .cast::<u64>()
               .read_unaligned()
         };
         (mid, cid)
      }
   } else {
      (0, 0)
   };

   // SAFETY: forwards all arguments verbatim to the original menu builder.
   let out = unsafe { (syms.orig_build)(sret, input, a2, a3, s0, s1, s2, s3) };

   if message_id == 0 || sret.is_null() || ACTIVE_COUNT.load(Ordering::Acquire) == 0 {
      return out;
   }

   let _ = std::panic::catch_unwind(|| {
      append_plugin_actions(syms, sret, message_id, channel_id);
   });
   out
}

/// The JSON of the message the last menu opened on, read from Discord's memory
/// while the menu's input still holds it.
static MENU_MESSAGE: Mutex<Option<(u64, std::time::Instant, Arc<str>)>> = Mutex::new(None);
/// GPUI rebuilds an open menu every frame, so its message is serialized again
/// only past this age, which still catches an edit before the next menu.
const MENU_MESSAGE_FRESH: std::time::Duration = std::time::Duration::from_millis(500);

/// Serializes the message at `message` for the menu built for it.
///
/// # Safety
///
/// `message` points to the live `Message` the menu is built for.
unsafe fn remember_message(message: *const u8, id: u64) {
   if MENU_MESSAGE
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .as_ref()
      .is_some_and(|(held, at, _)| *held == id && at.elapsed() < MENU_MESSAGE_FRESH)
   {
      return;
   }
   // SAFETY: the caller's `message` is live for this call.
   if let Some(json) = unsafe { crate::message::json(message, id) } {
      let shared: Arc<str> = Arc::from(json);
      let old = {
         let mut guard = MENU_MESSAGE.lock().unwrap_or_else(PoisonError::into_inner);
         guard.replace((id, std::time::Instant::now(), shared))
      };
      drop(old);
   }
}

/// The JSON of message `id`, when the last menu was opened on it.
pub fn menu_message(id: u64) -> Option<Arc<str>> {
   let held = MENU_MESSAGE.lock().unwrap_or_else(PoisonError::into_inner);
   let json = held
      .as_ref()
      .filter(|(held, ..)| *held == id)
      .map(|(.., json)| Arc::clone(json));
   drop(held);
   json
}

fn append_plugin_actions(
   syms: &MenuSymbols,
   vec: *mut RawMenuVec,
   message_id: u64,
   channel_id: u64,
) {
   let actions: Arc<[PreparedAction]> = match ACTIONS.read() {
      Ok(guard) => Arc::clone(&*guard),
      Err(poisoned) => Arc::clone(&*poisoned.into_inner()),
   };
   if actions.is_empty() {
      return;
   }

   let dynamic_ids: Vec<u64> = actions
      .iter()
      .filter(|action| action.has_visible)
      .map(|action| action.id)
      .collect();
   let dynamic_vis = if dynamic_ids.is_empty() {
      None
   } else {
      phoenix_runtime::engine().map(|engine| {
         crate::js::ui::check_actions_visible(&engine, &dynamic_ids, message_id, channel_id)
      })
   };

   let mut visible: Vec<&PreparedAction> = Vec::with_capacity(actions.len());
   let mut dyn_idx = 0usize;
   for action in actions.iter() {
      if action.has_visible {
         let shown = dynamic_vis
            .as_ref()
            .and_then(|flags| flags.get(dyn_idx).copied())
            .unwrap_or(true);
         dyn_idx += 1;
         if !shown {
            continue;
         }
      }
      visible.push(action);
   }
   if visible.is_empty() {
      return;
   }

   let tokens = register_clicks_batch(&visible, message_id, channel_id);

   // Push a native separator first if the menu already has Discord's own items.
   // SAFETY: `vec` is the live `Vec<MenuItem>` just returned by `orig_build`.
   let has_existing = unsafe { (*vec).len > 0 };
   if has_existing {
      let mut sep = RawMenuItem::zeroed();
      sep.put(0, layout::MENU_ITEM_SEPARATOR_TAG);
      // SAFETY: `vec_push` copies one `MenuItem`, which fits `sep`.
      unsafe { (syms.vec_push)(vec, &raw mut sep) };
   }
   let at = &syms.layout;

   for (action, token) in visible.into_iter().zip(tokens) {
      let Some(rc_ptr) = gpui::alloc_rc_u64(token) else {
         continue;
      };
      let label_ss = SharedString::from_str(&action.label);
      let id_str = action.element_id;

      // A native `MenuItem::Action` with our `Rc<dyn Fn>` click handler, then
      // Discord's `MenuItemProps`, id, optional icon and optional danger color
      // (`2`), at the offsets `sigs` decoded.
      let mut item = RawMenuItem::zeroed();
      item.put(0, at.action_tag);
      item.put(at.on_click_tag, 0u64);
      item.put(at.on_click, rc_ptr);
      item.put(at.on_click + 8, &raw const MENU_ACTION_VTBL);
      // SAFETY: `props_new` fills `props_size` bytes at `props`, inside the
      // item; the builders take the item by value and return it through
      // buffers that fit it.
      unsafe {
         (syms.props_new)(item.as_mut_ptr().add(at.props), &raw const label_ss, 0, 0);

         let mut next = RawMenuItem::uninit();
         (syms.with_id)(&raw mut next, &raw mut item, id_str.as_ptr(), id_str.len());
         let mut item = next;

         if let Some(icon_id) = action.icon_id {
            let mut next = RawMenuItem::uninit();
            (syms.with_icon)(&raw mut next, &raw mut item, icon_id);
            item = next;
         }

         if action.danger {
            let mut next = RawMenuItem::uninit();
            (syms.with_color)(&raw mut next, &raw mut item, 2);
            item = next;
         }

         (syms.vec_push)(vec, &raw mut item);
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn click_table_deduplicates_identical_clicks_and_evicts_oldest() {
      let mut table = ClickTable::default();
      let c1 = PendingClick {
         action:  1,
         message: 100,
         channel: 10,
      };
      let c2 = PendingClick {
         action:  2,
         message: 100,
         channel: 10,
      };
      let c3 = PendingClick {
         action:  3,
         message: 100,
         channel: 10,
      };

      let t1 = table.register(c1, 2);
      assert_eq!(table.register(c1, 2), t1);
      let t2 = table.register(c2, 2);
      assert_ne!(t1, t2);
      assert_eq!(table.map.len(), 2);

      let t3 = table.register(c3, 2);
      assert_eq!(table.map.len(), 2);
      assert!(!table.map.contains_key(&t1));
      assert_eq!(table.map.get(&t2), Some(&c2));
      assert_eq!(table.map.get(&t3), Some(&c3));
   }

   #[test]
   fn prepare_actions_precomputes_slot_ids_and_icons() {
      let prepared = prepare_actions(vec![
         ActionMeta {
            id:          50,
            label:       "Delete".to_owned(),
            icon:        Some("res://ic_trash".to_owned()),
            danger:      true,
            priority:    10,
            has_visible: true,
         },
         ActionMeta {
            id:          40,
            label:       "View Raw".to_owned(),
            icon:        Some("res://ic_angle_brackets".to_owned()),
            danger:      false,
            priority:    0,
            has_visible: false,
         },
      ]);
      assert_eq!(prepared.len(), 2);
      assert_eq!(prepared[0].id, 40);
      assert_eq!(prepared[0].element_id, "sunbird-msg-action-0");
      assert_eq!(prepared[0].icon_id, Some(0x099));
      assert_eq!(prepared[1].id, 50);
      assert_eq!(prepared[1].element_id, "sunbird-msg-action-1");
      assert_eq!(prepared[1].icon_id, Some(0x280));
   }
}
