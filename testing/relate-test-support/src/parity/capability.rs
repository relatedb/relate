//! What a surface's envelope does not carry, as its own spec states it
//! (ADR-1054): the one table the string judge consults before it calls a
//! missing field a divergence. A field is listed only where the surface's
//! spec says the envelope does not carry it, with the line that says so; a
//! gap the spec does not name is a bug and stays red. The scenario gate's
//! shrink-only `KNOWN_DIVERGENCES` is a separate list of defects with
//! tickets and is consulted separately.

use super::known::{missing, Missing};
use super::outcome::{Divergence, Surface, ABSENT};

#[derive(Clone, Copy, Debug)]
pub struct NotCarried {
    pub surface: Surface,
    pub field: Missing,
    /// `<path>:<first line>-<last line>` of the spec passage.
    pub spec: &'static str,
    /// The sentence that passage contains, whitespace-normalized.
    pub sentence: &'static str,
}

/// Shrink-only: an entry goes when its surface starts carrying the field.
pub const NOT_CARRIED: &[NotCarried] = &[NotCarried {
    surface: Surface::Bolt,
    field: Missing::GqlStatus,
    spec: "docs/api/bolt/spec.md:500-502",
    sentence: "4.4 and 5.4 carry the classic `code` and `message`, and a 6.0 FAILURE carries the status beside them",
}];

/// The entry that says `surface` does not carry the field `d` shows absent.
pub fn not_carried(surface: Surface, d: &Divergence) -> Option<&'static NotCarried> {
    if d.got != ABSENT {
        return None;
    }
    let field = missing(d)?;
    NOT_CARRIED
        .iter()
        .find(|c| c.surface == surface && c.field == field)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every cited spec passage exists and says what the entry claims.
    #[test]
    fn every_entry_cites_a_spec_line_that_says_so() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for entry in NOT_CARRIED {
            let (path, lines) = entry.spec.rsplit_once(':').expect("path:first-last");
            let (first, last) = lines.split_once('-').expect("first-last");
            let (first, last): (usize, usize) = (first.parse().unwrap(), last.parse().unwrap());
            let body = std::fs::read_to_string(root.join(path))
                .unwrap_or_else(|e| panic!("{}: {e}", entry.spec));
            let passage: Vec<&str> = body
                .lines()
                .skip(first - 1)
                .take(last - first + 1)
                .collect();
            assert_eq!(
                passage.len(),
                last - first + 1,
                "{}: past the end",
                entry.spec
            );
            let flat = passage
                .join(" ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                flat.contains(entry.sentence),
                "{}: the cited lines do not contain `{}`: {flat}",
                entry.spec,
                entry.sentence
            );
        }
    }
}
