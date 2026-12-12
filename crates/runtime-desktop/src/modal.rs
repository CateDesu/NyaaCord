//! Native GPUI / Mana modal overlay, syntax-colorized code viewer, and native
//! `TextInput` / `TextArea` editors for Desktop Phoenix.
//!
//! Hooks Discord's window root render (`modal-layer-scrim` ->
//! `WindowRoot::render`) and composes Discord's own
//! `mana_html::hosted::modal::Modal`, `TextInput`, and `TextArea` natively on
//! top of the active window — no Win32 popup windows and no `WebView2`
//! overlays.

use std::{
   collections::HashMap,
   ffi::c_void,
   mem::MaybeUninit,
   ops::{Deref, DerefMut},
   ptr, slice, str,
   sync::{
      Arc, Condvar, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError,
      atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
   },
   time::Duration,
};

use phoenix_hook::image::Image;
use phoenix_runtime::highlight::{self, JsonKind, Kind};
use phoenix_sigs::desktop::{self, FieldLayout, ModalLayout, layout};

use crate::{
   gpui::{
      self, BtnSize, BtnVariant, RawAnyElement, RawButton, RawDiv, RcFnVtbl, Scratch, SharedString,
      Style, W_FULL, argb_to_hsla, gpui_px, intern_str,
   },
   os::{DesktopOs, Os},
};

const MAX_HIGHLIGHT_LINES: usize = 600;
const MONO_FONT: &str = "gg sans mono";

// GitHub-Dark / Discord syntax palette (ARGB -> HSLA via `argb_to_hsla`).
const COL_PLAIN: u32 = 0xFFE6_EDF3;
const COL_KEY: u32 = 0xFF79_C0FF;
const COL_STRING: u32 = 0xFF7E_E787;
const COL_NUMBER: u32 = 0xFFFF_A657;
const COL_BOOL: u32 = 0xFFD2_A8FF;
const COL_NULL: u32 = 0xFFFF_7B72;
const COL_PUNCT: u32 = 0xFF8B_949E;
const COL_KEYWORD: u32 = 0xFFFF_7B72;
const COL_COMMENT: u32 = 0xFF8B_949E;
const COL_MUTED: u32 = 0xFF94_9BA4;
const COL_ERROR: u32 = 0xFFFF_7B72;
const COL_OK: u32 = 0xFF7E_E787;

// ---------------------------------------------------------------------------
// Public Modal Specs
// ---------------------------------------------------------------------------

/// A clickable action button inside a native GPUI page modal
/// (`phoenix.ui.openPage`).
#[derive(Clone)]
pub struct ModalButton {
   pub label: String,
   pub danger: bool,
   pub on_press: Arc<dyn Fn() + Send + Sync>,
}

/// A section inside a native GPUI page modal (`phoenix.ui.openPage`).
#[derive(Clone)]
pub enum ModalSection {
   Buttons {
      title: Option<String>,
      buttons: Vec<ModalButton>,
   },
   Text {
      title: Option<String>,
      text: String,
   },
   Code {
      title: Option<String>,
      text: String,
      monospace: bool,
      highlight: bool,
   },
}

/// Specification for a native GPUI plugin page (`phoenix.ui.openPage`).
#[derive(Clone)]
pub struct PageModalSpec {
   pub title: String,
   pub sections: Vec<ModalSection>,
}

/// A native `phoenix.ui.choose` / `showSheet` dialog whose answer a waiting
/// worker thread reads.
pub struct Choice {
   picked: Mutex<Option<i32>>,
   done: Condvar,
}

impl Choice {
   pub(crate) const fn new() -> Self {
      Self {
         picked: Mutex::new(None),
         done: Condvar::new(),
      }
   }

   /// Records `index` unless the dialog already answered.
   pub fn pick(&self, index: i32) {
      let mut picked = self.picked.lock().unwrap_or_else(PoisonError::into_inner);
      if picked.is_none() {
         *picked = Some(index);
      }
      drop(picked);
      self.done.notify_all();
   }

   /// Waits for the picked index, or `None` when `timeout` passes first.
   pub fn wait(&self, timeout: Duration) -> Option<i32> {
      let picked = self.picked.lock().unwrap_or_else(PoisonError::into_inner);
      let (picked, _) = self
         .done
         .wait_timeout_while(picked, timeout, |picked| picked.is_none())
         .unwrap_or_else(PoisonError::into_inner);
      *picked
   }

   pub(crate) fn answer(self: &Arc<Self>, timeout: Duration) -> i32 {
      self.wait(timeout).unwrap_or_else(|| {
         dismiss_choice(self);
         -1
      })
   }
}

/// One button of a native choose dialog.
pub struct ChoiceOption {
   pub label: String,
   pub danger: bool,
}

#[derive(Clone)]
struct CodeEditorModal {
   id: u64,
   plugin: String,
   pending_init: Option<String>,
   status: FieldStatus,
}

#[derive(Clone)]
enum FieldStatus {
   Idle,
   Working(String),
   Failed(String),
}

impl FieldStatus {
   fn line(&self) -> Option<(&str, u32)> {
      match self {
         Self::Idle => None,
         Self::Working(msg) => Some((msg, COL_OK)),
         Self::Failed(msg) => Some((msg, COL_ERROR)),
      }
   }
}

/// What a plugin's text, number or secret setting holds.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum FieldKind {
   Text,
   Number,
   /// Starts empty rather than showing the stored value.
   Secret,
}

impl FieldKind {
   fn value(self, raw: String) -> Result<phoenix_runtime::Chosen, &'static str> {
      match self {
         Self::Text | Self::Secret => Ok(phoenix_runtime::Chosen::Text(raw)),
         Self::Number => raw
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|number| number.is_finite())
            .map(phoenix_runtime::Chosen::Number)
            .ok_or("Enter a number"),
      }
   }
}

/// A plugin setting edited in a native field.
#[derive(Clone)]
pub struct SettingField {
   pub plugin: String,
   pub key: String,
   pub title: String,
   pub initial: String,
   pub kind: FieldKind,
}

/// A plugin URL to install, or a setting to edit.
#[derive(Clone)]
struct InstallUrlModal {
   id: u64,
   setting: Option<SettingField>,
   pending_init: Option<String>,
   status: FieldStatus,
}

struct PreparedButton {
   id: &'static str,
   label: String,
   danger: bool,
   on_press: Arc<dyn Fn() + Send + Sync>,
}

#[derive(Debug, PartialEq)]
enum PreparedCodeLine {
   Empty,
   Highlighted(Vec<([f32; 4], String)>),
   MonoPlain(String),
   Plain(String),
}

enum PreparedSection {
   Buttons {
      title: Option<String>,
      buttons: Vec<PreparedButton>,
   },
   Text {
      title: Option<String>,
      lines: Vec<String>,
   },
   Code {
      box_id: &'static str,
      title: Option<String>,
      monospace: bool,
      lines: Vec<PreparedCodeLine>,
   },
}

/// Pre-highlighted, `Arc`-shared page modal state built once on open so GPUI
/// frames never clone modal specs or re-lex code lines.
struct PreparedPageModal {
   title: String,
   sections: Vec<PreparedSection>,
}

enum ActiveModal {
   Page {
      id:   u64,
      spec: Arc<PreparedPageModal>,
   },
   Choice {
      id:     u64,
      spec:   Arc<PreparedPageModal>,
      choice: Arc<Choice>,
   },
   CodeEditor(CodeEditorModal),
   InstallUrl(InstallUrlModal),
}

impl ActiveModal {
   const fn id(&self) -> u64 {
      match self {
         Self::Page { id, .. } | Self::Choice { id, .. } => *id,
         Self::CodeEditor(editor) => editor.id,
         Self::InstallUrl(editor) => editor.id,
      }
   }
}

/// The active modal copied out of the state lock for one render pass. A choose
/// dialog draws as the page it is.
enum Snapshot {
   Page(Arc<PreparedPageModal>),
   CodeEditor(CodeEditorModal),
   InstallUrl(InstallUrlModal),
}

// ---------------------------------------------------------------------------
// ABI Mirrors & Resolved Discord Symbols
// ---------------------------------------------------------------------------

type RawModal = Scratch<{ layout::SCRATCH_CAP }>;
type RawTextInput = Scratch<{ layout::SCRATCH_CAP }>;
type RawTextArea = Scratch<{ layout::SCRATCH_CAP }>;

#[repr(C, align(8))]
#[derive(Clone, Copy)]
struct RawEntity {
   id_lo: u32,
   id_hi: u32,
   rest: [u64; 3],
}
const _: () = assert!(size_of::<RawEntity>() == layout::ENTITY);

#[repr(C, align(8))]
struct RawContext {
   app: *mut c_void,
   weak: RawEntity,
}

#[repr(C)]
struct RawVecAny {
   cap: usize,
   ptr: *mut RawAnyElement,
   len: usize,
}

type OverlayRenderFn = unsafe extern "C" fn(
   sret: *mut RawVecAny,
   workspace: *mut c_void,
   arg3: *mut c_void,
   window: *mut c_void,
   cx: *mut c_void,
) -> *mut RawVecAny;

type VecPushAnyFn = unsafe extern "C" fn(*mut RawVecAny, *mut RawAnyElement);

type ModalNewFn = unsafe extern "C" fn(*mut RawModal, *const SharedString) -> *mut RawModal;
type ModalIntoAnyFn = unsafe extern "C" fn(*mut RawAnyElement, *mut RawModal) -> *mut RawAnyElement;
type ModalChildDivFn =
   unsafe extern "C" fn(*mut RawModal, *mut RawModal, *mut RawDiv) -> *mut RawModal;
type ModalFooterBtnFn =
   unsafe extern "C" fn(*mut RawModal, *mut RawModal, *mut RawButton) -> *mut RawModal;
type DivIdFn = unsafe extern "C" fn(*mut RawDiv, *mut RawDiv, *const u8, usize) -> *mut RawDiv;

type CxNewFieldFn =
   unsafe extern "C" fn(*mut RawEntity, *mut c_void, *mut c_void) -> *mut RawEntity;
type EntityMapGetFn = unsafe extern "C" fn(*mut c_void, u32, u32) -> *mut c_void;
type EntityDowngradeFn = unsafe extern "C" fn(*mut RawEntity, *const RawEntity) -> *mut RawEntity;
type WeakDropFn = unsafe extern "C" fn(*mut c_void);
type TextGetFn =
   unsafe extern "C" fn(*mut SharedString, *const c_void, *const c_void) -> *mut SharedString;
type SetValueFn = unsafe extern "C" fn(*mut c_void, *const u8, usize, *mut c_void, *mut c_void);
type UpdateEntityDynFn = unsafe extern "C" fn(
   *mut c_void,
   *const RawEntity,
   *const u8,
   usize,
   *mut c_void,
   *const RcFnVtbl,
);
type ArcDropSlowFn = unsafe extern "C" fn(*mut *const u8);
type TextInputNewFn =
   unsafe extern "C" fn(*mut RawTextInput, *const RawEntity) -> *mut RawTextInput;
type TextInputIntoAnyFn =
   unsafe extern "C" fn(*mut RawAnyElement, *mut RawTextInput) -> *mut RawAnyElement;
type TextAreaNewFn = unsafe extern "C" fn(*mut RawTextArea, *const RawEntity) -> *mut RawTextArea;
type TextAreaIntoAnyFn =
   unsafe extern "C" fn(*mut RawAnyElement, *mut RawTextArea) -> *mut RawAnyElement;
type ListenerPushFn = unsafe extern "C" fn(*mut c_void, *mut u8, *const RcFnVtbl);
type IsHoveredFn = unsafe extern "C" fn(*const c_void, *const c_void) -> bool;

struct ModalSymbols {
   vec_push_any: VecPushAnyFn,
   modal_new: ModalNewFn,
   modal_into_any: ModalIntoAnyFn,
   modal_child_div: ModalChildDivFn,
   modal_footer_button: ModalFooterBtnFn,
   div_id: DivIdFn,
   layout: ModalLayout,
}

/// Click-outside-to-close, wired the way Discord's own overlay `backdrop` is.
struct DismissSymbols {
   push: ListenerPushFn,
   is_hovered: IsHoveredFn,
   /// `Div` offset of its `Box<Interactivity>`.
   interactivity: usize,
   mouse_down_listeners: usize,
   propagate_event: usize,
}

struct TextFieldSymbols {
   cx_new_single: CxNewFieldFn,
   cx_new_multiline: CxNewFieldFn,
   entity_map_get: EntityMapGetFn,
   entity_downgrade: EntityDowngradeFn,
   weak_drop: WeakDropFn,
   text_get: TextGetFn,
   set_value: SetValueFn,
   update_entity_dyn: UpdateEntityDynFn,
   arc_drop_slow: ArcDropSlowFn,
   text_input_new: TextInputNewFn,
   text_input_into_any: TextInputIntoAnyFn,
   text_area_new: TextAreaNewFn,
   text_area_into_any: TextAreaIntoAnyFn,
   layout: FieldLayout,
}

// SAFETY: resolved static function pointers in `Discord.exe`.
unsafe impl Send for ModalSymbols {}
unsafe impl Sync for ModalSymbols {}
unsafe impl Send for TextFieldSymbols {}
unsafe impl Sync for TextFieldSymbols {}
unsafe impl Send for DismissSymbols {}
unsafe impl Sync for DismissSymbols {}

static ORIG_OVERLAY_RENDER: OnceLock<OverlayRenderFn> = OnceLock::new();

/// The Settings layer's render, `fn(sret, layer, window, cx) -> sret`.
type SettingsLayerFn = unsafe extern "C" fn(
   *mut RawAnyElement,
   *mut c_void,
   *mut c_void,
   *mut c_void,
) -> *mut RawAnyElement;
static ORIG_SETTINGS_LAYER: OnceLock<SettingsLayerFn> = OnceLock::new();
/// Whether the open modal is drawn inside the Settings layer, from Settings'
/// first render while it is open until it closes. GPUI renders `Workspace` and
/// Settings independently (each re-renders only when notified, and replays its
/// last frame otherwise), so deciding this per frame made the modal flash
/// between the two.
static IN_SETTINGS: AtomicBool = AtomicBool::new(false);
/// When Settings last rendered, in ms since [`epoch_ms`]'s start.
static SETTINGS_AT: AtomicU64 = AtomicU64::new(0);
/// Settings this recently rendered may still be open: the press that opens a
/// modal from it re-renders it first.
const SETTINGS_RECENT_MS: u64 = 500;
/// Whether a redraw is due once [`SETTINGS_RECENT_MS`] has passed.
static RECHECK: AtomicBool = AtomicBool::new(false);

fn epoch_ms() -> u64 {
   static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
   u64::try_from(
      EPOCH
         .get_or_init(std::time::Instant::now)
         .elapsed()
         .as_millis(),
   )
   .unwrap_or(u64::MAX)
}
static MODAL_SYM: OnceLock<ModalSymbols> = OnceLock::new();
static FIELD_SYM: OnceLock<TextFieldSymbols> = OnceLock::new();
static DISMISS_SYM: OnceLock<DismissSymbols> = OnceLock::new();
/// Set while one mouse press is dispatched if it landed on the modal card.
static PRESS_IN_CARD: AtomicBool = AtomicBool::new(false);
static WINDOW_VAL_OFFSET: AtomicUsize = AtomicUsize::new(0);

static MODAL_OPEN: AtomicBool = AtomicBool::new(false);
static NEXT_PAGE_ID: AtomicU64 = AtomicU64::new(1);
static ACTIVE_MODAL: LazyLock<Mutex<Option<ActiveModal>>> = LazyLock::new(|| Mutex::new(None));

struct ActiveGuard {
   guard:  MutexGuard<'static, Option<ActiveModal>>,
   before: Option<u64>,
}

impl Deref for ActiveGuard {
   type Target = Option<ActiveModal>;

   fn deref(&self) -> &Self::Target {
      &self.guard
   }
}

impl DerefMut for ActiveGuard {
   fn deref_mut(&mut self) -> &mut Self::Target {
      &mut self.guard
   }
}

impl Drop for ActiveGuard {
   /// `MODAL_OPEN` and `IN_SETTINGS` update under the same lock so a close or
   /// replacement never leaves a new modal hidden under stale Settings state.
   fn drop(&mut self) {
      let after = self.guard.as_ref().map(ActiveModal::id);
      MODAL_OPEN.store(after.is_some(), Ordering::Release);
      if after != self.before {
         IN_SETTINGS.store(false, Ordering::Release);
      }
   }
}

fn active_modal() -> ActiveGuard {
   let guard = ACTIVE_MODAL.lock().unwrap_or_else(PoisonError::into_inner);
   let before = guard.as_ref().map(ActiveModal::id);
   ActiveGuard { guard, before }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum EditorField {
   Code,
   Url,
   Setting(FieldKind),
}

impl EditorField {
   const fn multiline(self) -> bool {
      matches!(self, Self::Code | Self::Setting(FieldKind::Text))
   }

   const fn placeholder(self) -> &'static str {
      match self {
         Self::Code => "// Plugin JavaScript source...",
         Self::Url => "https://example.com/plugin.js",
         Self::Setting(FieldKind::Secret) => "Leave empty to clear",
         Self::Setting(_) => "",
      }
   }
}

static FIELD_ENTITIES: LazyLock<Mutex<HashMap<EditorField, RawEntity>>> =
   LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone)]
enum ModalAction {
   Close,
   PageButton(Arc<dyn Fn() + Send + Sync>),
   SaveCode { modal_id: u64, plugin: String },
   CopyCode,
   SubmitInstallUrl,
}

type ModalActions = gpui::FrameActions<ModalAction>;

static MODAL_ACTIONS: Mutex<(u64, ModalActions)> = Mutex::new((0, ModalActions::new()));

fn lookup_modal_action(id: u64) -> Option<(u64, ModalAction)> {
   let actions = MODAL_ACTIONS.lock().unwrap_or_else(PoisonError::into_inner);
   let current = active_modal().as_ref()?.id();
   if actions.0 != current {
      return None;
   }
   Some((current, actions.1.get(id)?.clone()))
}

// ---------------------------------------------------------------------------
// Vtables for Modal on_close (3 args), Modal Buttons (4 args), & update_entity
// ---------------------------------------------------------------------------

static MODAL_CLOSE_VTBL: RcFnVtbl = RcFnVtbl {
   drop_in_place: ptr::null(),
   size: size_of::<u64>(),
   align: align_of::<u64>(),
   call_once: modal_close_callback as *const c_void,
   call_mut: modal_close_callback as *const c_void,
   call: modal_close_callback as *const c_void,
   extra: ptr::null(),
};

static MODAL_BTN_VTBL: RcFnVtbl = RcFnVtbl {
   drop_in_place: ptr::null(),
   size: size_of::<u64>(),
   align: align_of::<u64>(),
   call_once: modal_button_callback as *const c_void,
   call_mut: modal_button_callback as *const c_void,
   call: modal_button_callback as *const c_void,
   extra: ptr::null(),
};

// `Box<dyn Fn(&MouseDownEvent, DispatchPhase, &Hitbox, &mut Window, &mut App)>`
// listeners. The scrim captures the id of the modal it can close.
static SCRIM_PRESS_VTBL: RcFnVtbl = RcFnVtbl {
   drop_in_place: noop_drop as *const c_void,
   size: size_of::<u64>(),
   align: align_of::<u64>(),
   call_once: scrim_press as *const c_void,
   call_mut: scrim_press as *const c_void,
   call: scrim_press as *const c_void,
   extra: ptr::null(),
};

static CARD_PRESS_VTBL: RcFnVtbl = RcFnVtbl {
   drop_in_place: noop_drop as *const c_void,
   size: 0,
   align: 1,
   call_once: card_press as *const c_void,
   call_mut: card_press as *const c_void,
   call: card_press as *const c_void,
   extra: ptr::null(),
};

const PHASE_BUBBLE: u8 = 0;
const PHASE_CAPTURE: u8 = 1;

const unsafe extern "C" fn noop_drop(_data: *mut u8) {}

/// GPUI dispatches a press front to back in the capture phase, then back to
/// front in the bubble phase, so the card (painted over the scrim) bubbles
/// first. A press the card saw is kept; any other press on the scrim closes.
///
/// Both press handlers are Rust ABI like the `Fn::call` slot they fill: on
/// Linux `extern "C"` would assume the caller widened `phase`, which Rust
/// callers do not.
unsafe fn scrim_press(
   data: *const u8,
   _event: *const c_void,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      if phase == PHASE_CAPTURE {
         PRESS_IN_CARD.store(false, Ordering::Relaxed);
         return;
      }
      let Some(sym) = DISMISS_SYM.get() else {
         return;
      };
      // SAFETY: GPUI passes the live `&Hitbox`, `&Window` and `&mut App`.
      if phase != PHASE_BUBBLE || app.is_null() || !unsafe { (sym.is_hovered)(hitbox, window) } {
         return;
      }
      // Like Discord's backdrop, swallow the press so the chat underneath never
      // sees it (`cx.stop_propagation()`).
      // SAFETY: `propagate_event` is a `bool` in `App`, located by `sigs`.
      unsafe { app.add(sym.propagate_event).write(0) };
      if !PRESS_IN_CARD.swap(false, Ordering::Relaxed) {
         // SAFETY: the scrim holds the id captured when it was drawn.
         close_modal(unsafe { data.cast::<u64>().read_unaligned() });
      }
   });
}

unsafe fn card_press(
   _data: *const u8,
   _event: *const c_void,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   _app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      if phase == PHASE_BUBBLE
         && let Some(sym) = DISMISS_SYM.get()
         // SAFETY: GPUI passes the live `&Hitbox` and `&Window`.
         && unsafe { (sym.is_hovered)(hitbox, window) }
      {
         PRESS_IN_CARD.store(true, Ordering::Relaxed);
      }
   });
}

/// Pushes a listener into `div`'s `Interactivity` mouse-down list,
/// which also makes GPUI give `div` a hitbox.
fn on_mouse_down(div: &mut RawDiv, vtbl: &'static RcFnVtbl, modal_id: Option<u64>) -> bool {
   let Some(sym) = DISMISS_SYM.get() else {
      return false;
   };
   // SAFETY: `RawDiv` holds its `Box<Interactivity>` at `interactivity`
   // (decoded by `sigs`); `push` is Discord's own `Vec<Box<dyn ..>>::push`.
   unsafe {
      let interactivity = div
         .as_mut_ptr()
         .add(sym.interactivity)
         .cast::<*mut u8>()
         .read_unaligned();
      if interactivity.is_null() {
         return false;
      }
      let data = if let Some(id) = modal_id {
         let Some(data) = gpui::box_listener_id(id) else {
            return false;
         };
         data
      } else {
         ptr::dangling_mut::<u8>()
      };
      (sym.push)(
         interactivity.add(sym.mouse_down_listeners).cast::<c_void>(),
         data,
         vtbl,
      );
   }
   true
}

#[repr(C)]
struct SetValueEnv {
   entity: *const RawEntity,
   text_ptr: *const u8,
   text_len: usize,
   tf: *const TextFieldSymbols,
}

static SET_VALUE_VTBL: RcFnVtbl = RcFnVtbl {
   drop_in_place: ptr::null(),
   size: size_of::<SetValueEnv>(),
   align: align_of::<SetValueEnv>(),
   call_once: set_value_trampoline as *const c_void,
   call_mut: set_value_trampoline as *const c_void,
   call: set_value_trampoline as *const c_void,
   extra: ptr::null(),
};

unsafe extern "C" fn set_value_trampoline(
   env: *mut SetValueEnv,
   field: *mut c_void,
   _any_vtbl: *const c_void,
   app: *mut c_void,
) {
   if env.is_null() || field.is_null() || app.is_null() {
      return;
   }
   let _ = std::panic::catch_unwind(|| {
      // SAFETY: called synchronously from `App::update_entity_dyn` on the GPUI
      // main thread with valid `env`, leased `field`, and `app`.
      unsafe {
         let env_ref = &*env;
         let tf = &*env_ref.tf;
         let mut ctx = MaybeUninit::<RawContext>::uninit();
         let ctx_ptr = ctx.as_mut_ptr();
         (*ctx_ptr).app = app;
         (tf.entity_downgrade)(&raw mut (*ctx_ptr).weak, env_ref.entity);
         let mut ctx = ctx.assume_init();
         // Discord passes a non-null dangling pointer (`1`) for empty slices.
         let ptr = if env_ref.text_len == 0 {
            ptr::dangling()
         } else {
            env_ref.text_ptr
         };
         (tf.set_value)(
            field,
            ptr,
            env_ref.text_len,
            ptr::null_mut(),
            (&raw mut ctx).cast::<c_void>(),
         );
         // `weak_drop` takes the `Weak` inside the `WeakEntity`, as Discord's
         // own `cx.new` drops its context.
         let weak_slot = (&raw mut ctx.weak)
            .cast::<u8>()
            .add(tf.layout.weak_ptr)
            .cast::<c_void>();
         (tf.weak_drop)(weak_slot);
      }
   });
}

/// `Modal::on_close` invokes `Fn::call(&self, window, cx)` — 3 arguments, no
/// click event argument.
unsafe extern "C" fn modal_close_callback(
   self_ptr: *const u64,
   _window: *mut c_void,
   _cx: *mut c_void,
) {
   if !self_ptr.is_null() {
      // SAFETY: the on_close closure holds the modal id supplied by
      // build_overlay.
      let _ = std::panic::catch_unwind(|| close_modal(unsafe { *self_ptr }));
   }
}

/// Mana `Button::on_click` invokes `Fn::call(&self, event, window, app)` — 4
/// arguments, giving us a live `*mut App` for reading native `FieldState`s.
unsafe extern "C" fn modal_button_callback(
   self_ptr: *const u64,
   _event: *const c_void,
   _window: *mut c_void,
   app: *mut c_void,
) {
   if self_ptr.is_null() {
      return;
   }
   let _ = std::panic::catch_unwind(|| {
      // SAFETY: `self_ptr` points to `RcInner.action_id`.
      let id = unsafe { *self_ptr };
      let Some((owner, action)) = lookup_modal_action(id) else {
         return;
      };
      match action {
         ModalAction::Close => close_modal(owner),
         ModalAction::PageButton(cb) => {
            if let Err(err) = std::thread::Builder::new()
               .name("nyaacord-modal-btn".to_owned())
               .spawn(move || cb())
            {
               log::warn!("desktop modal: button worker spawn failed: {err}");
            }
         },
         ModalAction::CopyCode => {
            if let Some(code) = editor_text(app, EditorField::Code) {
               match phoenix_ui_desktop::copy(&code) {
                  Ok(()) => phoenix_ui_desktop::toast("Copied plugin source"),
                  Err(err) => phoenix_ui_desktop::toast(&format!("Copy failed: {err}")),
               }
            }
         },
         ModalAction::SaveCode { modal_id, plugin } => {
            let Some(code) = editor_text(app, EditorField::Code) else {
               set_editor_status(
                  modal_id,
                  FieldStatus::Failed("Could not read text field".to_owned()),
               );
               return;
            };
            match phoenix_runtime::save_source(&plugin, code) {
               Ok(()) => {
                  gpui::invalidate_plugins_cache();
                  close_code_editor(modal_id);
                  phoenix_ui_desktop::toast(&format!("Saved & reloaded {plugin}"));
               },
               Err(err) => {
                  set_editor_status(modal_id, FieldStatus::Failed(format!("Save failed: {err}")));
               },
            }
         },
         ModalAction::SubmitInstallUrl => submit_install_url(app, owner),
      }
   });
}

fn submit_install_url(app: *mut c_void, owner: u64) {
   let (modal_id, setting) = match active_modal().as_ref() {
      Some(ActiveModal::InstallUrl(inst)) if inst.id == owner => {
         if matches!(inst.status, FieldStatus::Working(_)) {
            return;
         }
         (inst.id, inst.setting.clone())
      },
      _ => return,
   };
   if let Some(field) = setting {
      save_setting(app, modal_id, &field);
      return;
   }
   let Some(raw) = editor_text(app, EditorField::Url) else {
      set_install_url_status(
         modal_id,
         FieldStatus::Failed("Could not read URL field".to_owned()),
      );
      return;
   };
   let url = raw.trim().to_owned();
   if url.is_empty() {
      set_install_url_status(
         modal_id,
         FieldStatus::Failed("Enter an https:// URL ending in .js".to_owned()),
      );
      return;
   }
   set_install_url_status(
      modal_id,
      FieldStatus::Working("Downloading and installing plugin...".to_owned()),
   );
   if let Err(err) = std::thread::Builder::new()
      .name("nyaacord-install-url".to_owned())
      .spawn(move || match phoenix_runtime::install(&url) {
         Ok(name) => {
            gpui::invalidate_plugins_cache();
            close_install_url(modal_id);
            phoenix_ui_desktop::toast(&format!("Installed {name}"));
         },
         Err(err) => {
            set_install_url_status(modal_id, FieldStatus::Failed(err.to_string()));
         },
      })
   {
      set_install_url_status(
         modal_id,
         FieldStatus::Failed(format!("Could not start installer thread: {err}")),
      );
   }
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

fn prepare_code_lines(text: &str, monospace: bool, do_highlight: bool) -> Vec<PreparedCodeLine> {
   let is_json = do_highlight && highlight::looks_like_json(text);
   text
      .split('\n')
      .enumerate()
      .map(|(idx, line)| {
         let line = line.strip_suffix('\r').unwrap_or(line);
         if line.is_empty() {
            return PreparedCodeLine::Empty;
         }
         if do_highlight && idx < MAX_HIGHLIGHT_LINES {
            let spans = if is_json {
               coalesce(highlight::json(line).into_iter().map(|(kind, tok)| {
                  let color = match kind {
                     JsonKind::Key => COL_KEY,
                     JsonKind::String => COL_STRING,
                     JsonKind::Number => COL_NUMBER,
                     JsonKind::Bool => COL_BOOL,
                     JsonKind::Null => COL_NULL,
                     JsonKind::Punctuation => COL_PUNCT,
                     JsonKind::Plain => COL_PLAIN,
                  };
                  (color, tok)
               }))
            } else {
               coalesce(highlight::js(line).into_iter().map(|(kind, tok)| {
                  let color = match kind {
                     Kind::Keyword => COL_KEYWORD,
                     Kind::String => COL_STRING,
                     Kind::Number => COL_NUMBER,
                     Kind::Comment => COL_COMMENT,
                     Kind::Plain => COL_PLAIN,
                  };
                  (color, tok)
               }))
            };
            let precolored = spans
               .into_iter()
               .map(|(color, tok)| (argb_to_hsla(color), tok))
               .collect();
            PreparedCodeLine::Highlighted(precolored)
         } else if monospace {
            PreparedCodeLine::MonoPlain(line.to_owned())
         } else {
            PreparedCodeLine::Plain(line.to_owned())
         }
      })
      .collect()
}

fn prepare_page(spec: PageModalSpec) -> Arc<PreparedPageModal> {
   let sections = spec
      .sections
      .into_iter()
      .enumerate()
      .map(|(sec_idx, section)| match section {
         ModalSection::Buttons { title, buttons } => PreparedSection::Buttons {
            title,
            buttons: buttons
               .into_iter()
               .enumerate()
               .map(|(btn_idx, btn)| PreparedButton {
                  id: intern_str(&format!("sunbird-modal-btn-{sec_idx}-{btn_idx}")),
                  label: btn.label,
                  danger: btn.danger,
                  on_press: btn.on_press,
               })
               .collect(),
         },
         ModalSection::Text { title, text } => PreparedSection::Text {
            title,
            lines: text.lines().map(str::to_owned).collect(),
         },
         ModalSection::Code {
            title,
            text,
            monospace,
            highlight,
         } => PreparedSection::Code {
            box_id: intern_str(&format!("sunbird-code-{sec_idx}")),
            title,
            monospace,
            lines: prepare_code_lines(&text, monospace, highlight),
         },
      })
      .collect();
   Arc::new(PreparedPageModal {
      title: spec.title,
      sections,
   })
}

/// Opens a native GPUI modal for `phoenix.ui.openPage` and triggers a GPUI
/// redraw immediately.
pub fn open_page(spec: PageModalSpec) -> u64 {
   let id = NEXT_PAGE_ID.fetch_add(1, Ordering::Relaxed);
   let prepared = prepare_page(spec);
   set_active(Some(ActiveModal::Page { id, spec: prepared }));
   id
}

fn set_active(modal: Option<ActiveModal>) {
   let replaced = {
      let mut guard = active_modal();
      std::mem::replace(&mut *guard, modal)
   };
   if let Some(ActiveModal::Choice { choice, .. }) = replaced {
      choice.pick(-1);
   }
   force_redraw();
}

/// Opens a native choose or sheet dialog.
/// A `showSheet` body is a [`ModalSection::Code`]; a `choose` message is
/// [`ModalSection::Text`]. Without resolved GPUI modal symbols the dialog
/// cannot be drawn, so it answers -1 immediately and returns `false`.
pub fn show_choice(
   choice: &Arc<Choice>,
   title: String,
   body: Option<ModalSection>,
   options: Vec<ChoiceOption>,
) -> bool {
   if ORIG_OVERLAY_RENDER.get().is_none() {
      choice.pick(-1);
      return false;
   }

   let mut sections = Vec::with_capacity(2);
   if let Some(body) = body {
      sections.push(body);
   }
   if !options.is_empty() {
      let buttons = options
         .into_iter()
         .enumerate()
         .map(|(index, option)| {
            let picked = Arc::clone(choice);
            ModalButton {
               label: option.label,
               danger: option.danger,
               on_press: Arc::new(move || {
                  finish_choice(&picked, i32::try_from(index).unwrap_or(-1));
               }),
            }
         })
         .collect();
      sections.push(ModalSection::Buttons {
         title: None,
         buttons,
      });
   }
   set_active(Some(ActiveModal::Choice {
      id: NEXT_PAGE_ID.fetch_add(1, Ordering::Relaxed),
      spec: prepare_page(PageModalSpec { title, sections }),
      choice: Arc::clone(choice),
   }));
   true
}

/// Opens a choose dialog and waits up to `timeout` for the picked index, -1
/// when it is dismissed or left open.
pub fn ask(
   title: String,
   body: Option<ModalSection>,
   options: Vec<ChoiceOption>,
   timeout: Duration,
) -> i32 {
   let choice = Arc::new(Choice::new());
   let _ = show_choice(&choice, title, body, options);
   choice.answer(timeout)
}

/// Closes `choice`'s dialog if it is still the one on screen.
pub fn dismiss_choice(choice: &Arc<Choice>) {
   finish_choice(choice, -1);
}

/// Answers `choice` with `index` and closes its dialog, leaving any dialog
/// that already replaced it open.
fn finish_choice(choice: &Arc<Choice>, index: i32) {
   let mut guard = active_modal();
   let current = matches!(guard.as_ref(), Some(ActiveModal::Choice { choice: active, .. }) if Arc::ptr_eq(active, choice));
   if current || index == -1 {
      choice.pick(index);
   }
   if current {
      *guard = None;
      drop(guard);
      force_redraw();
   }
}

/// Closes an open page modal if its id still matches `id`.
pub fn close_page(id: u64) {
   let mut guard = active_modal();
   if matches!(&*guard, Some(ActiveModal::Page { id: cur, .. }) if *cur == id) {
      *guard = None;
      drop(guard);
      force_redraw();
   }
}

pub fn page_is_open(id: u64) -> bool {
   matches!(active_modal().as_ref(), Some(ActiveModal::Page { id: current, .. }) if *current == id)
}

/// Opens a native GPUI multiline code editor modal for `plugin`.
pub fn open_code_editor(plugin: String, initial_source: String) {
   let id = NEXT_PAGE_ID.fetch_add(1, Ordering::Relaxed);
   set_active(Some(ActiveModal::CodeEditor(CodeEditorModal {
      id,
      plugin,
      pending_init: Some(initial_source),
      status: FieldStatus::Idle,
   })));
}

/// Opens a native GPUI single-line URL installer modal.
pub fn open_install_url() {
   let id = NEXT_PAGE_ID.fetch_add(1, Ordering::Relaxed);
   set_active(Some(ActiveModal::InstallUrl(InstallUrlModal {
      id,
      setting: None,
      pending_init: Some(String::new()),
      status: FieldStatus::Idle,
   })));
}

/// Opens the editor for a plugin's text, number or secret setting.
pub fn open_setting_editor(field: SettingField) {
   let id = NEXT_PAGE_ID.fetch_add(1, Ordering::Relaxed);
   set_active(Some(ActiveModal::InstallUrl(InstallUrlModal {
      id,
      pending_init: Some(field.initial.clone()),
      setting: Some(field),
      status: FieldStatus::Idle,
   })));
}

/// Stores the field's text as `field`'s value and closes the modal, or says
/// why it can't.
fn save_setting(app: *mut c_void, modal_id: u64, field: &SettingField) {
   let Some(raw) = editor_text(app, EditorField::Setting(field.kind)) else {
      set_install_status(
         modal_id,
         FieldStatus::Failed("Could not read the text field".to_owned()),
      );
      return;
   };
   let value = match field.kind.value(raw) {
      Ok(value) => value,
      Err(message) => {
         set_install_status(modal_id, FieldStatus::Failed(message.to_owned()));
         return;
      },
   };
   if !phoenix_runtime::set_setting(&field.plugin, &field.key, value) {
      set_install_status(
         modal_id,
         FieldStatus::Failed("This setting has changed. Reopen it to edit.".to_owned()),
      );
      return;
   }
   gpui::invalidate_plugins_cache();
   close_install_modal(modal_id);
}

fn close_modal(id: u64) {
   let closed = active_modal().take_if(|modal| modal.id() == id);
   if let Some(closed) = closed {
      if let ActiveModal::Choice { choice, .. } = closed {
         choice.pick(-1);
      }
      force_redraw();
   }
}

fn close_install_modal(modal_id: u64) {
   let mut guard = active_modal();
   if matches!(guard.as_ref(), Some(ActiveModal::InstallUrl(inst)) if inst.id == modal_id) {
      *guard = None;
      drop(guard);
      force_redraw();
   }
}

fn close_install_url(modal_id: u64) {
   let mut guard = active_modal();
   if matches!(
      guard.as_ref(),
      Some(ActiveModal::InstallUrl(inst)) if inst.id == modal_id && inst.setting.is_none()
   ) {
      *guard = None;
      drop(guard);
      force_redraw();
   }
}

fn close_code_editor(modal_id: u64) {
   let mut guard = active_modal();
   if matches!(guard.as_ref(), Some(ActiveModal::CodeEditor(ed)) if ed.id == modal_id) {
      *guard = None;
      drop(guard);
      force_redraw();
   }
}

fn set_editor_status(modal_id: u64, status: FieldStatus) {
   let mut guard = active_modal();
   if let Some(ActiveModal::CodeEditor(ed)) = guard.as_mut()
      && ed.id == modal_id
   {
      ed.status = status;
      drop(guard);
      force_redraw();
   }
}

fn set_install_status(modal_id: u64, status: FieldStatus) {
   let mut guard = active_modal();
   if let Some(ActiveModal::InstallUrl(inst)) = guard.as_mut()
      && inst.id == modal_id
   {
      inst.status = status;
      drop(guard);
      force_redraw();
   }
}

fn set_install_url_status(modal_id: u64, status: FieldStatus) {
   let mut guard = active_modal();
   if let Some(ActiveModal::InstallUrl(inst)) = guard.as_mut()
      && inst.id == modal_id
      && inst.setting.is_none()
   {
      inst.status = status;
      drop(guard);
      force_redraw();
   }
}

/// Forces every visible GPUI window in this process to re-render, from any
/// thread.
pub fn force_redraw() {
   Os::force_redraw(WINDOW_VAL_OFFSET.load(Ordering::Acquire));
}

// ---------------------------------------------------------------------------
// Installation (`crate::prepare`)
// ---------------------------------------------------------------------------

/// Locates Discord's native `Modal`, `Div::id`, `TextInput`/`TextArea`, and
/// window root render, then hooks `WindowRoot::render`.
#[expect(clippy::too_many_lines, reason = "one symbol table per located group")]
pub fn install(image: &Image<'static>) {
   let (Some(div_into_any), Some(gpui_layout)) = (gpui::div_into_any_addr(), gpui::layout()) else {
      log::warn!("desktop modal: GPUI builders unavailable, skipping");
      return;
   };
   if !gpui::supports_push_any() {
      log::warn!("desktop modal: Div::child(AnyElement) unavailable, skipping");
      return;
   }
   let found = match desktop::modal(image, div_into_any, &gpui_layout.div) {
      Ok(m) => m,
      Err(err) => {
         log::warn!("desktop modal: {err}, native modals disabled");
         return;
      },
   };
   WINDOW_VAL_OFFSET.store(found.window_validation_offset, Ordering::Release);
   // SAFETY: resolved and shape-checked against `Discord.exe` by `sigs`.
   let _ = DISMISS_SYM.set(unsafe {
      DismissSymbols {
         push: std::mem::transmute::<usize, ListenerPushFn>(found.dismiss.listener_push),
         is_hovered: std::mem::transmute::<usize, IsHoveredFn>(found.dismiss.hitbox_is_hovered),
         interactivity: gpui_layout.div.interactivity,
         mouse_down_listeners: found.dismiss.mouse_down_listeners,
         propagate_event: found.dismiss.propagate_event,
      }
   });

   // SAFETY: resolved and layout-verified against `Discord.exe`.
   let modal_sym = unsafe {
      ModalSymbols {
         vec_push_any: std::mem::transmute::<usize, VecPushAnyFn>(found.vec_push_any),
         modal_new: std::mem::transmute::<usize, ModalNewFn>(found.modal_new),
         modal_into_any: std::mem::transmute::<usize, ModalIntoAnyFn>(found.modal_into_any),
         modal_child_div: std::mem::transmute::<usize, ModalChildDivFn>(found.modal_child_div),
         modal_footer_button: std::mem::transmute::<usize, ModalFooterBtnFn>(
            found.modal_footer_button,
         ),
         div_id: std::mem::transmute::<usize, DivIdFn>(found.div_id),
         layout: found.layout,
      }
   };
   let _ = MODAL_SYM.set(modal_sym);

   match desktop::text_fields(image) {
      Ok(tf) => {
         // SAFETY: resolved and cross-checked against `Discord.exe`.
         let sym = unsafe {
            TextFieldSymbols {
               cx_new_single: std::mem::transmute::<usize, CxNewFieldFn>(tf.cx_new_single),
               cx_new_multiline: std::mem::transmute::<usize, CxNewFieldFn>(tf.cx_new_multiline),
               entity_map_get: std::mem::transmute::<usize, EntityMapGetFn>(tf.entity_map_get),
               entity_downgrade: std::mem::transmute::<usize, EntityDowngradeFn>(
                  tf.entity_downgrade,
               ),
               weak_drop: std::mem::transmute::<usize, WeakDropFn>(tf.weak_drop),
               text_get: std::mem::transmute::<usize, TextGetFn>(tf.text_get),
               set_value: std::mem::transmute::<usize, SetValueFn>(tf.set_value),
               update_entity_dyn: std::mem::transmute::<usize, UpdateEntityDynFn>(
                  tf.update_entity_dyn,
               ),
               arc_drop_slow: std::mem::transmute::<usize, ArcDropSlowFn>(tf.arc_drop_slow),
               text_input_new: std::mem::transmute::<usize, TextInputNewFn>(tf.text_input_new),
               text_input_into_any: std::mem::transmute::<usize, TextInputIntoAnyFn>(
                  tf.text_input_into_any,
               ),
               text_area_new: std::mem::transmute::<usize, TextAreaNewFn>(tf.text_area_new),
               text_area_into_any: std::mem::transmute::<usize, TextAreaIntoAnyFn>(
                  tf.text_area_into_any,
               ),
               layout: tf.layout,
            }
         };
         let _ = FIELD_SYM.set(sym);
         log::info!(
            "desktop modal: resolved native TextInput/TextArea (single={:#x}, multi={:#x}) {:x?}",
            tf.cx_new_single,
            tf.cx_new_multiline,
            tf.layout,
         );
      },
      Err(err) => {
         log::warn!("desktop modal: native TextInput/TextArea unavailable: {err}");
      },
   }

   let pro = desktop::Prologues::of(phoenix_hook::x86::Abi::of(image)).frame;
   // SAFETY: runs from `prepare` before Discord threads execute;
   // `overlay_render_detour` matches `Workspace::render_overlays`'s 5-arg sret
   // ABI returning `Vec<AnyElement>`.
   let trampoline = match unsafe {
      image.hook_entry(
         found.overlay_render,
         pro.pattern,
         pro.len,
         overlay_render_detour as *const () as usize,
      )
   } {
      Ok(trampoline) => trampoline,
      Err(err) => {
         log::warn!("desktop modal: overlay render hook failed: {err}");
         return;
      },
   };
   // SAFETY: `trampoline` replays the 19-byte prologue and jumps to `+19`.
   let orig = unsafe { std::mem::transmute::<usize, OverlayRenderFn>(trampoline) };
   let _ = ORIG_OVERLAY_RENDER.set(orig);
   install_settings_layer(image, pro);
   log::info!(
      "desktop modal: hooked Workspace::render_overlays @ {:#x} (push={:#x}, val +{:#x}) {:x?}",
      found.overlay_render,
      found.vec_push_any,
      found.window_validation_offset,
      found.layout,
   );
}

/// Hooks the Settings layer's render, so modals opened over Settings draw
/// above it.
fn install_settings_layer(image: &Image<'static>, pro: desktop::Prologue) {
   let func = match desktop::settings_layer(image) {
      Ok(func) => func,
      Err(err) => {
         log::warn!("desktop modal: {err}, modals stay under Settings");
         return;
      },
   };
   // SAFETY: from `prepare`, before Discord's threads run; the detour has the
   // Settings layer render's sret signature.
   match unsafe {
      image.hook_entry(
         func,
         pro.pattern,
         pro.len,
         settings_layer_detour as *const () as usize,
      )
   } {
      Ok(trampoline) => {
         // SAFETY: `trampoline` replays the prologue of `func`.
         let _ = ORIG_SETTINGS_LAYER
            .set(unsafe { std::mem::transmute::<usize, SettingsLayerFn>(trampoline) });
         log::info!("desktop modal: hooked Settings layer @ {func:#x}");
      },
      Err(err) => log::warn!("desktop modal: Settings layer hook failed: {err}"),
   }
}

// ---------------------------------------------------------------------------
// Native FieldState Helpers (GPUI Main Thread Only)
// ---------------------------------------------------------------------------

/// Lazily initializes a single-line or multi-line `Entity<FieldState>` on the
/// GPUI main thread and writes its static placeholder.
unsafe fn ensure_field_entity(
   app: *mut c_void,
   window: *mut c_void,
   kind: EditorField,
) -> Option<RawEntity> {
   let tf = FIELD_SYM.get()?;
   if app.is_null() || window.is_null() {
      return None;
   }
   let mut guard = FIELD_ENTITIES
      .lock()
      .unwrap_or_else(PoisonError::into_inner);
   if let Some(&ent) = guard.get(&kind) {
      return Some(ent);
   }
   // SAFETY: invoked on the GPUI main thread inside `WindowRoot::render` with
   // valid `app` and `window` pointers.
   let ent = unsafe {
      let mut out = MaybeUninit::<RawEntity>::uninit();
      if kind.multiline() {
         (tf.cx_new_multiline)(out.as_mut_ptr(), app, window);
      } else {
         (tf.cx_new_single)(out.as_mut_ptr(), app, window);
      }
      let ent = out.assume_init();
      let field = (tf.entity_map_get)(
         app.cast::<u8>()
            .add(tf.layout.app_entities)
            .cast::<c_void>(),
         ent.id_lo,
         ent.id_hi,
      );
      if !field.is_null() {
         for slot in tf.layout.placeholders {
            field
               .cast::<u8>()
               .add(slot)
               .cast::<SharedString>()
               .write_unaligned(SharedString::from_static(kind.placeholder()));
         }
      }
      ent
   };
   guard.insert(kind, ent);
   drop(guard);
   Some(ent)
}

unsafe fn set_field_text(app: *mut c_void, entity: &RawEntity, text: &str) {
   let Some(tf) = FIELD_SYM.get() else {
      return;
   };
   if app.is_null() {
      return;
   }
   let mut env = SetValueEnv {
      entity: ptr::from_ref(entity),
      text_ptr: text.as_ptr(),
      text_len: text.len(),
      tf: ptr::from_ref(tf),
   };
   // SAFETY: `update_entity_dyn` leases `FieldState`, calls `set_value_trampoline`
   // synchronously on this stack frame, ends the lease, and flushes effects.
   unsafe {
      (tf.update_entity_dyn)(
         app,
         ptr::from_ref(entity),
         b"FieldState".as_ptr(),
         10,
         (&raw mut env).cast::<c_void>(),
         &raw const SET_VALUE_VTBL,
      );
   }
}

unsafe fn read_field_text(app: *mut c_void, entity: &RawEntity) -> Option<String> {
   let tf = FIELD_SYM.get()?;
   if app.is_null() {
      return None;
   }
   // SAFETY: invoked synchronously from a GPUI button callback with live `app`.
   unsafe {
      let field = (tf.entity_map_get)(
         app.cast::<u8>()
            .add(tf.layout.app_entities)
            .cast::<c_void>(),
         entity.id_lo,
         entity.id_hi,
      );
      if field.is_null() {
         return None;
      }
      let mut ss = MaybeUninit::<SharedString>::uninit();
      (tf.text_get)(ss.as_mut_ptr(), field, app);
      let mut ss = ss.assume_init();
      let result = decode_shared_string(&ss);
      if ss.tag >= 0x19 && !ss.ptr.is_null() {
         #[expect(clippy::cast_ptr_alignment, reason = "an `Arc` header is word aligned")]
         let strong = &*ss.ptr.cast::<AtomicUsize>();
         if strong.fetch_sub(1, Ordering::Release) == 1 {
            std::sync::atomic::fence(Ordering::Acquire);
            (tf.arc_drop_slow)(&raw mut ss.ptr);
         }
      }
      Some(result)
   }
}

unsafe fn decode_shared_string(ss: &SharedString) -> String {
   let tag = ss.tag;
   if tag <= 0x17 {
      // SAFETY: inline bytes live at offsets `1..=tag` inside `SharedString`.
      let bytes =
         unsafe { slice::from_raw_parts(ptr::from_ref(ss).cast::<u8>().add(1), usize::from(tag)) };
      return String::from_utf8_lossy(bytes).into_owned();
   }
   if tag == 0x18 {
      if ss.ptr.is_null() || ss.len == 0 {
         return String::new();
      }
      // SAFETY: static slice `ptr..ptr + len`.
      let bytes = unsafe { slice::from_raw_parts(ss.ptr, ss.len) };
      return String::from_utf8_lossy(bytes).into_owned();
   }
   if tag == 0x19 {
      if ss.ptr.is_null() || ss.len == 0 {
         return String::new();
      }
      // SAFETY: `ArcInner` has `strong: usize` (+0), `weak: usize` (+8), UTF-8
      // payload at `+0x10` for `ss.len` bytes.
      let bytes = unsafe { slice::from_raw_parts(ss.ptr.add(0x10), ss.len) };
      return String::from_utf8_lossy(bytes).into_owned();
   }
   String::new()
}

fn editor_text(app: *mut c_void, kind: EditorField) -> Option<String> {
   let ent = *FIELD_ENTITIES
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .get(&kind)?;
   // SAFETY: called from a GPUI button callback with the live app.
   unsafe { read_field_text(app, &ent) }
}

fn editor_widget(
   app: *mut c_void,
   window: *mut c_void,
   kind: EditorField,
   initial: Option<&str>,
) -> Option<RawAnyElement> {
   let tf = FIELD_SYM.get()?;
   // SAFETY: the modal renderer supplies the live app and window. Each host widget
   // receives its matching FieldState and is moved into an AnyElement.
   unsafe {
      let ent = ensure_field_entity(app, window, kind)?;
      if let Some(initial) = initial {
         set_field_text(app, &ent, initial);
      }
      let mut any = MaybeUninit::<RawAnyElement>::uninit();
      if kind.multiline() {
         let mut area = RawTextArea::zeroed();
         (tf.text_area_new)(&raw mut area, &raw const ent);
         if kind == EditorField::Code
            && let Some(rows) = tf.layout.text_area_rows
         {
            area.put(rows, [1u8, EDITOR_ROWS]);
            area.put(rows + 2, [1u8, EDITOR_ROWS]);
         }
         (tf.text_area_into_any)(any.as_mut_ptr(), &raw mut area);
      } else {
         let mut input = RawTextInput::zeroed();
         (tf.text_input_new)(&raw mut input, &raw const ent);
         (tf.text_input_into_any)(any.as_mut_ptr(), &raw mut input);
      }
      Some(any.assume_init())
   }
}

// ---------------------------------------------------------------------------
// Workspace::render_overlays Detour & Native Modal Builder
// ---------------------------------------------------------------------------

unsafe extern "C" fn overlay_render_detour(
   sret: *mut RawVecAny,
   workspace: *mut c_void,
   arg3: *mut c_void,
   window: *mut c_void,
   cx: *mut c_void,
) -> *mut RawVecAny {
   let Some(orig) = ORIG_OVERLAY_RENDER.get().copied() else {
      return sret;
   };
   // SAFETY: always render Discord's own overlay stack first.
   let out = unsafe { orig(sret, workspace, arg3, window, cx) };
   if !MODAL_OPEN.load(Ordering::Acquire) {
      IN_SETTINGS.store(false, Ordering::Release);
      return out;
   }
   // ponytail: closing Settings under an open modal hides the modal until
   // Settings opens again or the modal is replaced; nothing tells this render
   // apart from one where Settings only replays its last frame.
   if IN_SETTINGS.load(Ordering::Acquire) || sret.is_null() || cx.is_null() {
      return out;
   }
   // Settings rendering after this in the same frame would build the modal a
   // second time, so leave it to Settings while it was just on screen, and look
   // again once that has passed in case it closed.
   // ponytail: Settings left idle past this before a modal opens from a timer
   // still gets one frame with the modal built in both places.
   let at = SETTINGS_AT.load(Ordering::Acquire);
   if at != 0 && epoch_ms().saturating_sub(at) < SETTINGS_RECENT_MS {
      if !RECHECK.swap(true, Ordering::AcqRel)
         && std::thread::Builder::new()
            .name("nyaacord-modal-recheck".to_owned())
            .spawn(|| {
               std::thread::sleep(std::time::Duration::from_millis(SETTINGS_RECENT_MS + 100));
               RECHECK.store(false, Ordering::Release);
               force_redraw();
            })
            .is_err()
      {
         RECHECK.store(false, Ordering::Release);
      }
      return out;
   }

   let _ = std::panic::catch_unwind(|| {
      // SAFETY: `[cx]` is `*mut App` inside `Context<Workspace>`.
      let app = unsafe { *(cx.cast::<*mut c_void>()) };
      let Some(msym) = MODAL_SYM.get() else {
         return;
      };
      let Some(scrim) = build_overlay(window, app) else {
         return;
      };
      let mut scrim_any = MaybeUninit::<RawAnyElement>::uninit();
      gpui::write_any(scrim, scrim_any.as_mut_ptr());
      // SAFETY: `scrim_any` was initialized by `div_into_any` and
      // `vec_push_any` is Discord's own `Vec::<AnyElement>::push`.
      unsafe {
         let mut scrim_any = scrim_any.assume_init();
         (msym.vec_push_any)(sret, &raw mut scrim_any);
      }
   });
   out
}

unsafe extern "C" fn settings_layer_detour(
   sret: *mut RawAnyElement,
   layer: *mut c_void,
   window: *mut c_void,
   cx: *mut c_void,
) -> *mut RawAnyElement {
   let Some(orig) = ORIG_SETTINGS_LAYER.get().copied() else {
      return sret;
   };
   // SAFETY: Discord's own render first, with its own arguments.
   let out = unsafe { orig(sret, layer, window, cx) };
   SETTINGS_AT.store(epoch_ms().max(1), Ordering::Release);
   if !MODAL_OPEN.load(Ordering::Acquire) {
      IN_SETTINGS.store(false, Ordering::Release);
      return out;
   }
   if sret.is_null() || cx.is_null() {
      return out;
   }
   IN_SETTINGS.store(true, Ordering::Release);
   let _ = std::panic::catch_unwind(|| {
      // SAFETY: `[cx]` is `*mut App` inside the layer's `Context`.
      let app = unsafe { *(cx.cast::<*mut c_void>()) };
      let Some(scrim) = build_overlay(window, app) else {
         return;
      };
      let Some(mut over) = gpui::raw_div() else {
         return;
      };
      gpui::style_div(&mut over, |s| {
         s.set(s.at.position, POSITION_ABSOLUTE);
         s.lengths(&s.at.inset, gpui_px(0.0));
         s.lengths(&s.at.size, W_FULL);
      });
      // SAFETY: takes the rendered Settings `AnyElement` out of `sret`; a
      // replacement is written back below either way.
      let mut settings = unsafe { ptr::read(sret) };
      if !gpui::push_any(&mut over, &mut settings) {
         // SAFETY: puts the untouched Settings element back.
         unsafe { ptr::write(sret, settings) };
         return;
      }
      gpui::write_any(gpui::push_div(over, scrim), sret);
   });
   out
}

const WHITE_SPACE_NOWRAP: u8 = 1;
const FLEX_NOWRAP: u8 = 0;
const FLEX_WRAP: u8 = 1;
const OVERFLOW_SCROLL: u8 = 3;
const POSITION_ABSOLUTE: u8 = 1;
const DISPLAY_FLEX: u8 = 1;
const ALIGN_CENTER: u8 = 4;

/// Lines the plugin code editor shows; it scrolls past them.
const EDITOR_ROWS: u8 = 30;

fn set_mono_font(s: &Style, font_px: f32, line_px: f32) {
   s.length(s.at.font_size, gpui_px(font_px));
   s.length(s.at.line_height, gpui_px(line_px));
   s.shared_string(s.at.font_family, SharedString::from_static(MONO_FONT));
   s.set(s.at.white_space, WHITE_SPACE_NOWRAP);
}

fn div_with_static_id(msym: &ModalSymbols, mut div: RawDiv, id_s: &'static str) -> RawDiv {
   let mut out = RawDiv::uninit();
   // SAFETY: `Div::id` moves `div` into `out` and enables native mouse-wheel
   // scrolling via `Interactivity.element_id`.
   unsafe { (msym.div_id)(&raw mut out, &raw mut div, id_s.as_ptr(), id_s.len()) };
   out
}

fn make_modal_button(
   actions: &mut ModalActions,
   id: &str,
   label: &str,
   variant: BtnVariant,
   size: BtnSize,
   action: ModalAction,
) -> Option<RawButton> {
   let action_id = actions.push(action);
   gpui::build_raw_button(
      id,
      label,
      variant,
      size,
      &raw const MODAL_BTN_VTBL,
      action_id,
   )
}

fn push_modal_button(
   actions: &mut ModalActions,
   parent: RawDiv,
   id: &str,
   label: &str,
   variant: BtnVariant,
   size: BtnSize,
   action: ModalAction,
) -> RawDiv {
   let Some(btn) = make_modal_button(actions, id, label, variant, size, action) else {
      return parent;
   };
   gpui::push_raw_button(parent, btn)
}

fn mono_span_hsla(text: &str, hsla: [f32; 4]) -> Option<RawDiv> {
   let mut d = gpui::raw_div()?;
   gpui::style_div(&mut d, |s| {
      set_mono_font(s, 12.5, 18.0);
      s.hsla(s.at.text_color, hsla);
      // Prevent token spans from shrinking inside flex-row lines.
      s.float(s.at.flex_shrink, 0.0);
   });
   let mut any = gpui::str_to_any(text)?;
   if !gpui::push_any(&mut d, &mut any) {
      return None;
   }
   Some(d)
}

fn plain_text_div_hsla(text: &str, hsla: [f32; 4], font_px: f32) -> Option<RawDiv> {
   let mut d = gpui::raw_div()?;
   gpui::style_div(&mut d, |s| {
      s.length(s.at.font_size, gpui_px(font_px));
      s.length(s.at.line_height, gpui_px(font_px + 5.0));
      s.hsla(s.at.text_color, hsla);
   });
   let mut any = gpui::str_to_any(text)?;
   if !gpui::push_any(&mut d, &mut any) {
      return None;
   }
   Some(d)
}

fn plain_text_div(text: &str, argb: u32, font_px: f32) -> Option<RawDiv> {
   plain_text_div_hsla(text, argb_to_hsla(argb), font_px)
}

/// Joins same-colored neighbors and folds whitespace into a neighbor. Every
/// span is a full GPUI `Div` rebuilt each frame, so a JSON line drops from
/// about six to three or four.
fn coalesce<'a>(tokens: impl Iterator<Item = (u32, &'a str)>) -> Vec<(u32, String)> {
   let mut spans: Vec<(u32, String)> = Vec::new();
   for (color, tok) in tokens {
      let blank = tok.trim().is_empty();
      match spans.last_mut() {
         Some((last, text)) if blank || *last == color || text.trim().is_empty() => {
            if !blank {
               *last = color;
            }
            text.push_str(tok);
         },
         _ => spans.push((color, tok.to_owned())),
      }
   }
   spans
}

fn build_code_box(
   msym: &ModalSymbols,
   box_id: &'static str,
   monospace: bool,
   lines: &[PreparedCodeLine],
) -> Option<RawDiv> {
   let plain_hsla = argb_to_hsla(COL_PLAIN);
   let mut box_div = gpui::v_stack(1.0)?;
   box_div = div_with_static_id(msym, box_div, box_id);
   gpui::style_div(&mut box_div, |s| {
      // Dark Discord code-block background + border + horizontal scroll.
      s.solid_background([0.62, 0.10, 0.08, 1.0]);
      s.lengths(&s.at.border_widths, gpui_px(1.0));
      s.lengths(&s.at.corner_radii, gpui_px(8.0));
      s.lengths(&s.at.padding, gpui_px(12.0));
      s.length(s.at.size[0], W_FULL);
      s.hsla(s.at.border_color, [0.62, 0.08, 0.45, 0.25]);
      s.set(s.at.overflow_x, OVERFLOW_SCROLL);
      if monospace {
         set_mono_font(s, 12.5, 18.0);
      }
   });

   for line in lines {
      match line {
         PreparedCodeLine::Empty => {
            if let Some(sp) = mono_span_hsla(" ", plain_hsla) {
               box_div = gpui::push_div(box_div, sp);
            }
         },
         PreparedCodeLine::Highlighted(spans) => {
            let Some(mut row) = gpui::h_row(0.0, false) else {
               continue;
            };
            gpui::style_div(&mut row, |s| {
               s.set(s.at.white_space, WHITE_SPACE_NOWRAP);
               s.set(s.at.flex_wrap, FLEX_NOWRAP);
            });
            for (hsla, text) in spans {
               if let Some(span) = mono_span_hsla(text, *hsla) {
                  row = gpui::push_div(row, span);
               }
            }
            box_div = gpui::push_div(box_div, row);
         },
         PreparedCodeLine::MonoPlain(text) => {
            if let Some(span) = mono_span_hsla(text, plain_hsla) {
               box_div = gpui::push_div(box_div, span);
            }
         },
         PreparedCodeLine::Plain(text) => {
            if let Some(div) = plain_text_div_hsla(text, plain_hsla, 13.0) {
               box_div = gpui::push_div(box_div, div);
            }
         },
      }
   }
   Some(box_div)
}

fn build_page_body(
   msym: &ModalSymbols,
   actions: &mut ModalActions,
   spec: &PreparedPageModal,
) -> Option<RawDiv> {
   let plain_hsla = argb_to_hsla(COL_PLAIN);
   let muted_hsla = argb_to_hsla(COL_MUTED);
   let mut body = gpui::v_stack(14.0)?;
   gpui::style_div(&mut body, |s| s.length(s.at.size[0], W_FULL));
   for section in &spec.sections {
      match section {
         PreparedSection::Buttons { title, buttons } => {
            let mut block = gpui::v_stack(8.0)?;
            if let Some(t) = title
               && !t.is_empty()
               && let Some(hdr) = plain_text_div_hsla(t, muted_hsla, 12.0)
            {
               block = gpui::push_div(block, hdr);
            }
            let mut row = gpui::h_row(8.0, false)?;
            gpui::style_div(&mut row, |s| s.set(s.at.flex_wrap, FLEX_WRAP));
            for b in buttons {
               row = push_modal_button(
                  actions,
                  row,
                  b.id,
                  &b.label,
                  if b.danger {
                     BtnVariant::Critical
                  } else {
                     BtnVariant::Secondary
                  },
                  BtnSize::Small,
                  ModalAction::PageButton(Arc::clone(&b.on_press)),
               );
            }
            block = gpui::push_div(block, row);
            body = gpui::push_div(body, block);
         },
         PreparedSection::Text { title, lines } => {
            let mut block = gpui::v_stack(6.0)?;
            if let Some(t) = title
               && !t.is_empty()
               && let Some(hdr) = plain_text_div_hsla(t, muted_hsla, 12.0)
            {
               block = gpui::push_div(block, hdr);
            }
            for line in lines {
               if let Some(d) = plain_text_div_hsla(line, plain_hsla, 13.5) {
                  block = gpui::push_div(block, d);
               }
            }
            body = gpui::push_div(body, block);
         },
         PreparedSection::Code {
            box_id,
            title,
            monospace,
            lines,
         } => {
            let mut block = gpui::v_stack(6.0)?;
            if let Some(t) = title
               && !t.is_empty()
               && let Some(hdr) = plain_text_div_hsla(t, muted_hsla, 12.0)
            {
               block = gpui::push_div(block, hdr);
            }
            if let Some(code_box) = build_code_box(msym, box_id, *monospace, lines) {
               block = gpui::push_div(block, code_box);
            }
            body = gpui::push_div(body, block);
         },
      }
   }
   Some(body)
}

#[expect(
   clippy::too_many_lines,
   reason = "assembles the single active native Mana Modal and scrim overlay"
)]
fn build_overlay(window: *mut c_void, app: *mut c_void) -> Option<RawDiv> {
   let msym = MODAL_SYM.get()?;

   // Snapshot active modal & take any one-shot `pending_init` text to push into
   // the native GPUI `FieldState`.
   let (modal_id, modal_snapshot) = {
      let mut guard = active_modal();
      let active = guard.as_mut()?;
      let id = active.id();
      let snapshot = match active {
         ActiveModal::Page { spec, .. } | ActiveModal::Choice { spec, .. } => {
            Snapshot::Page(Arc::clone(spec))
         },
         ActiveModal::CodeEditor(ed) => Snapshot::CodeEditor(CodeEditorModal {
            id: ed.id,
            plugin: ed.plugin.clone(),
            pending_init: ed.pending_init.take(),
            status: ed.status.clone(),
         }),
         ActiveModal::InstallUrl(inst) => Snapshot::InstallUrl(InstallUrlModal {
            id: inst.id,
            setting: inst.setting.clone(),
            pending_init: inst.pending_init.take(),
            status: inst.status.clone(),
         }),
      };
      drop(guard);
      (id, snapshot)
   };

   let mut actions = ModalActions::with_capacity(8);

   let (title, subtitle, size_code, body_opt, footer_buttons): (
      String,
      Option<String>,
      u8,
      Option<RawDiv>,
      Vec<RawButton>,
   ) = match modal_snapshot {
      Snapshot::Page(spec) => {
         let body = build_page_body(msym, &mut actions, &spec);
         let mut footer = Vec::new();
         if let Some(close_btn) = make_modal_button(
            &mut actions,
            "sunbird-modal-close",
            "Close",
            BtnVariant::Secondary,
            BtnSize::Medium,
            ModalAction::Close,
         ) {
            footer.push(close_btn);
         }
         (spec.title.clone(), None, 3, body, footer)
      },
      Snapshot::CodeEditor(ed) => {
         let mut body = gpui::v_stack(10.0);
         if let Some(ref mut b) = body {
            gpui::style_div(b, |s| s.length(s.at.size[0], W_FULL));
            if let Some((msg, color)) = ed.status.line()
               && let Some(st) = plain_text_div(msg, color, 13.0)
            {
               *b = gpui::push_div(std::mem::replace(b, RawDiv::zeroed()), st);
            }
            if let Some(mut ta_any) =
               editor_widget(app, window, EditorField::Code, ed.pending_init.as_deref())
            {
               if let Some(mut wrap) = gpui::v_stack(4.0) {
                  gpui::style_div(&mut wrap, |s| {
                     s.length(s.at.size[0], W_FULL);
                     s.shared_string(s.at.font_family, SharedString::from_static(MONO_FONT));
                     s.length(s.at.font_size, gpui_px(12.5));
                  });
                  if gpui::push_any(&mut wrap, &mut ta_any) {
                     *b = gpui::push_div(std::mem::replace(b, RawDiv::zeroed()), wrap);
                  }
               }
            } else if let Some(msg) = plain_text_div(
               "Native TextArea could not be resolved on this Discord build.",
               COL_ERROR,
               13.5,
            ) {
               *b = gpui::push_div(std::mem::replace(b, RawDiv::zeroed()), msg);
            }
         }
         let mut footer = Vec::new();
         if let Some(btn) = make_modal_button(
            &mut actions,
            "sunbird-edit-cancel",
            "Cancel",
            BtnVariant::Secondary,
            BtnSize::Medium,
            ModalAction::Close,
         ) {
            footer.push(btn);
         }
         if let Some(btn) = make_modal_button(
            &mut actions,
            "sunbird-edit-copy",
            "Copy Source",
            BtnVariant::Secondary,
            BtnSize::Medium,
            ModalAction::CopyCode,
         ) {
            footer.push(btn);
         }
         if let Some(btn) = make_modal_button(
            &mut actions,
            "sunbird-edit-save",
            "Save & Reload",
            BtnVariant::Primary,
            BtnSize::Medium,
            ModalAction::SaveCode {
               modal_id: ed.id,
               plugin: ed.plugin.clone(),
            },
         ) {
            footer.push(btn);
         }
         (
            format!("Edit Plugin · {}", ed.plugin),
            None,
            3,
            body,
            footer,
         )
      },
      Snapshot::InstallUrl(inst) => {
         let mut body = gpui::v_stack(10.0);
         if let Some(ref mut b) = body {
            gpui::style_div(b, |s| s.length(s.at.size[0], W_FULL));
            let kind = inst
               .setting
               .as_ref()
               .map_or(EditorField::Url, |field| EditorField::Setting(field.kind));
            if let Some(mut ti_any) = editor_widget(app, window, kind, inst.pending_init.as_deref())
            {
               if let Some(mut wrap) = gpui::v_stack(4.0) {
                  gpui::style_div(&mut wrap, |s| s.length(s.at.size[0], W_FULL));
                  if gpui::push_any(&mut wrap, &mut ti_any) {
                     *b = gpui::push_div(std::mem::replace(b, RawDiv::zeroed()), wrap);
                  }
               }
            } else if let Some(msg) = plain_text_div(
               "Native text field could not be resolved on this Discord build.",
               COL_ERROR,
               13.5,
            ) {
               *b = gpui::push_div(std::mem::replace(b, RawDiv::zeroed()), msg);
            }
            if let Some((msg, color)) = inst.status.line()
               && let Some(st) = plain_text_div(msg, color, 13.0)
            {
               *b = gpui::push_div(std::mem::replace(b, RawDiv::zeroed()), st);
            }
         }
         let mut footer = Vec::new();
         if let Some(btn) = make_modal_button(
            &mut actions,
            "sunbird-url-cancel",
            "Cancel",
            BtnVariant::Secondary,
            BtnSize::Medium,
            ModalAction::Close,
         ) {
            footer.push(btn);
         }
         if !matches!(inst.status, FieldStatus::Working(_))
            && let Some(btn) = make_modal_button(
               &mut actions,
               "sunbird-url-install",
               if inst.setting.is_some() {
                  "Save"
               } else {
                  "Install Plugin"
               },
               BtnVariant::Primary,
               BtnSize::Medium,
               ModalAction::SubmitInstallUrl,
            )
         {
            footer.push(btn);
         }
         let (title, subtitle) = inst.setting.as_ref().map_or_else(
            || {
               (
                  "Install Plugin from URL".to_owned(),
                  Some(
                     "Paste an https:// URL pointing to a NyaaCord .js plugin bundle.".to_owned(),
                  ),
               )
            },
            |field| (field.title.clone(), Some(field.plugin.clone())),
         );
         (title, subtitle, 2, body, footer)
      },
   };

   let mut body_div = body_opt?;
   let close_rc = gpui::alloc_rc_u64(modal_id)?;

   // Build `mana_html::hosted::modal::Modal`.
   let at = &msym.layout;
   let title_ss = SharedString::from_str(&title);
   let mut m = RawModal::zeroed();
   // SAFETY: `Modal::new` builds into a buffer that fits a `Modal`.
   unsafe { (msym.modal_new)(&raw mut m, &raw const title_ss) };
   m.put(at.scale, size_code);
   if let Some(sub) = subtitle {
      m.put(at.subtitle, SharedString::from_str(&sub));
   }
   m.put(at.on_close, close_rc);
   m.put(at.on_close + 8, &raw const MODAL_CLOSE_VTBL);
   // SAFETY: `modal_child_div`, `modal_footer_button` and `modal_into_any`
   // take the `Modal` by value and return it through buffers that fit it.
   let mut modal_any = unsafe {
      let mut next = RawModal::zeroed();
      (msym.modal_child_div)(&raw mut next, &raw mut m, &raw mut body_div);
      let mut m = next;

      for mut btn in footer_buttons {
         let mut next = RawModal::zeroed();
         (msym.modal_footer_button)(&raw mut next, &raw mut m, &raw mut btn);
         m = next;
      }

      let mut any = MaybeUninit::<RawAnyElement>::uninit();
      (msym.modal_into_any)(any.as_mut_ptr(), &raw mut m);
      any.assume_init()
   };

   // Build full-window scrim overlay (`position: absolute; inset: 0; flex;
   // center; bg rgba(0,0,0,0.68)`).
   let mut scrim = gpui::raw_div()?;
   gpui::style_div(&mut scrim, |s| {
      s.set(s.at.position, POSITION_ABSOLUTE);
      s.lengths(&s.at.inset, gpui_px(0.0));
      s.lengths(&s.at.size, W_FULL);
      s.set(s.at.display, DISPLAY_FLEX);
      s.set(s.at.align_items, ALIGN_CENTER);
      s.set(s.at.justify_content, ALIGN_CENTER);
      s.solid_background([0.0, 0.0, 0.0, 0.68]);
   });
   // The card wraps the modal at its own size, so a press inside it can be told
   // apart from one on the scrim around it.
   let mut card = gpui::raw_div()?;
   gpui::style_div(&mut card, |s| s.set(s.at.display, DISPLAY_FLEX));
   if !gpui::push_any(&mut card, &mut modal_any) {
      return None;
   }
   on_mouse_down(&mut scrim, &SCRIM_PRESS_VTBL, Some(modal_id));
   on_mouse_down(&mut card, &CARD_PRESS_VTBL, None);

   let old_actions = {
      let mut list = MODAL_ACTIONS.lock().unwrap_or_else(PoisonError::into_inner);
      std::mem::replace(&mut *list, (modal_id, actions))
   };
   drop(old_actions);

   Some(gpui::push_div(scrim, card))
}

#[cfg(test)]
pub static MODAL_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
   #[test]
   fn text_settings_keep_multiline_rules_and_whitespace() {
      use super::{EditorField, FieldKind};
      use phoenix_runtime::Chosen;

      let rules = "a=>b\nc=>  ".to_owned();
      assert!(EditorField::Setting(FieldKind::Text).multiline());
      assert!(!EditorField::Setting(FieldKind::Number).multiline());
      assert_eq!(
         FieldKind::Text.value(rules.clone()),
         Ok(Chosen::Text(rules))
      );
      assert_eq!(
         FieldKind::Number.value(" 1.5 ".to_owned()),
         Ok(Chosen::Number(1.5))
      );
      assert!(FieldKind::Number.value("NaN".to_owned()).is_err());
   }

   #[test]
   fn coalesce_folds_whitespace_and_same_colors() {
      let tokens = [
         (1, "  "),
         (2, "\"k\""),
         (3, ":"),
         (1, " "),
         (4, "1"),
         (4, "2"),
         (3, ","),
      ];
      assert_eq!(
         super::coalesce(tokens.into_iter()),
         vec![
            (2, "  \"k\"".to_owned()),
            (3, ": ".to_owned()),
            (4, "12".to_owned()),
            (3, ",".to_owned()),
         ]
      );
   }

   #[test]
   fn replaced_buttons_and_close_callbacks_cannot_act_on_the_next_modal() {
      use super::*;
      let _serial = MODAL_TEST_LOCK
         .lock()
         .unwrap_or_else(PoisonError::into_inner);
      let open = || {
         open_page(PageModalSpec {
            title:    "Fixture".into(),
            sections: vec![],
         })
      };
      let first = open();
      let mut actions = ModalActions::new();
      let old_button = actions.push(ModalAction::Close);
      *MODAL_ACTIONS.lock().unwrap() = (first, actions);
      assert!(lookup_modal_action(old_button).is_some());
      let next = open();
      assert!(lookup_modal_action(old_button).is_none());
      let mut actions = ModalActions::new();
      let new_button = actions.push(ModalAction::Close);
      *MODAL_ACTIONS.lock().unwrap() = (next, actions);
      assert!(lookup_modal_action(old_button).is_none());
      assert!(lookup_modal_action(new_button).is_some());
      close_modal(first);
      assert!(page_is_open(next));
      close_modal(next);
      assert!(lookup_modal_action(new_button).is_none());
   }

   #[test]
   fn replacing_choice_resolves_it_and_updates_modal_open() {
      use std::{
         sync::{Arc, atomic::Ordering},
         time::Duration,
      };

      use super::*;

      let _serial = MODAL_TEST_LOCK
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let choice = Arc::new(Choice::new());
      set_active(Some(ActiveModal::Choice {
         id: NEXT_PAGE_ID.fetch_add(1, Ordering::Relaxed),
         spec: prepare_page(PageModalSpec {
            title: "Pick".to_owned(),
            sections: Vec::new(),
         }),
         choice: Arc::clone(&choice),
      }));
      assert!(MODAL_OPEN.load(Ordering::Acquire));

      // A queued click can arrive after replacement has taken the choice but
      // before cancellation.
      let replaced = active_modal().take().unwrap();
      finish_choice(&choice, 1);
      assert_eq!(choice.wait(Duration::ZERO), None);
      set_active(Some(replaced));

      let id = open_page(PageModalSpec {
         title: "Replacement".to_owned(),
         sections: Vec::new(),
      });
      assert_eq!(choice.wait(Duration::from_millis(50)), Some(-1));
      assert!(MODAL_OPEN.load(Ordering::Acquire));

      close_page(id);
      assert!(!MODAL_OPEN.load(Ordering::Acquire));
   }

   #[test]
   fn stale_install_url_worker_cannot_clobber_replaced_modal() {
      use std::sync::atomic::Ordering;

      use super::*;

      let _serial = MODAL_TEST_LOCK
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      open_install_url();
      let first_id = match active_modal().as_ref() {
         Some(ActiveModal::InstallUrl(inst)) => inst.id,
         _ => panic!("expected InstallUrl modal"),
      };
      set_install_url_status(first_id, FieldStatus::Working("Installing A".to_owned()));

      // Replacing with a setting editor ignores stale status/close calls from A.
      open_setting_editor(SettingField {
         plugin: "demo".to_owned(),
         key: "mode".to_owned(),
         title: "Mode".to_owned(),
         initial: "a".to_owned(),
         kind: FieldKind::Text,
      });
      set_install_url_status(first_id, FieldStatus::Failed("stale error".to_owned()));
      close_install_url(first_id);
      assert!(MODAL_OPEN.load(Ordering::Acquire));
      assert!(matches!(
         active_modal().as_ref(),
         Some(ActiveModal::InstallUrl(inst))
            if inst.setting.is_some() && matches!(inst.status, FieldStatus::Idle)
      ));

      // Replacing with a newer InstallUrl modal also ignores A's stale updates.
      open_install_url();
      let second_id = match active_modal().as_ref() {
         Some(ActiveModal::InstallUrl(inst)) => inst.id,
         _ => panic!("expected second InstallUrl modal"),
      };
      assert_ne!(first_id, second_id);
      set_install_url_status(second_id, FieldStatus::Working("Installing B".to_owned()));
      set_install_url_status(first_id, FieldStatus::Failed("stale error".to_owned()));
      close_install_url(first_id);
      assert!(matches!(
         active_modal().as_ref(),
         Some(ActiveModal::InstallUrl(inst))
            if inst.id == second_id && matches!(inst.status, FieldStatus::Working(ref s) if s == "Installing B")
      ));

      close_install_url(second_id);
      assert!(!MODAL_OPEN.load(Ordering::Acquire));

      // Closing a setting editor by id leaves a replacement page open.
      open_setting_editor(SettingField {
         plugin: "demo".to_owned(),
         key: "mode".to_owned(),
         title: "Mode".to_owned(),
         initial: "a".to_owned(),
         kind: FieldKind::Text,
      });
      let setting_id = match active_modal().as_ref() {
         Some(ActiveModal::InstallUrl(inst)) => inst.id,
         _ => panic!("expected setting modal"),
      };
      let page_id = open_page(PageModalSpec {
         title: "Opened from onChange".to_owned(),
         sections: Vec::new(),
      });
      close_install_modal(setting_id);
      assert!(MODAL_OPEN.load(Ordering::Acquire));
      close_page(page_id);
      assert!(!MODAL_OPEN.load(Ordering::Acquire));
   }

   #[test]
   fn open_page_prehighlights_json_and_shares_arc_spec_with_modal_id() {
      use std::{
         fmt::Write as _,
         sync::{Arc, atomic::Ordering},
      };

      use super::*;

      let _serial = MODAL_TEST_LOCK
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let mut long_json = String::from("{\n");
      for idx in 0..(MAX_HIGHLIGHT_LINES + 5) {
         let comma = if idx + 1 < MAX_HIGHLIGHT_LINES + 5 {
            ","
         } else {
            ""
         };
         let _ = writeln!(long_json, "  \"k{idx}\": {idx}{comma}");
      }
      long_json.push('}');

      let page_id = open_page(PageModalSpec {
         title: "Raw Message".to_owned(),
         sections: vec![ModalSection::Code {
            title: Some("Payload".to_owned()),
            text: long_json,
            monospace: true,
            highlight: true,
         }],
      });
      assert!(MODAL_OPEN.load(Ordering::Acquire));

      let spec_first = match active_modal().as_ref() {
         Some(ActiveModal::Page { id, spec }) => {
            assert_eq!(*id, page_id);
            Arc::clone(spec)
         },
         _ => panic!("expected prepared page modal"),
      };
      let spec_second = match active_modal().as_ref() {
         Some(ActiveModal::Page { spec, .. }) => Arc::clone(spec),
         _ => panic!("expected prepared page modal"),
      };
      assert!(Arc::ptr_eq(&spec_first, &spec_second));
      let PreparedSection::Code {
         box_id,
         monospace,
         lines,
         ..
      } = &spec_first.sections[0]
      else {
         panic!("expected code section");
      };
      assert_eq!(*box_id, "sunbird-code-0");
      assert!(*monospace);
      assert!(matches!(lines[1], PreparedCodeLine::Highlighted(ref spans) if !spans.is_empty()));
      // Lines past MAX_HIGHLIGHT_LINES fall back to unhighlighted MonoPlain.
      assert!(matches!(
         lines[MAX_HIGHLIGHT_LINES],
         PreparedCodeLine::MonoPlain(_)
      ));

      // Closing a mismatched page_id leaves the active page open.
      close_page(page_id.wrapping_add(1));
      assert!(MODAL_OPEN.load(Ordering::Acquire));
      close_page(page_id);
      assert!(!MODAL_OPEN.load(Ordering::Acquire));
   }

   #[test]
   fn replacing_or_closing_modal_clears_settings_ownership() {
      use std::sync::atomic::Ordering;

      use super::*;

      let _serial = MODAL_TEST_LOCK
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      set_active(None);

      open_install_url();
      let install_id = match active_modal().as_ref() {
         Some(ActiveModal::InstallUrl(inst)) => inst.id,
         _ => panic!("expected install modal"),
      };
      IN_SETTINGS.store(true, Ordering::Release);

      // In-place status edits for the same modal preserve Settings ownership.
      set_install_status(install_id, FieldStatus::Working("Installing...".to_owned()));
      assert!(IN_SETTINGS.load(Ordering::Acquire));

      // Replacing the modal clears Settings ownership so Workspace can draw it
      // if Settings closed.
      let page_id = open_page(PageModalSpec {
         title:    "Replacement".to_owned(),
         sections: Vec::new(),
      });
      assert!(!IN_SETTINGS.load(Ordering::Acquire));

      // Closing the active modal also clears Settings ownership immediately.
      IN_SETTINGS.store(true, Ordering::Release);
      close_page(page_id);
      assert!(!MODAL_OPEN.load(Ordering::Acquire));
      assert!(!IN_SETTINGS.load(Ordering::Acquire));
   }
}
