//! Counting-allocator disk-size and open-peak measurement & gate for
//! promoted Parquet vector columns (REL8-2655).
//!
//! One test binary: the global counting allocator measures the whole process.
#![cfg(feature = "parquet")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

use relate::test_opts::writable;
use relate::{Database, OpenOptions, Value};
use relate_model::{Coord, VectorCoordKind, VectorCoords};
use relate_test_support::{uri, walk_tree};

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn record_live(live: usize) {
    PEAK.fetch_max(live, Relaxed);
}

// SAFETY: every method forwards to `System` unchanged and only tallies sizes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = System.alloc(layout);
        if !p.is_null() {
            let live = LIVE.fetch_add(layout.size(), Relaxed) + layout.size();
            record_live(live);
        }
        p
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        System.dealloc(p, layout);
    }

    unsafe fn realloc(&self, p: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let q = System.realloc(p, layout, new_size);
        if !q.is_null() {
            if new_size >= layout.size() {
                let delta = new_size - layout.size();
                let live = LIVE.fetch_add(delta, Relaxed) + delta;
                record_live(live);
            } else {
                LIVE.fetch_sub(layout.size() - new_size, Relaxed);
            }
        }
        q
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

fn parquet_bytes(dir: &Path) -> u64 {
    let mut sum = 0u64;
    walk_tree(dir, |path, _| {
        if path.extension().and_then(|e| e.to_str()) == Some("parquet") {
            sum += std::fs::metadata(path).unwrap().len();
        }
    });
    sum
}

/// Pseudo-random float coordinates that are incompressible (high-entropy
/// mantissa) for FLOAT32 and exact binary16 values for FLOAT16, matching
/// real embedding entropy.
fn build_vectors(count: usize, dim: usize, kind: VectorCoordKind) -> Vec<Value> {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next_u32 = || -> u32 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 32) as u32
    };
    (0..count)
        .map(|_| match kind {
            VectorCoordKind::Float32 => {
                let xs: Vec<f32> = (0..dim)
                    .map(|_| {
                        let u = next_u32() as f32 / u32::MAX as f32;
                        u * 2.0 - 1.0
                    })
                    .collect();
                Value::vector(VectorCoordKind::Float32, VectorCoords::from_f32(xs))
            }
            VectorCoordKind::Float16 => {
                // High-entropy normal binary16 bit patterns in [-2.0, 2.0)
                // (sign random, exp 10..15, mantissa random 10 bits).
                let bits: Vec<u16> = (0..dim)
                    .map(|_| {
                        let r = next_u32();
                        let sign = ((r >> 31) as u16) << 15;
                        let exp = (10 + ((r >> 20) % 6) as u16) << 10;
                        let man = (r as u16) & 0x03ff;
                        sign | exp | man
                    })
                    .collect();
                Value::vector(VectorCoordKind::Float16, VectorCoords::from_f16_bits(bits))
            }
            _ => {
                let tokens = (0..dim).map(|d| Coord::F((d % 16) as f64 / 8.0));
                Value::vector(kind, VectorCoords::from_coords(kind, tokens).unwrap())
            }
        })
        .collect()
}

struct Metrics {
    parquet_bytes: u64,
    bytes_per_coord: f64,
    checkpoint_ms: f64,
    open_ms: f64,
    open_peak_heap_bytes: usize,
    open_live_heap_bytes: usize,
    open_transient_bytes: u64,
}

fn measure(count: usize, dim: usize, kind: VectorCoordKind, load_threads: usize) -> Metrics {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let vecs = build_vectors(count, dim, kind);
    let checkpoint_ms;
    {
        let db = Database::open_with(uri(&path), writable()).unwrap();
        let mut conn = db.connect().unwrap();
        for chunk in vecs.chunks(2_000) {
            let mut params = std::collections::BTreeMap::new();
            params.insert(
                "vs".to_string(),
                Value::List(std::sync::Arc::new(chunk.to_vec())),
            );
            conn.query_with_params("UNWIND $vs AS v CREATE (:Doc {emb: v})", params)
                .unwrap();
        }
        let t0 = Instant::now();
        db.checkpoint().unwrap();
        checkpoint_ms = t0.elapsed().as_secs_f64() * 1000.0;
    }
    drop(vecs);

    let disk = parquet_bytes(&path);
    let coords = (count * dim) as f64;
    let bytes_per_coord = disk as f64 / coords;

    let before = LIVE.load(Relaxed);
    PEAK.store(before, Relaxed);
    let t0 = Instant::now();
    let db = Database::open_with(
        uri(&path),
        OpenOptions {
            load_threads: Some(load_threads),
            ..writable()
        },
    )
    .unwrap();
    let open_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let peak = PEAK.load(Relaxed).saturating_sub(before);
    let live = LIVE.load(Relaxed).saturating_sub(before);
    let transient = db.open_peak_transient_bytes();

    // Sanity check count survived.
    let rows = db
        .connect()
        .unwrap()
        .query("MATCH (n:Doc) RETURN count(n)")
        .unwrap()
        .rows;
    assert_eq!(rows[0][0], Value::Int(count as i64));

    Metrics {
        parquet_bytes: disk,
        bytes_per_coord,
        checkpoint_ms,
        open_ms,
        open_peak_heap_bytes: peak,
        open_live_heap_bytes: live,
        open_transient_bytes: transient,
    }
}

#[test]
fn vector_checkpoint_size_and_open_peak() {
    for (name, kind, width, max_open_peak_mib) in [
        ("FLOAT32", VectorCoordKind::Float32, 4.0, 40.9),
        ("FLOAT16", VectorCoordKind::Float16, 2.0, 25.0),
    ] {
        let m = measure(10_000, 384, kind, 1);
        let peak_mib = m.open_peak_heap_bytes as f64 / (1024.0 * 1024.0);
        eprintln!(
            "{name} 10k x 384: disk={:.2} MB ({:.3} B/coord, expected ~{width}), \
             ckpt={:.1} ms, open={:.1} ms, open_peak={peak_mib:.2} MiB, open_live={:.2} MiB, transient={:.2} MiB",
            m.parquet_bytes as f64 / 1e6,
            m.bytes_per_coord,
            m.checkpoint_ms,
            m.open_ms,
            m.open_live_heap_bytes as f64 / (1024.0 * 1024.0),
            m.open_transient_bytes as f64 / (1024.0 * 1024.0),
        );
        // Promoted FixedSizeList column stays within 5% of the packed
        // coordinate width (4 B for f32, 2 B for f16).
        assert!(
            m.bytes_per_coord <= width * 1.05,
            "{name}: {:.3} B/coord exceeds 1.05 * {width}",
            m.bytes_per_coord
        );
        // Counting-allocator open peak stays below half the pre-promotion
        // 81.8 MiB Parquet open peak (and proportional for f16).
        assert!(
            peak_mib <= max_open_peak_mib,
            "{name}: open peak {peak_mib:.2} MiB exceeds {max_open_peak_mib} MiB"
        );
    }
}

#[test]
#[ignore]
fn measure_100k_x_1024_float32() {
    let m = measure(100_000, 1024, VectorCoordKind::Float32, 4);
    eprintln!(
        "FLOAT32 100k x 1024: disk={:.2} MB ({:.3} B/coord), \
         ckpt={:.1} ms, open={:.1} ms, open_peak={:.2} MiB, open_live={:.2} MiB, transient={:.2} MiB",
        m.parquet_bytes as f64 / 1e6,
        m.bytes_per_coord,
        m.checkpoint_ms,
        m.open_ms,
        m.open_peak_heap_bytes as f64 / (1024.0 * 1024.0),
        m.open_live_heap_bytes as f64 / (1024.0 * 1024.0),
        m.open_transient_bytes as f64 / (1024.0 * 1024.0),
    );
}
