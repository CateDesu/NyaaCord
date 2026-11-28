//! The few places Desktop Phoenix differs between Windows and Linux. Every
//! other file in this crate is the same on both.

use phoenix_hook::image::Image;

/// What this crate needs from the OS it runs on, picked at build time as
/// [`Os`].
pub trait DesktopOs {
   /// Hooks what [`Self::force_redraw`] needs, from `prepare` before
   /// Discord's own code runs.
   fn install(image: &Image<'static>);

   /// Makes every visible GPUI window in this process render a frame soon,
   /// from any thread. `validation_offset` is where GPUI's Windows window
   /// state keeps the token a forced update has to carry, 0 when not found.
   fn force_redraw(validation_offset: usize);

   /// The calling thread's id as the OS and debuggers show it.
   #[cfg_attr(
      not(windows),
      expect(
         dead_code,
         reason = "phoenix.native.hook, its one reader, is Windows-only for now"
      )
   )]
   fn current_thread_id() -> u32;

   /// Where `image` is mapped, so addresses print as the offsets `sigscan`
   /// shows for the file.
   fn image_base(image: &Image<'_>) -> usize;

   /// Copies `len` bytes of this process's memory at `addr`, or the readable
   /// start of them. Unmapped memory gives `None` instead of a fault.
   fn read_memory(addr: usize, len: usize) -> Option<Vec<u8>>;
}

#[cfg(target_os = "linux")]
pub use linux::Linux as Os;
#[cfg(windows)]
pub use windows::Windows as Os;

#[cfg(windows)]
mod windows {
   use std::ffi::c_void;

   use phoenix_hook::{image::Image, x86};

   use super::DesktopOs;

   /// GPUI's `WM_GPUI_FORCE_UPDATE_WINDOW`, `WM_USER + 5`.
   const WM_GPUI_FORCE_UPDATE_WINDOW: u32 = 0x0405;
   const GWLP_USERDATA: i32 = -21;

   #[link(name = "kernel32")]
   unsafe extern "system" {
      fn GetCurrentThreadId() -> u32;
   }

   #[link(name = "user32")]
   unsafe extern "system" {
      fn EnumWindows(cb: unsafe extern "system" fn(isize, isize) -> i32, lparam: isize) -> i32;
      fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
      fn IsWindowVisible(hwnd: isize) -> i32;
      fn GetClassNameW(hwnd: isize, buf: *mut u16, max_count: i32) -> i32;
      fn GetWindowLongPtrW(hwnd: isize, index: i32) -> isize;
      fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
      fn InvalidateRect(hwnd: isize, rect: *const c_void, erase: i32) -> i32;
   }

   pub struct Windows;

   impl DesktopOs for Windows {
      fn install(_image: &Image<'static>) {}

      fn force_redraw(validation_offset: usize) {
         let target = (std::process::id(), validation_offset);
         // SAFETY: `redraw_zed_window` reads `target` only during this call.
         unsafe { EnumWindows(redraw_zed_window, (&raw const target).addr().cast_signed()) };
      }

      fn current_thread_id() -> u32 {
         // SAFETY: no preconditions.
         unsafe { GetCurrentThreadId() }
      }

      fn image_base(image: &Image<'_>) -> usize {
         image.pdata.map_or(0, |(base, ..)| base)
      }

      fn read_memory(addr: usize, len: usize) -> Option<Vec<u8>> {
         x86::read_memory(addr, len)
      }
   }

   /// Posts GPUI's forced update with its validated window token to each of
   /// this process's visible `Zed::Window`s, which redraws from any thread
   /// where `InvalidateRect` alone waits for the next input.
   unsafe extern "system" fn redraw_zed_window(hwnd: isize, lparam: isize) -> i32 {
      // SAFETY: `lparam` is the `(pid, validation_offset)` `force_redraw` passed.
      let (want_pid, val_off) = unsafe { *(lparam as *const (u32, usize)) };
      let mut pid = 0u32;
      // SAFETY: Win32 window queries for this process's own visible
      // `Zed::Window`s, whose user data is GPUI's `Rc<WindowsWindowInner>`.
      unsafe {
         GetWindowThreadProcessId(hwnd, &raw mut pid);
         if pid != want_pid || IsWindowVisible(hwnd) == 0 {
            return 1;
         }
         if val_off != 0 {
            let mut cls = [0u16; 32];
            let n = GetClassNameW(hwnd, cls.as_mut_ptr(), 32).cast_unsigned() as usize;
            if cls
               .get(..n)
               .is_some_and(|name| String::from_utf16_lossy(name) == "Zed::Window")
            {
               // This runs off GPUI's thread, which may be freeing the window,
               // so the words behind the user data are copied, not dereferenced.
               let user_data = GetWindowLongPtrW(hwnd, GWLP_USERDATA).cast_unsigned();
               let word = |at: usize| {
                  x86::read_memory(at, 8)
                     .and_then(|bytes| bytes.try_into().ok())
                     .map(usize::from_le_bytes)
               };
               let pointer =
                  |at: usize| word(at).filter(|&value| value != 0 && value != usize::MAX);
               if let Some(rc) = pointer(user_data)
                  && pointer(rc).is_some()
                  && let Some(validation) = rc.checked_add(val_off).and_then(word)
               {
                  PostMessageW(hwnd, WM_GPUI_FORCE_UPDATE_WINDOW, validation, 0);
                  return 1;
               }
            }
         }
         InvalidateRect(hwnd, std::ptr::null(), 0);
      }
      1
   }
}

#[cfg(target_os = "linux")]
mod linux {
   use std::{
      cell::RefCell,
      ffi::CStr,
      sync::{
         Mutex, OnceLock, PoisonError,
         atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
      },
      time::Instant,
   };

   use phoenix_hook::{image::Image, x86};
   use phoenix_sigs::desktop;

   use super::DesktopOs;

   /// `WaylandWindowStatePtr::frame(&window, requested, force)`.
   type FrameFn = unsafe fn(*const usize, usize, usize, usize) -> usize;
   /// calloop's `Ping::ping(&ping)`.
   type PingFn = unsafe fn(*const usize);

   struct Frame {
      orig: FrameFn,
      force_render: usize,
      ping: PingFn,
   }

   /// A window's `status`, `ping` and `requested`, each holding one extra
   /// reference so they outlive the window.
   #[derive(Clone, Copy, PartialEq, Eq)]
   struct Window {
      status: usize,
      ping: usize,
      requested: usize,
   }

   /// `WaylandWindow`'s `status`: idle, requested, in flight, and in flight
   /// with another frame wanted.
   const IDLE: u8 = 7;
   const REQUESTED: u8 = 5;
   const IN_FLIGHT: u8 = 1;
   const AGAIN: u8 = 2;
   /// Where an `Rc`'s or `Arc`'s value starts, after its two counts.
   const RC_VALUE: usize = 0x10;
   /// A few frames at 60 Hz, so every window renders one forced frame.
   const FORCE_MS: u64 = 100;
   const MAX_WINDOWS: usize = 32;
   const PROCESS_NAME: &CStr = c"NyaaCord";

   #[derive(Default)]
   struct TrackedWindows {
      active: Vec<Window>,
      evicted_live: Vec<Window>,
   }

   static FRAME: OnceLock<Frame> = OnceLock::new();
   static WINDOWS: Mutex<TrackedWindows> = Mutex::new(TrackedWindows {
      active: Vec::new(),
      evicted_live: Vec::new(),
   });
   static EPOCH: OnceLock<Instant> = OnceLock::new();
   static FORCE_UNTIL: AtomicU64 = AtomicU64::new(0);

   thread_local! {
      static SEEN_WINDOWS: RefCell<Vec<Window>> = const { RefCell::new(Vec::new()) };
   }

   fn now_ms() -> u64 {
      u64::try_from(EPOCH.get_or_init(Instant::now).elapsed().as_millis()).unwrap_or(u64::MAX)
   }

   /// Checks whether a forced redraw is active, skipping `clock_gettime` on
   /// steady-state frames and clearing expired deadlines back to zero.
   fn should_force_render(force_until: &AtomicU64, now: impl FnOnce() -> u64) -> bool {
      let until = force_until.load(Ordering::Relaxed);
      if until == 0 {
         return false;
      }
      std::sync::atomic::fence(Ordering::Acquire);
      if now() < until {
         return true;
      }
      let _ = force_until.compare_exchange(until, 0, Ordering::Relaxed, Ordering::Relaxed);
      false
   }

   /// Runs on GPUI's main thread for every frame of every window. While a
   /// forced redraw is due it sets the window's `force_render`, which
   /// re-renders every view, cached ones included.
   unsafe fn frame_detour(window: *const usize, requested: usize, b: usize, c: usize) -> usize {
      let Some(frame) = FRAME.get() else {
         return 0;
      };
      // SAFETY: `window` is the 5-word `WaylandWindow` `frame` was called on.
      let [state, _, status, ping, requested_cell] =
         unsafe { std::ptr::read(window.cast::<[usize; 5]>()) };
      if should_force_render(&FORCE_UNTIL, now_ms) {
         // SAFETY: `state` is the live `Rc<RefCell<WaylandWindowState>>`,
         // unborrowed until `frame` runs.
         unsafe { *((state + frame.force_render) as *mut u8) = 1 };
      }
      remember(Window {
         status,
         ping,
         requested: requested_cell,
      });
      // SAFETY: forwards `frame`'s own arguments.
      unsafe { (frame.orig)(window, requested, b, c) }
   }

   /// Returns true when GPUI has dropped its own `Rc` to `window.status`,
   /// leaving only our retained strong reference.
   unsafe fn window_is_closed(window: Window) -> bool {
      if window.status == 0 {
         return true;
      }
      // SAFETY: `remember` holds one strong ref on `window.status`, and this
      // runs on GPUI's main thread.
      unsafe { AtomicU64::from_ptr(window.status as *mut u64).load(Ordering::Relaxed) <= 1 }
   }

   /// Retains one strong reference on each of `window`'s counted handles.
   unsafe fn retain_window(window: Window) -> bool {
      if window.status == window.ping
         || window.status == window.requested
         || window.ping == window.requested
      {
         return false;
      }
      for counted in [window.status, window.ping, window.requested] {
         if counted == 0 || !counted.is_multiple_of(align_of::<u64>()) {
            return false;
         }
         // SAFETY: each is a live `Rc` or `Arc` whose strong count leads it;
         // GPUI's main thread, this one, is the only other user of the `Rc`s.
         let strong = unsafe { AtomicU64::from_ptr(counted as *mut u64).load(Ordering::Relaxed) };
         if strong == 0 || strong >= i64::MAX.cast_unsigned() {
            return false;
         }
      }
      for counted in [window.status, window.ping, window.requested] {
         // SAFETY: checked non-null, aligned, distinct, and below overflow above.
         unsafe { AtomicU64::from_ptr(counted as *mut u64).fetch_add(1, Ordering::Relaxed) };
      }
      true
   }

   fn remember_in(
      tracked: &mut TrackedWindows,
      window: Window,
      max_windows: usize,
      is_closed: impl Fn(Window) -> bool,
      retain: impl FnOnce(Window) -> bool,
   ) {
      tracked
         .active
         .retain(|&existing| existing == window || !is_closed(existing));
      tracked
         .evicted_live
         .retain(|&existing| existing == window || !is_closed(existing));
      if tracked.active.contains(&window) {
         return;
      }
      let already_retained =
         if let Some(pos) = tracked.evicted_live.iter().position(|&w| w == window) {
            tracked.evicted_live.swap_remove(pos);
            true
         } else {
            false
         };
      if !already_retained && !retain(window) {
         return;
      }
      let cap = max_windows.max(1);
      while tracked.active.len() >= cap {
         let evicted = tracked.active.remove(0);
         if !is_closed(evicted) {
            tracked.evicted_live.push(evicted);
         }
      }
      tracked.active.push(window);
   }

   fn remember(window: Window) {
      if window.status == 0 || window.ping == 0 || window.requested == 0 {
         return;
      }
      let seen = SEEN_WINDOWS.with(|cache| cache.borrow().contains(&window));
      if seen {
         return;
      }
      let updated = {
         let mut tracked = WINDOWS.lock().unwrap_or_else(PoisonError::into_inner);
         // SAFETY: `window` and all previously stored windows hold valid `Rc`/`Arc`
         // pointers kept alive on GPUI's main thread.
         remember_in(
            &mut tracked,
            window,
            MAX_WINDOWS,
            |existing| unsafe { window_is_closed(existing) },
            |fresh| unsafe { retain_window(fresh) },
         );
         tracked.active.clone()
      };
      SEEN_WINDOWS.with(|cache| *cache.borrow_mut() = updated);
   }

   /// What `WaylandWindow::request_frame` does, with the status moves made
   /// atomic since this runs off GPUI's main thread.
   ///
   /// ponytail: GPUI moves the same status with plain loads and stores at the
   /// end of a frame, so a request landing between them is lost and the modal
   /// waits for the next input; owning the frame state would close that.
   fn request_frame(frame: &Frame, window: Window) {
      // SAFETY: `remember` keeps `status` alive; GPUI stores its `Cell<u8>`
      // byte-wise.
      let status = unsafe { AtomicU8::from_ptr((window.status + RC_VALUE) as *mut u8) };
      if status
         .compare_exchange(IDLE, REQUESTED, Ordering::AcqRel, Ordering::Acquire)
         .is_err()
      {
         let _ = status.compare_exchange(IN_FLIGHT, AGAIN, Ordering::AcqRel, Ordering::Acquire);
         return;
      }
      let mut now = libc::timespec {
         tv_sec: 0,
         tv_nsec: 0,
      };
      // SAFETY: `now` is a valid out pointer; `Instant` reads this clock.
      unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut now) };
      let requested = window.requested + RC_VALUE;
      // SAFETY: `remember` keeps `requested`, a `Cell<Option<Instant>>`, alive.
      unsafe {
         *(requested as *mut i64) = now.tv_sec;
         *((requested + 8) as *mut u32) = u32::try_from(now.tv_nsec).unwrap_or(0);
      }
      let ping = window.ping;
      // SAFETY: `ping` is the `Ping`'s one word, its `Arc`, kept alive by
      // `remember`; pinging is calloop's cross-thread wake-up.
      unsafe { (frame.ping)(&raw const ping) };
   }

   fn set_process_name(name: &CStr) -> std::io::Result<()> {
      // SAFETY: `name` is NUL-terminated; Linux truncates `PR_SET_NAME` at 15 bytes.
      let rc = unsafe { libc::prctl(libc::PR_SET_NAME, name.as_ptr(), 0_usize, 0_usize, 0_usize) };
      if rc == 0 {
         Ok(())
      } else {
         Err(std::io::Error::last_os_error())
      }
   }

   /// Builds clip pipelines without `vapostproc`, whose frames fail on some VA
   /// drivers and freeze the clip.
   fn skip_va_scaler(image: &Image<'static>) {
      let skip = match desktop::va_scaler_lookup(image) {
         Ok(skip) => skip,
         Err(err) => {
            log::warn!("desktop video: {err}, clips keep vapostproc");
            return;
         },
      };
      // SAFETY: rewrites one branch to its unconditional form, from `prepare`
      // before Discord's threads run.
      match unsafe { image.write_code(skip.at, skip.patch) } {
         Ok(()) => log::info!("desktop video: skipping vapostproc @ {:#x}", skip.at),
         Err(err) => log::warn!("desktop video: {err}"),
      }
   }

   /// `Option<Rc<dyn PlatformDisplay>>`, `ptr` 0 for `None`.
   #[repr(C)]
   #[derive(Clone, Copy)]
   struct DisplayRc {
      ptr: usize,
      vtable: usize,
   }

   #[repr(C)]
   struct DisplayVec {
      cap: usize,
      ptr: *const DisplayRc,
      len: usize,
   }

   type PrimaryDisplayFn = unsafe extern "C" fn(*const u8) -> DisplayRc;
   type DisplaysFn = unsafe extern "C" fn(*mut DisplayVec, *const u8);

   struct PrimaryDisplay {
      orig: PrimaryDisplayFn,
      displays: DisplaysFn,
   }

   static PRIMARY_DISPLAY: OnceLock<PrimaryDisplay> = OnceLock::new();
   static FALLBACK_DISPLAY: OnceLock<(usize, usize)> = OnceLock::new();
   static WARNED_NO_DISPLAYS: AtomicBool = AtomicBool::new(false);

   /// Validates the first element of a `Vec<Rc<dyn PlatformDisplay>>`.
   ///
   /// # Safety
   ///
   /// `displays` was just initialized by GPUI's `LinuxPlatform::displays`.
   unsafe fn read_first_display(displays: &DisplayVec) -> Option<(usize, usize)> {
      if displays.len == 0
         || displays.cap < displays.len
         || displays.ptr.is_null()
         || !displays.ptr.is_aligned()
      {
         if !WARNED_NO_DISPLAYS.swap(true, Ordering::Relaxed) {
            log::warn!("desktop overlay: displays() returned no readable Vec");
         }
         return None;
      }
      // SAFETY: `len > 0` and `ptr` is aligned; the `Vec` and remaining items
      // are intentionally leaked once so the cached `Rc` stays alive.
      let first = unsafe { *displays.ptr };
      if first.ptr == 0 || first.vtable == 0 || !first.ptr.is_multiple_of(align_of::<usize>()) {
         if !WARNED_NO_DISPLAYS.swap(true, Ordering::Relaxed) {
            log::warn!("desktop overlay: displays() returned an invalid display entry");
         }
         return None;
      }
      log::info!(
         "desktop overlay: no primary display, using the first of {}",
         displays.len
      );
      Some((first.ptr, first.vtable))
   }

   /// Clones a cached `Rc<dyn PlatformDisplay>` strong reference on GPUI's main
   /// thread without allowing strong-count overflow.
   ///
   /// # Safety
   ///
   /// `ptr` is an aligned `RcBox` kept alive by the cache; main thread only.
   unsafe fn clone_cached_display(ptr: usize, vtable: usize) -> Option<DisplayRc> {
      let strong_ptr = ptr as *mut usize;
      // SAFETY: caller guarantees `ptr` points to a live `RcBox` strong count.
      let strong = unsafe { *strong_ptr };
      if strong == 0 || strong >= isize::MAX.cast_unsigned() {
         return None;
      }
      // SAFETY: `strong + 1 <= isize::MAX` cannot overflow.
      unsafe { *strong_ptr = strong + 1 };
      Some(DisplayRc { ptr, vtable })
   }

   /// Wayland has no primary display, which leaves the overlay without one on
   /// `KWin`, so fall back to the first display.
   unsafe extern "C" fn primary_display_detour(platform: *const u8) -> DisplayRc {
      let Some(hook) = PRIMARY_DISPLAY.get() else {
         return DisplayRc { ptr: 0, vtable: 0 };
      };
      if platform.is_null() {
         return DisplayRc { ptr: 0, vtable: 0 };
      }
      // SAFETY: same argument.
      let primary = unsafe { (hook.orig)(platform) };
      if primary.ptr != 0 {
         return primary;
      }
      let (ptr, vtable) = if let Some(cached) = FALLBACK_DISPLAY.get().copied() {
         cached
      } else {
         let Some(found) = first_display(hook, platform) else {
            return primary;
         };
         let _ = FALLBACK_DISPLAY.set(found);
         FALLBACK_DISPLAY.get().copied().unwrap_or(found)
      };
      // SAFETY: `FALLBACK_DISPLAY` owns one leaked strong ref; main thread only.
      unsafe { clone_cached_display(ptr, vtable) }.unwrap_or(primary)
   }

   fn first_display(hook: &PrimaryDisplay, platform: *const u8) -> Option<(usize, usize)> {
      let mut displays = DisplayVec {
         cap: 0,
         ptr: std::ptr::null(),
         len: 0,
      };
      // SAFETY: same platform.
      unsafe { (hook.displays)(&raw mut displays, platform) };
      // SAFETY: `displays` was populated by `hook.displays`.
      unsafe { read_first_display(&displays) }
   }

   fn install_primary_display(image: &Image<'static>) {
      let found = match desktop::linux_primary_display(image) {
         Ok(found) => found,
         Err(err) => {
            log::warn!("desktop overlay: {err}");
            return;
         },
      };
      let prologue = desktop::LINUX_PRIMARY_DISPLAY_PROLOGUE;
      // SAFETY: from `prepare`, before Discord's threads run.
      let trampoline = match unsafe {
         image.hook_entry(
            found.primary_display,
            prologue.pattern,
            prologue.len,
            primary_display_detour as *const () as usize,
         )
      } {
         Ok(trampoline) => trampoline,
         Err(err) => {
            log::warn!("desktop overlay: {err}");
            return;
         },
      };
      // SAFETY: located by sigs.
      let _ = PRIMARY_DISPLAY.set(unsafe {
         PrimaryDisplay {
            orig: std::mem::transmute::<usize, PrimaryDisplayFn>(trampoline),
            displays: std::mem::transmute::<usize, DisplaysFn>(found.displays),
         }
      });
      log::info!(
         "desktop overlay: hooked primary_display @ {:#x}",
         found.primary_display
      );
   }

   pub struct Linux;

   impl DesktopOs for Linux {
      fn install(image: &Image<'static>) {
         match set_process_name(PROCESS_NAME) {
            Ok(()) => log::info!("process name: set to {}", PROCESS_NAME.to_string_lossy()),
            Err(err) => log::warn!("process name: {err}"),
         }
         skip_va_scaler(image);
         install_primary_display(image);
         let found = match desktop::wayland_frame(image) {
            Ok(found) => found,
            Err(err) => {
               log::warn!("desktop redraw: {err}, plugin UI waits for the next frame");
               return;
            },
         };
         let prologue = desktop::Prologues::of(x86::Abi::of(image)).frame;
         // SAFETY: from `prepare`, before Discord's threads run; the detour
         // has `frame`'s signature.
         let trampoline = match unsafe {
            image.hook_entry(
               found.frame,
               prologue.pattern,
               prologue.len,
               frame_detour as *const () as usize,
            )
         } {
            Ok(trampoline) => trampoline,
            Err(err) => {
               log::warn!("desktop redraw: {err}");
               return;
            },
         };
         // SAFETY: both are functions of these signatures, located by sigs.
         let _ = FRAME.set(unsafe {
            Frame {
               orig: std::mem::transmute::<usize, FrameFn>(trampoline),
               force_render: found.force_render,
               ping: std::mem::transmute::<usize, PingFn>(found.ping),
            }
         });
         log::info!("desktop redraw: hooked Wayland frame @ {:#x}", found.frame);
      }

      fn force_redraw(_validation_offset: usize) {
         let Some(frame) = FRAME.get() else {
            return;
         };
         FORCE_UNTIL.store(now_ms().saturating_add(FORCE_MS).max(1), Ordering::Release);
         let windows = WINDOWS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active
            .clone();
         for window in windows {
            request_frame(frame, window);
         }
      }

      fn current_thread_id() -> u32 {
         // SAFETY: no preconditions.
         unsafe { libc::gettid() }.cast_unsigned()
      }

      fn image_base(image: &Image<'_>) -> usize {
         // The first PT_LOAD of a PIE maps file offset 0 at the load bias.
         image
            .segments
            .iter()
            .map(|segment| segment.addr)
            .min()
            .map_or(0, |addr| addr & !0xFFF)
      }

      fn read_memory(addr: usize, len: usize) -> Option<Vec<u8>> {
         x86::read_memory(addr, len)
      }
   }

   #[cfg(test)]
   mod tests {
      use super::*;

      #[test]
      fn sets_thread_comm_name_without_renaming_main_process() {
         let main_before =
            std::fs::read_to_string("/proc/self/comm").expect("read /proc/self/comm");
         let thread_comm = std::thread::spawn(|| {
            set_process_name(PROCESS_NAME).expect("set process name");
            std::fs::read_to_string("/proc/thread-self/comm")
               .or_else(|_| {
                  // SAFETY: no preconditions.
                  let tid = unsafe { libc::gettid() };
                  std::fs::read_to_string(format!("/proc/self/task/{tid}/comm"))
               })
               .expect("read thread comm")
         })
         .join()
         .expect("join thread");
         let main_after = std::fs::read_to_string("/proc/self/comm").expect("read /proc/self/comm");

         assert_eq!(thread_comm.trim_end_matches('\n'), "NyaaCord");
         assert_eq!(main_before, main_after);
      }

      #[test]
      fn fallback_display_validates_entries_and_refcount_bounds() {
         let empty = DisplayVec {
            cap: 0,
            ptr: std::ptr::dangling(),
            len: 0,
         };
         assert_eq!(unsafe { read_first_display(&empty) }, None);

         let invalid = DisplayRc { ptr: 0, vtable: 16 };
         let bad_vec = DisplayVec {
            cap: 1,
            ptr: &raw const invalid,
            len: 1,
         };
         assert_eq!(unsafe { read_first_display(&bad_vec) }, None);

         let mut rc_box = [1usize, 1usize];
         let valid = DisplayRc {
            ptr: rc_box.as_mut_ptr().addr(),
            vtable: 0x1000,
         };
         let ok_vec = DisplayVec {
            cap: 1,
            ptr: &raw const valid,
            len: 1,
         };
         let (ptr, vtable) = unsafe { read_first_display(&ok_vec) }.expect("valid display");
         assert_eq!((ptr, vtable), (valid.ptr, valid.vtable));

         let cloned = unsafe { clone_cached_display(ptr, vtable) }.expect("cloned display");
         assert_eq!((cloned.ptr, cloned.vtable), (ptr, vtable));
         assert_eq!(rc_box[0], 2);

         rc_box[0] = isize::MAX.cast_unsigned();
         assert!(unsafe { clone_cached_display(ptr, vtable) }.is_none());
         assert_eq!(rc_box[0], isize::MAX.cast_unsigned());
      }

      #[test]
      fn force_render_fast_path_skips_clock_when_idle_and_clears_expired_deadline() {
         let until = AtomicU64::new(0);
         let mut clock_calls = 0usize;
         assert!(!should_force_render(&until, || {
            clock_calls += 1;
            100
         }));
         assert_eq!(clock_calls, 0);

         until.store(200, Ordering::Release);
         assert!(should_force_render(&until, || {
            clock_calls += 1;
            150
         }));
         assert_eq!(clock_calls, 1);
         assert_eq!(until.load(Ordering::Relaxed), 200);

         // Expired deadline returns false and resets to 0 so future frames skip clock_gettime.
         assert!(!should_force_render(&until, || {
            clock_calls += 1;
            200
         }));
         assert_eq!(clock_calls, 2);
         assert_eq!(until.load(Ordering::Relaxed), 0);
         assert!(!should_force_render(&until, || {
            clock_calls += 1;
            250
         }));
         assert_eq!(clock_calls, 2);
      }

      #[test]
      fn remember_prunes_closed_windows_and_enforces_cap() {
         let s1 = [AtomicU64::new(1), AtomicU64::new(1), AtomicU64::new(1)];
         let s2 = [AtomicU64::new(1), AtomicU64::new(1), AtomicU64::new(1)];
         let s3 = [AtomicU64::new(1), AtomicU64::new(1), AtomicU64::new(1)];
         let make_window = |slots: &[AtomicU64; 3]| Window {
            status: (&raw const slots[0]).addr(),
            ping: (&raw const slots[1]).addr(),
            requested: (&raw const slots[2]).addr(),
         };
         let w1 = make_window(&s1);
         let w2 = make_window(&s2);
         let w3 = make_window(&s3);

         // Duplicate pointers must be rejected without touching refcounts.
         let dup = Window {
            status: w1.status,
            ping: w1.status,
            requested: w1.requested,
         };
         assert!(!unsafe { retain_window(dup) });
         assert_eq!(s1[0].load(Ordering::Relaxed), 1);

         let mut tracked = TrackedWindows::default();
         remember_in(
            &mut tracked,
            w1,
            2,
            |w| unsafe { window_is_closed(w) },
            |w| unsafe { retain_window(w) },
         );
         assert_eq!(tracked.active.len(), 1);
         assert_eq!(
            [
               s1[0].load(Ordering::Relaxed),
               s1[1].load(Ordering::Relaxed),
               s1[2].load(Ordering::Relaxed),
            ],
            [2, 2, 2]
         );

         // Simulate GPUI closing w1 (strong count drops to 1).
         s1[0].store(1, Ordering::Relaxed);
         remember_in(
            &mut tracked,
            w2,
            2,
            |w| unsafe { window_is_closed(w) },
            |w| unsafe { retain_window(w) },
         );
         assert_eq!(tracked.active.len(), 1);
         assert!(tracked.active[0] == w2);

         // Adding a third live window at cap=2 evicts oldest live window (w2) into
         // evicted_live, and re-seeing w2 restores it without double-retaining.
         s1[0].store(2, Ordering::Relaxed);
         remember_in(
            &mut tracked,
            w1,
            2,
            |w| unsafe { window_is_closed(w) },
            |w| unsafe { retain_window(w) },
         );
         assert_eq!(tracked.active.len(), 2);
         assert_eq!(s2[0].load(Ordering::Relaxed), 2);
         remember_in(
            &mut tracked,
            w3,
            2,
            |w| unsafe { window_is_closed(w) },
            |w| unsafe { retain_window(w) },
         );
         assert_eq!(tracked.active.len(), 2);
         assert!(tracked.active[0] == w1 && tracked.active[1] == w3);
         assert_eq!(tracked.evicted_live.len(), 1);
         assert!(tracked.evicted_live[0] == w2);

         // Re-seeing evicted live w2 moves it back to active without bumping strong count above 2.
         remember_in(
            &mut tracked,
            w2,
            2,
            |w| unsafe { window_is_closed(w) },
            |w| unsafe { retain_window(w) },
         );
         assert_eq!(s2[0].load(Ordering::Relaxed), 2);
         assert!(tracked.active[0] == w3 && tracked.active[1] == w2);
      }
   }
}
