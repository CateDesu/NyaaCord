//! `AppImage` verification, atomic replacement, rollback, and relaunch watchdog.

use std::{
   env,
   ffi::OsStr,
   fs::{
      self,
      File,
      OpenOptions,
      Permissions,
   },
   io::{
      self,
      Read,
      Seek,
      SeekFrom,
      Write,
   },
   os::unix::{
      ffi::OsStrExt,
      fs::{
         MetadataExt,
         OpenOptionsExt,
         PermissionsExt,
      },
      io::AsRawFd,
      process::CommandExt,
   },
   path::{
      Component,
      Path,
      PathBuf,
   },
   process::{
      Command,
      Stdio,
   },
   sync::atomic::{
      AtomicU64,
      Ordering,
   },
   thread,
   time::{
      Duration,
      Instant,
      SystemTime,
      UNIX_EPOCH,
   },
};

use crate::{
   ApplyOutcome,
   Error,
   github::{
      Config,
      ReleaseInfo,
   },
   http,
   sha256,
};

pub const MAX_APPIMAGE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CAPTURE_BYTES: u64 = 4096;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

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

fn has_mount_component(path: &Path) -> bool {
   path.components().any(|comp| {
      matches!(
         comp,
         Component::Normal(name) if name.as_encoded_bytes().starts_with(b".mount_")
      )
   })
}

fn has_normal_component(path: &Path) -> bool {
   path
      .components()
      .any(|comp| matches!(comp, Component::Normal(_)))
}

fn path_inside_appdirs(path: &Path, appdirs: &[PathBuf]) -> bool {
   appdirs
      .iter()
      .any(|dir| has_normal_component(dir) && path.starts_with(dir))
}

fn normalize_appdirs(raw_dirs: &[PathBuf]) -> Vec<PathBuf> {
   let mut dirs = Vec::new();
   for raw in raw_dirs {
      if raw.as_os_str().is_empty() {
         continue;
      }
      if has_normal_component(raw) {
         dirs.push(raw.clone());
      }
      if let Ok(canon) = fs::canonicalize(raw)
         && has_normal_component(&canon)
         && !dirs.contains(&canon)
      {
         dirs.push(canon);
      }
   }
   dirs
}

fn env_appdirs() -> Vec<PathBuf> {
   let mut raw = Vec::new();
   for var in ["APPDIR", "NYAACORD_APPDIR"] {
      if let Some(val) = env::var_os(var)
         && !val.is_empty()
      {
         raw.push(PathBuf::from(val));
      }
   }
   raw
}

fn is_mount_path_with_appdirs(path: &Path, raw_appdirs: &[PathBuf]) -> bool {
   let appdirs = normalize_appdirs(raw_appdirs);
   let check =
      |candidate: &Path| has_mount_component(candidate) || path_inside_appdirs(candidate, &appdirs);

   if check(path) {
      return true;
   }

   let abs = if path.is_absolute() {
      path.to_path_buf()
   } else if let Ok(cwd) = env::current_dir() {
      cwd.join(path)
   } else {
      path.to_path_buf()
   };
   if check(&abs) {
      return true;
   }

   if let Ok(canon) = fs::canonicalize(&abs)
      && check(&canon)
   {
      return true;
   }

   for ancestor in abs.ancestors().skip(1) {
      if ancestor.as_os_str().is_empty() {
         continue;
      }
      if let Ok(canon) = fs::canonicalize(ancestor) {
         return check(&canon);
      }
   }
   false
}

/// Returns true if `path` resides inside an `AppImage` mount directory or active `APPDIR`.
#[must_use]
pub fn is_mount_path(path: &Path) -> bool {
   is_mount_path_with_appdirs(path, &env_appdirs())
}

fn ensure_not_mount_path(target: &Path) -> Result<(), Error> {
   if is_mount_path(target) {
      return Err(Error::MountPath {
         path: target.to_path_buf(),
      });
   }
   Ok(())
}

fn resolve_target_path(target: &Path) -> Result<PathBuf, Error> {
   ensure_not_mount_path(target)?;
   let abs = absolutize(target)?;
   ensure_not_mount_path(&abs)?;

   match fs::symlink_metadata(&abs) {
      Ok(meta) if meta.file_type().is_symlink() => {
         let real = fs::canonicalize(&abs).map_err(|source| Error::InvalidAppImage {
            path: target.to_path_buf(),
            reason: format!("target symlink cannot be resolved: {source}"),
         })?;
         ensure_not_mount_path(&real)?;
         let real_meta = fs::metadata(&real).map_err(|source| Error::Io {
            path: real.clone(),
            source,
         })?;
         if !real_meta.is_file() {
            return Err(Error::InvalidAppImage {
               path: target.to_path_buf(),
               reason: "target symlink does not point to a regular file".to_owned(),
            });
         }
         Ok(real)
      },
      Ok(meta) if !meta.is_file() => Err(Error::InvalidAppImage {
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

fn target_parent_and_name(target: &Path) -> Result<(PathBuf, String), Error> {
   let name = target
      .file_name()
      .and_then(|n| n.to_str())
      .filter(|n| !n.is_empty())
      .ok_or_else(|| Error::InvalidAppImage {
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

fn sync_dir(dir: &Path) {
   if let Ok(handle) = File::open(dir) {
      let _ = handle.sync_all();
   }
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
   mode: u32,
) -> Result<(File, TempFileGuard), Error> {
   for _ in 0..16 {
      let path = unique_temp_path(parent, name, tag);
      match OpenOptions::new()
         .write(true)
         .create_new(true)
         .mode(mode)
         .open(&path)
      {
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

fn hardlink_or_copy_to_temp(
   src: &Path,
   parent: &Path,
   name: &str,
   tag: &str,
) -> Result<TempFileGuard, Error> {
   for _ in 0..16 {
      let dst = unique_temp_path(parent, name, tag);
      match fs::hard_link(src, &dst) {
         Ok(()) => return Ok(TempFileGuard::new(dst)),
         Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {},
         Err(_) => return copy_to_temp(src, parent, name, tag),
      }
   }
   Err(Error::Io {
      path: parent.to_path_buf(),
      source: io::Error::new(
         io::ErrorKind::AlreadyExists,
         "could not create unique temporary backup file",
      ),
   })
}

fn copy_to_temp(
   src: &Path,
   parent: &Path,
   name: &str,
   tag: &str,
) -> Result<TempFileGuard, Error> {
   let mut input = File::open(src).map_err(|source| Error::Io {
      path: src.to_path_buf(),
      source,
   })?;
   let (mut output, guard) = create_unique_temp_file(parent, name, tag, 0o755)?;
   io::copy(&mut input, &mut output).map_err(|source| Error::Io {
      path: guard.path().to_path_buf(),
      source,
   })?;
   output.sync_all().map_err(|source| Error::Io {
      path: guard.path().to_path_buf(),
      source,
   })?;
   Ok(guard)
}

fn kill_child_group(child: &mut std::process::Child) {
   if let Ok(pgid) = libc::pid_t::try_from(child.id())
      && pgid > 0
   {
      // SAFETY: `child` called `setpgid(0, 0)` in `pre_exec`, so `-pgid` targets only its group.
      unsafe {
         libc::kill(-pgid, libc::SIGKILL);
      }
   }
   let _ = child.kill();
   let _ = child.wait();
}

fn drain_pipe(
   pipe: Option<&mut (impl AsRawFd + Read)>,
   bytes: &mut Vec<u8>,
   limit: u64,
) -> io::Result<bool> {
   let pipe = pipe.ok_or_else(|| io::Error::other("missing output pipe"))?;
   let mut available = 0_i32;
   // A helper can inherit the pipe and keep it open after the runtime exits.
   // SAFETY: the descriptor is live and FIONREAD writes a single integer.
   if unsafe { libc::ioctl(pipe.as_raw_fd(), libc::FIONREAD, &raw mut available) } < 0 {
      return Err(io::Error::last_os_error());
   }
   let count = u64::try_from(available).unwrap_or_default();
   let mut pending = pipe.take(count);
   let remaining = limit.saturating_sub(bytes.len() as u64);
   (&mut pending).take(remaining).read_to_end(bytes)?;
   io::copy(&mut pending, &mut io::sink())?;
   Ok(count != 0)
}

fn parse_offset_output(
   path: &Path,
   status: std::process::ExitStatus,
   stdout: Vec<u8>,
   stderr: &[u8],
) -> Result<u64, Error> {
   if !status.success() {
      let detail = String::from_utf8_lossy(stderr).trim().to_owned();
      let reason = if detail.is_empty() {
         format!("--appimage-offset exited with {status}")
      } else {
         format!("--appimage-offset exited with {status}: {detail}")
      };
      return Err(Error::InvalidAppImage {
         path: path.to_path_buf(),
         reason,
      });
   }

   let text = String::from_utf8(stdout).map_err(|_| Error::InvalidAppImage {
      path: path.to_path_buf(),
      reason: "--appimage-offset output is not UTF-8".to_owned(),
   })?;
   let offset = text
      .trim()
      .parse::<u64>()
      .map_err(|_| Error::InvalidAppImage {
         path: path.to_path_buf(),
         reason: format!("invalid --appimage-offset output {:?}", text.trim()),
      })?;
   if offset == 0 {
      return Err(Error::InvalidAppImage {
         path: path.to_path_buf(),
         reason: "--appimage-offset returned zero".to_owned(),
      });
   }
   Ok(offset)
}

fn query_appimage_offset(path: &Path) -> Result<u64, Error> {
   let (status, stdout, stderr) = run_appimage_probe(path, "--appimage-offset", false)?;
   parse_offset_output(path, status, stdout, &stderr)
}

fn run_appimage_probe(
   path: &Path,
   arg: &str,
   extract_and_run: bool,
) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>), Error> {
   let mut cmd = Command::new(absolutize(path)?);
   cmd.arg(arg);
   if arg == "--appimage-offset" {
      cmd.env_remove("APPIMAGE_EXTRACT_AND_RUN");
   } else if extract_and_run {
      cmd.env("APPIMAGE_EXTRACT_AND_RUN", "1");
   }
   run_probe(path, arg, &mut cmd)
}

fn run_probe(
   path: &Path,
   arg: &str,
   cmd: &mut Command,
) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>), Error> {
   cmd.env_remove("LD_PRELOAD")
      .env_remove("APPIMAGE")
      .env_remove("APPDIR")
      .env_remove("OWD")
      .env_remove("ARGV0")
      .env_remove("NYAACORD_APPDIR")
      .env_remove("NYAACORD_VERSION")
      .env_remove("NYAACORD_ICON")
      .env("NYAACORD_AUTO_UPDATE", "0")
      .stdin(Stdio::null())
      .stdout(Stdio::piped())
      .stderr(Stdio::piped());

   // SAFETY: `setpgid` is async signal safe per POSIX.
   unsafe {
      cmd.pre_exec(|| {
         if libc::setpgid(0, 0) == -1 {
            return Err(io::Error::last_os_error());
         }
         Ok(())
      });
   }

   let mut child = {
      let mut attempt = 0_u8;
      loop {
         match cmd.spawn() {
            Ok(child) => break child,
            Err(source) if source.raw_os_error() == Some(libc::ETXTBSY) && attempt < 5 => {
               attempt += 1;
               thread::sleep(Duration::from_millis(20));
            },
            Err(source) => {
               return Err(Error::InvalidAppImage {
                  path: path.to_path_buf(),
                  reason: format!("failed to run {arg}: {source}"),
               });
            },
         }
      }
   };

   let start = Instant::now();
   let mut stdout = Vec::new();
   let mut stderr = Vec::new();
   loop {
      let result = child.try_wait().and_then(|status| {
         let out = drain_pipe(child.stdout.as_mut(), &mut stdout, MAX_CAPTURE_BYTES + 1)?;
         let err = drain_pipe(child.stderr.as_mut(), &mut stderr, MAX_CAPTURE_BYTES)?;
         Ok((status, out || err))
      });
      match result {
         Ok((status, active)) => {
            if stdout.len() as u64 > MAX_CAPTURE_BYTES {
               if status.is_none() {
                  kill_child_group(&mut child);
               }
               return Err(Error::InvalidAppImage {
                  path:   path.to_owned(),
                  reason: format!("{arg} output exceeds {MAX_CAPTURE_BYTES} bytes"),
               });
            }
            if let Some(status) = status {
               return Ok((status, stdout, stderr));
            }
            if start.elapsed() >= PROBE_TIMEOUT {
               kill_child_group(&mut child);
               return Err(Error::InvalidAppImage {
                  path: path.to_path_buf(),
                  reason: format!("{arg} timed out"),
               });
            }
            if !active {
               thread::sleep(Duration::from_millis(10));
            }
         },
         Err(source) => {
            kill_child_group(&mut child);
            return Err(Error::InvalidAppImage {
               path: path.to_path_buf(),
               reason: format!("failed to read {arg} result: {source}"),
            });
         },
      }
   }
}

fn verify_appimage_header(path: &Path) -> Result<(), Error> {
   let mut header = [0_u8; 11];
   {
      let mut file = File::open(path).map_err(|source| {
         Error::Io {
            path: path.to_path_buf(),
            source,
         }
      })?;
      file.read_exact(&mut header).map_err(|_| {
         Error::InvalidAppImage {
            path:   path.to_path_buf(),
            reason: "file is smaller than AppImage header".to_owned(),
         }
      })?;
   }

   if &header[0..4] != b"\x7fELF" {
      return Err(Error::InvalidAppImage {
         path:   path.to_path_buf(),
         reason: "missing ELF magic".to_owned(),
      });
   }
   if &header[8..11] != b"AI\x02" {
      return Err(Error::InvalidAppImage {
         path:   path.to_path_buf(),
         reason: "missing AppImage type 2 magic".to_owned(),
      });
   }

   Ok(())
}

/// Verifies an `AppImage` file header, optional size and SHA 256, runtime offset,
/// and embedded `SquashFS` superblock magic.
pub fn verify_appimage(
   path: &Path,
   expected_size: Option<u64>,
   expected_sha256: Option<&str>,
) -> Result<(), Error> {
   let meta = fs::metadata(path).map_err(|source| Error::Io {
      path: path.to_path_buf(),
      source,
   })?;
   if !meta.is_file() {
      return Err(Error::InvalidAppImage {
         path: path.to_path_buf(),
         reason: "not a regular file".to_owned(),
      });
   }

   let size = meta.len();
   if size == 0 {
      return Err(Error::InvalidAppImage {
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

   verify_appimage_header(path)?;

   if let Some(expected_raw) = expected_sha256 {
      let expected = sha256::normalize_hex(expected_raw).ok_or_else(|| Error::InvalidChecksum {
         value: expected_raw.to_owned(),
      })?;
      let actual = sha256::sha256_file(path)?;
      if actual != expected {
         return Err(Error::ChecksumMismatch { expected, actual });
      }
   }

   if (meta.permissions().mode() & 0o100) == 0 {
      make_executable(path)?;
   }

   let offset = query_appimage_offset(path)?;
   if offset.checked_add(4).is_none_or(|end| end > size) {
      return Err(Error::InvalidAppImage {
         path: path.to_path_buf(),
         reason: format!("SquashFS offset {offset} exceeds file size {size}"),
      });
   }

   let mut magic = [0_u8; 4];
   let mut file = File::open(path).map_err(|source| Error::Io {
      path: path.to_path_buf(),
      source,
   })?;
   file
      .seek(SeekFrom::Start(offset))
      .map_err(|source| Error::Io {
         path: path.to_path_buf(),
         source,
      })?;
   file.read_exact(&mut magic).map_err(|source| Error::Io {
      path: path.to_path_buf(),
      source,
   })?;
   if &magic != b"hsqs" {
      return Err(Error::InvalidAppImage {
         path: path.to_path_buf(),
         reason: format!("missing SquashFS hsqs magic at offset {offset}"),
      });
   }

   Ok(())
}

fn make_executable(path: &Path) -> Result<(), Error> {
   fs::set_permissions(path, Permissions::from_mode(0o755)).map_err(|source| Error::Io {
      path: path.to_owned(),
      source,
   })
}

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

fn lock_directory(parent: &Path) -> Result<File, Error> {
   File::open(parent)
      .and_then(|dir| {
         dir.lock()?;
         Ok(dir)
      })
      .map_err(|source| Error::Io {
         path: parent.to_owned(),
         source,
      })
}

fn installed_file(target: &Path) -> Result<Option<fs::Metadata>, Error> {
   match fs::metadata(target) {
      Ok(meta) => Ok(Some(meta)),
      Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
      Err(source) => Err(Error::Io {
         path: target.to_owned(),
         source,
      }),
   }
}

fn launch_identity(meta: &fs::Metadata) -> String {
   format!("{}:{}:{}", meta.dev(), meta.ino(), meta.mtime())
}

pub enum CheckedAppImageUpdate {
   AlreadyInstalled(String),
   Installed(InstalledAppImage),
}

/// Keeps publication serialized while the caller updates the version stamp and
/// prepares a relaunch.
pub struct InstalledAppImage {
   pub outcome: ApplyOutcome,
   _directory:  File,
}

fn parse_installed_version_probe(
   status: std::process::ExitStatus,
   stdout: &[u8],
) -> Option<String> {
   status
      .success()
      .then(|| std::str::from_utf8(stdout).ok())
      .flatten()
      .and_then(crate::pe::parse_version_output)
}

fn query_installed_version(path: &Path) -> Result<String, Error> {
   verify_appimage_header(path)?;
   let (status, stdout, _) = run_appimage_probe(path, "--version", false)?;
   if let Some(version) = parse_installed_version_probe(status, &stdout) {
      return Ok(version);
   }
   // Systems without libfuse2 can still execute extracted AppImages.
   if env::var_os("APPIMAGE_EXTRACT_AND_RUN").as_deref() != Some(OsStr::new("1"))
      && let Ok((status, stdout, _)) = run_appimage_probe(path, "--version", true)
      && let Some(version) = parse_installed_version_probe(status, &stdout)
   {
      return Ok(version);
   }
   Err(Error::InvalidAppImage {
      path:   path.to_owned(),
      reason: "could not read the installed NyaaCord version".to_owned(),
   })
}

fn is_same_path(left: &Path, right: &Path) -> bool {
   left == right
      || fs::canonicalize(left)
         .ok()
         .zip(fs::canonicalize(right).ok())
         .is_some_and(|(a, b)| a == b)
}

fn is_managed(target: &Path, managed_env: Option<&Path>, launcher_env: Option<&Path>) -> bool {
   let Some(dir) = target.parent() else {
      return false;
   };
   let matches_managed = managed_env.is_some_and(|managed| is_same_path(target, managed));
   let is_default_name = target.file_name() == Some(OsStr::new("NyaaCord-x86_64.AppImage"));
   let launcher_matches = launcher_env
      .and_then(Path::parent)
      .is_some_and(|launcher_dir| is_same_path(launcher_dir, dir));
   matches_managed
      || (is_default_name
         && (launcher_matches || (dir.join("sunbird").exists() && dir.join("version").exists())))
}

fn managed_target(target: &Path) -> bool {
   is_managed(
      target,
      env::var_os("NYAACORD_MANAGED_APPIMAGE")
         .as_deref()
         .map(Path::new),
      env::var_os("NYAACORD_LAUNCHER").as_deref().map(Path::new),
   )
}

fn stable_metadata(image: &Path, dir: &Path) -> Result<bool, Error> {
   // A forced update can repair a non-executable installation. Never chmod the live image.
   let probe;
   let image = if fs::metadata(image).is_ok_and(|meta| meta.mode() & 0o100 == 0) {
      probe = dir.join("probe.AppImage");
      fs::copy(image, &probe)
         .and_then(|_| fs::set_permissions(&probe, Permissions::from_mode(0o700)))
         .map_err(|source| Error::Io {
            path: probe.clone(),
            source,
         })?;
      probe.as_path()
   } else {
      image
   };
   let extract = |file: &str| {
      let mut cmd = Command::new(image);
      cmd.current_dir(dir)
         .env_remove("APPIMAGE_EXTRACT_AND_RUN")
         .args(["--appimage-extract", file]);
      run_probe(image, "--appimage-extract", &mut cmd).map(|(status, _, _)| status.success())
   };
   // Type 2 extraction succeeds without writing a file when a pattern has no match.
   if !extract("usr/lib/nyaacord/channel")? {
      return Ok(false);
   }
   let root = dir.join("squashfs-root/usr");
   let meta = root.join("lib/nyaacord");
   let channel = meta.join("channel");
   match fs::symlink_metadata(&channel) {
      Ok(file) => {
         return Ok(file.is_file() && fs::read_to_string(channel).is_ok_and(|s| s.trim() == "stable"));
      },
      Err(err) if err.kind() == io::ErrorKind::NotFound => {},
      Err(_) => return Ok(false),
   }
   // Legacy Stable packages include both the version and the standalone updater.
   let version = meta.join("version");
   Ok(extract("usr/lib/nyaacord/version")?
      && fs::symlink_metadata(&version).is_ok_and(|f| f.is_file())
      && fs::read_to_string(version).is_ok_and(|s| {
         let v = s.trim();
         !v.is_empty() && !v.ends_with("+canary")
      })
      && extract("usr/bin/nyaacord-updater")?
      && fs::symlink_metadata(root.join("bin/nyaacord-updater"))
         .is_ok_and(|f| f.is_file() && f.len() > 0))
}

fn require_stable_image(image: &Path, parent: &Path) -> Result<(), Error> {
   verify_appimage_header(image)?;
   let dir = unique_temp_path(parent, "nyaacord", "channel");
   fs::create_dir(&dir).map_err(|source| Error::Io {
      path: dir.clone(),
      source,
   })?;
   let stable = stable_metadata(image, &dir);
   let _ = fs::remove_dir_all(dir);
   if !stable? {
      return Err(Error::InvalidAppImage {
         path: image.to_owned(),
         reason: "managed installations require a Stable image".to_owned(),
      });
   }
   Ok(())
}

pub fn sync_managed_version_with(
   target: &Path,
   version: &str,
   managed_env: Option<&Path>,
   launcher_env: Option<&Path>,
) -> io::Result<()> {
   let Some(dir) = target.parent() else {
      return Ok(());
   };
   if !is_managed(target, managed_env, launcher_env) {
      return Ok(());
   }
   let dest = dir.join("version");
   let tmp = unique_temp_path(dir, "version", "tmp");
   let write_res = fs::write(&tmp, format!("{version}\n")).and_then(|()| fs::rename(&tmp, &dest));
   if write_res.is_err() {
      let _ = fs::remove_file(&tmp);
   }
   write_res
}

/// Updates the managed `version` stamp next to `target` when `target` is the
/// managed `NyaaCord` `AppImage`.
pub fn sync_managed_version(target: &Path, version: &str) -> io::Result<()> {
   let managed = env::var_os("NYAACORD_MANAGED_APPIMAGE")
      .filter(|value| !value.is_empty())
      .map(PathBuf::from);
   let launcher = env::var_os("NYAACORD_LAUNCHER")
      .filter(|value| !value.is_empty())
      .map(PathBuf::from);
   sync_managed_version_with(target, version, managed.as_deref(), launcher.as_deref())
}

/// Applies a release only if the installed `AppImage` still needs it.
pub fn apply_update_if_newer(
   release: &ReleaseInfo,
   target: &Path,
   config: &Config,
   on_progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<CheckedAppImageUpdate, Error> {
   if crate::version::parse(&release.version).is_none() {
      return Err(Error::Json(format!(
         "invalid release version {:?}",
         release.version
      )));
   }
   let target = resolve_target_path(target)?;
   // Take the identity before the version probe so a replacement during either
   // the probe or the download fails the comparison under the publication lock.
   let original = installed_file(&target)?;
   if original.is_some() {
      let version = query_installed_version(&target)?;
      if !crate::version::is_newer(&release.version, &version) {
         return Ok(CheckedAppImageUpdate::AlreadyInstalled(version));
      }
   }
   let (installed, replaced) =
      apply_update_from(release, target, original.as_ref(), config, on_progress)?;
   if replaced {
      Ok(CheckedAppImageUpdate::Installed(installed))
   } else {
      Ok(CheckedAppImageUpdate::AlreadyInstalled(
         installed.outcome.version,
      ))
   }
}

/// Downloads, verifies, backs up, and atomically replaces `target`.
pub fn apply_update(
   release: &ReleaseInfo,
   target: &Path,
   config: &Config,
   on_progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<ApplyOutcome, Error> {
   let target = resolve_target_path(target)?;
   let original = installed_file(&target)?;
   let (installed, _) = apply_update_from(release, target, original.as_ref(), config, on_progress)?;
   Ok(installed.outcome)
}

fn apply_update_from(
   release: &ReleaseInfo,
   target: PathBuf,
   original: Option<&fs::Metadata>,
   config: &Config,
   on_progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<(InstalledAppImage, bool), Error> {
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
   ensure_not_mount_path(&target)?;
   probe_writable(&parent, &name, &target)?;

   let identity = |meta: &fs::Metadata| (meta.dev(), meta.ino(), meta.len(), meta.modified().ok());

   let (mut file, mut new_guard) = create_unique_temp_file(&parent, &name, "new", 0o755)?;
   let download = {
      let opts = http::DownloadOptions {
         url: &release.download_url,
         headers: &[],
         max_bytes: MAX_APPIMAGE_BYTES,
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

   make_executable(new_guard.path())?;
   let expected_size = (release.size > 0).then_some(release.size);
   verify_appimage(new_guard.path(), expected_size, None)?;

   let directory = lock_directory(&parent)?;
   let managed = managed_target(&target);
   if managed {
      require_stable_image(new_guard.path(), &parent)?;
   }
   let installed = installed_file(&target)?;
   if let Some(meta) = &installed
      && meta.len() == download.bytes
      && sha256::sha256_file(&target)? == expected_sha
   {
      if meta.permissions().mode() & 0o100 == 0 {
         make_executable(&target)?;
      }
      let prev = previous_path(&target);
      let outcome = ApplyOutcome {
         target,
         previous: prev.is_file().then_some(prev),
         version: release.version.clone(),
      };
      return Ok((
         InstalledAppImage {
            outcome,
            _directory: directory,
         },
         false,
      ));
   }
   if installed.as_ref().map(identity) != original.map(identity) {
      return Err(Error::Io {
         path: target,
         source: io::Error::other("installed AppImage changed during download; retry the update"),
      });
   }

   if managed && installed.is_some() {
      require_stable_image(&target, &parent)?;
   }
   let previous = replace_appimage_with_backup(new_guard.path(), &target, installed.is_some())?;
   new_guard.disarm();
   sync_dir(&parent);

   let outcome = ApplyOutcome {
      target,
      previous,
      version: release.version.clone(),
   };
   Ok((
      InstalledAppImage {
         outcome,
         _directory: directory,
      },
      true,
   ))
}

fn replace_appimage_with_backup(
   staged: &Path,
   target: &Path,
   had_installed: bool,
) -> Result<Option<PathBuf>, Error> {
   let (parent, name) = target_parent_and_name(target)?;
   let backup = if had_installed {
      let prev_path = previous_path(target);
      match fs::symlink_metadata(&prev_path) {
         Ok(meta) if meta.is_file() => {},
         Ok(_) => {
            return Err(Error::InvalidAppImage {
               path: prev_path,
               reason: "backup is not a regular file".to_owned(),
            });
         },
         Err(err) if err.kind() == io::ErrorKind::NotFound => {},
         Err(source) => {
            return Err(Error::Io {
               path: prev_path,
               source,
            });
         },
      }
      Some((
         prev_path,
         hardlink_or_copy_to_temp(target, &parent, &name, "prev")?,
      ))
   } else {
      None
   };

   // Replace target before overwriting the backup so a failed swap keeps the
   // previous working backup intact.
   fs::rename(staged, target).map_err(|source| Error::Io {
      path: target.to_path_buf(),
      source,
   })?;

   let Some((prev_path, prev_guard)) = backup else {
      return Ok(None);
   };
   if let Err(source) = fs::rename(prev_guard.path(), &prev_path) {
      let _ = fs::rename(prev_guard.path(), target);
      return Err(Error::Io {
         path: prev_path,
         source,
      });
   }
   // Keep prev_guard armed so drop removes it if same-inode rename left it.
   Ok(Some(prev_path))
}

fn images_differ(first: &Path, second: &Path) -> io::Result<bool> {
   let status = Command::new("cmp")
      .arg("-s")
      .arg(first)
      .arg(second)
      .env_remove("LD_PRELOAD")
      .status()?;
   match status.code() {
      Some(0) => Ok(false),
      Some(1) => Ok(true),
      _ => Err(io::Error::other(
         "could not compare the backup with the installed AppImage",
      )),
   }
}

// Legacy launchers and helpers recognize a completed rollback by inode alone.
fn verified_backup_link(prev: &Path, checked: &Path) -> Option<TempFileGuard> {
   let path = unique_temp_path(checked.parent()?, "nyaacord", "restore");
   fs::hard_link(prev, &path).ok()?;
   let link = TempFileGuard::new(path);
   let meta = fs::symlink_metadata(link.path()).ok()?;
   if !meta.is_file()
      || meta.mode() & 0o100 == 0
      || meta.mode() & 0o6000 != 0
      || images_differ(link.path(), checked).ok()?
   {
      return None;
   }
   Some(link)
}

/// Restores `target` from its `.previous` backup after verifying the backup.
pub fn rollback(target: &Path) -> Result<PathBuf, Error> {
   let target = resolve_target_path(target)?;
   let (parent, name) = target_parent_and_name(&target)?;
   let _lock = lock_directory(&parent)?;
   // The managed launcher may have waited behind a direct AppImage update after a failed start.
   let failed_launch = env::var_os("NYAACORD_ROLLBACK_IF_CURRENT");
   if let Some(expected) = failed_launch.as_deref()
      && installed_file(&target)?.is_none_or(|meta| expected != OsStr::new(&launch_identity(&meta)))
   {
      return Err(Error::Io {
         path: target,
         source: io::Error::other("installed AppImage changed since launch"),
      });
   }
   let prev = previous_path(&target);
   let backup = match fs::symlink_metadata(&prev) {
      Ok(meta) if meta.is_file() => meta,
      Ok(_) => {
         return Err(Error::InvalidAppImage {
            path: prev,
            reason: "backup is not a regular file".to_owned(),
         });
      },
      Err(err) if err.kind() == io::ErrorKind::NotFound => {
         return Err(Error::NoPrevious { path: prev });
      },
      Err(source) => return Err(Error::Io { path: prev, source }),
   };

   // Recheck automatic recovery under the directory lock, including older callers.
   if failed_launch.is_some()
      && !images_differ(&target, &prev).map_err(|source| Error::Io {
         path: prev.clone(),
         source,
      })?
   {
      return Err(Error::Io {
         path: prev,
         source: io::Error::other("backup matches the failed AppImage"),
      });
   }

   // Verification can change permissions. Always probe an independent copy.
   let mut rb_guard = copy_to_temp(&prev, &parent, &name, "rb")?;
   verify_appimage(rb_guard.path(), None, None)?;
   if managed_target(&target) {
      require_stable_image(rb_guard.path(), &parent)?;
   }
   if backup.mode() & 0o100 != 0
      && let Some(link) = verified_backup_link(&prev, rb_guard.path())
   {
      rb_guard = link;
   }
   fs::rename(rb_guard.path(), &target).map_err(|source| Error::Io {
      path: target.clone(),
      source,
   })?;
   if let Ok(restored_version) = query_installed_version(&target) {
      let _ = sync_managed_version(&target, &restored_version);
   }
   sync_dir(&parent);

   Ok(prev)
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

fn sh_quote(path: &Path) -> Result<String, Error> {
   let bytes = path.as_os_str().as_bytes();
   let text = std::str::from_utf8(bytes)
      .map_err(|_| Error::Watchdog("path is not valid UTF-8".to_owned()))?;
   if text.contains('\0') {
      return Err(Error::Watchdog("path contains NUL byte".to_owned()));
   }
   let mut out = String::with_capacity(text.len() + 2);
   out.push('\'');
   for ch in text.chars() {
      if ch == '\'' {
         out.push_str("'\\''");
      } else {
         out.push(ch);
      }
   }
   out.push('\'');
   Ok(out)
}

fn is_executable_file(path: &Path) -> bool {
   fs::metadata(path).is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
}

fn xdg_sunbird_dir() -> Option<PathBuf> {
   let data_home = env::var_os("XDG_DATA_HOME")
      .filter(|val| !val.is_empty())
      .map(PathBuf::from)
      .or_else(|| {
         env::var_os("HOME")
            .filter(|val| !val.is_empty())
            .map(|home| PathBuf::from(home).join(".local/share"))
      })?;
   Some(data_home.join("sunbird"))
}

fn find_updater_exe(target_abs: &Path) -> Option<PathBuf> {
   let mut persistent = Vec::new();
   let mut ephemeral = Vec::new();

   if let Ok(exe) = env::current_exe()
      && exe.file_name() == Some(OsStr::new("nyaacord-updater"))
   {
      if is_mount_path(&exe) {
         ephemeral.push(exe);
      } else {
         persistent.push(exe);
      }
   }

   if let Some(launcher) = env::var_os("NYAACORD_LAUNCHER").filter(|val| !val.is_empty())
      && let Some(dir) = PathBuf::from(launcher).parent()
   {
      persistent.push(dir.join("nyaacord-updater"));
   }

   if let Some(dir) = target_abs.parent() {
      persistent.push(dir.join("nyaacord-updater"));
   }

   if let Some(dir) = xdg_sunbird_dir() {
      persistent.push(dir.join("nyaacord-updater"));
   }

   for var in ["NYAACORD_APPDIR", "APPDIR"] {
      if let Some(appdir) = env::var_os(var).filter(|val| !val.is_empty()) {
         let candidate = PathBuf::from(appdir).join("usr/bin/nyaacord-updater");
         if is_mount_path(&candidate) {
            ephemeral.push(candidate);
         } else {
            persistent.push(candidate);
         }
      }
   }

   persistent
      .into_iter()
      .find(|path| !is_mount_path(path) && is_executable_file(path))
      .or_else(|| ephemeral.into_iter().find(|path| is_executable_file(path)))
}

fn create_watchdog_script(content: &str) -> Result<PathBuf, Error> {
   let pid = std::process::id();
   let nanos = SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .map_or(0, |d| d.as_nanos());
   let tmp_dir = {
      let candidate = env::temp_dir();
      if candidate.as_os_str().is_empty() || is_mount_path(&candidate) {
         PathBuf::from("/tmp")
      } else {
         candidate
      }
   };

   for attempt in 0_u32..16 {
      let suffix = if attempt == 0 {
         format!("{pid}-{nanos}")
      } else {
         format!("{pid}-{nanos}-{attempt}")
      };
      let script_path = tmp_dir.join(format!("nyaacord-relaunch-{suffix}.sh"));
      match OpenOptions::new()
         .write(true)
         .create_new(true)
         .mode(0o700)
         .open(&script_path)
      {
         Ok(mut file) => {
            if let Err(source) = file
               .write_all(content.as_bytes())
               .and_then(|()| file.sync_all())
            {
               let _ = fs::remove_file(&script_path);
               return Err(Error::Io {
                  path: script_path,
                  source,
               });
            }
            return Ok(script_path);
         },
         Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {},
         Err(source) => {
            return Err(Error::Io {
               path: script_path,
               source,
            });
         },
      }
   }

   Err(Error::Watchdog(
      "could not create unique watchdog script".to_owned(),
   ))
}

const WATCHDOG_BACKUP_CHECK: &str = r#"
   [ "$(stat -Lc '%d:%i:%Y' "$TARGET")" = "$START_ID" ] || exit 1
   [ ! "$TARGET" -ef "$PREV" ] || exit 1
   [ -f "$PREV" ] && [ ! -L "$PREV" ] || exit 1
   # A restored image and its backup can be independent copies of the same release.
   DIFFERENT=0
   cmp -s "$TARGET" "$PREV" || DIFFERENT=$?
   [ "$DIFFERENT" -eq 1 ] || exit 1"#;

const WATCHDOG_CHANNEL_CHECK: &str = r#"
   extract_metadata() (
      cd "$TMP" && env -u APPIMAGE_EXTRACT_AND_RUN -u LD_PRELOAD -u APPIMAGE -u APPDIR -u OWD -u ARGV0 \
         "$TMP/image" --appimage-extract "$1" 8<&- >/dev/null 2>&1
   )
   extract_metadata usr/lib/nyaacord/channel || exit 1
   META="$TMP/squashfs-root/usr/lib/nyaacord"
   [ ! -L "$META/channel" ] || exit 1
   if [ -e "$META/channel" ]; then
      [ -f "$META/channel" ] && [ "$(cat "$META/channel")" = stable ] || exit 1
   else
      extract_metadata usr/lib/nyaacord/version || exit 1
      extract_metadata usr/bin/nyaacord-updater || exit 1
      HELPER="$TMP/squashfs-root/usr/bin/nyaacord-updater"
      [ -f "$HELPER" ] && [ ! -L "$HELPER" ] && [ -s "$HELPER" ] || exit 1
      [ -f "$META/version" ] && [ ! -L "$META/version" ] || exit 1
      OLD_VER=$(sed 's/^[[:space:]]*//;s/[[:space:]]*$//' "$META/version") || exit 1
      case "$OLD_VER" in ''|*+canary) exit 1 ;; esac
   fi"#;

const WATCHDOG_PUBLISH_BACKUP: &str = r#"
   RESTORE="$TMP/image"
   # Use the legacy inode guard only for an executable matching the verified copy.
   if [ -x "$PREV" ] && ln "$PREV" "$TMP/link" 2>/dev/null &&
      [ -f "$TMP/link" ] && [ ! -L "$TMP/link" ] && [ -x "$TMP/link" ] &&
      [ ! -u "$TMP/link" ] && [ ! -g "$TMP/link" ] && cmp -s "$TMP/image" "$TMP/link"; then
      RESTORE="$TMP/link"
   fi
   mv -fT "$RESTORE" "$TARGET" || exit 1"#;

fn build_watchdog_script(
   target_q: &str,
   prev_q: &str,
   updater_q: &str,
   wait_pid: u32,
   start_id: &str,
   managed: bool,
) -> String {
   let channel_check = if managed { WATCHDOG_CHANNEL_CHECK } else { "" };
   // `/proc/<pid>/stat` is checked alongside `kill -0` because a background child
   // that exited stays a zombie until `wait`, and `kill -0` succeeds on zombies.
   format!(
      r#"#!/bin/sh
SCRIPT="$0"
TARGET={target_q}
PREV={prev_q}
UPDATER={updater_q}
WAIT_PID={wait_pid}
START_ID='{start_id}'

trap 'rm -f "$SCRIPT"' EXIT INT TERM HUP

unset LD_PRELOAD APPIMAGE APPDIR OWD ARGV0 NYAACORD_APPDIR NYAACORD_VERSION NYAACORD_ICON NYAACORD_NO_RELAUNCH

is_alive() {{
   if ! kill -0 "$1" 2>/dev/null; then
      return 1
   fi
   if [ -r "/proc/$1/stat" ]; then
      STAT=$(cat "/proc/$1/stat" 2>/dev/null || true)
      STATE=${{STAT##*\) }}
      case "$STATE" in
         Z*|X*) return 1 ;;
      esac
   fi
   return 0
}}

verify_prev() {{
   if [ -n "$UPDATER" ] && [ -x "$UPDATER" ]; then
      "$UPDATER" verify --file "$1" >/dev/null 2>&1
      return $?
   fi
   HEX=$(od -An -tx1 -N11 "$1" 2>/dev/null | tr -d ' \t\r\n')
   case "$HEX" in
      7f454c46????????414902) return 0 ;;
      *) return 1 ;;
   esac
}}

if [ "$WAIT_PID" -gt 1 ]; then
   i=0
   while is_alive "$WAIT_PID"; do
      if [ "$i" -eq 10 ]; then
         kill -TERM "$WAIT_PID" 2>/dev/null || true
      elif [ "$i" -eq 50 ]; then
         kill -KILL "$WAIT_PID" 2>/dev/null || true
      elif [ "$i" -ge 75 ]; then
         break
      fi
      sleep 0.2
      i=$((i + 1))
   done
fi

DIR=$(dirname "$TARGET")

restore_previous() (
   exec 8<"$DIR" || exit 1
   if command -v flock >/dev/null 2>&1; then
      flock 8 || exit 1
   else
      python3 -c 'import fcntl; fcntl.flock(8, fcntl.LOCK_EX)' || exit 1
   fi
{WATCHDOG_BACKUP_CHECK}
   TMP=$(mktemp -d "$DIR/.nyaacord-rollback.XXXXXX") || exit 1
   trap 'rm -rf "$TMP"' EXIT
   cp "$PREV" "$TMP/image" || exit 1
   chmod 0755 "$TMP/image" || exit 1
   verify_prev "$TMP/image" 8<&- || exit 1
{channel_check}
{WATCHDOG_PUBLISH_BACKUP}
   if [ -f "$DIR/version" ] && {{ {{ [ -n "${{NYAACORD_MANAGED_APPIMAGE:-}}" ] && [ "$TARGET" -ef "$NYAACORD_MANAGED_APPIMAGE" ]; }} || {{ [ "$(basename "$TARGET")" = "NyaaCord-x86_64.AppImage" ] && [ -e "$DIR/sunbird" ]; }}; }}; then
      OLD_VER=$(NYAACORD_AUTO_UPDATE=0 "$TARGET" --version 8<&- 2>/dev/null | sed -n 's/^Nyaa[Cc]ord //p' | head -n 1 | tr -d '\r' | sed 's/^[vV]//' || true)
      [ -n "$OLD_VER" ] && printf '%s\n' "$OLD_VER" > "$TMP/version" && mv -f "$TMP/version" "$DIR/version" || true
   fi
)

sleep 0.2
NYAACORD_AUTO_UPDATE=0 "$TARGET" </dev/null >/dev/null 2>&1 &
NEW_PID=$!

j=0
while [ "$j" -lt 8 ]; do
   sleep 0.5
   if ! is_alive "$NEW_PID"; then
      wait "$NEW_PID"
      STATUS=$?
      if [ "$STATUS" -ne 0 ] && [ -n "$PREV" ] && [ -f "$PREV" ]; then
         if restore_previous; then
            if command -v notify-send >/dev/null 2>&1; then
               if [ -f "$DIR/nyaacord.png" ]; then
                  notify-send --app-name=NyaaCord --hint=string:desktop-entry:com.discord.libdiscord -i "$DIR/nyaacord.png" -- "NyaaCord update rolled back" "The updated AppImage exited early and the previous version was restored." >/dev/null 2>&1 || true
               else
                  notify-send --app-name=NyaaCord --hint=string:desktop-entry:com.discord.libdiscord -- "NyaaCord update rolled back" "The updated AppImage exited early and the previous version was restored." >/dev/null 2>&1 || true
               fi
            fi
            NYAACORD_AUTO_UPDATE=0 "$TARGET" </dev/null >/dev/null 2>&1 &
         fi
      fi
      exit 0
   fi
   j=$((j + 1))
done

exit 0
"#
   )
}

/// Spawns a detached POSIX watchdog that waits for `wait_pid`, relaunches
/// `target`, and rolls back to `previous` if the new `AppImage` crashes on start.
pub fn spawn_relaunch_watchdog(
   target: &Path,
   previous: Option<&Path>,
   wait_pid: u32,
) -> Result<(), Error> {
   let target_abs = resolve_target_path(target)?;
   let target_q = sh_quote(&target_abs)?;
   let prev_q = match previous {
      Some(p) => sh_quote(&absolutize(p)?)?,
      None => "''".to_owned(),
   };
   let updater_q = match find_updater_exe(&target_abs) {
      Some(exe) => sh_quote(&exe)?,
      None => "''".to_owned(),
   };

   let metadata = fs::metadata(&target_abs).map_err(|source| Error::Io {
      path: target_abs.clone(),
      source,
   })?;
   let script = build_watchdog_script(
      &target_q,
      &prev_q,
      &updater_q,
      wait_pid,
      &launch_identity(&metadata),
      managed_target(&target_abs),
   );
   let script_path = create_watchdog_script(&script)?;

   let mut cmd = Command::new("/bin/sh");
   cmd.arg(&script_path)
      .env_remove("LD_PRELOAD")
      .stdin(Stdio::null())
      .stdout(Stdio::null())
      .stderr(Stdio::null());

   // SAFETY: `setsid` is async signal safe per POSIX.
   unsafe {
      cmd.pre_exec(|| {
         if libc::setsid() == -1 {
            return Err(io::Error::last_os_error());
         }
         Ok(())
      });
   }

   if let Err(err) = cmd.spawn() {
      let _ = fs::remove_file(&script_path);
      return Err(Error::Watchdog(format!("failed to spawn /bin/sh: {err}")));
   }

   Ok(())
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn offset_probe_drains_verbose_runtime_diagnostics() {
      let path = unique_temp_path(&std::env::temp_dir(), "nyaacord-offset-test", "sh");
      let guard = TempFileGuard::new(path);
      std::fs::write(
         guard.path(),
         "#!/bin/sh\nhead -c 262144 /dev/zero >&2\nprintf '123\\n'\n",
      )
      .unwrap();
      std::fs::set_permissions(guard.path(), Permissions::from_mode(0o700)).unwrap();
      assert_eq!(query_appimage_offset(guard.path()).unwrap(), 123);

      std::fs::write(guard.path(), "#!/bin/sh\nhead -c 262144 /dev/zero\n").unwrap();
      let err = query_appimage_offset(guard.path()).unwrap_err();
      assert!(err.to_string().contains("output exceeds"));
   }

   #[test]
   fn offset_probe_finishes_while_a_helper_still_owns_stdout() {
      let dir = std::env::temp_dir();
      let path = unique_temp_path(&dir, "nyaacord-offset-test", "sh");
      let guard = TempFileGuard::new(path);
      std::fs::write(guard.path(), "#!/bin/sh\nsleep 3 &\nprintf '123\\n'\n").unwrap();
      std::fs::set_permissions(guard.path(), Permissions::from_mode(0o700)).unwrap();
      let started = Instant::now();
      assert_eq!(query_appimage_offset(guard.path()).unwrap(), 123);
      assert!(started.elapsed() < Duration::from_secs(2));
   }

   #[test]
   fn previous_path_appends_suffix() {
      let p = Path::new("/opt/NyaaCord-x86_64.AppImage");
      assert_eq!(
         previous_path(p),
         PathBuf::from("/opt/NyaaCord-x86_64.AppImage.previous")
      );
   }

   #[test]
   fn detects_mount_paths() {
      let appdirs = vec![PathBuf::from("/custom/extracted_appdir")];
      assert!(is_mount_path_with_appdirs(
         Path::new("/tmp/.mount_NyaaCo12345/usr/bin/app"),
         &appdirs
      ));
      assert!(is_mount_path_with_appdirs(
         Path::new("/tmp/.mount_abc"),
         &appdirs
      ));
      assert!(is_mount_path_with_appdirs(
         Path::new("/home/cate/.t3/tmp/.mount_NyaaCo9999/NyaaCord.AppImage"),
         &appdirs
      ));
      assert!(is_mount_path_with_appdirs(
         Path::new("/custom/extracted_appdir/NyaaCord.AppImage"),
         &appdirs
      ));
      assert!(!is_mount_path_with_appdirs(
         Path::new("/tmp/nyaacord-test/app.AppImage"),
         &appdirs
      ));
      assert!(!is_mount_path_with_appdirs(
         Path::new("/home/cate/Apps/NyaaCord.AppImage"),
         &appdirs
      ));
   }

   #[test]
   fn quotes_shell_paths_safely() {
      let path = Path::new("/tmp/it's a \"test\"/$HOME/`id`/app.AppImage");
      assert_eq!(
         sh_quote(path).expect("quoted"),
         "'/tmp/it'\\''s a \"test\"/$HOME/`id`/app.AppImage'"
      );
   }

   #[test]
   fn watchdog_script_uses_discord_desktop_entry_hint() {
      let script = build_watchdog_script(
         "'/tmp/NyaaCord.AppImage'",
         "'/tmp/NyaaCord.AppImage.previous'",
         "'/tmp/nyaacord-updater'",
         42,
         "1:2:3",
         true,
      );
      assert!(script.contains("--hint=string:desktop-entry:com.discord.libdiscord"));
      assert!(!script.contains("--hint=string:desktop-entry:sunbird"));
      assert!(script.contains("mv -f \"$TMP/version\" \"$DIR/version\""));
      assert!(script.contains("[ -e \"$DIR/sunbird\" ]"));
   }

   #[test]
   fn replace_appimage_preserves_backup_on_failed_swap_and_rejects_non_regular_backup() {
      let dir = env::temp_dir().join(format!("nyaacord-appimage-swap-{}", std::process::id()));
      let _ = fs::remove_dir_all(&dir);
      fs::create_dir_all(&dir).expect("create temp dir");

      let target = dir.join("NyaaCord-x86_64.AppImage");
      let prev = previous_path(&target);
      let staged = dir.join(".NyaaCord.new");
      fs::write(&target, b"v2-current").expect("write target");
      fs::write(&prev, b"v1-backup").expect("write prev");

      assert!(replace_appimage_with_backup(&staged, &target, true).is_err());
      assert_eq!(fs::read(&target).expect("target intact"), b"v2-current");
      assert_eq!(fs::read(&prev).expect("backup intact"), b"v1-backup");

      fs::write(&staged, b"v3-staged").expect("write staged");
      fs::remove_file(&prev).expect("remove prev");
      std::os::unix::fs::symlink(&target, &prev).expect("create symlink prev");
      assert!(matches!(
         replace_appimage_with_backup(&staged, &target, true),
         Err(Error::InvalidAppImage { .. })
      ));
      assert!(matches!(
         rollback(&target),
         Err(Error::InvalidAppImage { .. })
      ));
      assert_eq!(fs::read(&target).expect("target untouched"), b"v2-current");

      let _ = fs::remove_dir_all(&dir);
   }
}
