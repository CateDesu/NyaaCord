//! Desktop Phoenix loader for Linux and Windows.
//!
//! On Unix the constructor runs once the host library is mapped and relocated.
//! Desktop hooks Discord synchronously, from an APC queued by `DllMain` or the
//! constructor, then starts on a thread so startup never runs under the OS
//! loader lock. Plugins come from the bundle stored beside this library when
//! present plus `$PHOENIX_HOME/plugins`.

use std::{
   env,
   panic::{self, AssertUnwindSafe},
   path::PathBuf,
};

use phoenix_runtime::{Error, Plugin, Started, console::Tee};

#[cfg(unix)]
#[used]
#[unsafe(link_section = ".init_array")]
static CONSTRUCTOR: extern "C" fn() = init;

/// # Safety
///
/// Only the Windows loader calls this, under its loader lock.
#[cfg(windows)]
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllMain(
   module: *mut std::ffi::c_void,
   reason: u32,
   _reserved: *mut std::ffi::c_void,
) -> i32 {
   const DLL_PROCESS_ATTACH: u32 = 1;

   #[link(name = "kernel32")]
   unsafe extern "system" {
      fn DisableThreadLibraryCalls(module: *mut std::ffi::c_void) -> i32;
      fn GetCurrentThread() -> *mut std::ffi::c_void;
      fn QueueUserAPC(
         function: unsafe extern "system" fn(usize),
         thread: *mut std::ffi::c_void,
         data: usize,
      ) -> u32;
   }

   // Indexing joins threads, which block on the loader lock DllMain holds
   // until it returns. The injector loads this library from an APC on
   // Discord's suspended main thread, so an APC queued here runs right after
   // LoadLibraryW returns, still before Discord's entry point.
   unsafe extern "system" fn hook(_: usize) {
      desktop();
   }

   if reason == DLL_PROCESS_ATTACH {
      // SAFETY: `module` is the HINSTANCE handed to DllMain.
      unsafe { DisableThreadLibraryCalls(module) };
      // SAFETY: `hook` lives as long as the process and the pseudo handle
      // names the calling thread.
      if unsafe { QueueUserAPC(hook, GetCurrentThread(), 0) } == 0 {
         logging();
         log::error!(
            "phoenix could not queue its hooks: {}",
            std::io::Error::last_os_error()
         );
      }
   }
   1
}

#[cfg(unix)]
extern "C" fn init() {
   #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
   if linux::claim() {
      desktop();
   }
}

/// Hooks Discord before its own code runs, since Desktop Phoenix settles on
/// the access gate and reads its HTTP vtables in its first frames, then starts
/// phoenix on a thread.
#[cfg(any(windows, all(target_os = "linux", target_arch = "x86_64")))]
fn desktop() {
   logging();
   if panic::catch_unwind(|| {
      if env::var_os("SUNBIRD_GATE_ONLY").is_some() {
         match phoenix_runtime_desktop::open_gate_only() {
            Ok(()) => log::info!("SUNBIRD_GATE_ONLY: only the access gate is open"),
            Err(err) => log::error!("phoenix could not open the access gate: {err}"),
         }
         return;
      }
      let started = std::time::Instant::now();
      // SAFETY: the preload constructor and the main thread APC both run before the host entry.
      if let Err(err) = unsafe { phoenix_runtime_desktop::prepare() } {
         log::error!("phoenix could not hook Discord: {err}");
      }
      log::info!("hooked Discord in {:?}", started.elapsed());
      let _ = std::thread::Builder::new()
         .name("sunbird-init".to_owned())
         .spawn(run);
   })
   .is_err()
   {
      log::error!("phoenix panicked while hooking Discord");
   }
}

fn run() {
   // Unwinding out of a constructor aborts the host, so a bug here costs
   // plugins, not the app.
   match panic::catch_unwind(AssertUnwindSafe(|| start(home(), bundled()))) {
      Ok(Ok(started)) => {
         log::info!(
            "phoenix started on {} ({}), plugins: {:?}",
            started.target,
            started
               .build
               .map_or_else(|| "no build ID".to_owned(), |id| id.to_string()),
            started.plugins,
         );
      },
      Ok(Err(err)) => log::error!("phoenix did not start: {err}"),
      Err(_) => log::error!("phoenix panicked while starting"),
   }
}

#[cfg(any(windows, all(target_os = "linux", target_arch = "x86_64")))]
fn start(home: PathBuf, bundled: Vec<Plugin>) -> Result<Started, Error> {
   phoenix_runtime_desktop::start(home, bundled)
}

#[cfg(not(any(windows, all(target_os = "linux", target_arch = "x86_64"))))]
fn start(_home: PathBuf, _bundled: Vec<Plugin>) -> Result<Started, Error> {
   Err(Error::NoTarget)
}

fn home() -> PathBuf {
   if let Some(home) = env::var_os("PHOENIX_HOME").filter(|dir| !dir.is_empty()) {
      return PathBuf::from(home);
   }
   #[cfg(target_os = "linux")]
   {
      // Sits directly under Linux Phoenix's data directory, which holds
      // `app.lock`, `modules/` and `store/<account>/cache.sqlite`, so its
      // parent is the `store` root.
      let data = env::var_os("LIBDISCORD_DATA_DIR")
         .filter(|dir| !dir.is_empty())
         .map_or_else(
            || {
               env::var_os("XDG_DATA_HOME")
                  .filter(|dir| !dir.is_empty())
                  .map(PathBuf::from)
                  .or_else(|| {
                     env::var_os("HOME")
                        .filter(|dir| !dir.is_empty())
                        .map(|home| PathBuf::from(home).join(".local/share"))
                  })
                  .unwrap_or_else(env::temp_dir)
                  .join("discord-phoenix")
            },
            PathBuf::from,
         );
      data.join("sunbird")
   }
   #[cfg(windows)]
   {
      // Sits directly under `%LOCALAPPDATA%\DiscordPhoenix\sunbird` so its
      // parent matches Phoenix's `store/<account>/cache.sqlite` root.
      let base = env::var_os("LOCALAPPDATA")
         .filter(|dir| !dir.is_empty())
         .map_or_else(env::temp_dir, PathBuf::from);
      base.join("DiscordPhoenix").join("sunbird")
   }
}

#[cfg_attr(
   not(any(unix, windows)),
   allow(
      clippy::missing_const_for_fn,
      reason = "unix and windows read a bundle from disk"
   )
)]
fn bundled() -> Vec<Plugin> {
   #[cfg(unix)]
   {
      match unix::read_bundle() {
         Ok(plugins) => plugins,
         Err(err) => {
            log::error!("plugin bundle: {err}");
            Vec::new()
         },
      }
   }
   #[cfg(windows)]
   {
      match windows::read_bundle() {
         Ok(plugins) => plugins,
         Err(err) => {
            log::error!("plugin bundle: {err}");
            Vec::new()
         },
      }
   }
   #[cfg(not(any(unix, windows)))]
   {
      Vec::new()
   }
}

#[cfg(any(unix, windows, test))]
fn parse_bundle(bytes: &[u8]) -> Result<Vec<Plugin>, serde_json::Error> {
   let plugins: std::collections::BTreeMap<String, String> = serde_json::from_slice(bytes)?;
   Ok(plugins
      .into_iter()
      .map(|(name, source)| Plugin { name, source })
      .collect())
}

#[cfg(windows)]
mod windows {
   use std::{
      ffi::{OsString, c_void},
      fs,
      io::ErrorKind,
      os::windows::ffi::OsStringExt,
      path::PathBuf,
      ptr,
   };

   use phoenix_runtime::Plugin;
   use phoenix_sigs::PLUGIN_BUNDLE;

   const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u32 = 0x0000_0002;
   const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x0000_0004;

   #[link(name = "kernel32")]
   unsafe extern "system" {
      fn GetModuleHandleExW(
         flags: u32,
         module_name: *const c_void,
         module: *mut *mut c_void,
      ) -> i32;
      fn GetModuleFileNameW(module: *mut c_void, filename: *mut u16, size: u32) -> u32;
   }

   /// This DLL's path on disk, resolved from `DllMain`'s address.
   fn library_path() -> Option<PathBuf> {
      let mut module: *mut c_void = ptr::null_mut();
      let addr = (super::DllMain as *const ()).cast::<c_void>();
      // SAFETY: `addr` points inside this loaded DLL and `UNCHANGED_REFCOUNT`
      // avoids incrementing the module reference count.
      if unsafe {
         GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            addr,
            &raw mut module,
         )
      } == 0
         || module.is_null()
      {
         return None;
      }

      let mut cap: usize = 260;
      loop {
         let mut buf = vec![0_u16; cap];
         let buf_cap = u32::try_from(buf.len()).unwrap_or(u32::MAX);
         // SAFETY: `module` is this loaded DLL and `buf` holds `buf_cap` UTF-16 units.
         let len = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf_cap) } as usize;
         if len == 0 {
            return None;
         }
         if len < buf.len() {
            return Some(PathBuf::from(OsString::from_wide(&buf[..len])));
         }
         if cap >= 32_768 {
            return None;
         }
         cap = (cap * 2).min(32_768);
      }
   }

   /// Reads [`PLUGIN_BUNDLE`] from beside `phoenix.dll`.
   pub fn read_bundle() -> Result<Vec<Plugin>, String> {
      let Some(path) = library_path() else {
         return Ok(Vec::new());
      };
      let bundle_path = path.with_file_name(PLUGIN_BUNDLE);
      let bytes = match fs::read(&bundle_path) {
         Ok(bytes) => bytes,
         Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
         Err(err) => return Err(format!("{}: {err}", bundle_path.display())),
      };
      super::parse_bundle(&bytes).map_err(|err| format!("{}: {err}", bundle_path.display()))
   }
}

#[cfg(unix)]
mod unix {
   use std::{
      ffi::{CStr, c_void},
      fs,
      io::ErrorKind,
      path::Path,
   };

   use phoenix_runtime::Plugin;
   use phoenix_sigs::PLUGIN_BUNDLE;

   /// This library's path as the dynamic loader opened it.
   pub fn library_path() -> Option<&'static CStr> {
      let mut info = libc::Dl_info {
         dli_fname: std::ptr::null(),
         dli_fbase: std::ptr::null_mut(),
         dli_sname: std::ptr::null(),
         dli_saddr: std::ptr::null_mut(),
      };
      // SAFETY: dladdr fills `info` for an address inside a loaded module.
      if unsafe { libc::dladdr(super::init as *const c_void, &raw mut info) } == 0
         || info.dli_fname.is_null()
      {
         return None;
      }
      // SAFETY: dli_fname is NUL-terminated and lives as long as the module.
      Some(unsafe { CStr::from_ptr(info.dli_fname) })
   }

   pub fn read_bundle() -> misstep::Result<Vec<Plugin>> {
      let Some(path) = library_path() else {
         return Ok(Vec::new());
      };
      let path = path.to_str()?;

      let bytes = match fs::read(Path::new(path).with_file_name(PLUGIN_BUNDLE)) {
         Ok(bytes) => bytes,
         Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
         Err(err) => return Err(err.into()),
      };
      Ok(super::parse_bundle(&bytes)?)
   }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux {
   use std::{env, ffi::OsStr, os::unix::ffi::OsStrExt, path::Path};

   /// The Linux client's executable. `AppRun` is a shell script, so the
   /// preload reaches it and every process it starts.
   const CLIENT: &str = "discord-phoenix";

   /// Whether this process is the client. If so, takes this library out of
   /// `LD_PRELOAD` so the client's children (`discord_media`, the CEF helper,
   /// `xdg-open`) never load it.
   pub fn claim() -> bool {
      let client = std::fs::read_link("/proc/self/exe")
         .is_ok_and(|exe| exe.file_name() == Some(OsStr::new(CLIENT)));
      if client && let Some(path) = super::unix::library_path() {
         unpreload(Path::new(OsStr::from_bytes(path.to_bytes())));
      }
      client
   }

   fn unpreload(ours: &Path) {
      let Some(preload) = env::var_os("LD_PRELOAD") else {
         return;
      };
      let kept = preload
         .as_bytes()
         .split(|byte| matches!(byte, b':' | b' '))
         .filter(|entry| {
            !entry.is_empty() && Path::new(OsStr::from_bytes(entry)).file_name() != ours.file_name()
         })
         .collect::<Vec<_>>()
         .join(&b':');
      // SAFETY: constructors run before `main`, while the loader is the only
      // thread.
      unsafe {
         if kept.is_empty() {
            env::remove_var("LD_PRELOAD");
         } else {
            env::set_var("LD_PRELOAD", OsStr::from_bytes(&kept));
         }
      }
   }
}

fn logging() {
   use std::io::Write as _;

   struct Stderr;

   impl log::Log for Stderr {
      fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
         metadata.level() <= log::Level::Info
      }

      fn log(&self, record: &log::Record<'_>) {
         if self.enabled(record.metadata()) {
            // `eprintln!` panics when stderr is gone, a closed terminal or
            // a broken pipe, and a panic here takes Discord down.
            let _ = writeln!(
               std::io::stderr(),
               "[phoenix {}] {}",
               record.level(),
               record.args()
            );
         }
      }

      fn flush(&self) {}
   }

   if log::set_logger(&Tee(Stderr)).is_ok() {
      log::set_max_level(log::LevelFilter::Info);
   }
}

#[cfg(test)]
mod tests {
   #[test]
   fn parses_bundled_plugin_json() {
      let raw = br#"{"view-raw":"console.log(1)","clear-urls":"console.log(2)"}"#;
      let parsed = super::parse_bundle(raw).expect("valid plugin bundle JSON");
      assert_eq!(parsed.len(), 2);
      assert_eq!(parsed[0].name, "clear-urls");
      assert_eq!(parsed[0].source, "console.log(2)");
      assert_eq!(parsed[1].name, "view-raw");
      assert_eq!(parsed[1].source, "console.log(1)");
   }
}
