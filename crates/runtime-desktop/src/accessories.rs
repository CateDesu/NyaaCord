//! Native GPUI message accessories (`phoenix.ui.addMessageAccessory`) for
//! Desktop Phoenix.
//!
//! Hooks Discord's message row GPUI renderer (`MessageRow::render`) during
//! [`crate::prepare`] using build-independent anchors:
//! 1. Locate the unique Rust format template `\x10message-content-\xc0\x00` in
//!    `.rdata` and its `.text` `lea` xrefs (the two message-content helpers).
//! 2. Intersect their direct callers' `.pdata` functions to find the single
//!    `MessageRow::render` function (`sret: *mut RawAnyElement`, `row: *const
//!    c_void`, `r8`, `r9`, plus 7 stack qwords).
//! 3. Decode `message_id: u64`'s byte offset inside `row` from the `lea rax,
//!    [rcx + disp32]` right before the `message-content-` xref.
//! 4. After calling the original renderer, if any plugin returned accessory
//!    lines or a tint for `message_id`, wrap the rendered `AnyElement` in a
//!    native GPUI `Div` with colored text lines underneath and an optional
//!    tinted left accent bar — without ever modifying `message.content`.

use std::{
   collections::{HashMap, HashSet},
   ffi::c_void,
   ptr,
   sync::{
      Arc, LazyLock, OnceLock, PoisonError, RwLock,
      atomic::{AtomicU64, AtomicUsize, Ordering},
      mpsc,
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::desktop;

use crate::gpui::{self, RawAnyElement};

/// Offset of the pending/sending message text color inside `RowColors`
/// (verified at `0x14a741c1f`: `mov edx, [r12 + 0x34]`).
const ROW_COLORS_MUTED_DELTA: usize = 0x34;

type OptimisticDeleteFn =
   unsafe extern "C" fn(store: *mut c_void, args: *const *const u64, meta: *const c_void) -> u8;

type BuildMessageBodyFn = unsafe extern "C" fn(
   msg: *const c_void,
   config: *mut c_void,
   a2: u64,
   a3: u64,
   s0: u64,
   s1: u64,
) -> *mut c_void;

type RenderRowFn = unsafe extern "C" fn(
   sret: *mut RawAnyElement,
   row: *const c_void,
   a2: usize,
   a3: usize,
   s0: u64,
   s1: u64,
   s2: u64,
   s3: u64,
   s4: u64,
   s5: u64,
   s6: u64,
) -> *mut RawAnyElement;

/// Default muted HSLA color for accessory lines without an explicit `color`.
const MUTED_HSLA: [f32; 4] = [0.60, 0.08, 0.62, 0.85];

/// One rendered plugin message accessory line for Desktop GPUI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedAccessory {
   pub priority: i32,
   pub text: String,
   pub color: Option<u32>,
   pub tint: Option<u32>,
}

/// Precomputed accessory item stored in `CACHE` so GPUI render frames do zero
/// `Vec`/`String` cloning and zero per-frame `argb_to_hsla` conversions.
#[derive(Clone, Debug, PartialEq)]
pub struct PrecomputedAccessory {
   pub priority: i32,
   pub text: String,
   pub color: Option<u32>,
   pub color_hsla: [f32; 4],
   pub tint: Option<u32>,
   pub tint_rgba: Option<u32>,
   pub tint_hsla: Option<[f32; 4]>,
}

impl PrecomputedAccessory {
   fn from_rendered(item: RenderedAccessory) -> Self {
      let color_hsla = item.color.map_or(MUTED_HSLA, gpui::argb_to_hsla);
      let tint_rgba = item.tint.map(argb_to_rgba);
      let tint_hsla = item.tint.map(gpui::argb_to_hsla);
      Self {
         priority: item.priority,
         text: item.text,
         color: item.color,
         color_hsla,
         tint: item.tint,
         tint_rgba,
         tint_hsla,
      }
   }

   #[cfg(test)]
   fn to_rendered(&self) -> RenderedAccessory {
      RenderedAccessory {
         priority: self.priority,
         text: self.text.clone(),
         color: self.color,
         tint: self.tint,
      }
   }
}

static EMPTY_ACCESSORIES: LazyLock<Arc<[PrecomputedAccessory]>> =
   LazyLock::new(|| Arc::from([]));

fn precompute_items(mut items: Vec<RenderedAccessory>) -> Arc<[PrecomputedAccessory]> {
   if items.is_empty() {
      return Arc::clone(&EMPTY_ACCESSORIES);
   }
   items.sort_by_key(|a| a.priority);
   items
      .into_iter()
      .map(PrecomputedAccessory::from_rendered)
      .collect::<Vec<_>>()
      .into()
}

enum CacheEntry {
   Pending,
   Ready(Arc<[PrecomputedAccessory]>),
}

enum CacheLookup {
   Missing,
   PendingOrEmpty,
   Ready(Arc<[PrecomputedAccessory]>),
}

struct CacheSlot {
   render: u64,
   entry: CacheEntry,
   last_used: AtomicU64,
}

#[derive(Default)]
struct Cache {
   epoch: u64,
   clock: AtomicU64,
   entries: HashMap<u64, CacheSlot>,
}

impl Cache {
   fn next_tick(&self) -> u64 {
      self.clock.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
   }

   fn touch(&self, slot: &CacheSlot) {
      let tick = self.next_tick();
      slot.last_used.store(tick, Ordering::Relaxed);
   }

   fn begin_render(&mut self, mid: u64, max_entries: usize) -> u64 {
      self.epoch = self.epoch.wrapping_add(1);
      let render = self.epoch;
      if let Some(slot) = self.entries.get_mut(&mid) {
         slot.render = render;
      } else {
         self.evict_if_full(max_entries);
         self.entries.insert(
            mid,
            CacheSlot {
               render,
               entry: CacheEntry::Pending,
               last_used: AtomicU64::new(self.next_tick()),
            },
         );
      }
      render
   }

   /// Evicts the oldest ~25% of entries by insertion/access order when the cache
   /// reaches `max_entries`, avoiding a full cache wipe on active scroll views.
   fn evict_if_full(&mut self, max_entries: usize) {
      if self.entries.len() < max_entries {
         return;
      }
      let evict = (max_entries / 4).max(1);
      let target = max_entries.saturating_sub(evict);
      let to_remove = self.entries.len().saturating_sub(target);
      if to_remove == 0 {
         return;
      }
      if to_remove >= self.entries.len() {
         self.entries.clear();
         return;
      }
      let mut order: Vec<(u64, u64)> = self
         .entries
         .iter()
         .map(|(&mid, slot)| (slot.last_used.load(Ordering::Relaxed), mid))
         .collect();
      order.select_nth_unstable_by_key(to_remove, |&(tick, mid)| (tick, mid));
      for &(_, mid) in &order[..to_remove] {
         self.entries.remove(&mid);
      }
   }

   fn mark_pending_in(&mut self, message_id: u64, max_entries: usize) -> bool {
      if self.entries.contains_key(&message_id) {
         return false;
      }
      self.begin_render(message_id, max_entries);
      true
   }

   fn lookup_slot(&self, message_id: u64) -> CacheLookup {
      let Some(slot) = self.entries.get(&message_id) else {
         return CacheLookup::Missing;
      };
      self.touch(slot);
      match &slot.entry {
         CacheEntry::Pending => CacheLookup::PendingOrEmpty,
         CacheEntry::Ready(items) if items.is_empty() => CacheLookup::PendingOrEmpty,
         CacheEntry::Ready(items) => CacheLookup::Ready(Arc::clone(items)),
      }
   }

   #[cfg(test)]
   fn lookup_ready(&self, message_id: u64) -> Option<Arc<[PrecomputedAccessory]>> {
      match self.lookup_slot(message_id) {
         CacheLookup::Ready(items) => Some(items),
         CacheLookup::Missing | CacheLookup::PendingOrEmpty => None,
      }
   }

   fn collect_pending(&self, batch: &[u64]) -> Vec<(u64, u64)> {
      let mut pending = Vec::with_capacity(batch.len());
      for &mid in batch {
         if let Some(slot) = self.entries.get(&mid)
            && matches!(slot.entry, CacheEntry::Pending)
         {
            pending.push((mid, slot.render));
         }
      }
      pending
   }
}

static ORIG_RENDER_ROW: OnceLock<RenderRowFn> = OnceLock::new();
static ORIG_BUILD_BODY: OnceLock<BuildMessageBodyFn> = OnceLock::new();
static ORIG_OPT_DELETE: OnceLock<OptimisticDeleteFn> = OnceLock::new();
static MSG_ID_OFFSET: AtomicUsize = AtomicUsize::new(0);
static BODY_MSG_ID_OFFSET: AtomicUsize = AtomicUsize::new(0);
static ROW_COLORS_OFFSET: AtomicUsize = AtomicUsize::new(0);
static ACTIVE_COUNT: AtomicUsize = AtomicUsize::new(0);
static CACHE: LazyLock<RwLock<Cache>> = LazyLock::new(|| RwLock::new(Cache::default()));
static WORKER_TX: OnceLock<mpsc::Sender<u64>> = OnceLock::new();

const MAX_CACHE_ENTRIES: usize = 8192;
const MAX_WORKER_BATCH: usize = 64;

pub fn set_active_count(count: usize) {
   ACTIVE_COUNT.store(count, Ordering::Release);
   if count > 0 {
      ensure_worker();
   }
}

pub fn clear_cache() {
   let mut cache = CACHE.write().unwrap_or_else(PoisonError::into_inner);
   cache.epoch = cache.epoch.wrapping_add(1);
   cache.entries.clear();
}

#[cfg(test)]
pub fn cache_epoch() -> u64 {
   CACHE.read().unwrap_or_else(PoisonError::into_inner).epoch
}

pub fn begin_render(mid: u64) -> u64 {
   CACHE
      .write()
      .unwrap_or_else(PoisonError::into_inner)
      .begin_render(mid, MAX_CACHE_ENTRIES)
}

pub fn is_current_render(mid: u64, render: u64) -> bool {
   CACHE
      .read()
      .unwrap_or_else(PoisonError::into_inner)
      .entries
      .get(&mid)
      .is_some_and(|slot| slot.render == render)
}

pub fn is_pending_render(mid: u64, render: u64) -> bool {
   CACHE
      .read()
      .unwrap_or_else(PoisonError::into_inner)
      .entries
      .get(&mid)
      .is_some_and(|slot| slot.render == render && matches!(slot.entry, CacheEntry::Pending))
}

fn set_rendered_in(
   cache: &mut Cache,
   mid: u64,
   render: u64,
   items: Vec<RenderedAccessory>,
) -> bool {
   let tick = cache.next_tick();
   let Some(slot) = cache
      .entries
      .get_mut(&mid)
      .filter(|slot| slot.render == render)
   else {
      return false;
   };
   let items = precompute_items(items);
   let changed = !matches!(&slot.entry, CacheEntry::Ready(old) if old == &items);
   slot.entry = CacheEntry::Ready(items);
   slot.last_used.store(tick, Ordering::Relaxed);
   changed
}

/// Publishes results while this render still owns the message's cache slot.
pub fn set_rendered(mid: u64, render: u64, items: Vec<RenderedAccessory>) {
   let changed = {
      let mut cache = CACHE.write().unwrap_or_else(PoisonError::into_inner);
      set_rendered_in(&mut cache, mid, render, items)
   };
   if changed {
      invalidate_discord_windows();
   }
}

fn finish_pending_in(
   cache: &mut Cache,
   mid: u64,
   epoch: u64,
   items: Vec<RenderedAccessory>,
) -> bool {
   let tick = cache.next_tick();
   let slot = cache.entries.get_mut(&mid);
   let Some(slot) =
      slot.filter(|slot| slot.render == epoch && matches!(slot.entry, CacheEntry::Pending))
   else {
      return false;
   };
   let precomputed = precompute_items(items);
   let non_empty = !precomputed.is_empty();
   slot.entry = CacheEntry::Ready(precomputed);
   slot.last_used.store(tick, Ordering::Relaxed);
   non_empty
}

fn finish_pending_batch_in(
   cache: &mut Cache,
   results: Vec<(u64, u64, Vec<RenderedAccessory>)>,
) -> bool {
   let mut any_visible = false;
   for (mid, epoch, items) in results {
      if finish_pending_in(cache, mid, epoch, items) {
         any_visible = true;
      }
   }
   any_visible
}

#[cfg(test)]
pub fn finish_pending(mid: u64, epoch: u64, items: Vec<RenderedAccessory>) -> bool {
   CACHE
      .write()
      .is_ok_and(|mut cache| finish_pending_in(&mut cache, mid, epoch, items))
}

#[cfg(test)]
pub fn cached_for_test(mid: u64) -> Option<Vec<RenderedAccessory>> {
   let cache = CACHE.read().ok()?;
   match &cache.entries.get(&mid)?.entry {
      CacheEntry::Pending => None,
      CacheEntry::Ready(items) => Some(
         items
            .iter()
            .map(PrecomputedAccessory::to_rendered)
            .collect(),
      ),
   }
}

fn process_worker_batch(batch: &[u64]) {
   if ACTIVE_COUNT.load(Ordering::Acquire) == 0 || batch.is_empty() {
      return;
   }
   let pending = CACHE
      .read()
      .unwrap_or_else(PoisonError::into_inner)
      .collect_pending(batch);
   if pending.is_empty() {
      return;
   }
   let results = phoenix_runtime::engine().map_or_else(Vec::new, |engine| {
      crate::js::ui::render_accessories_batch(&engine, &pending)
   });
   if results.is_empty() {
      return;
   }
   let any_visible = {
      let mut cache = CACHE.write().unwrap_or_else(PoisonError::into_inner);
      finish_pending_batch_in(&mut cache, results)
   };
   if any_visible {
      invalidate_discord_windows();
   }
}

fn ensure_worker() -> &'static mpsc::Sender<u64> {
   WORKER_TX.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<u64>();
      let _ = std::thread::Builder::new()
         .name("sunbird-msg-acc".to_owned())
         .spawn(move || {
            let mut batch = Vec::new();
            let mut seen = HashSet::new();
            while let Ok(id) = rx.recv() {
               // Coalesce burst requests for queued message IDs into one JS lock
               // while capping each batch so rapid scrolling does not starve other hooks.
               batch.clear();
               seen.clear();
               seen.insert(id);
               batch.push(id);
               while batch.len() < MAX_WORKER_BATCH
                  && let Ok(more) = rx.try_recv()
               {
                  if seen.insert(more) {
                     batch.push(more);
                  }
               }
               if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                  process_worker_batch(&batch);
               }))
               .is_err()
               {
                  log::error!("desktop accessories: worker batch panicked");
               }
            }
         });
      tx
   })
}

fn lookup_cached(message_id: u64) -> Option<Arc<[PrecomputedAccessory]>> {
   let lookup = CACHE
      .read()
      .unwrap_or_else(PoisonError::into_inner)
      .lookup_slot(message_id);
   match lookup {
      CacheLookup::Ready(items) => return Some(items),
      CacheLookup::PendingOrEmpty => return None,
      CacheLookup::Missing => {},
   }
   let should_queue = CACHE
      .write()
      .unwrap_or_else(PoisonError::into_inner)
      .mark_pending_in(message_id, MAX_CACHE_ENTRIES);
   if should_queue {
      let _ = ensure_worker().send(message_id);
   }
   None
}

/// Fast read-only tint lookup for `build_body_detour` (called inside
/// `MessageRow::render`). Cache misses are queued right afterward by
/// `render_row_detour`, which triggers a repaint.
fn lookup_cached_tint_rgba(message_id: u64) -> Option<u32> {
   let cache = CACHE.read().unwrap_or_else(PoisonError::into_inner);
   match &cache.entries.get(&message_id)?.entry {
      CacheEntry::Ready(items) => items.iter().rev().find_map(|item| item.tint_rgba),
      CacheEntry::Pending => None,
   }
}

/// Converts plugin ARGB (`0xAARRGGBB`, with `0x00RRGGBB` treated as opaque)
/// into Discord GPUI's packed `0xRRGGBBAA` `u32` token format.
const fn argb_to_rgba(argb: u32) -> u32 {
   let raw_a = (argb >> 24) & 0xFF;
   let a = if raw_a == 0 && argb != 0 { 0xFF } else { raw_a };
   ((argb & 0x00FF_FFFF) << 8) | a
}

// ---------------------------------------------------------------------------
// GPUI Repaint Trigger
// ---------------------------------------------------------------------------

/// Requests an immediate GPUI re-render on all visible Discord windows so
/// updated message accessories appear right away.
pub fn invalidate_discord_windows() {
   crate::modal::force_redraw();
}

// ---------------------------------------------------------------------------
// Anchor Locator & Inline Hook
// ---------------------------------------------------------------------------

/// Locates and hooks Discord's GPUI `MessageRow::render` during
/// [`crate::prepare`].
pub fn install(image: &Image<'static>) {
   if !gpui::supports_accessories() {
      log::warn!("desktop accessories: GPUI text/push primitives unavailable, skipping");
      return;
   }

   let (render_row, offset) = match desktop::message_row(image) {
      Ok(row) => (row.func, row.msg_id_offset),
      Err(err) => {
         log::warn!("desktop accessories: {err}, skipping");
         return;
      },
   };
   MSG_ID_OFFSET.store(offset, Ordering::Release);

   let pro = desktop::Prologues::of(phoenix_hook::x86::Abi::of(image)).row;
   // SAFETY: runs from `prepare` before Discord threads execute;
   // `render_row_detour` matches `MessageRow::render`'s exact 11-argument sret
   // ABI.
   let trampoline = match unsafe {
      image.hook_entry(
         render_row,
         pro.pattern,
         pro.len,
         render_row_detour as *const () as usize,
      )
   } {
      Ok(trampoline) => trampoline,
      Err(err) => {
         log::warn!("desktop accessories: MessageRow hook failed: {err}");
         return;
      },
   };
   // SAFETY: `trampoline` replays the 17-byte prologue and jumps to `render_row
   // + 17`.
   let orig = unsafe { std::mem::transmute::<usize, RenderRowFn>(trampoline) };
   let _ = ORIG_RENDER_ROW.set(orig);
   log::info!(
      "desktop accessories: hooked MessageRow render @ {render_row:#x} (msg_id +{offset:#x})"
   );

   install_body_tint(image, render_row);
}

/// Hooks Discord's inner message body builder (`build_message_body`, called
/// once per row from `MessageRow::render`) so message tints also recolor the
/// rendered message body text natively via `config.row_colors` (`0xRRGGBBAA`).
fn install_body_tint(image: &Image<'static>, render_row: usize) {
   let body = match desktop::message_body(image, render_row) {
      Ok(body) => body,
      Err(err) => {
         log::warn!("desktop accessories: {err}, skipping body tint");
         return;
      },
   };
   let (body_fn, msg_id_off, colors_off) = (body.func, body.msg_id_offset, body.row_colors_offset);
   BODY_MSG_ID_OFFSET.store(msg_id_off, Ordering::Release);
   ROW_COLORS_OFFSET.store(colors_off, Ordering::Release);

   let pro = body.prologue;
   // SAFETY: runs from `prepare` before Discord threads execute;
   // `build_body_detour` matches `build_message_body`'s verified 6-argument ABI.
   let trampoline = match unsafe {
      image.hook_entry(
         body_fn,
         pro.pattern,
         pro.len,
         build_body_detour as *const () as usize,
      )
   } {
      Ok(trampoline) => trampoline,
      Err(err) => {
         log::warn!("desktop accessories: message body tint hook failed: {err}");
         return;
      },
   };
   // SAFETY: `trampoline` replays the displaced prologue and jumps past it.
   let orig = unsafe { std::mem::transmute::<usize, BuildMessageBodyFn>(trampoline) };
   let _ = ORIG_BUILD_BODY.set(orig);
   log::info!(
      "desktop accessories: hooked message body tint @ {body_fn:#x} (msg_id +{msg_id_off:#x}, \
       row_colors +{colors_off:#x})"
   );
}

unsafe extern "C" fn build_body_detour(
   msg: *const c_void,
   config: *mut c_void,
   a2: u64,
   a3: u64,
   s0: u64,
   s1: u64,
) -> *mut c_void {
   let Some(orig) = ORIG_BUILD_BODY.get().copied() else {
      return ptr::null_mut();
   };
   if ACTIVE_COUNT.load(Ordering::Acquire) == 0 || msg.is_null() || config.is_null() {
      // SAFETY: forwards all arguments verbatim to the original body builder.
      return unsafe { orig(msg, config, a2, a3, s0, s1) };
   }

   let msg_off = BODY_MSG_ID_OFFSET.load(Ordering::Acquire);
   // SAFETY: `msg` is Discord's live `&MessageViewData` and `msg_off` was
   // decoded from `build_message_body`'s own `message_id` read.
   let message_id = unsafe { ptr::read_unaligned(msg.cast::<u8>().add(msg_off).cast::<u64>()) };
   let Some(rgba) = (message_id != 0)
      .then(|| lookup_cached_tint_rgba(message_id))
      .flatten()
   else {
      // SAFETY: no tint for this message; forward verbatim.
      return unsafe { orig(msg, config, a2, a3, s0, s1) };
   };

   let base_off = ROW_COLORS_OFFSET.load(Ordering::Acquire);
   // SAFETY: `config` lives on `MessageRow::render`'s thread-local stack frame;
   // we temporarily override the two POD `u32` `0xRRGGBBAA` body text color
   // slots (`row_colors + 0x00` default and `+ 0x34` pending/muted) and restore
   // them on return.
   unsafe {
      let default_ptr = config.cast::<u8>().add(base_off);
      let muted_ptr = config.cast::<u8>().add(base_off + ROW_COLORS_MUTED_DELTA);
      let saved_default = default_ptr.cast::<u32>().read_unaligned();
      let saved_muted = muted_ptr.cast::<u32>().read_unaligned();
      default_ptr.cast::<u32>().write_unaligned(rgba);
      muted_ptr.cast::<u32>().write_unaligned(rgba);
      let out = orig(msg, config, a2, a3, s0, s1);
      default_ptr.cast::<u32>().write_unaligned(saved_default);
      muted_ptr.cast::<u32>().write_unaligned(saved_muted);
      out
   }
}

#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn render_row_detour(
   sret: *mut RawAnyElement,
   row: *const c_void,
   a2: usize,
   a3: usize,
   s0: u64,
   s1: u64,
   s2: u64,
   s3: u64,
   s4: u64,
   s5: u64,
   s6: u64,
) -> *mut RawAnyElement {
   let Some(orig) = ORIG_RENDER_ROW.get().copied() else {
      return sret;
   };
   // SAFETY: forwards all arguments verbatim to the original
   // `MessageRow::render`.
   let out = unsafe { orig(sret, row, a2, a3, s0, s1, s2, s3, s4, s5, s6) };

   if ACTIVE_COUNT.load(Ordering::Acquire) == 0 || row.is_null() || sret.is_null() {
      return out;
   }

   let offset = MSG_ID_OFFSET.load(Ordering::Acquire);
   // SAFETY: `row` is Discord's live `&MessageRow` and `offset` was decoded
   // from its `message-content-{id}` formatting read.
   let message_id = unsafe { row.cast::<u8>().add(offset).cast::<u64>().read_unaligned() };
   if message_id == 0 {
      return out;
   }

   let Some(items) = lookup_cached(message_id) else {
      return out;
   };

   let mut has_lines = false;
   let mut tint_hsla: Option<[f32; 4]> = None;
   for item in items.iter() {
      if item.tint_hsla.is_some() {
         tint_hsla = item.tint_hsla;
      }
      if !item.text.is_empty() {
         has_lines = true;
      }
   }
   if !has_lines && tint_hsla.is_none() {
      return out;
   }

   let _ = std::panic::catch_unwind(|| {
      gpui::wrap_with_accessories(sret, &items, has_lines, tint_hsla);
   });
   out
}

// ---------------------------------------------------------------------------
// Same-Client Optimistic Delete Hook
// ---------------------------------------------------------------------------

/// Locates and hooks Desktop Phoenix's same-client optimistic message delete
/// (`Store::delete_message`), so deleting a message from this client respects
/// `MESSAGE_DELETE` `before` hooks (such as `message-logger`).
pub fn install_optimistic_delete(image: &Image<'static>) {
   let Some(del_fn) = phoenix_runtime::gateway::original_handler("MESSAGE_DELETE") else {
      log::warn!(
         "desktop accessories: MESSAGE_DELETE handler not found, skipping optimistic delete hook"
      );
      return;
   };
   let opt_del = match desktop::optimistic_delete(image, del_fn) {
      Ok(opt_del) => opt_del,
      Err(err) => {
         log::warn!("desktop accessories: {err}, skipping optimistic delete hook");
         return;
      },
   };

   let pro = desktop::Prologues::of(phoenix_hook::x86::Abi::of(image)).frame;
   // SAFETY: runs from `prepare` before Discord threads execute;
   // `optimistic_delete_detour` matches `Store::delete_message`'s exact
   // `(store, args, meta) -> bool` ABI.
   let trampoline = match unsafe {
      image.hook_entry(
         opt_del,
         pro.pattern,
         pro.len,
         optimistic_delete_detour as *const () as usize,
      )
   } {
      Ok(trampoline) => trampoline,
      Err(err) => {
         log::warn!("desktop accessories: optimistic delete hook failed: {err}");
         return;
      },
   };
   // SAFETY: `trampoline` replays the 19-byte prologue and jumps to `opt_del +
   // 19`.
   let orig = unsafe { std::mem::transmute::<usize, OptimisticDeleteFn>(trampoline) };
   let _ = ORIG_OPT_DELETE.set(orig);
   log::info!("desktop accessories: hooked same-client optimistic delete @ {opt_del:#x}");
}

unsafe extern "C" fn optimistic_delete_detour(
   store: *mut c_void,
   args: *const *const u64,
   meta: *const c_void,
) -> u8 {
   if !args.is_null() {
      // SAFETY: `args` points to `[&channel_id, &message_id]` in
      // `Command::DeleteMessage`.
      let (ch_ptr, msg_ptr) = unsafe { (ptr::read(args), ptr::read(args.add(1))) };
      if !ch_ptr.is_null() && !msg_ptr.is_null() {
         let (channel_id, message_id) = unsafe { (ptr::read(ch_ptr), ptr::read(msg_ptr)) };
         if channel_id != 0
            && message_id != 0
            && std::panic::catch_unwind(|| {
               phoenix_runtime::gateway::check_optimistic_delete(channel_id, message_id)
            })
            .unwrap_or(false)
         {
            return 0;
         }
      }
   }
   let Some(orig) = ORIG_OPT_DELETE.get().copied() else {
      return 0;
   };
   // SAFETY: forwards all arguments verbatim to the original optimistic delete.
   unsafe { orig(store, args, meta) }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn argb_to_rgba_preserves_channels_and_alpha() {
      assert_eq!(argb_to_rgba(0xFFF2_3F43), 0xF23F_43FF);
      assert_eq!(argb_to_rgba(0x8058_65F2), 0x5865_F280);
      assert_eq!(argb_to_rgba(0x00F2_3F43), 0xF23F_43FF);
      assert_eq!(argb_to_rgba(0), 0);
   }

   #[test]
   fn finish_pending_preserves_ready_cleared_and_newer_epoch_entries() {
      let item = |priority, text: &str| RenderedAccessory {
         priority,
         text: text.to_owned(),
         color: None,
         tint: None,
      };
      let mut cache = Cache {
         epoch: 0,
         clock: AtomicU64::new(0),
         entries: HashMap::new(),
      };

      // Pending transitions to Ready sorted by priority with precomputed HSLA.
      assert!(cache.mark_pending_in(1, MAX_CACHE_ENTRIES));
      assert!(finish_pending_in(
         &mut cache,
         1,
         1,
         vec![item(2, "second"), item(1, "first")],
      ));
      let ready = cache.lookup_ready(1).expect("ready entry");
      assert_eq!(
         ready.iter().map(|a| a.text.as_str()).collect::<Vec<_>>(),
         vec!["first", "second"]
      );
      assert_eq!(
         ready[0].color_hsla.map(f32::to_bits),
         MUTED_HSLA.map(f32::to_bits)
      );
      // Repeated lookup returns the same Arc slice without cloning items.
      let ready_again = cache.lookup_ready(1).expect("second lookup");
      assert!(Arc::ptr_eq(&ready, &ready_again));

      // A Ready entry populated by an async promise during drain is never clobbered.
      let render = cache.begin_render(2, MAX_CACHE_ENTRIES);
      let async_items = vec![item(1, "from-promise"), item(2, "sync-2")];
      assert!(set_rendered_in(&mut cache, 2, render, async_items.clone()));
      assert!(!finish_pending_in(
         &mut cache,
         2,
         render,
         vec![item(2, "sync-1")]
      ));
      let kept = cache.lookup_ready(2).expect("async entry preserved");
      assert_eq!(
         kept
            .iter()
            .map(PrecomputedAccessory::to_rendered)
            .collect::<Vec<_>>(),
         async_items
      );

      // Cleared entries stay absent rather than caching stale worker items.
      assert!(!finish_pending_in(&mut cache, 3, 1, vec![item(1, "stale")]));
      assert!(!cache.entries.contains_key(&3));

      // Evicting and reusing a slot invalidates both worker and promise results.
      cache.entries.clear();
      assert!(cache.mark_pending_in(4, MAX_CACHE_ENTRIES));
      let fresh_render = cache.entries[&4].render;
      assert!(!finish_pending_in(
         &mut cache,
         4,
         1,
         vec![item(1, "stale-worker")],
      ));
      assert!(!set_rendered_in(
         &mut cache,
         4,
         1,
         vec![item(1, "stale-async")],
      ));
      assert!(matches!(
         cache.entries.get(&4).map(|slot| &slot.entry),
         Some(CacheEntry::Pending)
      ));
      assert!(finish_pending_in(
         &mut cache,
         4,
         fresh_render,
         vec![item(1, "fresh")]
      ));
      let fresh = cache.lookup_ready(4).expect("fresh entry");
      assert_eq!(fresh.len(), 1);
      assert_eq!(fresh[0].text, "fresh");
   }

   #[test]
   fn partial_eviction_drops_oldest_quarter_and_keeps_recently_used_entries() {
      let mut cache = Cache {
         epoch: 0,
         clock: AtomicU64::new(0),
         entries: HashMap::new(),
      };
      let color = 0xFF58_65F2;
      let tint = 0x80F2_3F43;
      let make = |n: u64| {
         vec![RenderedAccessory {
            priority: 0,
            text: format!("msg-{n}"),
            color: Some(color),
            tint: Some(tint),
         }]
      };

      for id in 1..=8 {
         let render = cache.begin_render(id, 8);
         assert!(set_rendered_in(&mut cache, id, render, make(id)));
      }
      assert_eq!(cache.entries.len(), 8);

      // Touch entry 1 so it becomes the most recently accessed entry.
      let touched = cache.lookup_ready(1).expect("entry 1 present");
      assert_eq!(
         touched[0].color_hsla.map(f32::to_bits),
         gpui::argb_to_hsla(color).map(f32::to_bits)
      );
      assert_eq!(touched[0].tint_rgba, Some(argb_to_rgba(tint)));
      assert_eq!(
         touched[0].tint_hsla.map(|h| h.map(f32::to_bits)),
         Some(gpui::argb_to_hsla(tint).map(f32::to_bits))
      );

      // Inserting a 9th entry evicts the oldest 25% (2 entries: ids 2 and 3),
      // keeping touched id 1 and newer ids 4..=8 intact instead of wiping all 8.
      assert!(cache.mark_pending_in(9, 8));
      assert_eq!(cache.entries.len(), 7);
      assert!(cache.entries.contains_key(&1));
      assert!(!cache.entries.contains_key(&2));
      assert!(!cache.entries.contains_key(&3));
      for id in 4..=9 {
         assert!(cache.entries.contains_key(&id), "expected id {id} retained");
      }
   }

   #[test]
   fn worker_batch_collects_and_commits_current_epoch_pending_entries() {
      let mut cache = Cache {
         epoch: 0,
         clock: AtomicU64::new(0),
         entries: HashMap::new(),
      };
      assert!(cache.mark_pending_in(10, MAX_CACHE_ENTRIES));
      assert!(cache.mark_pending_in(20, MAX_CACHE_ENTRIES));
      let render = cache.begin_render(30, MAX_CACHE_ENTRIES);
      assert!(set_rendered_in(
         &mut cache,
         30,
         render,
         vec![RenderedAccessory {
            priority: 0,
            text: "already-ready".to_owned(),
            color: None,
            tint: None,
         }],
      ));

      let pending = cache.collect_pending(&[10, 20, 30, 40]);
      assert_eq!(pending, vec![(10, 1), (20, 2)]);

      let any_visible = finish_pending_batch_in(
         &mut cache,
         vec![
            (
               10,
               1,
               vec![RenderedAccessory {
                  priority: 0,
                  text: "ok-10".to_owned(),
                  color: None,
                  tint: None,
               }],
            ),
            (20, 2, Vec::new()),
            // Stale epoch result in the same batch must be ignored.
            (
               10,
               2,
               vec![RenderedAccessory {
                  priority: 0,
                  text: "stale".to_owned(),
                  color: None,
                  tint: None,
               }],
            ),
         ],
      );
      assert!(any_visible);
      assert_eq!(cache.lookup_ready(10).expect("10 ready")[0].text, "ok-10");
      assert!(cache.lookup_ready(20).is_none());
      assert!(matches!(
         cache.entries.get(&20).map(|slot| &slot.entry),
         Some(CacheEntry::Ready(items)) if items.is_empty()
      ));
   }
}
