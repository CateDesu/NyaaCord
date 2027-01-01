//! Windows PE32+ executable verification, atomic replacement, and rollback.

use std::{
   env,
   fs::{self, File, OpenOptions},
   io::{self, Read, Seek, SeekFrom},
   path::{Component, Path, PathBuf},
   sync::atomic::{AtomicU64, Ordering},
   time::{SystemTime, UNIX_EPOCH},
};

#[cfg(windows)]
use crate::{
   ApplyOutcome,
   github::{Config, ReleaseInfo},
   http,
};
use crate::{Error, sha256, version};

/// Advisory lock filename shared between the launcher and updater in an install directory.
pub const INSTALL_LOCK_FILE: &str = ".client-sync.lock";

#[cfg(windows)]
pub const MAX_EXE_BYTES: u64 = 1024 * 1024 * 1024;
const DOS_HEADER_LEN: usize = 64;
const PE_MIN_HEADER_LEN: usize = 26;
const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
const IMAGE_FILE_DLL: u16 = 0x2000;
const PE32_PLUS_MAGIC: u16 = 0x020B;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Advisory exclusive file lock serializing installs, updates, and rollbacks in one directory.
pub struct UpdateLock {
   file:      File,
   directory: PathBuf,
}

impl UpdateLock {
   /// Creates or opens `.client-sync.lock` in `dir` and acquires an exclusive lock.
   pub fn acquire(dir: &Path) -> Result<Self, Error> {
      let directory = fs::canonicalize(dir).map_err(|source| {
         Error::Io {
            path: dir.to_owned(),
            source,
         }
      })?;
      let path = directory.join(INSTALL_LOCK_FILE);
      let file = OpenOptions::new()
         .read(true)
         .write(true)
         .create(true)
         .truncate(false)
         .open(&path)
         .map_err(|source| Error::Io {
            path: path.clone(),
            source,
         })?;
      file.lock().map_err(|source| Error::Io { path, source })?;
      Ok(Self { file, directory })
   }

   fn check_parent(&self, target: &Path) -> Result<(), Error> {
      let (parent, _) = target_parent_and_name(target)?;
      let directory = fs::canonicalize(&parent).map_err(|source| {
         Error::Io {
            path: parent,
            source,
         }
      })?;
      if self.directory != directory {
         return Err(Error::InvalidExecutable {
            path:   target.to_owned(),
            reason: "update lock belongs to another directory".to_owned(),
         });
      }
      Ok(())
   }
}

impl Drop for UpdateLock {
   fn drop(&mut self) {
      let _ = self.file.unlock();
   }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallUpdateDecision {
   Apply,
   AlreadyCurrent,
   UnknownInstalled,
}

/// Decides whether `target_release_ver` should replace an installed launcher reporting `installed_ver`.
#[must_use]
pub fn check_installed_for_release(
   installed_ver: Option<&str>,
   target_release_ver: &str,
) -> InstallUpdateDecision {
   let Some(inst_raw) = installed_ver.filter(|val| !val.trim().is_empty()) else {
      return InstallUpdateDecision::UnknownInstalled;
   };
   let Some(installed) = version::Version::parse(&version::normalize(inst_raw)) else {
      return InstallUpdateDecision::UnknownInstalled;
   };
   if let Some(target) = version::Version::parse(&version::normalize(target_release_ver))
      && installed >= target
   {
      return InstallUpdateDecision::AlreadyCurrent;
   }
   InstallUpdateDecision::Apply
}

pub(crate) fn parse_version_output(text: &str) -> Option<String> {
   let line = text.lines().next()?.trim();
   let ver = line
      .strip_prefix("NyaaCord ")
      .or_else(|| line.strip_prefix("Nyaacord "))?
      .trim();
   let version = version::normalize(ver);
   (!version.is_empty()).then_some(version)
}

/// Queries `exe --version` without triggering auto-update or flashing a console window.
#[cfg(windows)]
#[must_use]
pub fn query_exe_version(exe: &Path) -> Option<String> {
   parse_version_output(&query_exe_output(exe, "--version")?)
}

#[cfg(any(windows, test))]
fn stable_launcher_version(probe: impl Fn(&str) -> Option<String>) -> Option<String> {
   let version = parse_version_output(&probe("--version")?)?;
   let help = probe("--help")?;
   let mut lines = help.lines();
   let first = lines.next()?;
   if first.starts_with("NyaaCord-Channel:") {
      return (first == "NyaaCord-Channel: stable"
         && !lines.any(|line| line.starts_with("NyaaCord-Channel:")))
      .then_some(version);
   }
   // Legacy releases used both spellings. Require their Stable install and update options.
   let legacy = help.replace("Nyaacord", "NyaaCord");
   (legacy.lines().next()? == "Usage: NyaaCord-x86_64.exe [options] [-- Discord arguments]"
      && !version.ends_with("+canary")
      && !legacy.contains("Canary")
      && !legacy.contains("NyaaCord-Channel:")
      && legacy.contains(r"Install to %LOCALAPPDATA%\NyaaCord and create shortcuts")
      && legacy.contains("--check-update ")
      && legacy.contains("--rollback "))
   .then_some(version)
}

/// A version alone cannot distinguish a custom Canary build from Stable.
#[cfg(windows)]
#[must_use]
pub fn query_stable_version(exe: &Path) -> Option<String> {
   stable_launcher_version(|arg| query_exe_output(exe, arg))
}

#[cfg(windows)]
fn require_stable_launcher(exe: &Path) -> Result<String, Error> {
   query_stable_version(exe).ok_or_else(|| Error::InvalidExecutable {
      path: exe.to_owned(),
      reason: "could not verify a Stable NyaaCord launcher".to_owned(),
   })
}

#[cfg(windows)]
fn query_exe_output(exe: &Path, arg: &str) -> Option<String> {
   use std::{
      os::windows::{
         io::AsRawHandle as _,
         process::CommandExt as _,
      },
      process::{
         Command,
         Stdio,
      },
      time::{
         Duration,
         Instant,
      },
   };

   const CREATE_NO_WINDOW: u32 = 0x0800_0000;

   #[link(name = "kernel32")]
   unsafe extern "system" {
      fn PeekNamedPipe(
         pipe: *mut std::ffi::c_void,
         buffer: *mut std::ffi::c_void,
         size: u32,
         read: *mut u32,
         available: *mut u32,
         left: *mut u32,
      ) -> i32;
   }

   let mut child = Command::new(exe)
      .arg(arg)
      .env("NYAACORD_AUTO_UPDATE", "0")
      .stdin(Stdio::null())
      .stdout(Stdio::piped())
      .stderr(Stdio::null())
      .creation_flags(CREATE_NO_WINDOW)
      .spawn()
      .ok()?;
   let deadline = Instant::now() + Duration::from_secs(10);
   let mut pipe = child.stdout.take()?;
   let mut bytes = Vec::new();
   while let Ok(status) = child.try_wait() {
      // A descendant can retain stdout after the probe exits.
      let mut available = 0;
      // SAFETY: pipe owns a readable handle and available points to a writable
      // DWORD.
      if unsafe {
         PeekNamedPipe(
            pipe.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &raw mut available,
            std::ptr::null_mut(),
         )
      } == 0
         && io::Error::last_os_error().kind() != io::ErrorKind::BrokenPipe
      {
         break;
      }
      if u64::from(available) + bytes.len() as u64 > 4096
         || (&mut pipe)
            .take(u64::from(available))
            .read_to_end(&mut bytes)
            .is_err()
      {
         break;
      }
      if let Some(status) = status {
         return if status.success() {
            String::from_utf8(bytes).ok()
         } else {
            None
         };
      }
      if Instant::now() >= deadline {
         break;
      }
      if available == 0 {
         std::thread::sleep(Duration::from_millis(20));
      }
   }
   let _ = child.kill();
   let _ = child.wait();
   None
}

struct TempFileGuard {
   path: PathBuf,
   armed: bool,
}

impl TempFileGuard {
   const fn new(path: PathBuf) -> Self {
      Self { path, armed: true }
   }

   fn path(&self) -> &Path {
      &self.path
   }

   const fn disarm(&mut self) {
      self.armed = false;
   }
}

impl Drop for TempFileGuard {
   fn drop(&mut self) {
      if self.armed {
         let _ = fs::remove_file(&self.path);
      }
   }
}

/// Returns `<target>.previous` alongside `target`.
#[must_use]
pub fn previous_path(target: &Path) -> PathBuf {
   let mut os = target.as_os_str().to_os_string();
   os.push(".previous");
   PathBuf::from(os)
}

fn unique_temp_path(parent: &Path, name: &str, tag: &str) -> PathBuf {
   let pid = std::process::id();
   let nanos = SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .map_or(0, |d| d.as_nanos());
   let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
   parent.join(format!(".{name}.{tag}.{pid}.{nanos}.{seq}"))
}

fn create_unique_temp_file(
   parent: &Path,
   name: &str,
   tag: &str,
) -> Result<(File, TempFileGuard), Error> {
   for _ in 0..16 {
      let path = unique_temp_path(parent, name, tag).with_added_extension("exe");
      match OpenOptions::new().write(true).create_new(true).open(&path) {
         Ok(file) => return Ok((file, TempFileGuard::new(path))),
         Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {},
         Err(source) => return Err(Error::Io { path, source }),
      }
   }
   Err(Error::Io {
      path: parent.to_path_buf(),
      source: io::Error::new(
         io::ErrorKind::AlreadyExists,
         "could not create unique temporary file",
      ),
   })
}

fn absolutize(path: &Path) -> Result<PathBuf, Error> {
   let joined = if path.is_absolute() {
      path.to_path_buf()
   } else {
      let cwd = env::current_dir().map_err(|source| Error::Io {
         path: path.to_path_buf(),
         source,
      })?;
      cwd.join(path)
   };
   let mut clean = PathBuf::new();
   for comp in joined.components() {
      if comp != Component::CurDir {
         clean.push(comp);
      }
   }
   Ok(clean)
}

fn target_parent_and_name(target: &Path) -> Result<(PathBuf, String), Error> {
   let name = target
      .file_name()
      .and_then(|n| n.to_str())
      .filter(|n| !n.is_empty())
      .ok_or_else(|| Error::InvalidExecutable {
         path: target.to_path_buf(),
         reason: "target path has no valid file name".to_owned(),
      })?
      .to_owned();

   let parent = match target.parent() {
      Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
      _ => PathBuf::from("."),
   };
   Ok((parent, name))
}

#[cfg(windows)]
fn probe_writable(parent: &Path, name: &str, target: &Path) -> Result<(), Error> {
   for _ in 0..16 {
      let probe = unique_temp_path(parent, name, "probe");
      match OpenOptions::new().write(true).create_new(true).open(&probe) {
         Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            return Ok(());
         },
         Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {},
         Err(source) => {
            return Err(Error::NotWritable {
               path: target.to_path_buf(),
               source,
            });
         },
      }
   }
   Err(Error::NotWritable {
      path: target.to_path_buf(),
      source: io::Error::new(
         io::ErrorKind::AlreadyExists,
         "could not create unique writability probe",
      ),
   })
}

fn cleanup_stale_files(parent: &Path, name: &str) {
   let prefix = format!(".{name}.stale.");
   let Ok(entries) = fs::read_dir(parent) else {
      return;
   };
   for entry in entries.flatten() {
      if entry
         .file_name()
         .to_str()
         .and_then(|file| file.strip_prefix(&prefix))
         .is_some_and(|suffix| {
            suffix.split('.').count() == 3
               && suffix
                  .split('.')
                  .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
         })
      {
         let _ = fs::remove_file(entry.path());
      }
   }
}

fn verify_pe64_headers(path: &Path, size: u64) -> Result<(), Error> {
   let mut file = File::open(path).map_err(|source| Error::Io {
      path: path.to_path_buf(),
      source,
   })?;

   let mut dos = [0_u8; DOS_HEADER_LEN];
   file
      .read_exact(&mut dos)
      .map_err(|_| Error::InvalidExecutable {
         path: path.to_path_buf(),
         reason: "file is smaller than DOS header".to_owned(),
      })?;
   if &dos[0..2] != b"MZ" {
      return Err(Error::InvalidExecutable {
         path: path.to_path_buf(),
         reason: "missing MZ header".to_owned(),
      });
   }

   let pe_offset = u64::from(u32::from_le_bytes([dos[60], dos[61], dos[62], dos[63]]));
   if pe_offset < DOS_HEADER_LEN as u64
      || pe_offset
         .checked_add(PE_MIN_HEADER_LEN as u64)
         .is_none_or(|end| end > size)
   {
      return Err(Error::InvalidExecutable {
         path: path.to_path_buf(),
         reason: format!("invalid PE header offset {pe_offset}"),
      });
   }

   file
      .seek(SeekFrom::Start(pe_offset))
      .map_err(|source| Error::Io {
         path: path.to_path_buf(),
         source,
      })?;
   let mut pe = [0_u8; PE_MIN_HEADER_LEN];
   file
      .read_exact(&mut pe)
      .map_err(|_| Error::InvalidExecutable {
         path: path.to_path_buf(),
         reason: "truncated PE header".to_owned(),
      })?;

   if &pe[0..4] != b"PE\0\0" {
      return Err(Error::InvalidExecutable {
         path: path.to_path_buf(),
         reason: "missing PE signature".to_owned(),
      });
   }

   let machine = u16::from_le_bytes([pe[4], pe[5]]);
   if machine != IMAGE_FILE_MACHINE_AMD64 {
      return Err(Error::InvalidExecutable {
         path: path.to_path_buf(),
         reason: format!("unsupported COFF machine {machine:#06X}, expected x86-64 (0x8664)"),
      });
   }

   let opt_size = u16::from_le_bytes([pe[20], pe[21]]);
   if opt_size < 2
      || pe_offset
         .checked_add(24)
         .and_then(|off| off.checked_add(u64::from(opt_size)))
         .is_none_or(|end| end > size)
   {
      return Err(Error::InvalidExecutable {
         path: path.to_path_buf(),
         reason: format!("invalid PE optional header size {opt_size}"),
      });
   }

   let characteristics = u16::from_le_bytes([pe[22], pe[23]]);
   if (characteristics & IMAGE_FILE_DLL) != 0 {
      return Err(Error::InvalidExecutable {
         path: path.to_path_buf(),
         reason: "file is a DLL, expected an executable".to_owned(),
      });
   }

   let opt_magic = u16::from_le_bytes([pe[24], pe[25]]);
   if opt_magic != PE32_PLUS_MAGIC {
      return Err(Error::InvalidExecutable {
         path: path.to_path_buf(),
         reason: format!("unsupported PE optional header magic {opt_magic:#06X}, expected 0x020B"),
      });
   }

   Ok(())
}

/// Verifies a Windows PE32+ x86-64 executable header, plus optional size and SHA-256.
pub fn verify_pe64(
   path: &Path,
   expected_size: Option<u64>,
   expected_sha256: Option<&str>,
) -> Result<(), Error> {
   let meta = fs::metadata(path).map_err(|source| Error::Io {
      path: path.to_path_buf(),
      source,
   })?;
   if !meta.is_file() {
      return Err(Error::InvalidExecutable {
         path: path.to_path_buf(),
         reason: "not a regular file".to_owned(),
      });
   }

   let size = meta.len();
   if size == 0 {
      return Err(Error::InvalidExecutable {
         path: path.to_path_buf(),
         reason: "file is empty".to_owned(),
      });
   }
   if let Some(expected) = expected_size
      && size != expected
   {
      return Err(Error::SizeMismatch {
         expected,
         actual: size,
      });
   }

   verify_pe64_headers(path, size)?;

   if let Some(expected_raw) = expected_sha256 {
      let expected = sha256::normalize_hex(expected_raw).ok_or_else(|| Error::InvalidChecksum {
         value: expected_raw.to_owned(),
      })?;
      let actual = sha256::sha256_file(path)?;
      if actual != expected {
         return Err(Error::ChecksumMismatch { expected, actual });
      }
   }

   Ok(())
}

/// Moves an existing `target` to `<target>.previous` and moves `staged` into `target`.
///
/// Renaming a running `.exe` within its directory succeeds on Windows even when overwriting it
/// would fail. Keep the previous backup until both moves have succeeded.
#[cfg_attr(
   not(any(windows, test)),
   allow(dead_code, reason = "used by Windows apply_update and host tests")
)]
pub(crate) fn replace_exe_with_backup(
   staged: &Path,
   target: &Path,
) -> Result<Option<PathBuf>, Error> {
   let (parent, name) = target_parent_and_name(target)?;
   cleanup_stale_files(&parent, &name);

   let target_exists = fs::symlink_metadata(target).is_ok();
   if !target_exists {
      fs::rename(staged, target).map_err(|source| Error::Io {
         path: target.to_path_buf(),
         source,
      })?;
      return Ok(None);
   }

   let prev = previous_path(target);
   let displaced_prev = match fs::symlink_metadata(&prev) {
      Ok(meta) if meta.is_file() => {
         let stale = unique_temp_path(&parent, &name, "stale");
         fs::rename(&prev, &stale).map_err(|source| Error::Io {
            path: prev.clone(),
            source,
         })?;
         Some(stale)
      },
      Ok(_) => {
         return Err(Error::InvalidExecutable {
            path: prev,
            reason: "backup is not a regular file".to_owned(),
         });
      },
      Err(err) if err.kind() == io::ErrorKind::NotFound => None,
      Err(source) => return Err(Error::Io { path: prev, source }),
   };

   if let Err(source) = fs::rename(target, &prev) {
      if let Some(stale) = displaced_prev {
         let _ = fs::rename(stale, &prev);
      }
      return Err(Error::Io { path: prev, source });
   }

   if let Err(source) = fs::rename(staged, target) {
      if fs::rename(&prev, target).is_ok()
         && let Some(stale) = displaced_prev
      {
         let _ = fs::rename(stale, &prev);
      }
      return Err(Error::Io {
         path: target.to_path_buf(),
         source,
      });
   }

   if let Some(stale) = displaced_prev {
      let _ = fs::remove_file(stale);
   }
   Ok(Some(prev))
}

/// Restores `target` from `<target>.previous` while the caller already holds `UpdateLock`.
pub fn rollback_exe_locked(lock: &UpdateLock, target: &Path) -> Result<PathBuf, Error> {
   let target = resolve_target_path(target)?;
   lock.check_parent(&target)?;
   let prev = previous_path(&target);
   match fs::symlink_metadata(&prev) {
      Ok(meta) if meta.is_file() => {},
      Ok(_) => {
         return Err(Error::InvalidExecutable {
            path: prev,
            reason: "backup is not a regular file".to_owned(),
         });
      },
      Err(err) if err.kind() == io::ErrorKind::NotFound => {
         return Err(Error::NoPrevious { path: prev });
      },
      Err(source) => return Err(Error::Io { path: prev, source }),
   }

   let (parent, name) = target_parent_and_name(&target)?;
   cleanup_stale_files(&parent, &name);

   let (mut output, mut rb_guard) = create_unique_temp_file(&parent, &name, "rb")?;
   let mut input = File::open(&prev).map_err(|source| Error::Io {
      path: prev.clone(),
      source,
   })?;
   io::copy(&mut input, &mut output).map_err(|source| Error::Io {
      path: rb_guard.path().to_path_buf(),
      source,
   })?;
   output.sync_all().map_err(|source| Error::Io {
      path: rb_guard.path().to_path_buf(),
      source,
   })?;
   drop(output);
   drop(input);
   verify_pe64(rb_guard.path(), None, None)?;
   #[cfg(windows)]
   require_stable_launcher(rb_guard.path())?;

   if fs::symlink_metadata(&target).is_ok() {
      let stale = unique_temp_path(&parent, &name, "stale");
      fs::rename(&target, &stale).map_err(|source| Error::Io {
         path: target.clone(),
         source,
      })?;
      if let Err(source) = fs::rename(rb_guard.path(), &target) {
         let _ = fs::rename(&stale, &target);
         return Err(Error::Io {
            path: target,
            source,
         });
      }
      rb_guard.disarm();
      let _ = fs::remove_file(&stale);
   } else {
      fs::rename(rb_guard.path(), &target).map_err(|source| Error::Io {
         path: target,
         source,
      })?;
      rb_guard.disarm();
   }

   Ok(prev)
}

/// Acquires `UpdateLock` and restores `target` from `<target>.previous` while keeping `.previous` intact.
pub fn rollback_exe(target: &Path) -> Result<PathBuf, Error> {
   let target = resolve_target_path(target)?;
   let (parent, _) = target_parent_and_name(&target)?;
   let lock = UpdateLock::acquire(&parent)?;
   rollback_exe_locked(&lock, &target)
}

fn resolve_target_path(target: &Path) -> Result<PathBuf, Error> {
   let abs = absolutize(target)?;
   match fs::symlink_metadata(&abs) {
      Ok(meta) if meta.file_type().is_symlink() => {
         let real = fs::canonicalize(&abs).map_err(|source| Error::InvalidExecutable {
            path: target.to_path_buf(),
            reason: format!("target symlink cannot be resolved: {source}"),
         })?;
         let real_meta = fs::metadata(&real).map_err(|source| Error::Io {
            path: real.clone(),
            source,
         })?;
         if !real_meta.is_file() {
            return Err(Error::InvalidExecutable {
               path: target.to_path_buf(),
               reason: "target symlink does not point to a regular file".to_owned(),
            });
         }
         Ok(real)
      },
      Ok(meta) if !meta.is_file() => Err(Error::InvalidExecutable {
         path: target.to_path_buf(),
         reason: "target exists and is not a regular file".to_owned(),
      }),
      Ok(_) => Ok(abs),
      Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(abs),
      Err(source) => Err(Error::Io {
         path: target.to_path_buf(),
         source,
      }),
   }
}

/// Downloads, verifies, backs up, and atomically replaces a Windows `.exe` while
/// the caller already holds `UpdateLock` for `target`'s parent directory.
#[cfg(windows)]
pub fn apply_update_locked(
   lock: &UpdateLock,
   release: &ReleaseInfo,
   target: &Path,
   config: &Config,
   on_progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<ApplyOutcome, Error> {
   let target = resolve_target_path(target)?;
   lock.check_parent(&target)?;
   let expected_sha =
      sha256::normalize_hex(&release.sha256).ok_or_else(|| Error::InvalidChecksum {
         value: release.sha256.clone(),
      })?;
   let _ = http::validate_url(&release.download_url)?;

   let (parent, name) = target_parent_and_name(&target)?;
   if !parent.exists() {
      fs::create_dir_all(&parent).map_err(|source| Error::NotWritable {
         path: target.clone(),
         source,
      })?;
   }
   probe_writable(&parent, &name, &target)?;

   let (mut file, mut new_guard) = create_unique_temp_file(&parent, &name, "new")?;
   let download = {
      let opts = http::DownloadOptions {
         url: &release.download_url,
         headers: &[],
         max_bytes: MAX_EXE_BYTES,
         connect_timeout_ms: config.connect_timeout_ms,
         stall_timeout_secs: config.stall_timeout_secs,
      };
      let res = http::download_into_file(&opts, &mut file, new_guard.path(), on_progress);
      drop(file);
      res?
   };

   if release.size > 0 && download.bytes != release.size {
      return Err(Error::SizeMismatch {
         expected: release.size,
         actual: download.bytes,
      });
   }
   if download.sha256 != expected_sha {
      return Err(Error::ChecksumMismatch {
         expected: expected_sha,
         actual: download.sha256,
      });
   }

   let expected_size = (release.size > 0).then_some(release.size);
   verify_pe64(new_guard.path(), expected_size, None)?;
   let expected_ver = crate::version::normalize(&release.version);
   let version = require_stable_launcher(new_guard.path())?;
   if version != expected_ver {
      return Err(Error::InvalidExecutable {
         path:   target,
         reason: format!("expected NyaaCord {expected_ver}, downloaded launcher reported {version}"),
      });
   }

   if fs::metadata(&target).is_ok_and(|meta| meta.len() == download.bytes)
      && sha256::sha256_file(&target)? == expected_sha
   {
      let prev = previous_path(&target);
      return Ok(ApplyOutcome {
         target,
         previous: prev.is_file().then_some(prev),
         version: release.version.clone(),
      });
   }
   // Recheck after the download, including forced and background updates.
   if target.try_exists().map_err(|source| Error::Io {
      path: target.clone(),
      source,
   })? {
      require_stable_launcher(&target)?;
   }
   let previous = replace_exe_with_backup(new_guard.path(), &target)?;
   new_guard.disarm();

   Ok(ApplyOutcome {
      target,
      previous,
      version: release.version.clone(),
   })
}

/// Acquires `UpdateLock`, checks the live installed launcher version, and applies a Windows `.exe` update.
#[cfg(windows)]
pub fn apply_update(
   release: &ReleaseInfo,
   target: &Path,
   config: &Config,
   on_progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<ApplyOutcome, Error> {
   let target = resolve_target_path(target)?;
   let (parent, _) = target_parent_and_name(&target)?;
   if !parent.exists() {
      fs::create_dir_all(&parent).map_err(|source| Error::NotWritable {
         path: target.clone(),
         source,
      })?;
   }
   let lock = UpdateLock::acquire(&parent)?;
   if target.is_file() {
      let live_ver = query_stable_version(&target);
      match check_installed_for_release(live_ver.as_deref(), &release.version) {
         InstallUpdateDecision::AlreadyCurrent => {
            return Ok(ApplyOutcome {
               target,
               previous: None,
               version: live_ver.unwrap_or_else(|| release.version.clone()),
            });
         },
         InstallUpdateDecision::UnknownInstalled => {
            return Err(Error::InvalidExecutable {
               path: target,
               reason: "could not verify the installed Stable NyaaCord version".to_owned(),
            });
         },
         InstallUpdateDecision::Apply => {},
      }
   }
   apply_update_locked(&lock, release, &target, config, on_progress)
}

#[cfg(test)]
mod tests {
   use super::*;

   fn build_fake_pe64(payload: &[u8]) -> Vec<u8> {
      const PE_OFFSET: u32 = 0x80;
      const OPT_SIZE: u16 = 112;
      let pe_offset = PE_OFFSET as usize;
      let total_header = pe_offset + 24 + usize::from(OPT_SIZE);
      let mut buf = vec![0_u8; total_header];
      buf[0..2].copy_from_slice(b"MZ");
      buf[60..64].copy_from_slice(&PE_OFFSET.to_le_bytes());
      buf[pe_offset..pe_offset + 4].copy_from_slice(b"PE\0\0");
      buf[pe_offset + 4..pe_offset + 6].copy_from_slice(&IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
      buf[pe_offset + 20..pe_offset + 22].copy_from_slice(&OPT_SIZE.to_le_bytes());
      buf[pe_offset + 22..pe_offset + 24].copy_from_slice(&0x0022_u16.to_le_bytes());
      buf[pe_offset + 24..pe_offset + 26].copy_from_slice(&PE32_PLUS_MAGIC.to_le_bytes());
      buf.extend_from_slice(payload);
      buf
   }

   #[test]
   fn verifies_pe64_and_rejects_bad_headers() {
      let dir = env::temp_dir().join(format!(
         "phoenix-pe-test-{}-{}",
         std::process::id(),
         TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
      ));
      fs::create_dir_all(&dir).expect("create temp dir");

      let good = build_fake_pe64(b"nyaacord-v1");
      let mut hasher = sha256::Hasher::new();
      hasher.update(&good);
      let good_sha = hasher.finalize_hex();
      let good_path = dir.join("good.exe");
      fs::write(&good_path, &good).expect("write good pe");

      verify_pe64(&good_path, Some(good.len() as u64), Some(&good_sha))
         .expect("valid PE64 should pass");

      assert!(matches!(
         verify_pe64(&good_path, Some(123), None),
         Err(Error::SizeMismatch { .. })
      ));
      assert!(matches!(
         verify_pe64(&good_path, None, Some(&"0".repeat(64))),
         Err(Error::ChecksumMismatch { .. })
      ));

      let mut bad_mz = good.clone();
      bad_mz[0] = b'X';
      let bad_mz_path = dir.join("bad_mz.exe");
      fs::write(&bad_mz_path, &bad_mz).expect("write bad mz");
      assert!(matches!(
         verify_pe64(&bad_mz_path, None, None),
         Err(Error::InvalidExecutable { .. })
      ));

      let mut bad_machine = good.clone();
      bad_machine[0x80 + 4..0x80 + 6].copy_from_slice(&0x014C_u16.to_le_bytes());
      let bad_machine_path = dir.join("bad_machine.exe");
      fs::write(&bad_machine_path, &bad_machine).expect("write bad machine");
      assert!(matches!(
         verify_pe64(&bad_machine_path, None, None),
         Err(Error::InvalidExecutable { .. })
      ));

      let mut bad_opt = good.clone();
      bad_opt[0x80 + 24..0x80 + 26].copy_from_slice(&0x010B_u16.to_le_bytes());
      let bad_opt_path = dir.join("bad_opt.exe");
      fs::write(&bad_opt_path, &bad_opt).expect("write bad opt");
      assert!(matches!(
         verify_pe64(&bad_opt_path, None, None),
         Err(Error::InvalidExecutable { .. })
      ));

      let mut dll = good;
      dll[0x80 + 22..0x80 + 24].copy_from_slice(&0x2022_u16.to_le_bytes());
      let dll_path = dir.join("lib.dll");
      fs::write(&dll_path, &dll).expect("write dll");
      assert!(matches!(
         verify_pe64(&dll_path, None, None),
         Err(Error::InvalidExecutable { .. })
      ));

      let _ = fs::remove_dir_all(&dir);
   }

   #[test]
   fn replaces_and_rolls_back_pe64_with_backup() {
      let dir = env::temp_dir().join(format!(
         "phoenix-pe-swap-{}-{}",
         std::process::id(),
         TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
      ));
      fs::create_dir_all(&dir).expect("create temp dir");

      let target = dir.join("NyaaCord.exe");
      let staged = dir.join(".NyaaCord.exe.new");
      let v1 = build_fake_pe64(b"exe-v1");
      let v2 = build_fake_pe64(b"exe-v2-updated");
      fs::write(&target, &v1).expect("write v1");
      fs::write(&staged, &v2).expect("write v2");

      let personal = dir.join(".NyaaCord.exe.stale.saved-copy");
      fs::write(&personal, b"saved").expect("write personal backup");
      let prev = replace_exe_with_backup(&staged, &target).expect("replace");
      assert_eq!(fs::read(&personal).unwrap(), b"saved");
      assert_eq!(prev, Some(previous_path(&target)));
      assert_eq!(fs::read(&target).expect("read target"), v2);
      assert_eq!(fs::read(previous_path(&target)).expect("read prev"), v1);

      assert!(replace_exe_with_backup(&staged, &target).is_err());
      assert_eq!(fs::read(&target).expect("target after failed swap"), v2);
      assert_eq!(
         fs::read(previous_path(&target)).expect("backup after failed swap"),
         v1
      );

      #[cfg(unix)]
      {
         let alias_dir = dir.join("shortcuts");
         fs::create_dir(&alias_dir).expect("create shortcut dir");
         let alias = alias_dir.join("NyaaCord.exe");
         std::os::unix::fs::symlink(&target, &alias).expect("create alias");
         assert_eq!(
            rollback_exe(&alias).expect("rollback via alias"),
            previous_path(&target)
         );
         assert!(alias.is_symlink());
         assert!(dir.join(INSTALL_LOCK_FILE).is_file());
         assert!(!alias_dir.join(INSTALL_LOCK_FILE).exists());
      }
      if cfg!(windows) {
         // A synthetic header cannot answer the launcher probes.
         assert!(rollback_exe(&target).is_err());
         assert_eq!(fs::read(&target).unwrap(), v2);
      } else {
         let restored_from = rollback_exe(&target).expect("rollback");
         assert_eq!(restored_from, previous_path(&target));
         assert_eq!(fs::read(&target).expect("read rolled back"), v1);
      }
      assert!(previous_path(&target).exists());

      #[cfg(unix)]
      {
         let prev = previous_path(&target);
         fs::remove_file(&prev).expect("remove prev");
         std::os::unix::fs::symlink(&target, &prev).expect("symlink prev");
         assert!(matches!(
            rollback_exe(&target),
            Err(Error::InvalidExecutable { .. })
         ));
      }

      let _ = fs::remove_dir_all(&dir);
   }

   #[test]
   fn checks_installed_version_for_release() {
      assert_eq!(
         check_installed_for_release(Some("0.2.1"), "0.2.2"),
         InstallUpdateDecision::Apply
      );
      assert_eq!(
         check_installed_for_release(Some("0.2.2"), "0.2.2"),
         InstallUpdateDecision::AlreadyCurrent
      );
      assert_eq!(
         check_installed_for_release(Some("0.2.3"), "0.2.2"),
         InstallUpdateDecision::AlreadyCurrent
      );
      assert_eq!(
         check_installed_for_release(Some("v0.2.2"), "v0.2.2"),
         InstallUpdateDecision::AlreadyCurrent
      );
      assert_eq!(
         check_installed_for_release(None, "0.2.2"),
         InstallUpdateDecision::UnknownInstalled
      );
      assert_eq!(
         check_installed_for_release(Some("   "), "0.2.2"),
         InstallUpdateDecision::UnknownInstalled
      );
      assert_eq!(
         check_installed_for_release(Some("not-semver"), "0.2.2"),
         InstallUpdateDecision::UnknownInstalled
      );
      assert_eq!(
         check_installed_for_release(Some("0.2.1"), "not-semver"),
         InstallUpdateDecision::Apply
      );
   }

   #[test]
   fn update_lock_and_locked_rollback_preserve_previous() {
      let dir = env::temp_dir().join(format!(
         "phoenix-pe-lock-{}-{}",
         std::process::id(),
         TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
      ));
      fs::create_dir_all(&dir).expect("create temp dir");

      let target = dir.join("NyaaCord.exe");
      let staged = dir.join(".NyaaCord.exe.new");
      let v1 = build_fake_pe64(b"exe-v1");
      let v2 = build_fake_pe64(b"exe-v2");
      fs::write(&target, &v1).expect("write v1");
      fs::write(&staged, &v2).expect("write v2");

      {
         let lock = UpdateLock::acquire(&dir).expect("acquire lock");
         assert!(dir.join(INSTALL_LOCK_FILE).is_file());
         let prev = replace_exe_with_backup(&staged, &target).expect("replace under lock");
         assert_eq!(prev, Some(previous_path(&target)));
         assert_eq!(fs::read(&target).expect("read v2"), v2);

         let other = dir.join("other");
         fs::create_dir(&other).unwrap();
         let other_lock = UpdateLock::acquire(&other).unwrap();
         assert!(matches!(
            rollback_exe_locked(&other_lock, &target),
            Err(Error::InvalidExecutable { .. })
         ));
         assert_eq!(fs::read(&target).unwrap(), v2);

         if cfg!(windows) {
            assert!(rollback_exe_locked(&lock, &target).is_err());
            assert_eq!(fs::read(&target).unwrap(), v2);
         } else {
            let restored = rollback_exe_locked(&lock, &target).expect("rollback under lock");
            assert_eq!(restored, previous_path(&target));
            assert_eq!(fs::read(&target).expect("read restored v1"), v1);
         }
         assert_eq!(fs::read(previous_path(&target)).expect("read prev"), v1);
      }

      let _relock = UpdateLock::acquire(&dir).expect("re-acquire lock");
      let _ = fs::remove_dir_all(&dir);
   }

   #[test]
   fn stable_launcher_requires_positive_channel_evidence() {
      let legacy = r"Usage: NyaaCord-x86_64.exe [options] [-- Discord arguments]
  --install-only        Install to %LOCALAPPDATA%\NyaaCord and create shortcuts without launching
  --check-update        Check GitHub Releases for a newer NyaaCord release
  --rollback            Restore the previous NyaaCord backup";
      let probe = |help: Option<&str>| {
         stable_launcher_version(|arg| match arg {
            "--version" => Some("NyaaCord 0.2.18".into()),
            "--help" => help.map(str::to_owned),
            _ => unreachable!(),
         })
      };
      assert_eq!(probe(Some(legacy)).as_deref(), Some("0.2.18"));
      assert!(probe(Some(&legacy.replace("NyaaCord", "Nyaacord"))).is_some());
      for channel in ["canary", "unknown", "stable"] {
         let output = format!("NyaaCord-Channel: {channel}\r\n{legacy}");
         assert_eq!(probe(Some(&output)).is_some(), channel == "stable");
      }
      let conflicting = "NyaaCord-Channel: stable\nNyaaCord-Channel: canary";
      assert_eq!(probe(Some(conflicting)), None);
      assert_eq!(probe(None), None);
      assert_eq!(probe(Some("NyaaCord 0.2.18")), None);
      assert_eq!(probe(Some(&format!("{legacy}\nWindows Canary"))), None);
      assert_eq!(stable_launcher_version(|_| None), None);
   }

   #[test]
   fn parses_current_and_legacy_version_prefixes() {
      assert_eq!(
         parse_version_output("Nyaacord 0.2.2\r\n"),
         Some("0.2.2".to_owned())
      );
      assert_eq!(
         parse_version_output("NyaaCord 0.2.1\n"),
         Some("0.2.1".to_owned())
      );
      assert_eq!(parse_version_output("Other 0.2.2\n"), None);
      assert_eq!(parse_version_output("NyaaCord v\n"), None);
   }
}
