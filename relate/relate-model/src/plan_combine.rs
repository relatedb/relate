//! The `COMBINE` clause's PROFILE wire form (ADR-0897 §9): the per-source
//! records and the fused stage's facts as typed shapes, and the decoder
//! that reads them off a node's args — the memo group's sibling module
//! (`plan_memo.rs`), split from `plan_metrics_wire.rs` the same way.
//!
//! One canonical key scheme, in [`plan_keys`]: the fused pair
//! (`CombineFusedEntries`, `CombineFusedBytes`) and the `CombineSources`
//! list of maps ride the node's args together, only on a PROFILE node
//! that ran a COMBINE. A source entry is a miniature args map: its own
//! four keys (`Source`, `Kind`, `Index`, `Candidates`) plus the scan
//! group of its kind, spelled with the node-level `VectorScan*` /
//! `FulltextScan*` keys.

use super::plan_args::{metric_group_ints, optional_int};
use super::plan_keys;
use super::plan_metrics_wire::PlanFulltextScanWire;
use super::plan_wire::metric_u64;
use super::PlanVectorScanWire;
use crate::CypherValue;

/// Which kind of source one COMBINE source record describes (ADR-0897
/// §9): an index source's own kind, or a nested combined specification
/// (whose own sources report their own records beside it). The one
/// vocabulary the executor's producer and the wire decoder share.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CombineSourceKind {
    /// A `VECTOR INDEX` source.
    Vector,
    /// A `FULLTEXT INDEX` source.
    Fulltext,
    /// A nested `COMBINE (…)` source.
    Combine,
}

impl CombineSourceKind {
    /// Every kind, in vocabulary order.
    pub const VARIANTS: [Self; 3] = [Self::Vector, Self::Fulltext, Self::Combine];

    /// The wire name — the vocabulary's one spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Vector => "vector",
            Self::Fulltext => "fulltext",
            Self::Combine => "combine",
        }
    }

    /// The variant a wire name denotes — `None` outside the vocabulary
    /// (the decoder fails loudly on it).
    pub fn from_name(name: &str) -> Option<Self> {
        Self::VARIANTS
            .into_iter()
            .find(|kind| kind.as_str() == name)
    }
}

/// One COMBINE source's PROFILE record on the wire (ADR-0897 §9). The
/// scan group rides the entry by kind — `vector_scan` on a vector
/// source, `fulltext_scan` on a fulltext one, neither on a nested
/// combine — so a mismatched half-state is unrepresentable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanCombineSourceWire {
    /// The source's dot-joined 0-based ordinal path (`"1"`, `"1.0"`).
    pub source: String,
    /// The index name; `None` on a nested combine.
    pub index: Option<String>,
    /// Candidates the source's fetched lists held, summed over rows.
    pub candidates: u64,
    /// The scan facts, typed by the source kind.
    pub scan: PlanCombineSourceScan,
}

/// The kind-typed half of a COMBINE source record: which scan group the
/// entry carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanCombineSourceScan {
    /// A vector source's serving paths.
    Vector(PlanVectorScanWire),
    /// A fulltext source's work facts.
    Fulltext(PlanFulltextScanWire),
    /// A nested combine: its inner sources carry the scans.
    Combine,
}

impl PlanCombineSourceScan {
    /// The entry's kind.
    pub fn kind(&self) -> CombineSourceKind {
        match self {
            Self::Vector(_) => CombineSourceKind::Vector,
            Self::Fulltext(_) => CombineSourceKind::Fulltext,
            Self::Combine => CombineSourceKind::Combine,
        }
    }
}

/// The COMBINE facts of a PROFILE node (ADR-0897 §9): the per-source
/// records beside the fused stage's set size and workspace charge.
/// `Default` = the operator ran no COMBINE; the producer emits the fused
/// pair and the source list together, only when one ran.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlanCombineWire {
    /// Fused-set entries, summed over the clause's input rows.
    pub fused_entries: u64,
    /// Bytes the fused maps charged to the workspace, summed over rows.
    pub fused_bytes: u64,
    /// The per-source records, in first-seen order.
    pub sources: Vec<PlanCombineSourceWire>,
}

impl PlanCombineWire {
    /// Whether a COMBINE ran on the operator — the group's one presence
    /// rule (the executor twin is `CombineProfile::ran`).
    pub fn ran(&self) -> bool {
        !self.sources.is_empty()
    }
}

/// Read one node's COMBINE group (ADR-0897 §9): the default when the node
/// carries none of it, the typed records when it carries the fused pair
/// and a non-empty source list together on a PROFILE node. Anything else —
/// half the group, the group on an EXPLAIN node, an empty source list, an
/// entry whose scan group does not match its kind, a kind outside the
/// vocabulary — is a wire-contract break that fails loudly.
pub(super) fn combine_group(
    args: &crate::IndexMap<String, CypherValue>,
    has_metrics: bool,
) -> PlanCombineWire {
    let ints = metric_group_ints(args, plan_keys::COMBINE_FUSED_GROUP_KEYS);
    match (has_metrics, ints, args.get(plan_keys::COMBINE_SOURCES)) {
        (_, None, None) => PlanCombineWire::default(),
        (true, Some([fused_entries, fused_bytes]), Some(CypherValue::List(items)))
            if !items.is_empty() =>
        {
            PlanCombineWire {
                fused_entries: metric_u64(fused_entries),
                fused_bytes: metric_u64(fused_bytes),
                sources: items.iter().map(source_entry).collect(),
            }
        }
        (has_metrics, ints, sources) => panic!(
            "plan wire {}, {} and a non-empty {} list are emitted together, \
             only on a PROFILE node (ADR-0897), got metrics={has_metrics} \
             ints={ints:?} sources={sources:?}",
            plan_keys::COMBINE_FUSED_ENTRIES,
            plan_keys::COMBINE_FUSED_BYTES,
            plan_keys::COMBINE_SOURCES
        ),
    }
}

/// One source entry, the node-level group readers applied to the entry's
/// own map.
fn source_entry(item: &CypherValue) -> PlanCombineSourceWire {
    let CypherValue::Map(entry) = item else {
        panic!(
            "plan wire {} entries are maps (ADR-0897), got {item:?}",
            plan_keys::COMBINE_SOURCES
        )
    };
    let source = match entry.get(plan_keys::COMBINE_SOURCE_PATH) {
        Some(CypherValue::Str(path)) => path.to_string(),
        other => panic!(
            "plan wire combine entry carries a string {} (ADR-0897), got {other:?}",
            plan_keys::COMBINE_SOURCE_PATH
        ),
    };
    let kind = match entry.get(plan_keys::COMBINE_SOURCE_KIND) {
        Some(CypherValue::Str(name)) => {
            CombineSourceKind::from_name(name.as_str()).unwrap_or_else(|| {
                panic!(
                    "plan wire {} is one of {:?} (ADR-0897), got {name:?}",
                    plan_keys::COMBINE_SOURCE_KIND,
                    CombineSourceKind::VARIANTS.map(CombineSourceKind::as_str)
                )
            })
        }
        other => panic!(
            "plan wire combine entry carries a string {} (ADR-0897), got {other:?}",
            plan_keys::COMBINE_SOURCE_KIND
        ),
    };
    let index = match entry.get(plan_keys::COMBINE_SOURCE_INDEX) {
        None => None,
        Some(CypherValue::Str(name)) => Some(name.to_string()),
        other => panic!(
            "plan wire {} is a string when present (ADR-0897), got {other:?}",
            plan_keys::COMBINE_SOURCE_INDEX
        ),
    };
    let candidates =
        optional_int(entry, plan_keys::COMBINE_SOURCE_CANDIDATES).unwrap_or_else(|| {
            panic!(
                "plan wire combine entry carries {} (ADR-0897)",
                plan_keys::COMBINE_SOURCE_CANDIDATES
            )
        });
    let vector = metric_group_ints(entry, plan_keys::VECTOR_SCAN_GROUP_KEYS);
    let fulltext = metric_group_ints(entry, plan_keys::FULLTEXT_SCAN_GROUP_KEYS);
    let scan = match (kind, vector, fulltext, &index) {
        (CombineSourceKind::Vector, Some([value_scan, companion, filter_first]), None, Some(_)) => {
            PlanCombineSourceScan::Vector(PlanVectorScanWire {
                value_scan: metric_u64(value_scan),
                companion: metric_u64(companion),
                filter_first: metric_u64(filter_first),
            })
        }
        (CombineSourceKind::Fulltext, None, Some(ints), Some(_)) => {
            PlanCombineSourceScan::Fulltext(PlanFulltextScanWire::from_group(ints))
        }
        (CombineSourceKind::Combine, None, None, None) => PlanCombineSourceScan::Combine,
        (kind, vector, fulltext, index) => panic!(
            "plan wire combine entry {source:?} of kind {} carries the scan group of \
             its kind and an {} only on an index source (ADR-0897), got \
             vector={vector:?} fulltext={fulltext:?} index={index:?}",
            kind.as_str(),
            plan_keys::COMBINE_SOURCE_INDEX
        ),
    };
    PlanCombineSourceWire {
        source,
        index,
        candidates: metric_u64(candidates),
        scan,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::plan_test_fixtures::{args_mut, plan_wire_node};
    use crate::wire::{plan_node_wire, PlanMetricsWire};
    use crate::IndexMap;

    fn entry(pairs: &[(&str, CypherValue)]) -> CypherValue {
        CypherValue::Map(
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_string(), value.clone()))
                .collect::<IndexMap<_, _>>(),
        )
    }

    fn text(value: &str) -> CypherValue {
        CypherValue::Str(value.into())
    }

    /// A node carrying the COMBINE group: a PROFILE node (`time_ns`
    /// present) or an EXPLAIN one (`None`), the fixture's own switch.
    fn with_combine_at(time_ns: Option<i64>, sources: Vec<CypherValue>) -> CypherValue {
        let mut node = plan_wire_node("Match", 0, time_ns, vec![]);
        fused_pair(&mut node, 6, 144);
        args_mut(&mut node).insert(
            plan_keys::COMBINE_SOURCES.to_string(),
            CypherValue::List(sources),
        );
        node
    }

    fn with_combine(sources: Vec<CypherValue>) -> CypherValue {
        with_combine_at(Some(1), sources)
    }

    /// The fused pair's two keys, written once.
    fn fused_pair(node: &mut CypherValue, entries: i64, bytes: i64) {
        let args = args_mut(node);
        args.insert(
            plan_keys::COMBINE_FUSED_ENTRIES.to_string(),
            CypherValue::Int(entries),
        );
        args.insert(
            plan_keys::COMBINE_FUSED_BYTES.to_string(),
            CypherValue::Int(bytes),
        );
    }

    fn vector_entry(path: &str) -> CypherValue {
        entry(&[
            (plan_keys::COMBINE_SOURCE_PATH, text(path)),
            (plan_keys::COMBINE_SOURCE_KIND, text("vector")),
            (plan_keys::COMBINE_SOURCE_INDEX, text("v")),
            (plan_keys::COMBINE_SOURCE_CANDIDATES, CypherValue::Int(3)),
            (plan_keys::VECTOR_SCAN_VALUE, CypherValue::Int(1)),
            (plan_keys::VECTOR_SCAN_COMPANION, CypherValue::Int(0)),
            (plan_keys::VECTOR_SCAN_FILTER_FIRST, CypherValue::Int(1)),
        ])
    }

    fn fulltext_entry(path: &str) -> CypherValue {
        entry(&[
            (plan_keys::COMBINE_SOURCE_PATH, text(path)),
            (plan_keys::COMBINE_SOURCE_KIND, text("fulltext")),
            (plan_keys::COMBINE_SOURCE_INDEX, text("f")),
            (plan_keys::COMBINE_SOURCE_CANDIDATES, CypherValue::Int(5)),
            (plan_keys::FULLTEXT_SCAN_POSTINGS_READ, CypherValue::Int(9)),
            (plan_keys::FULLTEXT_SCAN_DOCS_SCORED, CypherValue::Int(5)),
            (plan_keys::FULLTEXT_SCAN_CORPUS_WARM, CypherValue::Int(1)),
            (plan_keys::FULLTEXT_SCAN_CORPUS_BUILT, CypherValue::Int(0)),
            (plan_keys::FULLTEXT_SCAN_CORPUS_COLD, CypherValue::Int(0)),
            (plan_keys::FULLTEXT_SCAN_CORPUS_REBUILT, CypherValue::Int(0)),
            (
                plan_keys::FULLTEXT_SCAN_CORPUS_STATEMENT_BUILT,
                CypherValue::Int(0),
            ),
            (
                plan_keys::FULLTEXT_SCAN_CORPUS_DOCUMENTS,
                CypherValue::Int(0),
            ),
            (
                plan_keys::FULLTEXT_SCAN_BUILD_ENUMERATE_NS,
                CypherValue::Int(0),
            ),
            (
                plan_keys::FULLTEXT_SCAN_BUILD_READ_TOKENIZE_NS,
                CypherValue::Int(0),
            ),
            (
                plan_keys::FULLTEXT_SCAN_BUILD_ASSEMBLE_NS,
                CypherValue::Int(0),
            ),
        ])
    }

    fn nested_entry(path: &str) -> CypherValue {
        entry(&[
            (plan_keys::COMBINE_SOURCE_PATH, text(path)),
            (plan_keys::COMBINE_SOURCE_KIND, text("combine")),
            (plan_keys::COMBINE_SOURCE_CANDIDATES, CypherValue::Int(7)),
        ])
    }

    /// The three kinds decode to the kind-typed scan, the nested combine
    /// to none, and the fused pair rides beside them.
    #[test]
    fn the_three_source_kinds_decode_to_their_typed_scans() {
        let node = with_combine(vec![
            vector_entry("0"),
            fulltext_entry("1.0"),
            nested_entry("1"),
        ]);
        let combine = plan_node_wire(&node)
            .metrics
            .expect("a PROFILE node")
            .combine;
        assert_eq!((combine.fused_entries, combine.fused_bytes), (6, 144));
        assert!(combine.ran());
        let [vector, fulltext, nested] = &combine.sources[..] else {
            panic!("three sources");
        };
        assert_eq!(vector.source, "0");
        assert_eq!(vector.index.as_deref(), Some("v"));
        assert_eq!(
            vector.scan,
            PlanCombineSourceScan::Vector(PlanVectorScanWire {
                value_scan: 1,
                companion: 0,
                filter_first: 1
            })
        );
        assert_eq!(fulltext.source, "1.0");
        assert_eq!(fulltext.candidates, 5);
        assert_eq!(
            fulltext.scan,
            PlanCombineSourceScan::Fulltext(PlanFulltextScanWire {
                postings_read: 9,
                docs_scored: 5,
                corpus_warm: 1,
                ..Default::default()
            })
        );
        assert_eq!(nested.scan, PlanCombineSourceScan::Combine);
        assert_eq!(nested.index, None);
        assert_eq!(nested.scan.kind(), CombineSourceKind::Combine);
    }

    /// The decoder reads the fulltext group positionally, so the key table's
    /// order is the contract: each key's value lands in the field the
    /// table names for that position (ADR-0930).
    #[test]
    fn the_fulltext_group_decodes_in_key_table_order() {
        let mut node = plan_wire_node("Match", 0, Some(1), vec![]);
        for (i, key) in plan_keys::FULLTEXT_SCAN_GROUP_KEYS.iter().enumerate() {
            args_mut(&mut node).insert((*key).to_string(), CypherValue::Int(i as i64 + 1));
        }
        let scan = plan_node_wire(&node)
            .metrics
            .expect("a PROFILE node")
            .fulltext_scan;
        assert_eq!(
            scan,
            PlanFulltextScanWire {
                postings_read: 1,
                docs_scored: 2,
                corpus_warm: 3,
                // slot 4 is the derived `FulltextScanCorpusBuilt`, not read
                corpus_cold: 5,
                corpus_rebuilt: 6,
                corpus_statement_built: 7,
                corpus_documents: 8,
                build_enumerate_ns: 9,
                build_read_tokenize_ns: 10,
                build_assemble_ns: 11,
            }
        );
        assert_eq!(scan.corpus_builds(), 18);
    }

    /// A node with no COMBINE keys decodes to the default.
    #[test]
    fn a_node_without_the_group_decodes_to_the_default() {
        let node = plan_wire_node("Match", 0, Some(1), vec![]);
        let metrics: PlanMetricsWire = plan_node_wire(&node).metrics.expect("a PROFILE node");
        assert_eq!(metrics.combine, PlanCombineWire::default());
        assert!(!metrics.combine.ran());
    }

    /// The kind vocabulary round-trips and rejects a stranger.
    #[test]
    fn the_kind_names_round_trip() {
        for kind in CombineSourceKind::VARIANTS {
            assert_eq!(CombineSourceKind::from_name(kind.as_str()), Some(kind));
        }
        assert_eq!(CombineSourceKind::from_name("graph"), None);
    }

    /// A vector entry carrying the fulltext group (the swapped half-state)
    /// is a wire-contract break, never silently re-read.
    #[test]
    #[should_panic(expected = "scan group of its kind")]
    fn a_swapped_scan_group_fails_the_parse() {
        let mut swapped = fulltext_entry("0");
        let CypherValue::Map(map) = &mut swapped else {
            unreachable!()
        };
        map.insert(plan_keys::COMBINE_SOURCE_KIND.to_string(), text("vector"));
        let _ = plan_node_wire(&with_combine(vec![swapped]));
    }

    /// The fused pair without the source list is half a group.
    #[test]
    #[should_panic(expected = "emitted together")]
    fn the_fused_pair_without_sources_fails_the_parse() {
        let mut node = plan_wire_node("Match", 0, Some(1), vec![]);
        fused_pair(&mut node, 1, 1);
        let _ = plan_node_wire(&node);
    }

    /// An unknown kind is outside the vocabulary.
    #[test]
    #[should_panic(expected = "is one of")]
    fn an_unknown_kind_fails_the_parse() {
        let mut odd = vector_entry("0");
        let CypherValue::Map(map) = &mut odd else {
            unreachable!()
        };
        map.insert(plan_keys::COMBINE_SOURCE_KIND.to_string(), text("graph"));
        let _ = plan_node_wire(&with_combine(vec![odd]));
    }

    /// The group is PROFILE-only: it rides an EXPLAIN node as a break.
    #[test]
    #[should_panic(expected = "only on a PROFILE node")]
    fn the_group_on_an_explain_node_fails_the_parse() {
        let _ = plan_node_wire(&with_combine_at(None, vec![vector_entry("0")]));
    }
}
