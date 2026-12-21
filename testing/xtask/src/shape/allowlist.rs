//! The committed shape allowlist (`testing/xtask/shape-allowlist.txt`): one
//! line per accepted exception, each carrying its reason, and the ratchet
//! that lets the list only shrink.
//!
//! Line grammar (`#` starts a comment line, blank lines are skipped):
//!
//! ```text
//! file-length <path> <max-lines> -- <reason>
//! double-path <file>::<module> -- <reason>
//! limit-const <file>::<NAME> -- <reason>
//! not-limit <file>::<NAME> -- <reason>
//! limit-const-rule <n> -- <reason>
//! ```
//!
//! The reason is required and read by humans only; the model keeps what
//! the checks consult.

use std::collections::{BTreeMap, BTreeSet};

use crate::committed_list;

/// The parsed allowlist, one table per check.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Allowlist {
    /// `.rs` path (workspace-relative, `/`-separated) → the line count it
    /// may not grow past.
    pub(super) file_length: BTreeMap<String, usize>,
    /// `<file>::<module>` sites.
    pub(super) double_path: BTreeSet<String>,
    /// `<file>::<NAME>` limit constants outside the limits table.
    pub(super) limit_const: BTreeSet<String>,
    /// `<file>::<NAME>` constants the limit-const name rule matches that are
    /// not limits (a size, a threshold, a width), each with its reason.
    pub(super) not_limit: BTreeSet<String>,
    /// The version of the limit-const scan rule the two lists above were
    /// written under; raising it is the one way they may grow (a wider rule
    /// finds constants the old one missed), and the entries it adds are
    /// listed in the pull request that raises it.
    pub(super) limit_const_rule: u32,
}

/// The entry text before its ` -- <reason>`; the reason is required.
fn split_reason(rest: &str) -> Result<&str, String> {
    rest.split_once(" -- ")
        .map(|(head, _)| head.trim())
        .ok_or_else(|| "missing ` -- <reason>` (every entry carries its reason)".to_string())
}

impl Allowlist {
    pub(super) fn parse(text: &str, list_path: &str) -> Result<Self, String> {
        let mut list = Self::default();
        // `parse_entries` owns the line loop and the duplicate rule; each
        // line's identity is `<kind> <key>`.
        committed_list::parse_entries(text, list_path, |line| list.add(line))?;
        Ok(list)
    }

    /// Record one entry and return its identity.
    fn add(&mut self, line: &str) -> Result<String, String> {
        let (kind, rest) = line
            .split_once(' ')
            .ok_or("expected `<kind> <key> ... -- <reason>`")?;
        let head = split_reason(rest)?;
        match kind {
            "file-length" => {
                let (path, max) = head
                    .split_once(' ')
                    .ok_or("expected `file-length <path> <max-lines> -- <reason>`")?;
                let max_lines = max
                    .trim()
                    .parse()
                    .map_err(|_| format!("'{}' is not a line count", max.trim()))?;
                self.file_length.insert(path.to_string(), max_lines);
                Ok(format!("{kind} {path}"))
            }
            "double-path" => {
                if !head.contains("::") {
                    return Err(format!("'{head}' is not `<file>::<module>`"));
                }
                self.double_path.insert(head.to_string());
                Ok(format!("{kind} {head}"))
            }
            "limit-const" => {
                if !head.contains("::") {
                    return Err(format!("'{head}' is not `<file>::<NAME>`"));
                }
                self.limit_const.insert(head.to_string());
                Ok(format!("{kind} {head}"))
            }
            "not-limit" => {
                if !head.contains("::") {
                    return Err(format!("'{head}' is not `<file>::<NAME>`"));
                }
                self.not_limit.insert(head.to_string());
                Ok(format!("{kind} {head}"))
            }
            "limit-const-rule" => {
                self.limit_const_rule = head
                    .parse()
                    .map_err(|_| format!("'{head}' is not a rule version"))?;
                Ok(kind.to_string())
            }
            other => Err(format!("unknown entry kind '{other}'")),
        }
    }
}

/// The ratchet: what `now` carries that `base` (the merge base's list)
/// did not. A new entry, or a recorded line count raised past the base's,
/// is an exception added; the list only shrinks, so each is a violation.
pub(super) fn ratchet(base: &Allowlist, now: &Allowlist) -> Vec<String> {
    let mut out = crate::ratchet::raised(
        &base.file_length,
        &now.file_length,
        |path| {
            format!(
                "{path}: file-length entry added; the allowlist only shrinks (split the file instead)"
            )
        },
        |path, old, max| {
            format!("{path}: recorded max raised {old} -> {max}; the allowlist only shrinks")
        },
    );
    for site in now.double_path.difference(&base.double_path) {
        out.push(format!(
            "{site}: double-path entry added; the allowlist only shrinks (drop the re-export or the `pub mod`)"
        ));
    }
    // Raising the scan rule's version reseeds both lists: a wider rule finds
    // constants the old one missed, and the pull request lists them.
    let reseeded = now.limit_const_rule > base.limit_const_rule;
    if !reseeded {
        for (kind, now_set, base_set) in [
            ("limit-const", &now.limit_const, &base.limit_const),
            ("not-limit", &now.not_limit, &base.not_limit),
        ] {
            for site in now_set.difference(base_set) {
                out.push(format!(
                    "{site}: {kind} entry added; the allowlist only shrinks (add a row to the limits table instead)"
                ));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "\
# comment
file-length a/b.rs 1200 -- generated table
double-path a/lib.rs::x -- legacy facade
limit-const a/lib.rs::MAX_X -- predates the table
";

    #[test]
    fn parses_every_entry_kind() {
        let list = Allowlist::parse(LIST, "l").unwrap();
        assert_eq!(list.file_length["a/b.rs"], 1200);
        assert!(list.double_path.contains("a/lib.rs::x"));
        assert!(list.limit_const.contains("a/lib.rs::MAX_X"));
    }

    #[test]
    fn rejects_missing_reason_unknown_kind_and_duplicates() {
        for bad in [
            "file-length a.rs 1200",
            "file-length a.rs many -- nan",
            "bogus a.rs -- r",
            "double-path nomodule -- r",
            "limit-const nomodule -- r",
            "file-length a.rs 1200 -- r\nfile-length a.rs 1100 -- r",
            "double-path a.rs::x -- r\ndouble-path a.rs::x -- r",
        ] {
            assert!(Allowlist::parse(bad, "l").is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn a_new_not_limit_entry_needs_the_rule_bump_like_a_limit_const_one() {
        let base = Allowlist::parse("limit-const-rule 2 -- r", "l").unwrap();
        let relabelled = Allowlist::parse(
            "limit-const-rule 2 -- r\nnot-limit a.rs::NEW_LIMIT -- looks harmless",
            "l",
        )
        .unwrap();
        let found = ratchet(&base, &relabelled);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("not-limit entry added"), "{found:?}");
    }

    #[test]
    fn a_raised_rule_version_reseeds_the_limit_lists() {
        let base =
            Allowlist::parse("limit-const-rule 1 -- r\nlimit-const a.rs::MAX_A -- r", "l").unwrap();
        let wider = "limit-const-rule 2 -- r\nlimit-const a.rs::MAX_A -- r\nlimit-const a.rs::B_BYTES -- r\nnot-limit a.rs::C_BYTES -- r";
        let now = Allowlist::parse(wider, "l").unwrap();
        assert!(ratchet(&base, &now).is_empty());
        // The same growth under the same version is two violations.
        let same = Allowlist::parse(&wider.replace("rule 2", "rule 1"), "l").unwrap();
        assert_eq!(ratchet(&base, &same).len(), 2);
    }

    #[test]
    fn ratchet_flags_added_and_raised_entries_only() {
        let base = Allowlist::parse(LIST, "l").unwrap();
        assert!(ratchet(&base, &base).is_empty());

        let mut shrunk = base.clone();
        shrunk.file_length.insert("a/b.rs".into(), 1100);
        shrunk.double_path.clear();
        shrunk.limit_const.clear();
        assert!(ratchet(&base, &shrunk).is_empty());

        let mut grown = base.clone();
        grown.file_length.insert("a/b.rs".into(), 1300);
        grown.file_length.insert("c.rs".into(), 1001);
        grown.double_path.insert("d.rs::y".into());
        grown.limit_const.insert("e.rs::MAX_Y".into());
        let found = ratchet(&base, &grown);
        assert_eq!(found.len(), 4, "{found:?}");
    }
}
