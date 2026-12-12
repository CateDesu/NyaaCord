//! `phoenix.storage`, a JSON object per plugin on disk, and `phoenix.stores`,
//! read-only SQL over Phoenix's cache.

use std::{
   collections::{HashMap, VecDeque},
   ffi::OsString,
   fs,
   io::ErrorKind,
   panic::{self, AssertUnwindSafe},
   path::{Path, PathBuf},
   sync::{
      Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError,
      atomic::{AtomicU64, Ordering},
   },
   thread::{self, JoinHandle},
   time::{Duration, Instant},
};

use rquickjs::{Ctx, Exception, Function, Object, Value, function::Rest};

use crate::{
   STATE, io_error,
   js::{
      background::{Settlement, in_background_local},
      state, throw,
   },
   store,
};

/// Delay before flushing a queued write so rapid updates to one plugin coalesce.
const COALESCE_WINDOW: Duration = Duration::from_millis(25);
#[cfg(unix)]
const EXIT_FLUSH_TIMEOUT: Duration = Duration::from_millis(500);

static WRITER: OnceLock<StorageWriter> = OnceLock::new();

#[cfg(unix)]
extern "C" fn flush_at_exit() {
   let _ = panic::catch_unwind(|| {
      if let Some(writer) = WRITER.get() {
         writer.flush_timeout(EXIT_FLUSH_TIMEOUT);
      }
   });
}

fn writer() -> &'static StorageWriter {
   WRITER.get_or_init(|| {
      let writer = StorageWriter::new(COALESCE_WINDOW);
      #[cfg(unix)]
      {
         // SAFETY: `flush_at_exit` has the required `extern "C" fn()` signature and runs once.
         unsafe {
            let _ = libc::atexit(flush_at_exit);
         }
      }
      writer
   })
}

/// Waits until every queued plugin storage write has been persisted to disk.
pub fn flush() {
   if let Some(writer) = WRITER.get() {
      writer.flush();
   }
}

struct PendingWrite {
   json: String,
   first_seq: u64,
}

struct InFlightWrite {
   path: PathBuf,
   json: String,
   first_seq: u64,
}

#[derive(Default)]
struct WriterState {
   pending: HashMap<PathBuf, PendingWrite>,
   order: VecDeque<PathBuf>,
   in_flight: Option<InFlightWrite>,
   deadline: Option<Instant>,
   enqueued: u64,
   flush_target: u64,
   worker_alive: bool,
   shutdown: bool,
   #[cfg(test)]
   writes: u64,
}

impl WriterState {
   fn flushed_through(&self) -> u64 {
      let min_pending = self.pending.values().map(|entry| entry.first_seq).min();
      let min_in_flight = self.in_flight.as_ref().map(|entry| entry.first_seq);
      match (min_pending, min_in_flight) {
         (Some(a), Some(b)) => a.min(b).saturating_sub(1),
         (Some(a), None) | (None, Some(a)) => a.saturating_sub(1),
         (None, None) => self.enqueued,
      }
   }

   fn drain_pending(&mut self) -> Vec<(PathBuf, String)> {
      let mut drained = Vec::with_capacity(self.pending.len());
      while let Some(path) = self.order.pop_front() {
         if let Some(entry) = self.pending.remove(&path) {
            drained.push((path, entry.json));
         }
      }
      for (path, entry) in self.pending.drain() {
         drained.push((path, entry.json));
      }
      self.deadline = None;
      drained
   }
}

struct StorageWriter {
   inner: Arc<(Mutex<WriterState>, Condvar)>,
   delay: Duration,
   thread: Mutex<Option<JoinHandle<()>>>,
}

impl StorageWriter {
   fn new(delay: Duration) -> Self {
      let inner = Arc::new((
         Mutex::new(WriterState {
            worker_alive: true,
            ..WriterState::default()
         }),
         Condvar::new(),
      ));
      let worker_inner = Arc::clone(&inner);
      let handle = thread::Builder::new()
         .name("phoenix-storage".to_owned())
         .spawn(move || run_writer(&worker_inner));
      let thread = match handle {
         Ok(handle) => Some(handle),
         Err(err) => {
            log::error!("failed to start storage writer thread: {err}");
            lock(&inner.0).worker_alive = false;
            None
         },
      };
      Self {
         inner,
         delay,
         thread: Mutex::new(thread),
      }
   }

   fn enqueue(&self, path: PathBuf, json: String) {
      let fallback = {
         let mut state = lock(&self.inner.0);
         if !state.worker_alive || state.shutdown {
            Some((path, json))
         } else {
            state.enqueued += 1;
            let seq = state.enqueued;
            if let Some(entry) = state.pending.get_mut(&path) {
               entry.json = json;
            } else {
               state.order.push_back(path.clone());
               state.pending.insert(
                  path,
                  PendingWrite {
                     json,
                     first_seq: seq,
                  },
               );
            }
            if state.deadline.is_none() && !self.delay.is_zero() {
               state.deadline = Instant::now().checked_add(self.delay);
            }
            None
         }
      };
      if let Some((path, json)) = fallback {
         if let Err(err) = write_atomic(&path, &json) {
            log::error!("{}: {err}", path.display());
         }
         return;
      }
      self.inner.1.notify_all();
   }

   fn latest(&self, path: &Path) -> Option<String> {
      let state = lock(&self.inner.0);
      let json = state
         .pending
         .get(path)
         .map(|entry| entry.json.clone())
         .or_else(|| {
            state
               .in_flight
               .as_ref()
               .filter(|entry| entry.path == path)
               .map(|entry| entry.json.clone())
         });
      drop(state);
      json
   }

   fn flush(&self) {
      let remaining = {
         let mut state = lock(&self.inner.0);
         let target = state.enqueued;
         if state.flushed_through() >= target {
            return;
         }
         if state.worker_alive {
            state.flush_target = state.flush_target.max(target);
            self.inner.1.notify_all();
            while state.worker_alive && state.flushed_through() < target {
               state = wait(&self.inner.1, state);
            }
         }
         if state.worker_alive {
            Vec::new()
         } else {
            state.drain_pending()
         }
      };
      for (path, json) in remaining {
         if let Err(err) = write_atomic(&path, &json) {
            log::error!("{}: {err}", path.display());
         }
      }
   }

   #[cfg(any(unix, test))]
   fn flush_timeout(&self, timeout: Duration) {
      let deadline = Instant::now().checked_add(timeout);
      let remaining = {
         let mut state = lock(&self.inner.0);
         let target = state.enqueued;
         if state.flushed_through() >= target {
            return;
         }
         if state.worker_alive {
            state.flush_target = state.flush_target.max(target);
            self.inner.1.notify_all();
            while state.worker_alive && state.flushed_through() < target {
               let Some(remaining) =
                  deadline.and_then(|end| end.checked_duration_since(Instant::now()))
               else {
                  break;
               };
               if remaining.is_zero() {
                  break;
               }
               state = wait_timeout(&self.inner.1, state, remaining);
            }
         }
         if state.worker_alive {
            Vec::new()
         } else {
            state.drain_pending()
         }
      };
      for (path, json) in remaining {
         if let Err(err) = write_atomic(&path, &json) {
            log::error!("{}: {err}", path.display());
         }
      }
   }

   #[cfg(test)]
   fn write_count(&self) -> u64 {
      lock(&self.inner.0).writes
   }
}

impl Drop for StorageWriter {
   fn drop(&mut self) {
      {
         let mut state = lock(&self.inner.0);
         state.shutdown = true;
      }
      self.inner.1.notify_all();
      let handle = self
         .thread
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .take();
      if let Some(handle) = handle {
         let _ = handle.join();
      }
   }
}

fn lock(mutex: &Mutex<WriterState>) -> MutexGuard<'_, WriterState> {
   mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn wait<'a>(cv: &Condvar, guard: MutexGuard<'a, WriterState>) -> MutexGuard<'a, WriterState> {
   cv.wait(guard).unwrap_or_else(PoisonError::into_inner)
}

fn wait_timeout<'a>(
   cv: &Condvar,
   guard: MutexGuard<'a, WriterState>,
   duration: Duration,
) -> MutexGuard<'a, WriterState> {
   cv.wait_timeout(guard, duration)
      .unwrap_or_else(PoisonError::into_inner)
      .0
}

struct AliveGuard<'a>(&'a (Mutex<WriterState>, Condvar));

impl Drop for AliveGuard<'_> {
   fn drop(&mut self) {
      {
         let mut state = lock(&self.0.0);
         state.in_flight = None;
         state.worker_alive = false;
      }
      self.0.1.notify_all();
   }
}

fn run_writer(inner: &(Mutex<WriterState>, Condvar)) {
   let _alive = AliveGuard(inner);
   loop {
      let next = {
         let mut state = lock(&inner.0);
         loop {
            if state.pending.is_empty() {
               state.deadline = None;
               if state.shutdown {
                  return;
               }
               state = wait(&inner.1, state);
               continue;
            }
            let flush_now = state.shutdown || state.flush_target > state.flushed_through();
            if !flush_now
               && let Some(deadline) = state.deadline
            {
               let now = Instant::now();
               if now < deadline {
                  state = wait_timeout(&inner.1, state, deadline - now);
                  continue;
               }
            }
            let Some(path) = state.order.pop_front() else {
               state.pending.clear();
               state.deadline = None;
               continue;
            };
            let Some(entry) = state.pending.remove(&path) else {
               continue;
            };
            if state.pending.is_empty() {
               state.deadline = None;
            }
            let json = entry.json.clone();
            state.in_flight = Some(InFlightWrite {
               path: path.clone(),
               json: entry.json,
               first_seq: entry.first_seq,
            });
            drop(state);
            break (path, json);
         }
      };

      let (path, json) = next;
      if panic::catch_unwind(AssertUnwindSafe(|| {
         if let Err(err) = write_atomic(&path, &json) {
            log::error!("{}: {err}", path.display());
         }
      }))
      .is_err()
      {
         log::error!("storage writer panicked while persisting {}", path.display());
      }

      {
         let mut state = lock(&inner.0);
         state.in_flight = None;
         #[cfg(test)]
         {
            state.writes += 1;
         }
      }
      inner.1.notify_all();
   }
}

fn tmp_path(path: &Path) -> PathBuf {
   static SEQ: AtomicU64 = AtomicU64::new(0);
   let mut name = path
      .file_name()
      .map_or_else(|| OsString::from("storage"), OsString::from);
   let seq = SEQ.fetch_add(1, Ordering::Relaxed);
   name.push(format!(".{}.{seq}.tmp", std::process::id()));
   path.with_file_name(name)
}

pub(super) fn write_atomic(path: &Path, json: &str) -> std::io::Result<()> {
   use std::io::Write as _;
   if let Some(parent) = path.parent()
      && !parent.as_os_str().is_empty()
   {
      fs::create_dir_all(parent)?;
   }
   let tmp = tmp_path(path);
   let mut options = fs::OpenOptions::new();
   options.write(true).create_new(true);
   #[cfg(unix)]
   {
      use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
      let mode = fs::metadata(path).map_or(0o600, |m| m.permissions().mode() & 0o777);
      options.mode(mode);
   }
   let mut file = options.open(&tmp)?;
   let written = file.write_all(json.as_bytes());
   drop(file);
   if let Err(err) = written {
      let _ = fs::remove_file(&tmp);
      return Err(err);
   }
   if let Err(err) = fs::rename(&tmp, path) {
      let _ = fs::remove_file(&tmp);
      return Err(err);
   }
   Ok(())
}

/// A JSON object per plugin, loaded once and persisted asynchronously on changes.
pub fn storage<'js>(ctx: &Ctx<'js>, plugin: &str) -> rquickjs::Result<Object<'js>> {
   let path = STATE.get().map(|state| state.storage_path(plugin));
   storage_at(ctx, plugin, path, None)
}

fn storage_at<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   path: Option<PathBuf>,
   custom_writer: Option<Arc<StorageWriter>>,
) -> rquickjs::Result<Object<'js>> {
   let text = match &path {
      Some(path) => {
         let pending = custom_writer
            .as_deref()
            .or_else(|| WRITER.get())
            .and_then(|writer| writer.latest(path));
         if let Some(text) = pending {
            text
         } else {
            match fs::read_to_string(path) {
               Ok(text) => text,
               Err(err) if err.kind() == ErrorKind::NotFound => "{}".to_owned(),
               Err(err) => return Err(throw(ctx, &io_error(path)(err))),
            }
         }
      },
      None => "{}".to_owned(),
   };
   let store = ctx.json_parse(text)?.into_object().ok_or_else(|| {
      let label = path
         .as_ref()
         .map_or_else(|| format!("{plugin} storage"), |p| p.display().to_string());
      Exception::throw_type(ctx, &format!("{label} is not a JSON object"))
   })?;

   let persist = |ctx: &Ctx<'js>,
                  store: &Object<'js>,
                  path: &Option<PathBuf>,
                  custom_writer: &Option<Arc<StorageWriter>>|
    -> rquickjs::Result<()> {
      let Some(path) = path else {
         return Ok(());
      };
      let json = ctx
         .json_stringify(store.clone())?
         .map(|json| json.to_string())
         .transpose()?
         .unwrap_or_else(|| "{}".to_owned());
      match custom_writer {
         Some(writer) => writer.enqueue(path.clone(), json),
         None => writer().enqueue(path.clone(), json),
      }
      Ok(())
   };

   let storage = Object::new(ctx.clone())?;
   let read = store.clone();
   storage.set(
      "get",
      Function::new(ctx.clone(), move |key: String| {
         read.get::<_, Value<'js>>(key)
      })?,
   )?;
   let (write, file, set_writer) = (store.clone(), path.clone(), custom_writer.clone());
   storage.set(
      "set",
      Function::new(
         ctx.clone(),
         move |ctx: Ctx<'js>, key: String, value: Value<'js>| {
            write.set(key, value)?;
            persist(&ctx, &write, &file, &set_writer)
         },
      )?,
   )?;
   let (write, file, del_writer) = (store.clone(), path, custom_writer);
   storage.set(
      "delete",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, key: String| {
         write.remove(key)?;
         persist(&ctx, &write, &file, &del_writer)
      })?,
   )?;
   storage.set(
      "keys",
      Function::new(ctx.clone(), move || {
         store.keys::<String>().collect::<rquickjs::Result<Vec<_>>>()
      })?,
   )?;
   Ok(storage)
}

/// `phoenix.stores`, read-only SQL over Phoenix's cache.
pub fn stores_object<'js>(ctx: &Ctx<'js>, plugin: &str) -> rquickjs::Result<Object<'js>> {
   let stores = Object::new(ctx.clone())?;
   let owner = plugin.to_owned();
   stores.set(
      "sql",
      Function::new(
         ctx.clone(),
         move |ctx: Ctx<'js>, sql: String, args: Rest<Value<'js>>| {
            let args = args
               .0
               .into_iter()
               .map(|arg| {
                  if let Some(text) = arg.as_string() {
                     return text.to_string();
                  }
                  ctx.json_stringify(arg)?
                     .map_or_else(|| Ok("null".to_owned()), |json| json.to_string())
               })
               .collect::<rquickjs::Result<Vec<String>>>()?;
            let files = state().files_dir();
            in_background_local(&ctx, &owner, move || {
               Settlement::Rows(
                  store::database(&files).and_then(|db| store::query(&db, &sql, &args)),
               )
            })
         },
      )?,
   )?;
   Ok(stores)
}

#[cfg(test)]
mod tests {
   use super::*;

   fn temp_dir(label: &str) -> PathBuf {
      static SEQ: AtomicU64 = AtomicU64::new(0);
      let seq = SEQ.fetch_add(1, Ordering::Relaxed);
      std::env::temp_dir().join(format!(
         "nyaacord-storage-{label}-{}-{seq}",
         std::process::id()
      ))
   }

   fn tmp_files_in(dir: &Path) -> Vec<PathBuf> {
      fs::read_dir(dir)
         .into_iter()
         .flatten()
         .flatten()
         .map(|entry| entry.path())
         .filter(|path| path.extension().is_some_and(|ext| ext == "tmp"))
         .collect()
   }

   #[test]
   fn coalesces_rapid_writes_and_flushes_atomically() {
      let dir = temp_dir("coalesce");
      let _ = fs::remove_dir_all(&dir);
      let path = dir.join("plugin.json");

      let writer = StorageWriter::new(Duration::from_millis(200));
      for i in 0..50 {
         writer.enqueue(path.clone(), format!(r#"{{"v":{i}}}"#));
      }
      writer.flush();

      assert_eq!(fs::read_to_string(&path).unwrap(), r#"{"v":49}"#);
      assert_eq!(writer.write_count(), 1);
      assert_eq!(tmp_files_in(&dir), Vec::<PathBuf>::new());

      drop(writer);
      let _ = fs::remove_dir_all(&dir);
   }

   #[test]
   fn js_storage_is_immediately_consistent_and_persists_on_flush() {
      let dir = temp_dir("js-consistency");
      let _ = fs::remove_dir_all(&dir);
      let path = dir.join("demo.json");

      let writer = Arc::new(StorageWriter::new(Duration::from_millis(200)));
      let runtime = rquickjs::Runtime::new().unwrap();
      let context = rquickjs::Context::full(&runtime).unwrap();

      context.with(|ctx| {
         let obj = storage_at(&ctx, "demo", Some(path.clone()), Some(Arc::clone(&writer))).unwrap();
         ctx.globals().set("storage", obj).unwrap();
         ctx.eval::<(), _>(
            r#"
               storage.set("a", 1);
               storage.set("b", "two");
               storage.set("a", 3);
               if (storage.get("a") !== 3) throw new Error("stale a");
               if (storage.get("b") !== "two") throw new Error("stale b");
               const keys = storage.keys().sort().join(",");
               if (keys !== "a,b") throw new Error("bad keys: " + keys);
            "#,
         )
         .unwrap();

         // Reloading before flush reads the queued snapshot rather than stale disk data.
         let reloaded =
            storage_at(&ctx, "demo", Some(path.clone()), Some(Arc::clone(&writer))).unwrap();
         ctx.globals().set("reloaded", reloaded).unwrap();
         ctx.eval::<(), _>(
            r#"
               if (reloaded.get("a") !== 3) throw new Error("reload missed queued a");
               if (reloaded.get("b") !== "two") throw new Error("reload missed queued b");
               reloaded.delete("b");
               if (reloaded.get("b") !== undefined) throw new Error("delete did not clear b");
            "#,
         )
         .unwrap();
      });

      writer.flush();
      let persisted: serde_json::Value =
         serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
      assert_eq!(persisted, serde_json::json!({ "a": 3 }));
      assert_eq!(tmp_files_in(&dir), Vec::<PathBuf>::new());

      // Fresh load from disk after flush sees the same persisted state.
      let fresh_writer = Arc::new(StorageWriter::new(Duration::from_millis(20)));
      context.with(|ctx| {
         let from_disk =
            storage_at(&ctx, "demo", Some(path.clone()), Some(fresh_writer)).unwrap();
         ctx.globals().set("fromDisk", from_disk).unwrap();
         ctx.eval::<(), _>(
            r#"
               if (fromDisk.get("a") !== 3) throw new Error("disk read missed a");
               if (fromDisk.get("b") !== undefined) throw new Error("disk read kept b");
            "#,
         )
         .unwrap();
         for key in ["storage", "reloaded", "fromDisk"] {
            let _ = ctx.globals().remove(key);
         }
      });

      drop(context);
      runtime.run_gc();
      drop(runtime);
      drop(writer);
      let _ = fs::remove_dir_all(&dir);
   }

   #[test]
   fn global_flush_persists_multiple_files_and_auto_flushes_after_window() {
      let dir = temp_dir("global-and-timer");
      let _ = fs::remove_dir_all(&dir);
      let file_a = dir.join("alpha.json");
      let file_b = dir.join("beta.json");

      writer().enqueue(file_a.clone(), r#"{"step":1}"#.to_owned());
      writer().enqueue(file_b.clone(), r#"{"name":"first"}"#.to_owned());
      writer().enqueue(file_a.clone(), r#"{"step":2}"#.to_owned());
      writer().enqueue(file_b.clone(), r#"{"name":"final"}"#.to_owned());
      flush();

      assert_eq!(fs::read_to_string(&file_a).unwrap(), r#"{"step":2}"#);
      assert_eq!(fs::read_to_string(&file_b).unwrap(), r#"{"name":"final"}"#);
      assert_eq!(tmp_files_in(&dir), Vec::<PathBuf>::new());

      let auto_path = dir.join("auto.json");
      let timed_writer = StorageWriter::new(Duration::from_millis(15));
      timed_writer.enqueue(auto_path.clone(), r#"{"auto":1}"#.to_owned());
      timed_writer.enqueue(auto_path.clone(), r#"{"auto":2}"#.to_owned());

      let deadline = Instant::now() + Duration::from_secs(2);
      while Instant::now() < deadline {
         if fs::read_to_string(&auto_path).is_ok_and(|text| text == r#"{"auto":2}"#) {
            break;
         }
         thread::sleep(Duration::from_millis(10));
      }
      assert_eq!(fs::read_to_string(&auto_path).unwrap(), r#"{"auto":2}"#);
      assert_eq!(tmp_files_in(&dir), Vec::<PathBuf>::new());

      drop(timed_writer);
      let _ = fs::remove_dir_all(&dir);
   }

   #[test]
   fn flush_and_flush_timeout_drain_synchronously_when_worker_is_dead() {
      let dir = temp_dir("dead-worker");
      let _ = fs::remove_dir_all(&dir);
      let path_a = dir.join("a.json");
      let path_b = dir.join("b.json");

      let inner = Arc::new((Mutex::new(WriterState::default()), Condvar::new()));
      {
         let mut state = lock(&inner.0);
         state.enqueued = 1;
         state.order.push_back(path_a.clone());
         state.pending.insert(
            path_a.clone(),
            PendingWrite {
               json: r#"{"dead":1}"#.to_owned(),
               first_seq: 1,
            },
         );
      }
      let writer = StorageWriter {
         inner,
         delay: Duration::from_millis(50),
         thread: Mutex::new(None),
      };

      // Neither flush_timeout nor flush may deadlock when worker_alive is false.
      writer.flush_timeout(Duration::from_millis(50));
      assert_eq!(fs::read_to_string(&path_a).unwrap(), r#"{"dead":1}"#);

      // Direct enqueue also persists immediately when the worker is not alive.
      writer.enqueue(path_b.clone(), r#"{"sync":2}"#.to_owned());
      writer.flush();
      assert_eq!(fs::read_to_string(&path_b).unwrap(), r#"{"sync":2}"#);
      assert_eq!(tmp_files_in(&dir), Vec::<PathBuf>::new());

      drop(writer);
      let _ = fs::remove_dir_all(&dir);
   }
}
