//! Promises that worker threads settle.

use std::{
   collections::VecDeque,
   panic::{self, AssertUnwindSafe},
   sync::{
      Arc, Condvar, Mutex, OnceLock, PoisonError,
      atomic::{AtomicUsize, Ordering},
   },
   thread::{self, JoinHandle},
};

use rquickjs::{CatchResultExt, Ctx, Exception, Function, Value};

use crate::{
   discord, fetch,
   js::{Engine, Registry, http::response_object_owned},
   store,
};

const NETWORK_WORKERS: usize = 8;
const LOCAL_WORKERS: usize = 2;
const MAX_INTERACTIVE_WORKERS: usize = 4;

type Job = Box<dyn FnOnce() + Send + 'static>;
type Spawner = fn(String, Job) -> std::io::Result<JoinHandle<()>>;

fn default_spawn(name: String, entry: Job) -> std::io::Result<JoinHandle<()>> {
   thread::Builder::new().name(name).spawn(entry)
}

struct QueueState {
   jobs: VecDeque<Job>,
   idle: usize,
   live: usize,
   spawning: usize,
   next_worker: usize,
   closed: bool,
}

struct PoolShared {
   queue: Mutex<QueueState>,
   wake: Condvar,
}

/// Bounded reusable worker pool for blocking background work.
struct WorkerPool {
   name: &'static str,
   shared: Arc<PoolShared>,
   max_workers: usize,
   spawner: Spawner,
   workers: Mutex<Vec<JoinHandle<()>>>,
}

impl WorkerPool {
   fn new(name: &'static str, max_workers: usize) -> Self {
      Self::with_spawner(name, max_workers, default_spawn)
   }

   fn with_spawner(name: &'static str, max_workers: usize, spawner: Spawner) -> Self {
      Self {
         name,
         shared: Arc::new(PoolShared {
            queue: Mutex::new(QueueState {
               jobs: VecDeque::new(),
               idle: 0,
               live: 0,
               spawning: 0,
               next_worker: 0,
               closed: false,
            }),
            wake: Condvar::new(),
         }),
         max_workers: max_workers.max(1),
         spawner,
         workers: Mutex::new(Vec::new()),
      }
   }

   fn submit(&self, job: impl FnOnce() + Send + 'static) -> bool {
      self.submit_boxed(Box::new(job))
   }

   fn submit_boxed(&self, job: Job) -> bool {
      let mut job = Some(job);
      let (spawn_index, notify) = {
         let mut state = self
            .shared
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
         loop {
            if state.closed {
               return false;
            }
            if state.live > 0 {
               state.jobs.push_back(job.take().expect("job still owned"));
               let need_spawn = state.jobs.len() > state.idle.saturating_add(state.spawning)
                  && state.live.saturating_add(state.spawning) < self.max_workers;
               let notify = state.idle > 0;
               if need_spawn {
                  let index = state.next_worker;
                  state.next_worker = state.next_worker.wrapping_add(1);
                  state.spawning += 1;
                  break (Some(index), notify);
               }
               break (None, true);
            }
            if state.spawning < self.max_workers {
               let index = state.next_worker;
               state.next_worker = state.next_worker.wrapping_add(1);
               state.spawning += 1;
               break (Some(index), false);
            }
            state = self
               .shared
               .wake
               .wait(state)
               .unwrap_or_else(PoisonError::into_inner);
         }
      };

      if notify {
         self.shared.wake.notify_one();
      }

      if let Some(index) = spawn_index {
         let shared = Arc::clone(&self.shared);
         match (self.spawner)(format!("{}-{index}", self.name), Box::new(move || worker_loop(&shared))) {
            Ok(handle) => {
               self
                  .workers
                  .lock()
                  .unwrap_or_else(PoisonError::into_inner)
                  .push(handle);
               let mut state = self
                  .shared
                  .queue
                  .lock()
                  .unwrap_or_else(PoisonError::into_inner);
               state.spawning = state.spawning.saturating_sub(1);
               state.live += 1;
               let accepted = job.take().is_none_or(|pending| {
                  if state.closed {
                     false
                  } else {
                     state.jobs.push_back(pending);
                     true
                  }
               });
               drop(state);
               self.shared.wake.notify_all();
               return accepted;
            },
            Err(err) => {
               log::error!("background worker spawn failed: {err}");
               let mut state = self
                  .shared
                  .queue
                  .lock()
                  .unwrap_or_else(PoisonError::into_inner);
               state.spawning = state.spawning.saturating_sub(1);
               let accepted = job.take().map_or(state.live > 0, |pending| {
                  if state.closed || state.live == 0 {
                     false
                  } else {
                     state.jobs.push_back(pending);
                     true
                  }
               });
               drop(state);
               self.shared.wake.notify_all();
               return accepted;
            },
         }
      }
      true
   }
}

impl Drop for WorkerPool {
   fn drop(&mut self) {
      {
         let mut state = self
            .shared
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
         state.closed = true;
         drop(state);
         self.shared.wake.notify_all();
      }
      let handles = std::mem::take(
         &mut *self
            .workers
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
      );
      for handle in handles {
         let _ = handle.join();
      }
   }
}

fn run_job(job: Job) {
   if panic::catch_unwind(AssertUnwindSafe(job)).is_err() {
      log::error!("background worker caught panic");
   }
}

fn worker_loop(shared: &PoolShared) {
   loop {
      let job = {
         let mut state = shared.queue.lock().unwrap_or_else(PoisonError::into_inner);
         loop {
            if let Some(job) = state.jobs.pop_front() {
               break Some(job);
            }
            if state.closed {
               break None;
            }
            state.idle += 1;
            state = shared
               .wake
               .wait(state)
               .unwrap_or_else(PoisonError::into_inner);
            state.idle -= 1;
         }
      };
      let Some(job) = job else {
         return;
      };
      run_job(job);
   }
}

fn network_pool() -> &'static WorkerPool {
   static POOL: OnceLock<WorkerPool> = OnceLock::new();
   POOL.get_or_init(|| WorkerPool::new("phoenix-bg", NETWORK_WORKERS))
}

fn local_pool() -> &'static WorkerPool {
   static POOL: OnceLock<WorkerPool> = OnceLock::new();
   POOL.get_or_init(|| WorkerPool::new("phoenix-local", LOCAL_WORKERS))
}

impl Engine {
   /// Settles promise `id` with what its worker thread produced, and runs what
   /// awaited it.
   pub fn settle(&self, id: u64, settlement: Settlement) {
      self.with(|ctx| {
         let Some(PendingJob {
            resolve, reject, ..
         }) = ctx
            .userdata::<Registry<'_>>()
            .and_then(|registry| registry.pending.borrow_mut().remove(&id))
         else {
            return;
         };
         let value: rquickjs::Result<Result<Value<'_>, String>> = match settlement {
            Settlement::Fetch(Ok(response)) | Settlement::Discord(Ok(response)) => {
               response_object_owned(&ctx, response).map(|object| Ok(object.into_value()))
            },
            Settlement::Int(Ok(number)) => Ok(Ok(Value::new_int(ctx.clone(), number))),
            Settlement::Int(Err(err)) => Ok(Err(err)),
            Settlement::Text(Ok(text)) => {
               rquickjs::String::from_str(ctx.clone(), &text).map(|text| Ok(text.into_value()))
            },
            Settlement::Rows(Ok(rows)) => serde_json::to_string(&rows)
               .map_err(|err| Exception::throw_internal(&ctx, &err.to_string()))
               .and_then(|json| ctx.json_parse(json))
               .map(Ok),
            Settlement::Json(Ok(Some(json))) => ctx.json_parse(json).map(Ok),
            Settlement::Json(Ok(None)) => Ok(Ok(Value::new_null(ctx.clone()))),
            Settlement::Fetch(Err(err)) => Ok(Err(err.to_string())),
            Settlement::Discord(Err(err)) | Settlement::Text(Err(err)) => Ok(Err(err.to_string())),
            Settlement::Rows(Err(err)) | Settlement::Json(Err(err)) => Ok(Err(err.to_string())),
         };
         let outcome = match value.catch(&ctx) {
            Ok(Ok(value)) => resolve.call::<_, ()>((value,)),
            Ok(Err(message)) => Exception::from_message(ctx.clone(), &message)
               .and_then(|err| reject.call::<_, ()>((err,))),
            Err(err) => {
               let message = err.to_string();
               Exception::from_message(ctx.clone(), &message)
                  .and_then(|err| reject.call::<_, ()>((err,)))
            },
         };
         if let Err(err) = outcome.catch(&ctx) {
            log::error!("settling promise {id}: {err}");
         }
      });
   }
}

/// What a worker thread hands back to settle a promise with.
pub enum Settlement {
   Fetch(Result<fetch::Response, fetch::FetchError>),
   Discord(Result<fetch::Response, discord::DiscordError>),
   Text(Result<String, discord::DiscordError>),
   Int(Result<i32, String>),
   Rows(Result<store::Rows, store::StoreError>),
   Json(Result<Option<String>, store::StoreError>),
}

static ACTIVE_INTERACTIVE: AtomicUsize = AtomicUsize::new(0);

struct InteractivePermit(&'static AtomicUsize);

impl Drop for InteractivePermit {
   fn drop(&mut self) {
      self.0.fetch_sub(1, Ordering::AcqRel);
   }
}

fn try_acquire_interactive(
   counter: &'static AtomicUsize,
   limit: usize,
) -> Option<InteractivePermit> {
   let mut current = counter.load(Ordering::Acquire);
   loop {
      if current >= limit {
         return None;
      }
      match counter.compare_exchange_weak(
         current,
         current + 1,
         Ordering::AcqRel,
         Ordering::Acquire,
      ) {
         Ok(_) => return Some(InteractivePermit(counter)),
         Err(actual) => current = actual,
      }
   }
}

pub(super) struct PendingJob<'js> {
   pub(super) plugin: Option<Box<str>>,
   resolve: Function<'js>,
   reject: Function<'js>,
}

fn register_pending<'js>(
   ctx: &Ctx<'js>,
   plugin: Option<&str>,
) -> rquickjs::Result<(rquickjs::Promise<'js>, u64)> {
   static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

   let (promise, resolve, reject) = ctx.promise()?;
   let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
   ctx.userdata::<Registry<'js>>()
      .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?
      .pending
      .borrow_mut()
      .insert(
         id,
         PendingJob {
            plugin: plugin.map(Into::into),
            resolve,
            reject,
         },
      );
   Ok((promise, id))
}

fn rejected_promise<'js>(
   ctx: &Ctx<'js>,
   message: &str,
) -> rquickjs::Result<rquickjs::Promise<'js>> {
   let (promise, _, reject) = ctx.promise()?;
   let error = Exception::from_message(ctx.clone(), message)?;
   reject.call::<_, ()>((error,))?;
   Ok(promise)
}

fn reject_pending(ctx: &Ctx<'_>, id: u64, message: &str) -> rquickjs::Result<()> {
   let Some(PendingJob { reject, .. }) = ctx
      .userdata::<Registry<'_>>()
      .and_then(|registry| registry.pending.borrow_mut().remove(&id))
   else {
      return Ok(());
   };
   let error = Exception::from_message(ctx.clone(), message)?;
   reject.call::<_, ()>((error,))
}

fn run_work_catching(id: u64, work: impl FnOnce() -> Settlement + Send + 'static) -> Settlement {
   panic::catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|_| {
      log::error!("background job {id} panicked");
      Settlement::Int(Err("background task panicked".to_owned()))
   })
}

fn settle_job(id: u64, work: impl FnOnce() -> Settlement + Send + 'static) {
   let settlement = run_work_catching(id, work);
   if let Some(engine) = crate::engine() {
      engine.settle(id, settlement);
   }
}

fn schedule_in_pool<'js>(
   ctx: &Ctx<'js>,
   plugin: Option<&str>,
   pool: &WorkerPool,
   work: impl FnOnce() -> Settlement + Send + 'static,
) -> rquickjs::Result<rquickjs::Promise<'js>> {
   let (promise, id) = register_pending(ctx, plugin)?;
   if !pool.submit(move || settle_job(id, work)) {
      reject_pending(ctx, id, "failed to start background worker")?;
   }
   Ok(promise)
}

/// Runs network or general blocking `work` on the bounded background pool and
/// returns a promise it settles.
pub fn in_background<'js>(
   ctx: &Ctx<'js>,
   work: impl FnOnce() -> Settlement + Send + 'static,
) -> rquickjs::Result<rquickjs::Promise<'js>> {
   schedule_in_pool(ctx, None, network_pool(), work)
}

/// Drops the job's JS continuation if its plugin unloads before it finishes.
pub fn in_background_for<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   work: impl FnOnce() -> Settlement + Send + 'static,
) -> rquickjs::Result<rquickjs::Promise<'js>> {
   schedule_in_pool(ctx, Some(plugin), network_pool(), work)
}

/// Runs fast local store queries on a dedicated small pool so slow network
/// fetches cannot block them.
pub fn in_background_local<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   work: impl FnOnce() -> Settlement + Send + 'static,
) -> rquickjs::Result<rquickjs::Promise<'js>> {
   schedule_in_pool(ctx, Some(plugin), local_pool(), work)
}

fn schedule_interactive<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   counter: &'static AtomicUsize,
   limit: usize,
   spawner: Spawner,
   work: impl FnOnce() -> Settlement + Send + 'static,
) -> rquickjs::Result<rquickjs::Promise<'js>> {
   let Some(permit) = try_acquire_interactive(counter, limit) else {
      return rejected_promise(ctx, "too many interactive dialogs in flight");
   };
   let (promise, id) = register_pending(ctx, Some(plugin))?;
   if let Err(err) = spawner(
      "phoenix-dialog".to_owned(),
      Box::new(move || {
         let settlement = run_work_catching(id, work);
         // Release the dialog slot before running JS continuations so chained
         // `await ui.choose(...)` flows never block themselves.
         drop(permit);
         if let Some(engine) = crate::engine() {
            engine.settle(id, settlement);
         }
      }),
   ) {
      log::error!("interactive worker spawn failed: {err}");
      reject_pending(ctx, id, "failed to start interactive worker")?;
   }
   Ok(promise)
}

/// Runs a long-lived user dialog on its own bounded worker thread so open
/// modals never occupy the shared background pools or spawn unbounded threads.
pub fn in_background_interactive<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   work: impl FnOnce() -> Settlement + Send + 'static,
) -> rquickjs::Result<rquickjs::Promise<'js>> {
   schedule_interactive(
      ctx,
      plugin,
      &ACTIVE_INTERACTIVE,
      MAX_INTERACTIVE_WORKERS,
      default_spawn,
      work,
   )
}

#[cfg(test)]
mod tests {
   use std::{
      collections::HashSet,
      sync::{
         atomic::{AtomicUsize, Ordering},
         mpsc,
      },
      time::Duration,
   };

   use super::*;

   #[test]
   fn bounded_pool_reuses_worker_and_recovers_from_panics() {
      let pool = WorkerPool::new("test-bg", 1);

      let (tx1, rx1) = mpsc::channel();
      assert!(pool.submit(move || {
         let _ = tx1.send(thread::current().id());
      }));
      let first_tid = rx1
         .recv_timeout(Duration::from_secs(2))
         .expect("first job should complete");

      assert!(pool.submit(|| {
         panic!("expected test panic inside worker");
      }));

      let (tx2, rx2) = mpsc::channel();
      assert!(pool.submit(move || {
         let _ = tx2.send((thread::current().id(), 42_u32));
      }));
      let (second_tid, value) = rx2
         .recv_timeout(Duration::from_secs(2))
         .expect("job after panic should still run");
      assert_eq!(value, 42);
      assert_eq!(
         first_tid, second_tid,
         "single worker thread must survive a panicking job"
      );
   }

   #[test]
   fn bounded_pool_caps_workers_under_concurrent_burst() {
      let pool = WorkerPool::new("test-burst", 4);
      let completed = Arc::new(AtomicUsize::new(0));
      let tids = Arc::new(Mutex::new(HashSet::new()));

      for _ in 0..24 {
         let completed = Arc::clone(&completed);
         let tids = Arc::clone(&tids);
         assert!(pool.submit(move || {
            tids
               .lock()
               .unwrap_or_else(PoisonError::into_inner)
               .insert(thread::current().id());
            thread::sleep(Duration::from_millis(5));
            completed.fetch_add(1, Ordering::Relaxed);
         }));
      }

      drop(pool);
      assert_eq!(completed.load(Ordering::Relaxed), 24);
      let unique_threads = tids.lock().unwrap_or_else(PoisonError::into_inner).len();
      assert!(
         (1..=4).contains(&unique_threads),
         "expected between 1 and 4 worker threads, saw {unique_threads}"
      );
   }

   #[test]
   fn burst_spawns_extra_workers_even_when_one_worker_is_idle() {
      let pool = WorkerPool::new("test-scale", 3);

      // Warm a single worker and let it return to idle.
      let (warm_tx, warm_rx) = mpsc::channel();
      assert!(pool.submit(move || {
         let _ = warm_tx.send(());
      }));
      warm_rx
         .recv_timeout(Duration::from_secs(2))
         .expect("warm job should complete");
      thread::sleep(Duration::from_millis(15));

      // Submit three overlapping jobs that require three concurrent workers to finish.
      let gate = Arc::new((Mutex::new(0_usize), Condvar::new()));
      let (done_tx, done_rx) = mpsc::channel();
      for _ in 0..3 {
         let gate = Arc::clone(&gate);
         let done_tx = done_tx.clone();
         assert!(pool.submit(move || {
            {
               let mut arrived = gate.0.lock().unwrap_or_else(PoisonError::into_inner);
               *arrived += 1;
               if *arrived == 3 {
                  gate.1.notify_all();
               } else {
                  let _ = gate.1.wait_timeout_while(
                     arrived,
                     Duration::from_secs(2),
                     |count| *count < 3,
                  );
               }
            }
            let _ = done_tx.send(thread::current().id());
         }));
      }

      let mut tids = HashSet::new();
      for _ in 0..3 {
         tids.insert(
            done_rx
               .recv_timeout(Duration::from_secs(2))
               .expect("all 3 concurrent jobs should complete"),
         );
      }
      assert_eq!(tids.len(), 3, "burst must scale to 3 parallel workers");
   }

   fn failing_spawn(_name: String, _entry: Job) -> std::io::Result<JoinHandle<()>> {
      Err(std::io::Error::new(
         std::io::ErrorKind::WouldBlock,
         "simulated spawn failure",
      ))
   }

   #[test]
   fn spawn_failure_rejects_promises_and_leaves_no_pending_or_stranded_jobs() {
      use phoenix_sigs::registry::GatewayRegistry;

      static FAIL_COUNTER: AtomicUsize = AtomicUsize::new(0);

      let failing_pool = WorkerPool::with_spawner("fail-bg", 2, failing_spawn);
      assert!(!failing_pool.submit(|| {}));
      assert!(
         failing_pool
            .shared
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .jobs
            .is_empty()
      );

      let engine = Engine::new(&GatewayRegistry::default()).expect("engine");
      let rejected = Arc::new(Mutex::new(Vec::<String>::new()));
      let rejected_bg = Arc::clone(&rejected);
      let rejected_int = Arc::clone(&rejected);

      engine.with(|ctx| {
         let p1 = schedule_in_pool(&ctx, Some("test"), &failing_pool, || Settlement::Int(Ok(1)))
            .expect("pool promise");
         let capture1 = rquickjs::Function::new(ctx.clone(), move |err: Value<'_>| {
            let msg = err
               .as_object()
               .and_then(|o| o.get::<_, String>("message").ok())
               .unwrap_or_default();
            rejected_bg
               .lock()
               .unwrap_or_else(PoisonError::into_inner)
               .push(msg);
         })
         .expect("catch fn 1");
         let then1 = p1.then().expect("then 1");
         then1
            .call::<_, ()>((rquickjs::function::This(p1.clone()), Value::new_undefined(ctx.clone()), capture1))
            .expect("attach 1");

         let p2 = schedule_interactive(&ctx, "test", &FAIL_COUNTER, 2, failing_spawn, || {
            Settlement::Int(Ok(2))
         })
         .expect("interactive promise");
         assert_eq!(FAIL_COUNTER.load(Ordering::Acquire), 0);
         let capture2 = rquickjs::Function::new(ctx.clone(), move |err: Value<'_>| {
            let msg = err
               .as_object()
               .and_then(|o| o.get::<_, String>("message").ok())
               .unwrap_or_default();
            rejected_int
               .lock()
               .unwrap_or_else(PoisonError::into_inner)
               .push(msg);
         })
         .expect("catch fn 2");
         let then2 = p2.then().expect("then 2");
         then2
            .call::<_, ()>((rquickjs::function::This(p2.clone()), Value::new_undefined(ctx.clone()), capture2))
            .expect("attach 2");

         assert!(
            ctx.userdata::<Registry<'_>>()
               .expect("registry")
               .pending
               .borrow()
               .is_empty(),
            "failed spawns must not leak pending entries"
         );
      });

      let msgs = rejected
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .clone();
      assert_eq!(msgs.len(), 2);
      assert!(msgs[0].contains("background worker"));
      assert!(msgs[1].contains("interactive worker"));
   }

   #[test]
   fn interactive_cap_rejects_excess_dialogs_and_releases_on_completion() {
      use phoenix_sigs::registry::GatewayRegistry;

      static TEST_INTERACTIVE: AtomicUsize = AtomicUsize::new(0);
      TEST_INTERACTIVE.store(0, Ordering::Release);

      let engine = Engine::new(&GatewayRegistry::default()).expect("engine");
      let gate = Arc::new((Mutex::new(false), Condvar::new()));
      let rejected = Arc::new(AtomicUsize::new(0));
      let rejected_cb = Arc::clone(&rejected);

      engine.with(|ctx| {
         for _ in 0..2 {
            let g = Arc::clone(&gate);
            let _ = schedule_interactive(
               &ctx,
               "test",
               &TEST_INTERACTIVE,
               2,
               default_spawn,
               move || {
                  let (lock, cv) = &*g;
                  let mut open = lock.lock().unwrap_or_else(PoisonError::into_inner);
                  while !*open {
                     open = cv.wait(open).unwrap_or_else(PoisonError::into_inner);
                  }
                  drop(open);
                  Settlement::Int(Ok(0))
               },
            )
            .expect("within cap");
         }
         assert_eq!(TEST_INTERACTIVE.load(Ordering::Acquire), 2);

         // Third concurrent dialog exceeds cap=2 and rejects cleanly without spawning.
         let overflow =
            schedule_interactive(&ctx, "test", &TEST_INTERACTIVE, 2, default_spawn, || {
               Settlement::Int(Ok(99))
            })
            .expect("overflow promise");
         assert_eq!(TEST_INTERACTIVE.load(Ordering::Acquire), 2);
         let on_err = rquickjs::Function::new(ctx.clone(), move |_err: Value<'_>| {
            rejected_cb.fetch_add(1, Ordering::Relaxed);
         })
         .expect("on_err");
         let then = overflow.then().expect("then");
         then
            .call::<_, ()>((
               rquickjs::function::This(overflow.clone()),
               Value::new_undefined(ctx.clone()),
               on_err,
            ))
            .expect("attach");
      });

      assert_eq!(rejected.load(Ordering::Relaxed), 1);

      {
         let (lock, cv) = &*gate;
         *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
         cv.notify_all();
      }
      let deadline = std::time::Instant::now() + Duration::from_secs(2);
      while TEST_INTERACTIVE.load(Ordering::Acquire) != 0 {
         assert!(std::time::Instant::now() < deadline, "permits did not release");
         thread::sleep(Duration::from_millis(5));
      }
   }

   #[test]
   fn settle_rejects_promise_when_json_settlement_is_malformed() {
      use phoenix_sigs::registry::GatewayRegistry;

      let engine = Engine::new(&GatewayRegistry::default()).expect("engine");
      let rejected = Arc::new(AtomicUsize::new(0));
      let rejected_cb = Arc::clone(&rejected);
      let id = engine.with(|ctx| {
         let (promise, id) = register_pending(&ctx, Some("test")).expect("register");
         let on_err = rquickjs::Function::new(ctx.clone(), move |_err: Value<'_>| {
            rejected_cb.fetch_add(1, Ordering::Relaxed);
         })
         .expect("on_err");
         let then = promise.then().expect("then");
         then
            .call::<_, ()>((
               rquickjs::function::This(promise.clone()),
               Value::new_undefined(ctx.clone()),
               on_err,
            ))
            .expect("attach");
         id
      });

      engine.settle(id, Settlement::Json(Ok(Some("{not valid json".to_owned()))));
      assert_eq!(rejected.load(Ordering::Relaxed), 1);
   }
}
