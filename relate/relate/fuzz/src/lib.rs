//! Hostile-file fuzzing of the store open path.
//!
//! Every target feeds one mutated file (seeded from the golden stores in
//! `testdata/stores`) through the public API, read-only, and the shared
//! counting allocator turns an over-allocation into a crash:
//!
//! * a panic is a finding;
//! * live heap above `BOUND_FACTOR` x the input length plus `BOUND_FLOOR` is a
//!   finding (the allocator aborts with `memory bound exceeded`, so a hostile
//!   length field is caught before the process is OOM-killed);
//! * a hang is libFuzzer's `-timeout`.
//!
//! The bound is the property "opening an untrusted store never allocates more
//! than N x the file size": 64 x the input plus a 32 MiB floor for the engine's
//! own fixed structures, tuned from the golden seeds (see the README).

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Once;

/// Multiple of the input length a single open may hold live.
const BOUND_FACTOR: usize = 64;
/// Fixed allowance for the engine's own structures on any open.
const BOUND_FLOOR: usize = 32 * 1024 * 1024;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static LIMIT: AtomicUsize = AtomicUsize::new(usize::MAX);

struct Bounded;

impl Bounded {
    fn charge(add: usize) {
        let live = LIVE.fetch_add(add, Ordering::Relaxed) + add;
        PEAK.fetch_max(live, Ordering::Relaxed);
        if live > LIMIT.load(Ordering::Relaxed) {
            // Lift the limit first: reporting may itself allocate.
            LIMIT.store(usize::MAX, Ordering::Relaxed);
            eprintln!("memory bound exceeded");
            std::process::abort();
        }
    }

    fn release(freed: usize) {
        LIVE.fetch_sub(freed, Ordering::Relaxed);
    }
}

// SAFETY (all methods): every layout and pointer is forwarded unchanged to
// `System`, which upholds the `GlobalAlloc` contract; the counters only
// observe sizes and never touch the memory.
unsafe impl GlobalAlloc for Bounded {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        Self::charge(l.size());
        let p = System.alloc(l);
        if p.is_null() {
            Self::release(l.size());
        }
        p
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        Self::charge(l.size());
        let p = System.alloc_zeroed(l);
        if p.is_null() {
            Self::release(l.size());
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        Self::release(l.size());
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        if new > l.size() {
            Self::charge(new - l.size());
        } else {
            Self::release(l.size() - new);
        }
        let q = System.realloc(p, l, new);
        if q.is_null() {
            // The old block is still live: undo the size change.
            if new > l.size() {
                Self::release(new - l.size());
            } else {
                Self::charge(l.size() - new);
            }
        }
        q
    }
}

#[global_allocator]
static ALLOC: Bounded = Bounded;

/// The armed bound for one input: arming stores the limit, dropping (also on
/// unwind) disarms it and, with `RELATE_FUZZ_REPORT` set, prints the peak so
/// the bound can be tuned from the seeds.
struct Armed {
    base: usize,
    len: usize,
}

impl Armed {
    fn new(len: usize) -> Self {
        let base = LIVE.load(Ordering::Relaxed);
        PEAK.store(base, Ordering::Relaxed);
        LIMIT.store(bound(base, len), Ordering::Relaxed);
        Armed { base, len }
    }
}

impl Drop for Armed {
    fn drop(&mut self) {
        LIMIT.store(usize::MAX, Ordering::Relaxed);
        if std::env::var_os("RELATE_FUZZ_REPORT").is_some() {
            let peak = PEAK.load(Ordering::Relaxed).saturating_sub(self.base);
            eprintln!("open-fuzz peak {peak} len {}", self.len);
        }
    }
}

/// One byte above the bound for an input of `len` bytes: what the seeded
/// defect allocates so it stays a defect under any tuning of the bound.
pub fn just_over_bound(len: usize) -> usize {
    bound(0, len) + 1
}

/// The live-heap limit for an open that started at `base` live bytes.
fn bound(base: usize, len: usize) -> usize {
    base.saturating_add(len.saturating_mul(BOUND_FACTOR))
        .saturating_add(BOUND_FLOOR)
}

/// Run `f` under the bound for an input of `len` bytes.
pub fn bounded<R>(len: usize, f: impl FnOnce() -> R) -> R {
    let _armed = Armed::new(len);
    f()
}

/// The one probe of an opened store: open it, connect, count the nodes. An
/// open that refuses is the expected outcome for a hostile file, not a
/// finding; only a panic, a hang or the bound are.
fn exercise(len: usize, open: impl FnOnce() -> relate::Result<relate::Database>) {
    bounded(len, || {
        if let Ok(db) = open() {
            // A store that opened must hand out a connection; a failed
            // query on a hostile store is an expected refusal.
            let mut conn = db.connect().expect("an opened store connects");
            let _ = conn.query("MATCH (n) RETURN count(n) AS c");
        }
    });
}

/// The golden store directory the targets splice into
/// (`RELATE_FUZZ_GOLDEN`, default `testdata/stores/v1.7.0` of the checkout).
fn golden() -> PathBuf {
    std::env::var_os("RELATE_FUZZ_GOLDEN")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../testdata/stores/v1.7.0")
        })
}

/// Run an I/O step, repeating it when the call was interrupted by a signal
/// (`EINTR`): an interrupted copy of the golden set is the harness failing,
/// not a finding in the store the target opens (it reddened a nightly run).
/// Bounded, so a step that is interrupted forever still ends in an error.
fn retry_interrupted<T>(mut step: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    const ATTEMPTS: usize = 16;
    let mut attempt = 1;
    loop {
        match step() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted && attempt < ATTEMPTS => attempt += 1,
            done => return done,
        }
    }
}

/// One pass over the tree. It is idempotent (directories are created if
/// missing, files are overwritten), so the whole pass is the unit that is
/// repeated after an interruption, wherever in it the signal landed.
fn copy_tree_once(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let dest = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree_once(&entry.path(), &dest)?;
        } else {
            fs::copy(entry.path(), dest)?;
        }
    }
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    retry_interrupted(|| copy_tree_once(from, to))
}

/// A scratch copy of one golden directory, removed on drop (also on unwind).
/// The path is unique per process and per call, so the tree is always fresh.
struct Scratch(PathBuf);

impl Scratch {
    fn copy_of(set: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("relate-open-fuzz-{}-{n}", std::process::id()));
        copy_tree(&golden().join(set), &dir).expect("copy the golden set");
        Scratch(dir)
    }

    /// The path as the `&str` the open takes. The directory is built from
    /// `temp_dir()` plus ASCII, so a non-UTF-8 temp dir is the only way this
    /// fails; it must stop the run, never fuzz a path that does not exist.
    fn utf8(&self) -> &str {
        self.0
            .to_str()
            .expect("the scratch path is UTF-8: set TMPDIR to a UTF-8 directory")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Best effort: a drop may run while unwinding out of the open.
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Copy golden set `set`, write `bytes` over the golden file `rel_path` inside the copy, open the directory
/// read-only through the public API and probe it under the bound.
pub fn open_dir_with(set: &str, rel_path: &str, bytes: &[u8]) {
    let golden_file = golden().join(set).join(rel_path);
    assert!(
        golden_file.is_file(),
        "the golden file {} is gone: the target would fuzz nothing",
        golden_file.display()
    );
    open_dir_adding(set, rel_path, bytes);
}

/// Like [`open_dir_with`] for a file the golden set does not carry (added).
pub fn open_dir_adding(set: &str, rel_path: &str, bytes: &[u8]) {
    let scratch = Scratch::copy_of(set);
    let file = scratch.0.join(rel_path);
    fs::create_dir_all(file.parent().expect("a file path has a parent")).expect("scratch dir");
    fs::write(&file, bytes).expect("splice the input");
    control_dir_opens(set);
    exercise(bytes.len(), || {
        relate::Database::open_read_only(scratch.utf8())
    });
}

/// The control: the unmodified golden set opens, once per process. Each target
/// binary fuzzes one set, so a golden set that no longer opens (a moved
/// fixture, a format bump) fails the run loudly instead of letting every
/// input refuse at the door and the lane fuzz nothing.
fn control_dir_opens(set: &str) {
    static CONTROL: Once = Once::new();
    CONTROL.call_once(|| {
        let scratch = Scratch::copy_of(set);
        relate::Database::open_read_only(scratch.utf8())
            .unwrap_or_else(|e| panic!("the unmodified golden set `{set}` no longer opens ({e}): the target would fuzz nothing"));
    });
}

/// The control for the bundle target: the golden `.rl` bundle opens, once per process.
fn control_bundle_opens() {
    static CONTROL: Once = Once::new();
    CONTROL.call_once(|| {
        let golden = golden().join("bundle.rl");
        let bytes = fs::read(&golden).unwrap_or_else(|e| panic!("read {}: {e}", golden.display()));
        relate::Database::open_bundle_bytes(&bytes, relate::OpenOptions::default()).unwrap_or_else(
            |e| panic!("the golden bundle no longer opens ({e}): the target would fuzz nothing"),
        );
    });
}

/// Open `bytes` as a `.rl` bundle (ephemeral, read-only) under the bound.
pub fn open_bundle(bytes: &[u8]) {
    control_bundle_opens();
    exercise(bytes.len(), || {
        relate::Database::open_bundle_bytes(bytes, relate::OpenOptions::default())
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_interrupted_step_is_repeated_and_any_other_error_is_returned() {
        let mut calls = 0;
        let out = retry_interrupted(|| {
            calls += 1;
            if calls < 3 {
                Err(io::Error::from(io::ErrorKind::Interrupted))
            } else {
                Ok(calls)
            }
        });
        assert_eq!(out.unwrap(), 3);

        let mut calls = 0;
        let out: io::Result<()> = retry_interrupted(|| {
            calls += 1;
            Err(io::Error::from(io::ErrorKind::NotFound))
        });
        assert_eq!(out.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(calls, 1, "a real error is not retried");

        let out: io::Result<()> =
            retry_interrupted(|| Err(io::Error::from(io::ErrorKind::Interrupted)));
        assert_eq!(
            out.unwrap_err().kind(),
            io::ErrorKind::Interrupted,
            "bounded"
        );
    }
}
