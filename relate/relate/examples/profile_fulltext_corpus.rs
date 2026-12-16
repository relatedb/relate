//! How a fulltext search's corpus was served (ADR-0930): PROFILE reports
//! whether the search found the corpus warm, built it cold, rebuilt it
//! after an edit, or built it for the statement alone, plus the documents
//! the build processed and where its time went.
//!
//! Run with `cargo run -p relate --example profile_fulltext_corpus`.

use relate::{Database, FulltextScanCounters, PlanNode, Result};

const SEARCH: &str = "PROFILE MATCH (n:Doc) \
     SEARCH n IN (FULLTEXT INDEX doc_text FOR 'alpha' LIMIT 5) SCORE AS s RETURN n.id AS id";

fn main() -> Result<()> {
    let db = Database::open(":memory:")?;
    let mut conn = db.connect()?;
    conn.query("CREATE FULLTEXT INDEX doc_text FOR (n:Doc) ON EACH [n.body]")?;
    conn.query("UNWIND range(1, 20) AS i CREATE (:Doc {id: i, body: 'alpha ' + toString(i)})")?;
    conn.query("CALL db.awaitIndexes()")?;

    // The first search builds the corpus: cold, every phase measured.
    let cold = facts(&mut conn)?;
    assert_eq!((cold.corpus_cold, cold.corpus_documents), (1, 20));
    assert!(cold.build_enumerate_ns > 0 && cold.build_read_tokenize_ns > 0);
    assert!(cold.build_assemble_ns > 0);

    // The second finds it cached: the group is present, the build work is 0.
    let warm = facts(&mut conn)?;
    assert_eq!((warm.corpus_warm, warm.corpus_builds()), (1, 0));
    assert_eq!(warm.corpus_documents + warm.build_read_tokenize_ns, 0);

    // An edit to an indexed property outdates the cache: a rebuild.
    conn.query("MATCH (n:Doc {id: 1}) SET n.body = 'alpha edited'")?;
    let rebuilt = facts(&mut conn)?;
    assert_eq!((rebuilt.corpus_cold, rebuilt.corpus_rebuilt), (0, 1));

    // Inside a transaction with an uncommitted write the shared cache cannot
    // serve the snapshot, so the statement builds its own corpus.
    conn.begin()?;
    conn.query("CREATE (:Scratch)")?;
    let local = facts(&mut conn)?;
    assert_eq!(local.corpus_statement_built, 1);
    conn.rollback()?;
    Ok(())
}

/// The `fulltext_scan` facts of the PROFILE search's one scanning operator.
fn facts(conn: &mut relate::Connection) -> Result<FulltextScanCounters> {
    let result = conn.query(SEARCH)?;
    let root = result.plan_root().expect("PROFILE stamps the plan");
    let node = find(root, |node| {
        node.metrics.as_ref().is_some_and(|m| m.fulltext_scan.ran())
    })
    .expect("an operator reports the fulltext scan");
    Ok(node
        .metrics
        .as_ref()
        .expect("PROFILE metrics")
        .fulltext_scan)
}

/// The first node of the tree satisfying `pick`, in pre-order.
fn find(node: &PlanNode, pick: impl Fn(&PlanNode) -> bool + Copy) -> Option<&PlanNode> {
    if pick(node) {
        return Some(node);
    }
    node.children.iter().find_map(|child| find(child, pick))
}
