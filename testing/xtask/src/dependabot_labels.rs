//! `cargo xtask check-dependabot-labels` (ADR-1050): `.github/dependabot.yml`
//! never attaches the `full-ci` label.
//!
//! A Dependabot PR runs the fast gate until a maintainer applies `full-ci`.
//! A `labels:` entry listing it would apply the label on open and defeat the
//! rule. Nothing in the file has a reason to name the label, so the guard
//! does not parse YAML (every flow, block, quoted or anchored spelling of a
//! list would be a way past it): any non-comment line that names `full-ci`
//! as a word fails.

use std::fs;
use std::process::ExitCode;

use crate::{report, workspace_root, Verdict};

const CONFIG: &str = ".github/dependabot.yml";
const LABEL: &str = "full-ci";

pub(crate) const HELP: &str = "\
Check that .github/dependabot.yml never attaches the `full-ci` label (ADR-1050).

Usage: cargo xtask check-dependabot-labels

Fails when a line of the file names `full-ci` (a comment included): the label is the
maintainer's request for the full matrix on a Dependabot PR, and Dependabot
must not apply it. Fix: remove `full-ci` from that entry's `labels:`.

Exit status:
  0  no line names the label
  1  at least one line does
  2  usage error or the file could not be read
";

/// The `1`-based lines of `text` that name the label as a whole word, comments included:
/// no line has a reason to name it, and a rule that tried to tell a comment from a quoted
/// scalar could be got past.
fn offending_lines(text: &str) -> Vec<usize> {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    text.lines()
        .enumerate()
        .filter(|(_, line)| line.split(|c: char| !is_word(c)).any(|word| word == LABEL))
        .map(|(idx, _)| idx + 1)
        .collect()
}

/// The command body; `main` wraps it in the shared single-verb dispatch.
pub(crate) fn run() -> ExitCode {
    let path = workspace_root().join(CONFIG);
    let verdict = fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))
        .map(|text| Verdict {
            violations: offending_lines(&text)
                .into_iter()
                .map(|line| {
                    format!(
                        "{CONFIG}:{line}: names `{LABEL}` (ADR-1050: the label is the maintainer's request \
                         for the full matrix; remove it from this entry's `labels:`)"
                    )
                })
                .collect(),
            opening: "check-dependabot-labels".to_string(),
        });
    report(verdict).exit_code()
}

#[cfg(test)]
mod tests {
    use super::offending_lines;

    #[test]
    fn every_spelling_of_a_list_naming_the_label_is_reported_with_its_line() {
        let block = "updates:\n  - package-ecosystem: cargo\n    labels:\n      - dependencies\n      - full-ci\n";
        assert_eq!(offending_lines(block), vec![5]);
        assert_eq!(
            offending_lines("    labels: [dependencies, \"full-ci\"]\n"),
            vec![1]
        );
        assert_eq!(
            offending_lines("    labels:\n      - 'full-ci'  # why\n"),
            vec![2]
        );
        assert_eq!(
            offending_lines("    labels: [\n      dependencies,\n      full-ci,\n    ]\n"),
            vec![3]
        );
        assert_eq!(offending_lines("    labels:\n    - full-ci\n"), vec![2]);
        assert_eq!(offending_lines("    labels: &l [full-ci]\n"), vec![1]);
    }

    #[test]
    fn a_comment_naming_it_fails_and_longer_words_are_clean() {
        assert_eq!(
            offending_lines("# never attach full-ci here\n    labels: [dependencies]\n"),
            vec![1]
        );
        assert_eq!(
            offending_lines("    labels: [\"a #\", \"full-ci\"]\n"),
            vec![1]
        );
        assert!(offending_lines("    labels: [dependencies, full-ci-not, myfull-ci]\n").is_empty());
    }

    #[test]
    fn the_committed_config_is_clean() {
        let path = crate::workspace_root().join(super::CONFIG);
        let text = std::fs::read_to_string(path).expect("dependabot.yml exists");
        assert!(offending_lines(&text).is_empty());
    }
}
