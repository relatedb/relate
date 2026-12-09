//! ADR-0734's one store tier: a restore attaches the row-group column
//! source and nothing else, and the batched point read serves from it.

use relate_core::Value;
use relate_names::{NamedToken, SmallName, Token};

use super::test_table::{ints, table};
use super::Graph;
use crate::exec::test_support::exec_autocommit;
use crate::overlay::ExecGraph;

fn named(key: &str) -> NamedToken {
    (SmallName::from_name(key), Token::Unresolved)
}

/// A store-on restore's shape: the loader stages one node part and the
/// source is attached as the tier grows. The source is the store, and the
/// batched point read answers from it, not the compact records (the rows
/// carry no `k` there, as a store-on promoted key does not).
#[test]
fn a_restore_attaches_only_the_column_source_which_serves_point_reads() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE (:N), (:N), (:N), (:N)").unwrap();
    let ids = g.all_node_ids_at(g.commit_ts());
    assert_eq!(ids.len(), 4);

    let table = table(
        &ids,
        vec![("k", ints(vec![Some(1), Some(2), Some(3), Some(4)]))],
        2,
    );
    let columns = g.columns.get_or_init(|| {
        std::sync::Arc::new(super::VortexColumns::new(
            std::sync::Arc::new(super::ColumnSource::new(Vec::new(), 1 << 20, g.commit_ts())),
            |name| g.interner.intern(name),
        ))
    });
    let vortex = (columns.as_ref() as &dyn std::any::Any)
        .downcast_ref::<super::VortexColumns>()
        .expect("a Vortex source");
    vortex.push_part(table, |name| g.interner.intern(name));

    assert!(g.has_column_source(), "the restore attached the source");
    assert_eq!(g.column_source_parts(), 1);

    let ts = g.commit_ts();
    let mut out = vec![None; ids.len()];
    ExecGraph::read_at(&g, ts)
        .node_prop_batch(&ids, &named("k"), &mut out)
        .unwrap();
    assert_eq!(
        out,
        [1, 2, 3, 4].map(|value| Some(Value::Int(value))),
        "the batched point read answers from the source"
    );
}
