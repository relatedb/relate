//! The normalized outcome of one scenario on one surface, the typed
//! comparison and the surface exposure table (ADR-1054).

use super::val::Val;
use serde_json::{json, Value as Json};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rows {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Val>>,
    /// `r`, `w`, `rw` or `s` (ADR-0162); `None` where the surface does not carry it.
    pub query_type: Option<String>,
    /// The resolved namespace; `None` where the surface does not carry it.
    pub namespace: Option<String>,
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
}

impl Surface {
    /// Every surface the gate covers, in declaration order.
    pub const ALL: [Surface; 4] = [Surface::RustApi, Surface::CAbi, Surface::Http, Surface::Mcp];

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
    Cell { row: usize, col: usize },
    QueryType,
    Namespace,
    GqlStatus,
    Neo4jCode,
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
