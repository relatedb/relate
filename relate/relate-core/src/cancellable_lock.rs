//! A lock whose waiter stops on its cancellation (ADR-0111): the one
//! wait a commit queued behind another holder takes, so a statement's
//! cancellation and its deadline (ADR-0692) reach a commit that has not
//! started its own work yet. A guard is generic over how it holds the
//! lock — borrowed, or owned through an `Arc` so a held lock can cross
//! to the thread that finishes the work.

use std::borrow::Borrow;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::{CancelToken, Error, Result};

/// How long a cancellable waiter sleeps between cancellation polls.
const POLL: Duration = Duration::from_millis(20);

/// What a panic while the lock is held leaves behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnPanic {
    /// The guard's drop releases the lock as on any exit: the holder's
    /// work left nothing the next holder could misread.
    Release,
    /// The lock refuses every later acquire: the holder's work may be
    /// half done, and only a recovery outside the lock may finish it.
    Poison,
}

/// A mutual-exclusion lock with no protected value, whose acquire polls
/// a [`CancelToken`] while it waits.
#[derive(Debug)]
pub struct CancellableLock {
    state: Mutex<LockState>,
    freed: Condvar,
    on_panic: OnPanic,
}

#[derive(Debug, Default)]
struct LockState {
    held: bool,
    poisoned: bool,
}

/// A held [`CancellableLock`], released on drop.
#[derive(Debug)]
pub struct CancellableGuard<L: Borrow<CancellableLock>> {
    lock: L,
    /// Whether the guard was taken while its thread was already
    /// unwinding (a drop-time cleanup): only a panic that starts while
    /// the lock is held poisons it.
    taken_unwinding: bool,
}

impl CancellableLock {
    pub fn new(on_panic: OnPanic) -> Self {
        Self {
            state: Mutex::default(),
            freed: Condvar::new(),
            on_panic,
        }
    }

    /// The lock's state. Poison or not, every writer sets its fields
    /// whole under the mutex, so a panic elsewhere never tears it: the
    /// lock's own poisoning is [`LockState::poisoned`], set by policy.
    fn state(&self) -> MutexGuard<'_, LockState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Acquire `lock`. With `cancel` the wait polls it between short
    /// slices and checks it once more before taking the lock, so a waiter
    /// whose statement was cancelled or timed out stops instead of
    /// starting late; without one the wait blocks. A lock a panicking
    /// holder poisoned ([`OnPanic::Poison`]) refuses.
    pub fn acquire<L: Borrow<Self>>(
        lock: L,
        cancel: Option<&CancelToken>,
    ) -> Result<CancellableGuard<L>> {
        let this = lock.borrow();
        let mut state = this.state();
        loop {
            if state.poisoned {
                return Err(Error::internal(
                    "a lock holder panicked and left the lock poisoned",
                ));
            }
            if !state.held {
                break;
            }
            state = match cancel {
                Some(cancel) => {
                    cancel.check()?;
                    this.freed
                        .wait_timeout(state, POLL)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                None => this
                    .freed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner),
            };
        }
        if let Some(cancel) = cancel {
            cancel.check()?;
        }
        state.held = true;
        drop(state);
        Ok(CancellableGuard {
            lock,
            taken_unwinding: std::thread::panicking(),
        })
    }

    /// Whether the lock is held.
    pub fn is_held(&self) -> bool {
        self.state().held
    }
}

impl<L: Borrow<CancellableLock>> Drop for CancellableGuard<L> {
    fn drop(&mut self) {
        let lock = self.lock.borrow();
        let mut state = lock.state();
        state.held = false;
        state.poisoned |=
            lock.on_panic == OnPanic::Poison && std::thread::panicking() && !self.taken_unwinding;
        drop(state);
        // Every waiter wakes and re-checks: a waiter woken alone could be
        // one whose cancellation then returns it without the lock, and the
        // wakeup would be lost to a waiter that blocks without a token.
        lock.freed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn lock(on_panic: OnPanic) -> Arc<CancellableLock> {
        Arc::new(CancellableLock::new(on_panic))
    }

    #[test]
    fn a_waiter_stops_on_its_cancellation() {
        let lock = lock(OnPanic::Release);
        let held = CancellableLock::acquire(Arc::clone(&lock), None).unwrap();
        let token = CancelToken::new();
        let waiter = {
            let lock = Arc::clone(&lock);
            let token = token.clone();
            std::thread::spawn(move || CancellableLock::acquire(lock, Some(&token)).map(drop))
        };
        token.cancel();
        assert!(matches!(waiter.join().unwrap(), Err(Error::Cancelled)));
        drop(held);
        assert!(!lock.is_held());
        drop(CancellableLock::acquire(&*lock, Some(&CancelToken::new())).unwrap());
    }

    /// A released lock wakes every waiter: a cancelled one that stops
    /// cannot swallow the wakeup a waiter without a token needs.
    #[test]
    fn a_cancelled_waiter_never_swallows_a_blocking_waiters_wakeup() {
        for _ in 0..50 {
            let lock = lock(OnPanic::Release);
            let held = CancellableLock::acquire(Arc::clone(&lock), None).unwrap();
            let token = CancelToken::new();
            let cancelled = {
                let lock = Arc::clone(&lock);
                let token = token.clone();
                std::thread::spawn(move || CancellableLock::acquire(lock, Some(&token)).map(drop))
            };
            let (tx, rx) = std::sync::mpsc::channel();
            let blocking = {
                let lock = Arc::clone(&lock);
                std::thread::spawn(move || {
                    let acquired = CancellableLock::acquire(lock, None).map(drop);
                    tx.send(acquired.is_ok()).unwrap();
                })
            };
            std::thread::sleep(Duration::from_millis(2));
            token.cancel();
            drop(held);
            assert_eq!(
                rx.recv_timeout(Duration::from_secs(10)),
                Ok(true),
                "the blocking waiter took the released lock"
            );
            blocking.join().unwrap();
            let _ = cancelled.join().unwrap();
        }
    }

    #[test]
    fn a_released_lock_wakes_its_waiter() {
        let lock = lock(OnPanic::Release);
        let held = CancellableLock::acquire(Arc::clone(&lock), None).unwrap();
        let waiter = {
            let lock = Arc::clone(&lock);
            std::thread::spawn(move || CancellableLock::acquire(lock, None).map(drop))
        };
        drop(held);
        waiter.join().unwrap().unwrap();
        assert!(!lock.is_held());
    }

    #[test]
    fn a_panicking_holder_releases_or_poisons_by_policy() {
        for (on_panic, refuses) in [(OnPanic::Release, false), (OnPanic::Poison, true)] {
            let lock = lock(on_panic);
            let holder = Arc::clone(&lock);
            let _ = std::thread::spawn(move || {
                let _held = CancellableLock::acquire(holder, None).unwrap();
                panic!("the holder panics");
            })
            .join();
            assert!(!lock.is_held(), "{on_panic:?}: the panic released the lock");
            let next = CancellableLock::acquire(&*lock, Some(&CancelToken::new()));
            assert_eq!(next.is_err(), refuses, "{on_panic:?}");
        }
    }

    /// A guard a drop-time cleanup takes while its thread already unwinds
    /// — a persist-on-drop checkpoint — finishes its work under the lock:
    /// that unwinding started before the lock was held, so it poisons
    /// nothing.
    #[test]
    fn a_guard_taken_while_unwinding_does_not_poison() {
        struct TakesOnDrop(Arc<CancellableLock>);
        impl Drop for TakesOnDrop {
            fn drop(&mut self) {
                assert!(std::thread::panicking());
                drop(CancellableLock::acquire(&*self.0, None).unwrap());
            }
        }
        let lock = lock(OnPanic::Poison);
        let held = Arc::clone(&lock);
        let _ = std::thread::spawn(move || {
            let _cleanup = TakesOnDrop(held);
            panic!("unwind through the cleanup");
        })
        .join();
        assert!(
            CancellableLock::acquire(&*lock, None).is_ok(),
            "the cleanup's guard poisoned nothing"
        );
    }

    #[test]
    fn a_poisoned_state_mutex_still_grants_the_lock() {
        let lock = lock(OnPanic::Release);
        let poisoner = Arc::clone(&lock);
        let _ = std::thread::spawn(move || {
            let _state = poisoner.state.lock().unwrap();
            panic!("poison the state mutex");
        })
        .join();
        assert!(lock.state.is_poisoned());
        let held = CancellableLock::acquire(&*lock, None).unwrap();
        assert!(lock.is_held());
        drop(held);
        assert!(!lock.is_held());
    }
}
