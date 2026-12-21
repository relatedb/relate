//! `cargo xtask gate-change`: an advisory report of the lines a change
//! adds to or removes from the repository's gates.
//!
//! A gate is only as strong as the files that define it: an allowlist that
//! grows, a CI command that disappears, an `|| true` that swallows a
//! failure. This command diffs the gate files against the merge base and
//! lists the weakening lines. It is advisory: findings print (and go to the
//! job summary) and the exit status stays 0; only an unreadable repository
//! is an error (exit 2). Whether a finding blocks, and behind which label,
//! is a policy decision made elsewhere.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::ExitCode;

use crate::ratchet::{git, DEFAULT_BASE};
use crate::Outcome;

pub(crate) const HELP: &str = "\
Report gate-weakening lines in the diff against the merge base. Advisory.

Usage: cargo xtask gate-change [OPTIONS]

Options:
  --base <REF>  Ref whose merge base the diff is taken against
                (default: origin/main)
  -h, --help    Print help

Reports: lines added to a ratchet or allowlist file (shape-allowlist,
row_vec_allowlist, publish_closure, lint-baseline); gate commands removed
from, or failure-swallowing text added to, `.sonic/ci.yml` and the
workflow files; a workflow `needs:` line that changed (the old line is
reported, so a dropped `CI gate` entry shows); any line naming
EXPECTED_FAILURES. When `GITHUB_STEP_SUMMARY` is set the report is appended
to it.

Exit status:
  0  report printed, with or without findings
  2  usage error, or git could not be read
";

/// Files whose added lines grow an exception list.
const LISTS: &[&str] = &[
    "testing/xtask/shape-allowlist.txt",
    "testing/xtask/row_vec_allowlist.txt",
    "testing/xtask/publish_closure.txt",
    "testing/xtask/lint-baseline.txt",
];

/// Files that define what CI runs.
fn is_ci_file(path: &str) -> bool {
    path == ".sonic/ci.yml" || (path.starts_with(".github/workflows/") && path.ends_with(".yml"))
}

/// Substrings that mark a removed workflow line as a command the job ran.
const RUN_MARKERS: &[&str] = &["run:", "cargo ", "python3 ", "bash ", "make ", "scripts/"];

/// Whether a removed line of `path` drops a command CI ran: in the sonic
/// config every removed list entry is a stage command; in a workflow, a
/// removed line that runs something.
fn removes_command(path: &str, line: &str) -> bool {
    let t = line.trim();
    if path == ".sonic/ci.yml" {
        t.starts_with("- ")
    } else {
        RUN_MARKERS.iter().any(|m| t.contains(m))
    }
}

/// Substrings of an added CI line that swallow a failure.
const SWALLOWS: &[&str] = &["continue-on-error", "|| true", "|| :"];

/// One weakening line in a file.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Finding {
    path: String,
    what: &'static str,
    line: String,
}

/// Where the diff reader is in a file's section: its header lines, or its
/// hunks, where a `+`/`-` line is content whatever it starts with.
enum Section {
    Header { old: String, new: String },
    Hunks { path: String },
}

/// The added (`+`) and removed (`-`) lines of a `--unified=0` diff, per
/// file. A deleted file (`+++ /dev/null`) is attributed to its old path,
/// so its lines report as removals under the path they were removed from.
pub(crate) fn changed_lines(diff: &str) -> Vec<(String, char, String)> {
    let mut out = Vec::new();
    let mut section = Section::Hunks {
        path: String::new(),
    };
    for raw in diff.lines() {
        if raw.starts_with("diff --git ") {
            section = Section::Header {
                old: String::new(),
                new: String::new(),
            };
            continue;
        }
        match &mut section {
            Section::Header { old, new } => {
                if let Some(p) = raw.strip_prefix("--- ") {
                    *old = p.strip_prefix("a/").unwrap_or(p).to_string();
                } else if let Some(p) = raw.strip_prefix("+++ ") {
                    *new = p.strip_prefix("b/").unwrap_or(p).to_string();
                } else if raw.starts_with("@@") {
                    let path = if new == "/dev/null" {
                        old.clone()
                    } else {
                        new.clone()
                    };
                    section = Section::Hunks { path };
                }
            }
            Section::Hunks { path } => {
                if let Some(l) = raw.strip_prefix('+') {
                    out.push((path.clone(), '+', l.to_string()));
                } else if let Some(l) = raw.strip_prefix('-') {
                    out.push((path.clone(), '-', l.to_string()));
                }
            }
        }
    }
    out
}

fn is_comment(line: &str) -> bool {
    let t = line.trim();
    t.is_empty() || t.starts_with('#')
}

/// The weakening lines among `changed`.
pub(crate) fn findings(changed: &[(String, char, String)]) -> Vec<Finding> {
    let mut out = Vec::new();
    for (path, sign, line) in changed {
        let mut push = |what| {
            out.push(Finding {
                path: path.clone(),
                what,
                line: line.trim().to_string(),
            });
        };
        if line.contains("EXPECTED_FAILURES") {
            push("EXPECTED_FAILURES touched");
        }
        if LISTS.contains(&path.as_str()) && *sign == '+' && !is_comment(line) {
            push("entry added to a ratchet list");
        }
        if is_ci_file(path) && !is_comment(line) {
            let t = line.trim();
            match sign {
                '-' if removes_command(path, line) => {
                    push("CI command removed");
                }
                '-' if t.starts_with("needs:") => push("needs list changed"),
                '+' if SWALLOWS.iter().any(|c| t.contains(c)) => push("failure swallowed"),
                _ => {}
            }
        }
    }
    out
}

fn render(base_ref: &str, found: &[Finding]) -> String {
    if found.is_empty() {
        return format!("gate-change: no gate-weakening line against {base_ref}\n");
    }
    let mut out = format!(
        "gate-change: {} gate-weakening line(s) against {base_ref} (advisory)\n",
        found.len()
    );
    for f in found {
        let _ = writeln!(
            out,
            "- {}: {}: `{}`",
            f.path,
            f.what,
            f.line.replace('`', "'")
        );
    }
    out
}

fn report(root: &Path, base_ref: &str) -> Result<String, String> {
    let merge_base = git(root, &["merge-base", "HEAD", base_ref])
        .map_err(|e| format!("{e} (fetch {base_ref} or pass --base <REF>)"))?;
    let diff = git(
        root,
        &["diff", "--unified=0", "--no-color", merge_base.trim(), "--"],
    )?;
    Ok(render(base_ref, &findings(&changed_lines(&diff))))
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    let mut base_ref = DEFAULT_BASE;
    let mut rest = args.iter().skip(1);
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                return Outcome::Clean.exit_code();
            }
            "--base" => match rest.next() {
                Some(r) => base_ref = r.as_str(),
                None => return crate::usage_error("--base needs a ref"),
            },
            other => return crate::usage_error(&format!("unexpected argument '{other}'")),
        }
    }
    match report(&crate::workspace_root(), base_ref) {
        Ok(text) => {
            print!("{text}");
            if let Some(path) = std::env::var_os("GITHUB_STEP_SUMMARY") {
                let summary = format!("### Gate changes\n\n{text}\n");
                if let Err(e) = fs::OpenOptions::new()
                    .append(true)
                    .create(true)
                    .open(&path)
                    .and_then(|mut f| std::io::Write::write_all(&mut f, summary.as_bytes()))
                {
                    eprintln!("warning: job summary {}: {e}", Path::new(&path).display());
                }
            }
            Outcome::Clean.exit_code()
        }
        Err(e) => {
            eprintln!("error: {e}");
            Outcome::Error.exit_code()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "\
diff --git a/testing/xtask/shape-allowlist.txt b/testing/xtask/shape-allowlist.txt
--- a/testing/xtask/shape-allowlist.txt
+++ b/testing/xtask/shape-allowlist.txt
@@ -3,0 +4,2 @@
+# a comment
+file-length big.rs 1500 -- table
diff --git a/.sonic/ci.yml b/.sonic/ci.yml
--- a/.sonic/ci.yml
+++ b/.sonic/ci.yml
@@ -10,2 +10,2 @@
-      - cargo xtask shape --base origin/main
+      - cargo xtask shape --base origin/main || true
-      - echo hello
+      - echo bye
";

    #[test]
    fn a_growing_list_a_removed_gate_and_a_swallowed_failure_are_reported() {
        let found = findings(&changed_lines(DIFF));
        let whats: Vec<_> = found.iter().map(|f| (f.path.as_str(), f.what)).collect();
        assert_eq!(
            whats,
            [
                (
                    "testing/xtask/shape-allowlist.txt",
                    "entry added to a ratchet list"
                ),
                (".sonic/ci.yml", "CI command removed"),
                (".sonic/ci.yml", "failure swallowed"),
                (".sonic/ci.yml", "CI command removed"),
            ]
        );
    }

    #[test]
    fn a_shrinking_list_and_comment_edits_are_quiet() {
        let diff = "diff --git a/x b/x\n--- a/testing/xtask/shape-allowlist.txt\n+++ b/testing/xtask/shape-allowlist.txt\n@@ -1 +1 @@\n-file-length a.rs 1100\n+# note\n";
        assert!(findings(&changed_lines(diff)).is_empty());
    }

    #[test]
    fn expected_failures_is_reported_anywhere() {
        let diff = "diff --git a/x b/x\n--- a/docs/x.md\n+++ b/docs/x.md\n@@ -1 +1 @@\n+EXPECTED_FAILURES += 3\n";
        assert_eq!(findings(&changed_lines(diff)).len(), 1);
    }

    #[test]
    fn a_removed_line_starting_with_dashes_is_a_line_not_a_header() {
        let diff = "diff --git a/x b/x\n--- a/.github/workflows/x.yml\n+++ b/.github/workflows/x.yml\n@@ -1 +1 @@\n--- cargo test -p x\n";
        let found = findings(&changed_lines(diff));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].what, "CI command removed");
    }

    #[test]
    fn a_deleted_file_reports_removals_under_its_old_path() {
        let diff = "diff --git a/testing/xtask/shape-allowlist.txt b/testing/xtask/shape-allowlist.txt\ndeleted file mode 100644\n--- a/testing/xtask/shape-allowlist.txt\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-file-length a.rs 1100\n-file-length b.rs 1200\n";
        let lines = changed_lines(diff);
        assert_eq!(lines.len(), 2);
        assert!(lines
            .iter()
            .all(|(p, s, _)| p == "testing/xtask/shape-allowlist.txt" && *s == '-'));
        assert!(findings(&lines).is_empty());
    }

    #[test]
    fn render_says_when_clean() {
        assert!(render("origin/main", &[]).contains("no gate-weakening"));
    }
}
