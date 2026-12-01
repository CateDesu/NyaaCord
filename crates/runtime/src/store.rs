//! Read-only SQL over Phoenix's cache, `<files>/store/<account>/cache.sqlite`.
//!
//! Every Phoenix shares the `(k TEXT PRIMARY KEY NOT NULL, v BLOB NOT NULL)
//! WITHOUT ROWID` schema, and the platform runs the query.

use std::{
   fs,
   path::{Path, PathBuf},
   sync::{Mutex, PoisonError},
   time::{Duration, SystemTime},
};

#[cfg(feature = "sqlite")]
use rusqlite::{Connection, OpenFlags, params_from_iter, types::ValueRef};
use serde::{
   Serialize, Serializer,
   ser::{SerializeMap, SerializeSeq},
};

/// Minimum age before a cached file mtime is trusted against same tick writes.
const MTIME_SETTLE: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
   len: u64,
   modified: Option<SystemTime>,
   #[cfg(unix)]
   dev: u64,
   #[cfg(unix)]
   ino: u64,
   #[cfg(unix)]
   ctime: i64,
   #[cfg(unix)]
   ctime_nsec: i64,
   #[cfg(windows)]
   created: u64,
}

impl FileStamp {
   fn from_metadata(meta: &fs::Metadata) -> Self {
      #[cfg(unix)]
      use std::os::unix::fs::MetadataExt as _;
      #[cfg(windows)]
      use std::os::windows::fs::MetadataExt as _;

      Self {
         len: meta.len(),
         modified: meta.modified().ok(),
         #[cfg(unix)]
         dev: meta.dev(),
         #[cfg(unix)]
         ino: meta.ino(),
         #[cfg(unix)]
         ctime: meta.ctime(),
         #[cfg(unix)]
         ctime_nsec: meta.ctime_nsec(),
         #[cfg(windows)]
         created: meta.creation_time(),
      }
   }

   fn is_settled(self) -> bool {
      self.modified.is_some_and(|mtime| {
         SystemTime::now()
            .duration_since(mtime)
            .is_ok_and(|age| age >= MTIME_SETTLE)
      })
   }
}

struct PrefsCache {
   path: PathBuf,
   stamp: FileStamp,
   main_account: Option<String>,
}

static PREFS_CACHE: Mutex<Option<PrefsCache>> = Mutex::new(None);

#[cfg(test)]
static PREFS_PARSES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(all(test, feature = "sqlite"))]
static SQLITE_OPENS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Keeps a careless `select *` from copying a whole message table into JS.
pub const ROW_LIMIT: usize = 10_000;

/// One column of one row.
#[derive(Serialize)]
#[serde(untagged)]
pub enum Cell {
   Null,
   Integer(i64),
   Float(f64),
   Text(String),
   Blob(Vec<u8>),
}

impl Cell {
   /// The text of a string column, or of a BLOB holding UTF-8, which is how
   /// Phoenix stores its JSON values.
   #[must_use]
   pub fn text(&self) -> Option<&str> {
      match self {
         Self::Text(text) => Some(text),
         Self::Blob(bytes) => str::from_utf8(bytes).ok(),
         Self::Null | Self::Integer(_) | Self::Float(_) => None,
      }
   }
}

/// A query result. Serializes as an array of objects keyed by column name.
pub struct Rows {
   pub columns: Vec<String>,
   pub rows: Vec<Vec<Cell>>,
}

impl Rows {
   /// The `column` of the first row.
   #[must_use]
   pub fn first(&self, column: &str) -> Option<&Cell> {
      let at = self.columns.iter().position(|name| name == column)?;
      self.rows.first()?.get(at)
   }
}

impl Serialize for Rows {
   fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
      struct Row<'a>(&'a [String], &'a [Cell]);

      impl Serialize for Row<'_> {
         fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(Some(self.0.len()))?;
            for (name, cell) in self.0.iter().zip(self.1) {
               map.serialize_entry(name, cell)?;
            }
            map.end()
         }
      }

      let mut seq = serializer.serialize_seq(Some(self.rows.len()))?;
      for row in &self.rows {
         seq.serialize_element(&Row(&self.columns, row))?;
      }
      seq.end()
   }
}

#[derive(Debug, flub::Error)]
pub enum StoreError {
   #[error("no Phoenix store under {dir}")]
   Missing { dir: PathBuf },
   #[error("{message}")]
   Sql { message: String },
   #[error("phoenix has not started")]
   NotStarted,
   #[error(transparent)]
   Backend(Box<dyn std::error::Error + Send + Sync>),
}

/// The cache of the account Phoenix shows.
///
/// Desktop keeps every signed-in account syncing, so the newest write can be
/// any of them: it names the one in front in `device_prefs.json`. Otherwise,
/// the account written to last.
pub fn database(files: &Path) -> Result<PathBuf, StoreError> {
   let dir = files.join("store");
   if let Some(path) = main_account(files)
      .map(|id| dir.join(id).join("cache.sqlite"))
      .filter(|path| path.is_file())
   {
      return Ok(path);
   }
   fs::read_dir(&dir)
      .into_iter()
      .flatten()
      .filter_map(Result::ok)
      .map(|entry| entry.path().join("cache.sqlite"))
      .filter_map(|path| Some((fs::metadata(&path).ok()?.modified().ok()?, path)))
      .max()
      .map(|(_, path)| path)
      .ok_or(StoreError::Missing { dir })
}

/// Desktop's `desktop.main_account`, the account switched to last.
pub fn main_account(files: &Path) -> Option<String> {
   #[derive(serde::Deserialize)]
   struct Prefs {
      #[serde(rename = "desktop.main_account")]
      main_account: Option<String>,
   }
   let prefs_path = files.join("device_prefs.json");
   let meta = fs::metadata(&prefs_path).ok()?;
   let stamp = FileStamp::from_metadata(&meta);
   let settled = stamp.is_settled();
   if settled
      && let Some(cached) = PREFS_CACHE
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .as_ref()
      && cached.path == prefs_path
      && cached.stamp == stamp
   {
      return cached.main_account.clone();
   }
   #[cfg(test)]
   PREFS_PARSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
   let bytes = fs::read(&prefs_path).ok()?;
   let parsed = serde_json::from_slice::<Prefs>(&bytes).ok();
   let account = parsed
      .as_ref()
      .and_then(|prefs| prefs.main_account.as_deref())
      // An id, never a path.
      .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
      .map(str::to_owned);
   *PREFS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) =
      (settled && parsed.is_some()).then(|| PrefsCache {
         path: prefs_path,
         stamp,
         main_account: account.clone(),
      });
   account
}

/// The JSON in row `key` of Phoenix's `meta` table, like `me` or `selected`.
pub fn meta(database: &Path, key: &str) -> Result<Option<String>, StoreError> {
   let rows = query(
      database,
      "SELECT v FROM meta WHERE k = ?",
      &[key.to_owned()],
   )?;
   Ok(rows.first("v").and_then(Cell::text).map(str::to_owned))
}

/// Runs `sql` with `args` bound to its `?`s.
pub fn query(database: &Path, sql: &str, args: &[String]) -> Result<Rows, StoreError> {
   crate::platform()
      .ok_or(StoreError::NotStarted)?
      .query(database, sql, args)
}

#[cfg(feature = "sqlite")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DbStamp {
   file: FileStamp,
   /// `SQLite` header bytes 18..44 hold the write/read format versions (`2` =
   /// WAL), file change counter, page count, freelist pointers, and schema
   /// cookie. Reading them from the cached probe fd detects in-place writes
   /// when Linux `immutable=1` skips `SQLite`'s own header rechecks without
   /// opening and closing a new fd on every query.
   #[cfg(not(windows))]
   header: [u8; 26],
}

#[cfg(all(feature = "sqlite", not(windows)))]
fn read_sqlite_header(file: &fs::File) -> Option<[u8; 26]> {
   let mut header = [0_u8; 26];
   #[cfg(unix)]
   {
      use std::os::unix::fs::FileExt as _;
      file.read_exact_at(&mut header, 18).ok()?;
   }
   #[cfg(not(unix))]
   {
      use std::io::{Read as _, Seek as _, SeekFrom};
      let mut file = file.try_clone().ok()?;
      file.seek(SeekFrom::Start(18)).ok()?;
      file.read_exact(&mut header).ok()?;
   }
   Some(header)
}

/// Opens Phoenix's database read-only beside Phoenix's own connection.
///
/// On Linux and iOS, file locks belong to the process, so this second `SQLite`
/// inside Phoenix's process would take Phoenix's WAL locks as free, reset the
/// shared `-shm` index Phoenix has mapped (a `SIGBUS` in Phoenix's database
/// thread on Linux), and drop Phoenix's locks on close. `immutable` takes no
/// locks and never opens the WAL or `-shm`, at the cost of not seeing writes
/// Phoenix has not checkpointed yet.
#[cfg(feature = "sqlite")]
struct CachedConnection {
   path: PathBuf,
   stamp: Option<DbStamp>,
   #[cfg(not(windows))]
   probe_file: Option<fs::File>,
   conn: Connection,
}

#[cfg(feature = "sqlite")]
impl CachedConnection {
   fn open(database: &Path) -> rusqlite::Result<Self> {
      #[cfg(not(windows))]
      let (probe_file, stamp) = fs::File::open(database).map_or_else(
         |_| (None, None),
         |file| {
            let stamp = file.metadata().ok().and_then(|meta| {
               let header = read_sqlite_header(&file)?;
               Some(DbStamp {
                  file: FileStamp::from_metadata(&meta),
                  header,
               })
            });
            (Some(file), stamp)
         },
      );
      #[cfg(windows)]
      let stamp = fs::metadata(database).ok().map(|meta| DbStamp {
         file: FileStamp::from_metadata(&meta),
      });
      let conn = open(database)?;
      let _ = conn.busy_timeout(Duration::from_secs(3));
      Ok(Self {
         path: database.to_path_buf(),
         stamp,
         #[cfg(not(windows))]
         probe_file,
         conn,
      })
   }

   fn is_fresh(&self, database: &Path) -> bool {
      if self.path != database {
         return false;
      }
      let Some(prev) = self.stamp else {
         return false;
      };
      let Ok(meta) = fs::metadata(database) else {
         return false;
      };
      let file = FileStamp::from_metadata(&meta);
      if file != prev.file {
         return false;
      }
      #[cfg(not(windows))]
      {
         let Some(probe) = &self.probe_file else {
            return false;
         };
         let Some(header) = read_sqlite_header(probe) else {
            return false;
         };
         if header != prev.header {
            return false;
         }
         // In WAL mode, checkpoints into the main DB file do not always bump
         // the file change counter at [24..28], so avoid caching across
         // same-tick writes until mtime settles.
         let wal_mode = header[0] == 2 || header[1] == 2;
         if wal_mode && !file.is_settled() {
            return false;
         }
      }
      true
   }
}

#[cfg(feature = "sqlite")]
static CONNECTION: Mutex<Option<CachedConnection>> = Mutex::new(None);

#[cfg(feature = "sqlite")]
fn open(database: &Path) -> rusqlite::Result<Connection> {
   #[cfg(test)]
   SQLITE_OPENS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
   let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
   if cfg!(windows) {
      return Connection::open_with_flags(database, flags);
   }
   let path = database
      .to_string_lossy()
      .replace('%', "%25")
      .replace('?', "%3f")
      .replace('#', "%23");
   Connection::open_with_flags(
      format!("file:{path}?immutable=1"),
      flags | OpenFlags::SQLITE_OPEN_URI,
   )
}

#[cfg(feature = "sqlite")]
fn run_query(conn: &Connection, sql: &str, args: &[String]) -> rusqlite::Result<Rows> {
   let mut stmt = conn.prepare(sql)?;
   let columns = stmt.column_names().map(str::to_owned).collect::<Vec<_>>();
   let col_count = columns.len();

   let mut cursor = stmt.query(params_from_iter(args.iter().map(String::as_str)))?;
   let mut rows = Vec::new();
   while rows.len() < ROW_LIMIT
      && let Some(row) = cursor.next()?
   {
      let mut cells = Vec::with_capacity(col_count);
      for index in 0..col_count {
         let cell = match row.get_ref(index)? {
            ValueRef::Null => Cell::Null,
            ValueRef::Integer(value) => Cell::Integer(value),
            ValueRef::Real(value) => Cell::Float(value),
            ValueRef::Text(bytes) => Cell::Text(String::from_utf8_lossy(bytes).into_owned()),
            ValueRef::Blob(bytes) => Cell::Blob(bytes.to_vec()),
         };
         cells.push(cell);
      }
      rows.push(cells);
   }
   Ok(Rows { columns, rows })
}

/// [`query`] over a bundled `SQLite`, for platforms that have no `SQLite` of their
/// own to reach.
///
/// Reuses one persistent read-only connection and reopens it if the path or
/// file identity changes or a query fails.
#[cfg(feature = "sqlite")]
pub fn sqlite(database: &Path, sql: &str, args: &[String]) -> Result<Rows, StoreError> {
   let mut guard = CONNECTION.lock().unwrap_or_else(PoisonError::into_inner);
   let reused = guard
      .as_ref()
      .is_some_and(|cached| cached.is_fresh(database));
   if !reused {
      *guard = None;
      *guard = Some(CachedConnection::open(database)?);
   }
   let result = guard
      .as_ref()
      .map(|cached| run_query(&cached.conn, sql, args))
      .expect("connection was opened above");
   match result {
      Ok(rows) => {
         drop(guard);
         Ok(rows)
      },
      Err(_) if reused => {
         *guard = None;
         let fresh = CachedConnection::open(database)?;
         let retry = run_query(&fresh.conn, sql, args);
         if retry.is_ok() {
            *guard = Some(fresh);
         }
         drop(guard);
         retry.map_err(Into::into)
      },
      Err(err) => {
         *guard = None;
         drop(guard);
         Err(err.into())
      },
   }
}

#[cfg(feature = "sqlite")]
impl From<rusqlite::Error> for StoreError {
   fn from(err: rusqlite::Error) -> Self {
      Self::Sql {
         message: err.to_string(),
      }
   }
}

#[cfg(test)]
mod tests {
   use std::{
      sync::atomic::Ordering,
      time::{Duration, SystemTime},
   };

   use super::*;

   static TEST_LOCK: Mutex<()> = Mutex::new(());

   #[test]
   fn database_prefers_the_main_account() {
      let _guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
      *PREFS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
      let files = std::env::temp_dir().join(format!("phoenix-store-{}", std::process::id()));
      let _ = fs::remove_dir_all(&files);
      let cache = |id: &str, age: u64| {
         let dir = files.join("store").join(id);
         fs::create_dir_all(&dir).unwrap();
         let file = fs::File::create(dir.join("cache.sqlite")).unwrap();
         file
            .set_modified(SystemTime::now() - Duration::from_secs(age))
            .unwrap();
         dir.join("cache.sqlite")
      };
      let front = cache("1", 60);
      let newest = cache("2", 0);
      assert_eq!(database(&files).unwrap(), newest);
      let prefs = |main: &str| {
         fs::write(
            files.join("device_prefs.json"),
            format!(r#"{{"desktop.main_account":"{main}","other":1}}"#),
         )
         .unwrap();
      };
      prefs("1");
      assert_eq!(database(&files).unwrap(), front);
      for unusable in ["3", "../2", ""] {
         prefs(unusable);
         assert_eq!(database(&files).unwrap(), newest);
      }
      fs::remove_dir_all(&files).unwrap();
   }

   #[test]
   fn database_caches_settled_device_prefs_and_invalidates_on_change() {
      let _guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
      *PREFS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
      let files = std::env::temp_dir().join(format!("phoenix-store-cache-{}", std::process::id()));
      let _ = fs::remove_dir_all(&files);
      let make_cache = |id: &str| {
         let dir = files.join("store").join(id);
         fs::create_dir_all(&dir).unwrap();
         fs::File::create(dir.join("cache.sqlite")).unwrap();
         dir.join("cache.sqlite")
      };
      let first = make_cache("1");
      let second = make_cache("2");
      let prefs_path = files.join("device_prefs.json");
      fs::write(&prefs_path, r#"{"desktop.main_account":"1"}"#).unwrap();
      let settled = SystemTime::now() - Duration::from_secs(5);
      fs::File::options()
         .write(true)
         .open(&prefs_path)
         .unwrap()
         .set_modified(settled)
         .unwrap();

      let before = PREFS_PARSES.load(Ordering::Relaxed);
      assert_eq!(database(&files).unwrap(), first);
      assert_eq!(PREFS_PARSES.load(Ordering::Relaxed), before + 1);
      // Settled mtime and size match, so the second call uses the cache.
      assert_eq!(database(&files).unwrap(), first);
      assert_eq!(PREFS_PARSES.load(Ordering::Relaxed), before + 1);

      // Rewriting device_prefs.json invalidates the cached account immediately.
      fs::write(&prefs_path, r#"{"desktop.main_account":"2","extra":true}"#).unwrap();
      assert_eq!(database(&files).unwrap(), second);
      assert_eq!(PREFS_PARSES.load(Ordering::Relaxed), before + 2);

      let _ = fs::remove_dir_all(&files);
   }

   #[cfg(feature = "sqlite")]
   fn seed_db(path: &Path, value: &str) {
      let _ = fs::remove_file(path);
      let conn = Connection::open(path).expect("create temp db");
      conn
         .execute_batch(&format!(
            "CREATE TABLE meta (k TEXT PRIMARY KEY NOT NULL, v BLOB NOT NULL) WITHOUT ROWID;
             INSERT INTO meta (k, v) VALUES ('me', CAST('{value}' AS BLOB));"
         ))
         .expect("seed temp db");
   }

   #[cfg(feature = "sqlite")]
   #[test]
   fn sqlite_reads_typed_columns_and_bound_parameters() {
      let _guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
      *CONNECTION.lock().unwrap_or_else(PoisonError::into_inner) = None;
      let path = std::env::temp_dir().join(format!("phoenix-store-{}.sqlite", std::process::id()));
      seed_db(&path, r#"{"id":"42"}"#);

      let rows = sqlite(
         &path,
         "SELECT k, v, 7 AS n, 1.5 AS f, NULL AS z FROM meta WHERE k = ?",
         &["me".to_owned()],
      )
      .expect("query temp db");
      assert_eq!(rows.columns, ["k", "v", "n", "f", "z"]);
      assert_eq!(rows.rows.len(), 1);
      assert_eq!(rows.first("k").and_then(Cell::text), Some("me"));
      assert_eq!(rows.first("v").and_then(Cell::text), Some(r#"{"id":"42"}"#));
      assert!(matches!(rows.first("n"), Some(Cell::Integer(7))));
      assert!(matches!(rows.first("f"), Some(Cell::Float(f)) if (*f - 1.5).abs() < f64::EPSILON));
      assert!(matches!(rows.first("z"), Some(Cell::Null)));

      *CONNECTION.lock().unwrap_or_else(PoisonError::into_inner) = None;
      let _ = fs::remove_file(&path);
   }

   #[cfg(feature = "sqlite")]
   #[test]
   fn sqlite_reuses_connection_and_reopens_on_replacement_and_path_change() {
      let _guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
      *CONNECTION.lock().unwrap_or_else(PoisonError::into_inner) = None;
      let path_a =
         std::env::temp_dir().join(format!("phoenix-store-reuse-a-{}.sqlite", std::process::id()));
      let path_b =
         std::env::temp_dir().join(format!("phoenix-store-reuse-b-{}.sqlite", std::process::id()));
      seed_db(&path_a, r#"{"id":"1"}"#);
      seed_db(&path_b, r#"{"id":"2"}"#);

      let opens0 = SQLITE_OPENS.load(Ordering::Relaxed);
      for _ in 0..3 {
         let rows = sqlite(&path_a, "SELECT v FROM meta WHERE k = ?", &["me".to_owned()])
            .expect("query db a");
         assert_eq!(rows.first("v").and_then(Cell::text), Some(r#"{"id":"1"}"#));
      }
      assert_eq!(SQLITE_OPENS.load(Ordering::Relaxed), opens0 + 1);

      // Replacing the file at path_a forces a reopen and returns the new row.
      #[cfg(unix)]
      {
         seed_db(&path_a, r#"{"id":"99"}"#);
         let rows = sqlite(&path_a, "SELECT v FROM meta WHERE k = ?", &["me".to_owned()])
            .expect("query replaced db a");
         assert_eq!(rows.first("v").and_then(Cell::text), Some(r#"{"id":"99"}"#));
         assert_eq!(SQLITE_OPENS.load(Ordering::Relaxed), opens0 + 2);
      }

      // Switching to another database path reopens onto that database.
      let opens_before_b = SQLITE_OPENS.load(Ordering::Relaxed);
      let rows = sqlite(&path_b, "SELECT v FROM meta WHERE k = ?", &["me".to_owned()])
         .expect("query db b");
      assert_eq!(rows.first("v").and_then(Cell::text), Some(r#"{"id":"2"}"#));
      assert_eq!(SQLITE_OPENS.load(Ordering::Relaxed), opens_before_b + 1);

      // Adding a table to an already-open DB recovers via retry reopen.
      {
         let writer = Connection::open(&path_b).expect("writer db b");
         writer
            .execute_batch("CREATE TABLE extra (k TEXT PRIMARY KEY, v TEXT); INSERT INTO extra VALUES ('a', 'ok');")
            .expect("add table");
      }
      let rows = sqlite(&path_b, "SELECT v FROM extra WHERE k = ?", &["a".to_owned()])
         .expect("query newly added table");
      assert_eq!(rows.first("v").and_then(Cell::text), Some("ok"));

      *CONNECTION.lock().unwrap_or_else(PoisonError::into_inner) = None;
      let _ = fs::remove_file(&path_a);
      let _ = fs::remove_file(&path_b);
   }

   #[test]
   fn unsettled_device_prefs_is_not_cached_across_same_tick_rewrite() {
      let _guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
      *PREFS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
      let files =
         std::env::temp_dir().join(format!("phoenix-store-unsettled-{}", std::process::id()));
      let _ = fs::remove_dir_all(&files);
      let make_cache = |id: &str| {
         let dir = files.join("store").join(id);
         fs::create_dir_all(&dir).unwrap();
         fs::File::create(dir.join("cache.sqlite")).unwrap();
         dir.join("cache.sqlite")
      };
      let first = make_cache("1");
      let second = make_cache("2");
      let prefs_path = files.join("device_prefs.json");
      fs::write(&prefs_path, r#"{"desktop.main_account":"1"}"#).unwrap();
      let initial_mtime = fs::metadata(&prefs_path).unwrap().modified().unwrap();

      // Reading while unsettled must not populate PREFS_CACHE.
      assert_eq!(database(&files).unwrap(), first);
      assert!(
         PREFS_CACHE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none(),
         "unsettled prefs read must not be cached"
      );

      // Overwrite with identical length and identical mtime to simulate a same-tick write.
      fs::write(&prefs_path, r#"{"desktop.main_account":"2"}"#).unwrap();
      fs::File::options()
         .write(true)
         .open(&prefs_path)
         .unwrap()
         .set_modified(initial_mtime)
         .unwrap();
      assert_eq!(database(&files).unwrap(), second);

      let _ = fs::remove_dir_all(&files);
   }

   #[cfg(all(feature = "sqlite", unix))]
   #[test]
   fn sqlite_reopens_on_same_size_same_mtime_in_place_update() {
      let _guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
      *CONNECTION.lock().unwrap_or_else(PoisonError::into_inner) = None;
      let path =
         std::env::temp_dir().join(format!("phoenix-store-inplace-{}.sqlite", std::process::id()));
      seed_db(&path, r#"{"id":"1111"}"#);
      let fixed_mtime = SystemTime::now() - Duration::from_secs(5);
      fs::File::options()
         .write(true)
         .open(&path)
         .unwrap()
         .set_modified(fixed_mtime)
         .unwrap();

      let opens0 = SQLITE_OPENS.load(Ordering::Relaxed);
      let rows = sqlite(&path, "SELECT v FROM meta WHERE k = ?", &["me".to_owned()])
         .expect("initial query");
      assert_eq!(
         rows.first("v").and_then(Cell::text),
         Some(r#"{"id":"1111"}"#)
      );
      assert_eq!(SQLITE_OPENS.load(Ordering::Relaxed), opens0 + 1);

      // Update in place with the same payload length and restore the exact mtime
      // so FileStamp stays identical while SQLite's header change counter advances.
      let size_before = fs::metadata(&path).unwrap().len();
      {
         let writer = Connection::open(&path).expect("writer");
         writer
            .execute(
               "UPDATE meta SET v = CAST(? AS BLOB) WHERE k = 'me'",
               [r#"{"id":"2222"}"#],
            )
            .expect("update row");
      }
      fs::File::options()
         .write(true)
         .open(&path)
         .unwrap()
         .set_modified(fixed_mtime)
         .unwrap();
      assert_eq!(fs::metadata(&path).unwrap().len(), size_before);

      let rows = sqlite(&path, "SELECT v FROM meta WHERE k = ?", &["me".to_owned()])
         .expect("post-update query");
      assert_eq!(
         rows.first("v").and_then(Cell::text),
         Some(r#"{"id":"2222"}"#)
      );
      assert_eq!(SQLITE_OPENS.load(Ordering::Relaxed), opens0 + 2);

      *CONNECTION.lock().unwrap_or_else(PoisonError::into_inner) = None;
      let _ = fs::remove_file(&path);
   }

   #[cfg(all(feature = "sqlite", unix))]
   #[test]
   fn sqlite_sees_wal_mode_checkpoints_and_reuses_once_settled() {
      let _guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
      *CONNECTION.lock().unwrap_or_else(PoisonError::into_inner) = None;
      let path =
         std::env::temp_dir().join(format!("phoenix-store-wal-{}.sqlite", std::process::id()));
      let wal_path = PathBuf::from(format!("{}-wal", path.display()));
      let shm_path = PathBuf::from(format!("{}-shm", path.display()));
      let _ = fs::remove_file(&path);
      let _ = fs::remove_file(&wal_path);
      let _ = fs::remove_file(&shm_path);

      let writer = Connection::open(&path).expect("create wal db");
      writer
         .execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE meta (k TEXT PRIMARY KEY NOT NULL, v BLOB NOT NULL) WITHOUT ROWID;
             INSERT INTO meta (k, v) VALUES ('me', CAST('{\"id\":\"1001\"}' AS BLOB));
             PRAGMA wal_checkpoint(TRUNCATE);",
         )
         .expect("seed wal db");

      // Unsettled WAL checkpoint sees the row and updates immediately on a second same-tick checkpoint.
      let rows = sqlite(&path, "SELECT v FROM meta WHERE k = ?", &["me".to_owned()])
         .expect("initial wal query");
      assert_eq!(
         rows.first("v").and_then(Cell::text),
         Some(r#"{"id":"1001"}"#)
      );

      writer
         .execute_batch(
            "UPDATE meta SET v = CAST('{\"id\":\"2002\"}' AS BLOB) WHERE k = 'me';
             PRAGMA wal_checkpoint(PASSIVE);",
         )
         .expect("checkpoint updated wal row");
      let rows = sqlite(&path, "SELECT v FROM meta WHERE k = ?", &["me".to_owned()])
         .expect("post-checkpoint wal query");
      assert_eq!(
         rows.first("v").and_then(Cell::text),
         Some(r#"{"id":"2002"}"#)
      );

      // Once settled, consecutive reads reuse the cached connection without reopening.
      let settled = SystemTime::now() - Duration::from_secs(5);
      fs::File::options()
         .write(true)
         .open(&path)
         .unwrap()
         .set_modified(settled)
         .unwrap();
      let opens0 = SQLITE_OPENS.load(Ordering::Relaxed);
      for _ in 0..3 {
         let rows = sqlite(&path, "SELECT v FROM meta WHERE k = ?", &["me".to_owned()])
            .expect("settled wal query");
         assert_eq!(
            rows.first("v").and_then(Cell::text),
            Some(r#"{"id":"2002"}"#)
         );
      }
      assert_eq!(SQLITE_OPENS.load(Ordering::Relaxed), opens0 + 1);

      drop(writer);
      *CONNECTION.lock().unwrap_or_else(PoisonError::into_inner) = None;
      let _ = fs::remove_file(&path);
      let _ = fs::remove_file(&wal_path);
      let _ = fs::remove_file(&shm_path);
   }
}
