//! The one compatibility seam between the two Vortex releases the store
//! builds against — 0.95 on the feature branch and 0.99 when the dependabot
//! bump lands. `build.rs` emits `vortex_099` from the locked `vortex`
//! version, and every spelling that moved lives in this module alone:
//!
//! - [`compare`]: 0.99's compare kernel takes an explicit `CompareMode`;
//!   0.95's takes the operator alone. Every caller declines a float column
//!   before the kernel, so the total order that mode names is the only order
//!   the store ever asks for — the answer is identical either way.
//! - [`StoreRuntime`]: 0.95's `CurrentThreadRuntime` sits behind 0.99's
//!   `smol` cargo feature, which the 0.95 facade does not have. On 0.99 the
//!   session handle addresses a dispatcher whose spawns land on the calling
//!   thread's own single-thread runtime while that thread drives a future
//!   (the current-thread runtime's cooperative shape), and on a fallback
//!   pool outside any drive. `block_on` drives on a thread-local
//!   single-thread runtime.

use std::future::Future;
use std::sync::Arc;

use relate_core::Result;
use vortex::array::builtins::ArrayBuiltins;
#[cfg(vortex_099)]
use vortex::array::scalar_fn::builtin::operators::CompareMode;
use vortex::array::scalar_fn::builtin::operators::CompareOperator;
use vortex::array::ArrayRef;
use vortex::dtype::DType;
use vortex::io::runtime::Handle;
use vortex::layout::LayoutStrategy;
use vortex::session::VortexSession;

/// The store's blocking runtime, as the reads use it: `block_on` drives one
/// future on the caller's thread and `handle` is the session handle that
/// spawned Vortex tasks dispatch through.
pub(crate) trait StoreBlocking {
    fn block_on<Fut, R>(&self, fut: Fut) -> R
    where
        Fut: Future<Output = R>;
    fn handle(&self) -> Handle;
}

// The blocking-runtime drives since the last take — the `test-hooks` counter
// proving what a store read pays the compatibility seam per call: one
// `block_on` per cold chunk read, none from a warm or retained-probe read.
#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    static BLOCK_ONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "test-hooks"))]
pub(super) fn note_block_on() {
    BLOCK_ONS.with(|drives| drives.set(drives.get() + 1));
}

/// The runtime drives since the last call — a test hook for the facade's
/// differential tests.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub fn take_block_ons() -> u64 {
    BLOCK_ONS.with(|drives| drives.replace(0))
}

/// The comparison's truth array through the Vortex compare kernel — one
/// spelling per release (see the module doc).
pub(crate) fn compare(
    lhs: ArrayRef,
    rhs: ArrayRef,
    operator: CompareOperator,
) -> vortex::error::VortexResult<ArrayRef> {
    #[cfg(vortex_099)]
    let result = lhs.compare(rhs, operator, CompareMode::TOTAL_ORDER);
    #[cfg(not(vortex_099))]
    let result = lhs.compare(rhs, operator);
    result
}

/// Seal `arrays` into one Vortex file with `strategy`, driving the write on
/// the store's own runtime (0.95) or on the thread's 0.99 driver. The write's
/// spawned tasks dispatch through the session handle, which lands them on the
/// same driver, so the whole write is one cooperative block (see the module
/// doc).
#[cfg(not(vortex_099))]
pub(crate) fn write_file(
    rt: &StoreRuntime,
    session: &VortexSession,
    strategy: Arc<dyn LayoutStrategy>,
    dtype: DType,
    arrays: Vec<ArrayRef>,
) -> Result<Vec<u8>> {
    seal_on(rt, session, strategy, dtype, arrays)
}

/// [`write_file`] on 0.99: the driver is the thread's own, and the write is
/// driven inside it so its spawned tasks land there too.
#[cfg(vortex_099)]
pub(crate) fn write_file(
    _rt: &StoreRuntime,
    session: &VortexSession,
    strategy: Arc<dyn LayoutStrategy>,
    dtype: DType,
    arrays: Vec<ArrayRef>,
) -> Result<Vec<u8>> {
    release::with_driver(|driver| seal_on(driver, session, strategy, dtype, arrays))
}

fn seal_on<B: vortex::io::runtime::BlockingRuntime>(
    driver: &B,
    session: &VortexSession,
    strategy: Arc<dyn LayoutStrategy>,
    dtype: DType,
    arrays: Vec<ArrayRef>,
) -> Result<Vec<u8>> {
    use vortex::array::iter::ArrayIteratorAdapter;
    use vortex::file::WriteOptionsSessionExt;

    let mut bytes = Vec::new();
    let iter = ArrayIteratorAdapter::new(dtype, arrays.into_iter().map(Ok));
    session
        .write_options()
        .with_strategy(strategy)
        .blocking(driver)
        .write(&mut bytes, iter)
        .map_err(super::vortex_error)?;
    Ok(bytes)
}

#[cfg(not(vortex_099))]
mod release {
    use std::future::Future;

    use vortex::io::runtime::current::CurrentThreadRuntime;
    use vortex::io::runtime::{BlockingRuntime, Handle};

    /// 0.95's current-thread runtime: it is `Send + Sync`, so every table
    /// owns one, exactly as before this seam existed.
    pub(crate) type StoreRuntime = CurrentThreadRuntime;

    impl super::StoreBlocking for StoreRuntime {
        fn block_on<Fut, R>(&self, fut: Fut) -> R
        where
            Fut: Future<Output = R>,
        {
            #[cfg(any(test, feature = "test-hooks"))]
            super::note_block_on();
            BlockingRuntime::block_on(self, fut)
        }

        fn handle(&self) -> Handle {
            BlockingRuntime::handle(self)
        }
    }
}

#[cfg(vortex_099)]
mod release {
    use std::cell::Cell;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, LazyLock, Mutex};

    use vortex::io::runtime::single::SingleThreadRuntime;
    use vortex::io::runtime::{
        AbortHandle, AbortHandleRef, BlockingRuntime, Executor, Handle, Task,
    };

    /// The 0.99 store runtime: stateless, because the driver it blocks on is
    /// a thread local and the executor the session names is process-wide.
    pub(crate) struct StoreRuntime;

    impl StoreRuntime {
        pub(crate) fn new() -> Self {
            Self
        }
    }

    impl super::StoreBlocking for StoreRuntime {
        fn block_on<Fut, R>(&self, fut: Fut) -> R
        where
            Fut: Future<Output = R>,
        {
            #[cfg(any(test, feature = "test-hooks"))]
            super::note_block_on();
            drive(fut)
        }

        fn handle(&self) -> Handle {
            Handle::new(Arc::downgrade(&DISPATCH))
        }
    }

    /// Drive `fut` on this thread's single-thread runtime, marking the thread
    /// as driving so a task spawned from inside it lands here too — the
    /// current-thread runtime's cooperative shape, without the `smol`
    /// feature that gates it on 0.99.
    pub(super) fn drive<Fut, R>(fut: Fut) -> R
    where
        Fut: Future<Output = R>,
    {
        let _driving = Driving::enter();
        DRIVER.with(|driver| BlockingRuntime::block_on(driver, fut))
    }

    /// [`drive`] for a synchronous `BlockingRuntime` call (the seal's write):
    /// the thread is marked driving and handed its own runtime.
    pub(super) fn with_driver<R>(run: impl FnOnce(&SingleThreadRuntime) -> R) -> R {
        let _driving = Driving::enter();
        DRIVER.with(run)
    }

    thread_local! {
        static DRIVER: SingleThreadRuntime = SingleThreadRuntime::default();
        static DRIVING: Cell<bool> = const { Cell::new(false) };
    }

    /// Marks the thread as driving for the guard's lifetime, restoring the
    /// previous answer on exit (a pool job may run inside another drive).
    struct Driving(bool);

    impl Driving {
        fn enter() -> Self {
            Self(DRIVING.with(|driving| driving.replace(true)))
        }
    }

    impl Drop for Driving {
        fn drop(&mut self) {
            DRIVING.with(|driving| driving.set(self.0));
        }
    }

    /// The session's executor: a task spawned while this thread drives goes
    /// onto its driver; anything spawned outside a drive (a synchronous
    /// decode helper) takes the process-wide fallback pool instead.
    struct Dispatcher;

    static DISPATCH: LazyLock<Arc<dyn Executor>> = LazyLock::new(|| Arc::new(Dispatcher));

    impl Dispatcher {
        fn driver(&self) -> Option<Handle> {
            DRIVING
                .with(Cell::get)
                .then(|| DRIVER.with(|driver| driver.handle()))
        }
    }

    impl Executor for Dispatcher {
        fn spawn(&self, fut: Pin<Box<dyn Future<Output = ()> + Send + 'static>>) -> AbortHandleRef {
            match self.driver() {
                Some(handle) => Box::new(Spawned(Some(handle.spawn(fut)))),
                None => fallback_pool().submit(Box::new(move |driver| {
                    BlockingRuntime::block_on(driver, fut);
                })),
            }
        }

        fn spawn_cpu(&self, task: Box<dyn FnOnce() + Send + 'static>) -> AbortHandleRef {
            match self.driver() {
                Some(handle) => Box::new(Spawned(Some(handle.spawn_cpu(task)))),
                None => fallback_pool().submit(Box::new(move |_driver| task())),
            }
        }

        fn spawn_blocking_io(&self, task: Box<dyn FnOnce() + Send + 'static>) -> AbortHandleRef {
            self.spawn_cpu(task)
        }
    }

    /// A task spawned onto the driving thread. Vortex drops this handle when
    /// it loses interest but expects the task to finish (the runtime's
    /// contract), so an ordinary drop detaches; only `abort` cancels.
    struct Spawned(Option<Task<()>>);

    impl AbortHandle for Spawned {
        fn abort(mut self: Box<Self>) {
            drop(self.0.take());
        }
    }

    impl Drop for Spawned {
        fn drop(&mut self) {
            if let Some(task) = self.0.take() {
                task.detach();
            }
        }
    }

    /// The fallback for a spawn outside any drive: a fixed worker pool (one
    /// thread per available core), each worker driving jobs on its own
    /// single-thread runtime.
    struct Pool {
        jobs: Mutex<mpsc::Sender<Job>>,
    }

    type Job = Box<dyn FnOnce(&SingleThreadRuntime) + Send + 'static>;

    fn fallback_pool() -> &'static Pool {
        static POOL: LazyLock<Pool> = LazyLock::new(Pool::new);
        &POOL
    }

    impl Pool {
        fn new() -> Self {
            let (send, recv) = mpsc::channel::<Job>();
            let recv = Arc::new(Mutex::new(recv));
            let workers =
                std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
            for _ in 0..workers {
                let recv = Arc::clone(&recv);
                std::thread::spawn(move || {
                    let driver = SingleThreadRuntime::default();
                    // One waiter holds the queue lock in `recv`; the others
                    // wait on the lock, so a finished worker takes the next
                    // job without contending with the blocked receiver.
                    loop {
                        let job = match recv.lock() {
                            Ok(queue) => queue.recv(),
                            Err(_) => return,
                        };
                        let Ok(job) = job else { return };
                        job(&driver);
                    }
                });
            }
            Self {
                jobs: Mutex::new(send),
            }
        }

        /// Queue `run`, answering the handle that marks the job cancelled
        /// before a worker reaches it. A job already running completes (a
        /// decode is read-only, so the abandoned answer is simply dropped).
        fn submit(&self, run: Job) -> AbortHandleRef {
            let cancelled = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&cancelled);
            if let Ok(jobs) = self.jobs.lock() {
                let _ = jobs.send(Box::new(move |driver| {
                    if !flag.load(Ordering::Acquire) {
                        run(driver);
                    }
                }));
            }
            Box::new(Cancelled(cancelled))
        }
    }

    struct Cancelled(Arc<AtomicBool>);

    impl AbortHandle for Cancelled {
        fn abort(self: Box<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }
}

pub(crate) use release::StoreRuntime;
