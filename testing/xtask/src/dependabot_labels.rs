//! `cargo xtask check-dependabot-labels` (ADR-1050): `.github/dependabot.yml`
//! never attaches the `full-ci` label.
//!
//! A Dependabot PR runs the fast gate until a maintainer applies `full-ci`.
//! A `labels:` entry listing it would apply the label on open and defeat the
//! rule. Nothing in the file has a reason to name the label, so the guard
//! does not parse YAML (every flow, block, quoted or anchored spelling of a
//! list would be a way past it). It reads the text the way YAML would decode
//! a double-quoted scalar (`\xNN`, `\uNNNN`, `\UNNNNNNNN` escapes and an
//! escaped line break), ignores case (GitHub label names are
//! case-insensitive), and fails any line, a comment included, that names
//! `full-ci` as a word.

use std::fs;
use std::process::ExitCode;

use crate::{report, workspace_root, Verdict};

const CONFIG: &str = ".github/dependabot.yml";
const LABEL: &str = "full-ci";

pub(crate) const HELP: &str = "\
Check that .github/dependabot.yml never attaches the `full-ci` label (ADR-1050).

Usage: cargo xtask check-dependabot-labels

Fails when a line of the file names `full-ci` (a comment included, any case, and a
YAML-escaped spelling such as `full\\u002dci` counts): the label is the maintainer's
request for the full matrix on a Dependabot PR, and Dependabot must not apply it.
Fix: remove `full-ci` from that entry's `labels:`.

Exit status:
  0  no line names the label
  1  at least one line does
  2  usage error or the file could not be read
";

/// `text` as YAML decodes a double-quoted scalar, each character with the `1`-based line it
/// started on: `\xNN`, `\uNNNN` and `\UNNNNNNNN` become the character, and an escaped line
/// break joins the next line (its indentation dropped). Applied to every line, quoted or not:
/// a guard that tried to tell the scalar styles apart could be got past.
fn decode(text: &str) -> Vec<(char, usize)> {
    let src: Vec<char> = text.chars().collect();
    let mut out = Vec::with_capacity(src.len());
    let (mut i, mut line) = (0, 1);
    while i < src.len() {
        let c = src[i];
        if c == '\\' {
            match src.get(i + 1) {
                Some('\n') => {
                    line += 1;
                    i += 2;
                    while matches!(src.get(i), Some(' ' | '\t')) {
                        i += 1;
                    }
                    continue;
                }
                Some(&kind @ ('x' | 'u' | 'U')) => {
                    let width = match kind {
                        'x' => 2,
                        'u' => 4,
                        _ => 8,
                    };
                    let hex: String = src[i + 2..].iter().take(width).collect();
                    let decoded = (hex.len() == width
                        && hex.chars().all(|h| h.is_ascii_hexdigit()))
                    .then(|| u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32))
                    .flatten();
                    if let Some(d) = decoded {
                        out.push((d, line));
                        i += 2 + width;
                        continue;
                    }
                }
                _ => {}
            }
        }
        out.push((c, line));
        if c == '\n' {
            line += 1;
        }
        i += 1;
    }
    out
}

/// The `1`-based lines of `text` that name the label as a whole word, whatever its case or
/// YAML spelling, comments included: no line has a reason to name it, and a rule that tried
/// to tell a comment from a quoted scalar could be got past.
fn offending_lines(text: &str) -> Vec<usize> {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    let decoded = decode(text);
    let mut lines = Vec::new();
    let mut word = String::new();
    let mut start_line = 0;
    for (c, line) in decoded.into_iter().chain(std::iter::once((' ', 0))) {
        if is_word(c) {
            if word.is_empty() {
                start_line = line;
            }
            word.push(c.to_ascii_lowercase());
        } else {
            if word == LABEL && lines.last() != Some(&start_line) {
                lines.push(start_line);
            }
            word.clear();
        }
    }
    lines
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
    fn case_and_yaml_escaped_spellings_are_reported() {
        assert_eq!(offending_lines("    labels: [\"Full-CI\"]\n"), vec![1]);
        assert_eq!(offending_lines("    labels: [FULL-CI]\n"), vec![1]);
        for spelling in [
            r#"    labels: ["full\u002dci"]"#,
            r#"    labels: ["full\x2dci"]"#,
            r#"    labels: ["full\U0000002dci"]"#,
            r#"    labels: ["\u0066ull-ci"]"#,
            r#"    labels: ["FULL\u002DCI"]"#,
        ] {
            assert_eq!(
                offending_lines(&format!("{spelling}\n")),
                vec![1],
                "{spelling}"
            );
        }
    }

    #[test]
    fn an_escaped_line_break_inside_a_scalar_is_joined_and_reported_on_its_first_line() {
        assert_eq!(
            offending_lines("    labels:\n      - \"full-\\\n          ci\"\n"),
            vec![2]
        );
        assert!(offending_lines("    labels: [\"full\\u00\", \"x2dci\"]\n").is_empty());
        assert!(offending_lines("    labels: [\"a\\u002d\", \"ci\"]\n").is_empty());
    }

    #[test]
    fn the_committed_config_is_clean() {
        let path = crate::workspace_root().join(super::CONFIG);
        let text = std::fs::read_to_string(path).expect("dependabot.yml exists");
        assert!(offending_lines(&text).is_empty());
    }
}
