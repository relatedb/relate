//! TEMPORARY (REL8-3272 / REL8-3262): bare-scan, label-set and property-read
//! cost per row, warm in-process, plus RSS per node after load. Reporting only;
//! lives on a tmp branch and never merges.
use std::time::Instant;

fn rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

fn main() -> relate::Result<()> {
    // Pairs: each CREATE makes (:P) -[:R]-> (:Q:Z), so n pairs = 2n nodes, n rels.
    let pairs: i64 = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(150_000);
    let nodes = pairs * 2;
    // Optional 2nd arg: run only queries whose label contains it; 3rd arg: repeat count.
    let only = std::env::args().nth(2).unwrap_or_default();
    let reps: usize = std::env::args().nth(3).and_then(|a| a.parse().ok()).unwrap_or(7);
    let rss0 = rss_kib();
    let db = relate::Database::open(":memory:")?;
    let mut conn = db.connect()?;
    let mut i = 0;
    while i < pairs {
        let hi = (i + 999).min(pairs - 1);
        conn.query(&format!(
            "UNWIND range({i},{hi}) AS k CREATE (:P {{name: 'n'+toString(k), age: k%90}})\
             -[:R {{w: k}}]->(:Q:Z {{age: k%90}})"
        ))?;
        i += 1000;
    }
    let rss1 = rss_kib();
    println!(
        "load: {} nodes, rss delta {} KiB = {:.1} B/node (rels included)",
        nodes,
        rss1.saturating_sub(rss0),
        rss1.saturating_sub(rss0) as f64 * 1024.0 / nodes as f64
    );
    for (label, q, rows) in [
        ("CONTROL stats-answered count(*)", "MATCH (n) RETURN count(*)", nodes),
        ("CONTROL stats-answered (:P) count", "MATCH (n:P) RETURN count(*)", pairs),
        ("CONTROL stats-answered (:Z) count", "MATCH (n:Z) RETURN count(*)", pairs),
        ("scan return n (stubs)", "MATCH (n) RETURN n", nodes),
        ("scan return labels(n)", "MATCH (n) RETURN labels(n)", nodes),
        ("scan sum(n.age) prop read", "MATCH (n) RETURN sum(n.age)", nodes),
        ("expand typed (:P)-[:R]->() count", "MATCH (:P)-[:R]->() RETURN count(*)", pairs),
        ("expand typed return type(r)", "MATCH ()-[r:R]->() RETURN type(r)", pairs),
    ] {
        if !label.contains(only.as_str()) {
            continue;
        }
        let mut xs = Vec::new();
        for _ in 0..reps {
            let t = Instant::now();
            conn.query(q)?;
            xs.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let ms = xs[xs.len() / 2];
        println!("{:7.3} µs/row {:8.1} ms  {label}", ms * 1000.0 / rows as f64, ms);
    }
    Ok(())
}
