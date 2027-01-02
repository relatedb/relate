//! The normalized outcome of one scenario on one surface, the typed
//! comparison and the surface exposure table (ADR-1054).

use super::val::Val;
use serde_json::{json, Value as Json};
use std::collections::BTreeMap;

/// The 11 mutation counters of the wire form, in the order the wire states
/// them (ADR-1056). A reader refuses any other name or a missing one.
const COUNTER_NAMES: [&str; 11] = [
    "nodes_created",
    "nodes_deleted",
    "relationships_created",
    "relationships_deleted",
    "properties_set",
    "labels_added",
    "labels_removed",
    "indexes_added",
    "indexes_removed",
    "constraints_added",
    "constraints_removed",
];

/// Counters by name. Always all 11 when present.
pub type Counters = BTreeMap<String, u64>;

/// The 11 counters out of a wire JSON object (ADR-1056): exactly those names,
/// each a non-negative integer. A missing name, an extra name or any other
/// value is refused, never padded with zero.
pub fn counters_from_wire(json: &Json) -> Result<Counters, String> {
    let object = json.as_object().ok_or("counters: want an object")?;
    if let Some(extra) = object.keys().find(|k| !COUNTER_NAMES.contains(&k.as_str())) {
        return Err(format!("counters: unknown counter {extra}"));
    }
    COUNTER_NAMES
        .iter()
        .map(|name| {
            let value = object
                .get(*name)
                .ok_or_else(|| format!("counters: {name} is missing"))?
                .as_u64()
                .ok_or_else(|| format!("counters: {name} is not a non-negative integer"))?;
            Ok(((*name).to_string(), value))
        })
        .collect()
}

/// The codes of a notification array in emission order (ADR-1056). Every
/// entry must carry a string `code`; anything else is refused.
pub fn notification_codes(json: &Json) -> Result<Vec<String>, String> {
    json.as_array()
        .ok_or("notifications: want an array")?
        .iter()
        .map(|n| {
            n.get("code")
                .and_then(Json::as_str)
                .map(str::to_string)
                .ok_or_else(|| format!("notifications: an entry has no string code: {n}"))
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rows {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Val>>,
    /// `r`, `w`, `rw` or `s` (ADR-0162); `None` where the surface does not carry it.
    pub query_type: Option<String>,
    /// The resolved namespace; `None` where the surface does not carry it.
    pub namespace: Option<String>,
    /// The 11 mutation counters; `None` where the surface does not return them.
    pub counters: Option<Counters>,
    /// The notification codes in emission order; `None` where the surface does
    /// not return the member. HTTP's documented omission of an empty list is
    /// read as `Some([])` by its runner alone (ADR-1056).
    pub notifications: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    /// The GQLSTATUS the engine's one error table assigns.
    pub gql_status: Option<String>,
    /// The Neo4j status code the same table assigns.
    pub neo4j_code: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Rows(Rows),
    Failed(Failure),
}

fn opt(json: &Json, key: &str) -> Result<Option<String>, String> {
    match json.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(s)) => Ok(Some(s.clone())),
        Some(other) => Err(format!("{key}: want a string, got {other}")),
    }
}

fn to_opt(value: &Option<String>) -> Json {
    value.as_ref().map_or(Json::Null, |s| json!(s))
}

impl Outcome {
    pub fn to_json(&self) -> Json {
        match self {
            Outcome::Rows(r) => json!({
                "kind": "rows",
                "columns": r.columns,
                "rows": r.rows.iter().map(|row| row.iter().map(Val::to_json).collect::<Vec<_>>()).collect::<Vec<_>>(),
                "queryType": to_opt(&r.query_type),
                "namespace": to_opt(&r.namespace),
                "counters": r.counters,
                "notifications": r.notifications,
            }),
            Outcome::Failed(f) => json!({
                "kind": "failed",
                "gqlStatus": to_opt(&f.gql_status),
                "neo4jCode": to_opt(&f.neo4j_code),
            }),
        }
    }

    pub fn from_json(json: &Json) -> Result<Self, String> {
        match json.get("kind").and_then(Json::as_str) {
            Some("rows") => Ok(Outcome::Rows(Rows {
                columns: json["columns"]
                    .as_array()
                    .ok_or("columns")?
                    .iter()
                    .map(|c| {
                        c.as_str()
                            .map(str::to_string)
                            .ok_or("column name".to_string())
                    })
                    .collect::<Result<_, _>>()?,
                rows: json["rows"]
                    .as_array()
                    .ok_or("rows")?
                    .iter()
                    .map(|row| {
                        row.as_array()
                            .ok_or("row".to_string())?
                            .iter()
                            .map(Val::from_json)
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .collect::<Result<_, _>>()?,
                query_type: opt(json, "queryType")?,
                namespace: opt(json, "namespace")?,
                counters: match json.get("counters") {
                    None | Some(Json::Null) => None,
                    Some(c) => Some(counters_from_wire(c)?),
                },
                notifications: match json.get("notifications") {
                    None | Some(Json::Null) => None,
                    Some(list) => Some(
                        list.as_array()
                            .ok_or("notifications")?
                            .iter()
                            .map(|c| c.as_str().map(str::to_string).ok_or("a code".to_string()))
                            .collect::<Result<_, _>>()?,
                    ),
                },
            })),
            Some("failed") => Ok(Outcome::Failed(Failure {
                gql_status: opt(json, "gqlStatus")?,
                neo4j_code: opt(json, "neo4jCode")?,
            })),
            other => Err(format!("unknown outcome kind {other:?}")),
        }
    }
}

/// A surface the gate covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    RustApi,
    CAbi,
    Http,
    Mcp,
    /// The Bolt wire (ADR-0057), read through a decoding client; its value
    /// encoding is reduced by `bolt::val_from_pack`.
    Bolt,
}

impl Surface {
    /// Every surface the gate covers, in declaration order.
    pub const ALL: [Surface; 5] = [
        Surface::RustApi,
        Surface::CAbi,
        Surface::Http,
        Surface::Mcp,
        Surface::Bolt,
    ];

    /// The inverse of [`Surface::name`], for the scenario file's deferral keys.
    pub fn from_name(name: &str) -> Option<Surface> {
        Surface::ALL.into_iter().find(|s| s.name() == name)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Surface::RustApi => "rust",
            Surface::CAbi => "c-abi",
            Surface::Http => "http",
            Surface::Mcp => "mcp",
            Surface::Bolt => "bolt",
        }
    }
}

/// The spelling of a field the surface did not return at all.
pub const ABSENT: &str = "<absent>";

/// The field a divergence names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Field {
    Kind,
    Columns,
    RowCount,
    Cell {
        row: usize,
        col: usize,
    },
    QueryType,
    Namespace,
    /// One counter, by its wire name.
    Counter(String),
    Notifications,
    GqlStatus,
    Neo4jCode,
    /// The text of an engine error (the string-hardening cases pin a status
    /// the message carries, e.g. `42I11`).
    Message,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Divergence {
    pub scenario: String,
    pub surface: Surface,
    pub field: Field,
    pub expected: String,
    pub got: String,
}

fn shown(o: &Option<String>) -> String {
    o.clone().unwrap_or_else(|| ABSENT.into())
}

/// Compare what `surface` returned with the reference, every field: a
/// surface that does not return a field the Rust API returns diverges on it
/// (result metadata stays aligned across surfaces).
pub fn compare(
    scenario: &str,
    surface: Surface,
    expected: &Outcome,
    got: &Outcome,
) -> Vec<Divergence> {
    let mut out = Vec::new();
    let mut push = |field: Field, expected: String, got: String| {
        out.push(Divergence {
            scenario: scenario.into(),
            surface,
            field,
            expected,
            got,
        });
    };
    match (expected, got) {
        (Outcome::Rows(e), Outcome::Rows(g)) => {
            if e.columns != g.columns {
                push(
                    Field::Columns,
                    format!("{:?}", e.columns),
                    format!("{:?}", g.columns),
                );
            }
            if e.rows.len() != g.rows.len() {
                push(
                    Field::RowCount,
                    e.rows.len().to_string(),
                    g.rows.len().to_string(),
                );
            }
            for (r, (er, gr)) in e.rows.iter().zip(&g.rows).enumerate() {
                if er.len() != gr.len() {
                    push(
                        Field::Cell {
                            row: r,
                            col: er.len().min(gr.len()),
                        },
                        format!("{} cells", er.len()),
                        format!("{} cells", gr.len()),
                    );
                    continue;
                }
                for (c, (ev, gv)) in er.iter().zip(gr).enumerate() {
                    if ev != gv {
                        push(Field::Cell { row: r, col: c }, ev.show(), gv.show());
                    }
                }
            }
            if e.query_type != g.query_type {
                push(Field::QueryType, shown(&e.query_type), shown(&g.query_type));
            }
            if e.namespace != g.namespace {
                push(Field::Namespace, shown(&e.namespace), shown(&g.namespace));
            }
            compare_counters(&e.counters, &g.counters, &mut push);
            if e.notifications != g.notifications {
                let show = |n: &Option<Vec<String>>| {
                    n.as_ref()
                        .map_or_else(|| ABSENT.to_string(), |l| format!("{l:?}"))
                };
                push(
                    Field::Notifications,
                    show(&e.notifications),
                    show(&g.notifications),
                );
            }
        }
        (Outcome::Failed(e), Outcome::Failed(g)) => {
            if e.gql_status != g.gql_status {
                push(Field::GqlStatus, shown(&e.gql_status), shown(&g.gql_status));
            }
            if e.neo4j_code != g.neo4j_code {
                push(Field::Neo4jCode, shown(&e.neo4j_code), shown(&g.neo4j_code));
            }
        }
        (e, g) => push(Field::Kind, kind(e).into(), kind(g).into()),
    }
    out
}

/// Every counter is compared by name; a surface that returns none diverges on
/// each of the 11 as `<absent>`.
fn compare_counters(
    expected: &Option<Counters>,
    got: &Option<Counters>,
    push: &mut impl FnMut(Field, String, String),
) {
    if expected == got {
        return;
    }
    for name in COUNTER_NAMES {
        let at = |c: &Option<Counters>| c.as_ref().and_then(|m| m.get(name)).map(u64::to_string);
        if at(expected) != at(got) {
            push(
                Field::Counter(name.to_string()),
                at(expected).unwrap_or_else(|| ABSENT.into()),
                at(got).unwrap_or_else(|| ABSENT.into()),
            );
        }
    }
}

fn kind(o: &Outcome) -> &'static str {
    match o {
        Outcome::Rows(_) => "rows",
        Outcome::Failed(_) => "failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(v: Vec<Vec<Val>>) -> Outcome {
        Outcome::Rows(Rows {
            columns: vec!["x".into()],
            rows: v,
            query_type: Some("r".into()),
            namespace: Some("neo4j".into()),
            counters: None,
            notifications: None,
        })
    }

    fn only(d: Vec<Divergence>) -> Field {
        assert_eq!(d.len(), 1, "{d:?}");
        d.into_iter().next().unwrap().field
    }

    /// The comparison itself is checked: each kind of difference must come
    /// back as its own typed divergence, on a surface that exposes it.
    #[test]
    fn each_divergence_kind_is_found_as_its_own_field() {
        let base = rows(vec![vec![Val::Int(1)], vec![Val::Int(2)]]);
        let s = Surface::RustApi;
        assert!(compare("t", s, &base, &base).is_empty());
        let Outcome::Rows(b) = &base else {
            unreachable!()
        };
        let mutate = |f: &dyn Fn(&mut Rows)| {
            let mut r = b.clone();
            f(&mut r);
            Outcome::Rows(r)
        };
        assert_eq!(
            only(compare(
                "t",
                s,
                &base,
                &mutate(&|r| r.query_type = Some("w".into()))
            )),
            Field::QueryType
        );
        assert_eq!(
            only(compare("t", s, &base, &mutate(&|r| r.query_type = None))),
            Field::QueryType
        );
        assert_eq!(
            only(compare(
                "t",
                s,
                &base,
                &mutate(&|r| r.namespace = Some("system".into()))
            )),
            Field::Namespace
        );
        assert_eq!(
            only(compare(
                "t",
                s,
                &base,
                &mutate(&|r| r.columns = vec!["y".into()])
            )),
            Field::Columns
        );
        assert_eq!(
            only(compare(
                "t",
                s,
                &base,
                &mutate(&|r| {
                    r.rows.pop();
                })
            )),
            Field::RowCount
        );
        assert_eq!(
            only(compare(
                "t",
                s,
                &base,
                &mutate(&|r| r.rows[1][0] = Val::float(2.0))
            )),
            Field::Cell { row: 1, col: 0 }
        );
        // Row order is part of the answer: a reversed result differs in both cells.
        let swapped = compare("t", s, &base, &mutate(&|r| r.rows.reverse()));
        assert_eq!(
            swapped.iter().map(|d| d.field.clone()).collect::<Vec<_>>(),
            vec![
                Field::Cell { row: 0, col: 0 },
                Field::Cell { row: 1, col: 0 }
            ]
        );
    }

    #[test]
    fn a_short_row_a_long_row_and_a_null_for_a_value_are_all_divergences() {
        let base = rows(vec![vec![Val::Int(1)]]);
        for got in [
            vec![vec![]],
            vec![vec![Val::Int(1), Val::Int(2)]],
            vec![vec![Val::Null]],
        ] {
            let d = compare("t", Surface::RustApi, &base, &rows(got.clone()));
            assert_eq!(d.len(), 1, "{got:?}: {d:?}");
        }
    }

    fn with_meta(counters: Option<Counters>, notifications: Option<Vec<String>>) -> Outcome {
        Outcome::Rows(Rows {
            counters,
            notifications,
            ..match rows(vec![]) {
                Outcome::Rows(r) => r,
                Outcome::Failed(_) => unreachable!(),
            }
        })
    }

    fn all_zero() -> Counters {
        COUNTER_NAMES.iter().map(|n| (n.to_string(), 0)).collect()
    }

    #[test]
    fn a_counter_that_differs_or_is_absent_is_a_divergence_naming_the_counter() {
        let base = with_meta(Some(all_zero()), Some(vec![]));
        let mut one_off = all_zero();
        one_off.insert("nodes_created".into(), 2);
        let d = compare(
            "t",
            Surface::Http,
            &base,
            &with_meta(Some(one_off), Some(vec![])),
        );
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].field, Field::Counter("nodes_created".into()));
        assert_eq!((d[0].expected.as_str(), d[0].got.as_str()), ("0", "2"));
        // No counters at all: each of the 11 diverges as absent.
        let d = compare("t", Surface::Http, &base, &with_meta(None, Some(vec![])));
        assert_eq!(d.len(), 11, "{d:?}");
        assert!(d.iter().all(|d| d.got == ABSENT));
    }

    #[test]
    fn a_reordered_extra_or_absent_notification_list_is_a_divergence() {
        let list = |codes: &[&str]| Some(codes.iter().map(|c| c.to_string()).collect());
        let base = with_meta(Some(all_zero()), list(&["A", "B"]));
        for got in [
            list(&["B", "A"]),
            list(&["A", "B", "B"]),
            list(&["A"]),
            None,
        ] {
            let d = compare(
                "t",
                Surface::Mcp,
                &base,
                &with_meta(Some(all_zero()), got.clone()),
            );
            assert_eq!(d.len(), 1, "{got:?}: {d:?}");
            assert_eq!(d[0].field, Field::Notifications);
        }
        assert!(compare("t", Surface::Mcp, &base, &base).is_empty());
    }

    #[test]
    fn the_counter_reader_refuses_a_short_extra_or_malformed_object() {
        let full = serde_json::to_value(all_zero()).unwrap();
        assert_eq!(counters_from_wire(&full).unwrap(), all_zero());
        let mut short = full.clone();
        short.as_object_mut().unwrap().remove("labels_added");
        assert!(counters_from_wire(&short)
            .unwrap_err()
            .contains("labels_added"));
        let mut extra = full.clone();
        extra["relationships_touched"] = json!(1);
        assert!(counters_from_wire(&extra)
            .unwrap_err()
            .contains("relationships_touched"));
        for bad in [json!(-1), json!(1.5), json!("1"), json!(null)] {
            let mut one = full.clone();
            one["nodes_created"] = bad.clone();
            assert!(counters_from_wire(&one).is_err(), "{bad}");
        }
        assert!(counters_from_wire(&json!([])).is_err());
    }

    #[test]
    fn the_notification_reader_keeps_order_and_refuses_an_entry_without_a_code() {
        let list = json!([{"code": "B"}, {"code": "A", "severity": "x"}]);
        assert_eq!(notification_codes(&list).unwrap(), vec!["B", "A"]);
        assert!(notification_codes(&json!([{"title": "t"}])).is_err());
        assert!(notification_codes(&json!([{"code": 3}])).is_err());
        assert!(notification_codes(&json!({})).is_err());
    }

    #[test]
    fn a_failure_is_compared_by_its_codes_and_never_equals_rows() {
        let f = |g: &str, n: &str| {
            Outcome::Failed(Failure {
                gql_status: Some(g.into()),
                neo4j_code: Some(n.into()),
            })
        };
        let e = f("42N06", "Neo.ClientError.Statement.SyntaxError");
        assert!(compare("t", Surface::CAbi, &e, &e).is_empty());
        assert_eq!(
            only(compare(
                "t",
                Surface::CAbi,
                &e,
                &f("42000", "Neo.ClientError.Statement.SyntaxError")
            )),
            Field::GqlStatus
        );
        assert_eq!(
            only(compare(
                "t",
                Surface::CAbi,
                &e,
                &f("42N06", "Neo.ClientError.Statement.ArithmeticError")
            )),
            Field::Neo4jCode
        );
        assert_eq!(
            only(compare("t", Surface::Http, &e, &rows(vec![]))),
            Field::Kind
        );
    }

    #[test]
    fn a_field_a_surface_does_not_return_is_a_divergence_on_every_surface() {
        let base = rows(vec![vec![Val::Int(1)]]);
        let Outcome::Rows(b) = &base else {
            unreachable!()
        };
        let mut r = b.clone();
        r.query_type = None;
        r.namespace = None;
        for surface in Surface::ALL {
            let d = compare("t", surface, &base, &Outcome::Rows(r.clone()));
            assert_eq!(
                d.iter().map(|d| d.field.clone()).collect::<Vec<_>>(),
                vec![Field::QueryType, Field::Namespace],
                "{surface:?}"
            );
            assert!(d.iter().all(|d| d.got == ABSENT));
        }
    }

    #[test]
    fn the_reference_form_round_trips() {
        let o = rows(vec![vec![Val::Null, Val::Int(1)]]);
        assert_eq!(Outcome::from_json(&o.to_json()).unwrap(), o);
        let f = Outcome::Failed(Failure {
            gql_status: Some("42N06".into()),
            neo4j_code: None,
        });
        assert_eq!(Outcome::from_json(&f.to_json()).unwrap(), f);
    }
}
