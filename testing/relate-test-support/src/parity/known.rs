//! The shrink-only table of divergences the gate knows (ADR-1054), and the
//! verdict that applies it.
//!
//! Result metadata stays aligned across surfaces, so a surface that does not
//! return a field the Rust API returns is a contract gap, not a coverage
//! choice: every such gap is an entry here with its ticket, and the verdict
//! is red when the entry stops reproducing ("remove this entry"), so the
//! table only shrinks. An entry is never added to make a change pass.

use super::outcome::{Divergence, Field, Surface, ABSENT};

/// A known gap in one result field: a field a surface does not return at
/// all, or (`Notifications`) a list it returns that differs from the Rust API.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Missing {
    QueryType,
    Namespace,
    GqlStatus,
    Neo4jCode,
    Notifications,
}

#[derive(Clone, Copy, Debug)]
pub struct Known {
    pub surface: Surface,
    pub field: Missing,
    /// The one scenario the gap reproduces on, or `None` for every scenario.
    pub scenario: Option<&'static str>,
    /// The exact (expected, got) the divergence must show, or `None` for a
    /// field that is simply not returned (`got` is then `<absent>`). A gap
    /// that pins its values excuses that difference only: a different list
    /// in the same scenario is a new finding.
    pub values: Option<(&'static str, &'static str)>,
    pub ticket: &'static str,
}

/// Shrink-only. Each entry's ticket fixes the surface; the fix removes the entry.
pub const KNOWN_DIVERGENCES: &[Known] = &[
    Known {
        surface: Surface::Http,
        field: Missing::QueryType,
        scenario: None,
        values: None,
        ticket: "REL8-4428",
    },
    Known {
        surface: Surface::Http,
        field: Missing::Namespace,
        scenario: None,
        values: None,
        ticket: "REL8-4428",
    },
    Known {
        surface: Surface::Http,
        field: Missing::Neo4jCode,
        scenario: None,
        values: None,
        ticket: "REL8-4428",
    },
    Known {
        surface: Surface::Mcp,
        field: Missing::QueryType,
        scenario: None,
        values: None,
        ticket: "REL8-4429",
    },
    Known {
        surface: Surface::Mcp,
        field: Missing::Namespace,
        scenario: None,
        values: None,
        ticket: "REL8-4429",
    },
    Known {
        surface: Surface::Mcp,
        field: Missing::GqlStatus,
        scenario: None,
        values: None,
        ticket: "REL8-4429",
    },
    Known {
        surface: Surface::Mcp,
        field: Missing::Neo4jCode,
        scenario: None,
        values: None,
        ticket: "REL8-4429",
    },
];

pub(super) fn missing(d: &Divergence) -> Option<Missing> {
    if d.field == Field::Notifications {
        return Some(Missing::Notifications);
    }
    if d.got != ABSENT {
        return None;
    }
    match d.field {
        Field::QueryType => Some(Missing::QueryType),
        Field::Namespace => Some(Missing::Namespace),
        Field::GqlStatus => Some(Missing::GqlStatus),
        Field::Neo4jCode => Some(Missing::Neo4jCode),
        Field::Kind
        | Field::Columns
        | Field::RowCount
        | Field::Cell { .. }
        | Field::Counter(_)
        | Field::Message
        | Field::Notifications => None,
    }
}

/// The verdict for one surface's whole run: every divergence the table does
/// not name is a failure, and every entry of the surface that did not
/// reproduce is a failure too.
pub fn judge(surface: Surface, divergences: &[Divergence]) -> Result<(), String> {
    judge_with(KNOWN_DIVERGENCES, surface, divergences)
}

/// Whether `k` excuses `d` on `surface`: the field is one the entry names, the
/// scenario matches and a pinned value pair, if any, is the one shown.
fn covers(k: &Known, surface: Surface, d: &Divergence) -> bool {
    k.surface == surface
        && missing(d).is_some_and(|m| {
            k.field == m
                && k.scenario.is_none_or(|s| s == d.scenario)
                && k.values.is_none_or(|(e, g)| e == d.expected && g == d.got)
        })
}

/// The ticket of the entry that excuses `d`, if one does. A lookup only: it
/// never adds an entry and does not ask that an entry still reproduces (the
/// scenario gate's verdict, [`judge`], does).
pub fn excusing_ticket(surface: Surface, d: &Divergence) -> Option<&'static str> {
    KNOWN_DIVERGENCES
        .iter()
        .find(|k| covers(k, surface, d))
        .map(|k| k.ticket)
}

fn judge_with(table: &[Known], surface: Surface, divergences: &[Divergence]) -> Result<(), String> {
    let mine: Vec<&Known> = table.iter().filter(|k| k.surface == surface).collect();
    let mut seen = vec![false; mine.len()];
    let mut unexpected = Vec::new();
    for d in divergences {
        match mine.iter().position(|k| covers(k, surface, d)) {
            Some(i) => seen[i] = true,
            None => unexpected.push(d),
        }
    }
    let mut problems = Vec::new();
    if !unexpected.is_empty() {
        problems.push(format!(
            "{} diverges from the Rust API: {unexpected:#?}",
            surface.name()
        ));
    }
    for (k, seen) in mine.iter().zip(&seen) {
        if !seen {
            problems.push(format!(
                "{}: {} no longer diverges on {:?}{}: remove this entry from KNOWN_DIVERGENCES",
                k.ticket,
                surface.name(),
                k.field,
                k.scenario
                    .map_or(String::new(), |s| format!(" in scenario {s}"))
            ));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gap(surface: Surface, field: Field) -> Divergence {
        Divergence {
            scenario: "s".into(),
            surface,
            field,
            expected: "r".into(),
            got: ABSENT.into(),
        }
    }

    const TABLE: &[Known] = &[Known {
        surface: Surface::Http,
        field: Missing::QueryType,
        scenario: None,
        values: None,
        ticket: "T-1",
    }];

    #[test]
    fn a_known_gap_passes_and_a_gap_that_closed_is_red() {
        assert!(judge_with(
            TABLE,
            Surface::Http,
            &[gap(Surface::Http, Field::QueryType)]
        )
        .is_ok());
        let closed = judge_with(TABLE, Surface::Http, &[]).unwrap_err();
        assert!(
            closed.contains("T-1")
                && closed.contains("no longer diverges")
                && closed.contains("remove this entry"),
            "{closed}"
        );
    }

    #[test]
    fn a_gap_not_in_the_table_and_a_wrong_value_on_a_known_field_are_red() {
        let other = judge_with(
            TABLE,
            Surface::Http,
            &[
                gap(Surface::Http, Field::QueryType),
                gap(Surface::Http, Field::Namespace),
            ],
        );
        assert!(other.unwrap_err().contains("Namespace"));
        // The field is known to be absent; a present-but-wrong value is a new defect.
        let mut wrong = gap(Surface::Http, Field::QueryType);
        wrong.got = "w".into();
        assert!(judge_with(TABLE, Surface::Http, &[wrong]).is_err());
        // Another surface's table entries do not excuse this one.
        assert!(judge_with(
            TABLE,
            Surface::CAbi,
            &[gap(Surface::CAbi, Field::QueryType)]
        )
        .is_err());
    }

    #[test]
    fn a_scenario_scoped_gap_excuses_only_its_own_scenario() {
        const SCOPED: &[Known] = &[Known {
            surface: Surface::Mcp,
            field: Missing::Notifications,
            scenario: Some("a"),
            values: Some(("[]", "[\"X\"]")),
            ticket: "T-2",
        }];
        let differs = |scenario: &str| Divergence {
            scenario: scenario.into(),
            surface: Surface::Mcp,
            field: Field::Notifications,
            expected: "[]".into(),
            got: "[\"X\"]".into(),
        };
        assert!(judge_with(SCOPED, Surface::Mcp, &[differs("a")]).is_ok());
        // A different list in the same scenario is a new finding.
        let mut changed = differs("a");
        changed.got = "[\"Y\"]".into();
        assert!(judge_with(SCOPED, Surface::Mcp, &[changed]).is_err());
        // The same difference in another scenario is a new finding.
        let other = judge_with(SCOPED, Surface::Mcp, &[differs("a"), differs("b")]);
        assert!(other.is_err(), "{other:?}");
        // The scoped entry that stopped reproducing is red and names its scenario.
        let closed = judge_with(SCOPED, Surface::Mcp, &[]).unwrap_err();
        assert!(
            closed.contains("T-2") && closed.contains("scenario a"),
            "{closed}"
        );
    }

    #[test]
    fn the_committed_table_names_a_ticket_per_entry_and_no_duplicates() {
        for (i, k) in KNOWN_DIVERGENCES.iter().enumerate() {
            assert!(k.ticket.starts_with("REL8-"), "{k:?}");
            assert!(
                !KNOWN_DIVERGENCES[..i]
                    .iter()
                    .any(|o| o.surface == k.surface && o.field == k.field),
                "{k:?}"
            );
        }
    }
}
