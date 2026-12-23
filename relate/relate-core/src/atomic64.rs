//! 64-bit atomics for every target.
//!
//! Targets with native 64-bit atomics (x86_64, aarch64, wasm32) re-export
//! `std::sync::atomic`: the build is exactly what it was. Targets whose
//! maximum atomic width is 32, such as the ESP32 family
//! (`xtensa-esp32-espidf`, `riscv32imc-esp-espidf`), take `portable-atomic`'s
//! lock-based fallback behind a thin wrapper that keeps std's method names.
//!
//! Engine code (`relate/*`) imports `AtomicU64` and `AtomicI64` from here,
//! never from `std::sync::atomic` (ADR-1026). Nothing enforces that yet: a
//! direct std import compiles on native and breaks the 32-bit build, which a
//! target compile check and a source guard are to catch.

#[cfg(target_has_atomic = "64")]
pub use std::sync::atomic::{AtomicI64, AtomicU64};

#[cfg(not(target_has_atomic = "64"))]
pub use fallback::{AtomicI64, AtomicU64};

// Compiled for tests on every target, so the wrapper is built and exercised
// by the ordinary host test run, not only on a target that uses it.
#[cfg(any(test, not(target_has_atomic = "64")))]
#[cfg_attr(
    target_has_atomic = "64",
    allow(dead_code, reason = "built for tests only where std has the types")
)]
mod fallback {
    use std::sync::atomic::Ordering;

    macro_rules! wide_atomic {
        ($name:ident, $int:ty) => {
            /// `portable_atomic`'s type with std's API: every method derefs
            /// through, plus `try_update`, std's name for `fetch_update`
            /// since Rust 1.95 (std deprecates the old name; `portable_atomic`
            /// carries only that one).
            #[derive(Default)]
            #[repr(transparent)]
            pub struct $name(portable_atomic::$name);

            impl $name {
                pub const fn new(v: $int) -> Self {
                    Self(portable_atomic::$name::new(v))
                }

                pub const fn into_inner(self) -> $int {
                    self.0.into_inner()
                }

                pub fn try_update(
                    &self,
                    set_order: Ordering,
                    fetch_order: Ordering,
                    f: impl FnMut($int) -> Option<$int>,
                ) -> Result<$int, $int> {
                    self.0.fetch_update(set_order, fetch_order, f)
                }
            }

            impl std::fmt::Debug for $name {
                fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    std::fmt::Debug::fmt(&self.0, f)
                }
            }

            impl std::ops::Deref for $name {
                type Target = portable_atomic::$name;
                fn deref(&self) -> &Self::Target {
                    &self.0
                }
            }

            impl std::ops::DerefMut for $name {
                fn deref_mut(&mut self) -> &mut Self::Target {
                    &mut self.0
                }
            }
        };
    }

    wide_atomic!(AtomicU64, u64);
    wide_atomic!(AtomicI64, i64);

    #[cfg(test)]
    mod tests {
        use super::*;

        // Const construction: the engine initialises statics this way.
        static CONST_BUILT: AtomicU64 = AtomicU64::new(1);

        #[test]
        fn the_wrapper_keeps_std_names_and_const_construction() {
            assert_eq!(CONST_BUILT.load(Ordering::Relaxed), 1);
            let a = AtomicU64::new(7);
            assert_eq!(a.load(Ordering::Relaxed), 7);
            assert_eq!(a.fetch_add(3, Ordering::Relaxed), 7);
            assert_eq!(
                a.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| Some(v * 2)),
                Ok(10)
            );
            assert_eq!(a.load(Ordering::Relaxed), 20);
            assert_eq!(
                a.try_update(Ordering::Relaxed, Ordering::Relaxed, |_| None),
                Err(20)
            );
            assert_eq!(a.into_inner(), 20);
        }

        #[test]
        fn signed_and_debug_match_std() {
            let a = AtomicI64::new(-5);
            assert_eq!(
                a.try_update(Ordering::SeqCst, Ordering::SeqCst, |v| Some(v - 1)),
                Ok(-5)
            );
            // The inner type prints the value, as std's does; asserted as a
            // literal so the test needs no std 64-bit type (the fallback arm's
            // targets have none).
            assert_eq!(format!("{a:?}"), "-6");
            assert_eq!(AtomicU64::default().into_inner(), 0);
        }
    }
}
