//! `cargo xtask check-claims`: the claims page guard.
//!
//! `docs/claims.md` says what a user may rely on and what backs each claim.
//! The page is hand-written; this guard keeps its citations true to the
//! repository: every cited gate is a row of `docs/testing/verification-gates.md`,
//! every cited ADR exists with the status the page prints, every cited test
//! path exists, every gate the table calls live is cited somewhere, every
//! claim block has its three headings, and every row of the not-backed table
//! carries an explicit disposition. It checks that citations exist, never
//! that they still prove their claim.

use std::fs;
use std::path::Path;
use std::process::ExitCode;

use crate::{report, workspace_root, Verdict};

pub(crate) const PAGE: &str = "docs/claims.md";
const GATES: &str = "docs/testing/verification-gates.md";
const ADR_DIR: &str = "docs/adr";

/// The headings every claim block carries, in order.
const HEADINGS: [&str; 3] = ["**Claims.**", "**Backed by.**", "**Not claimed.**"];
/// The dispositions a not-backed row may carry.
const DISPOSITIONS: [&str; 3] = ["open", "tests only", "partly backed"];

pub(crate) const HELP: &str = "\
Check the claims page (docs/claims.md) against the repository.

Usage: cargo xtask check-claims

Fails when:
  - a `[gate: NAME]` citation is not a row of docs/testing/verification-gates.md
  - an `[ADR-NNNN status]` citation names no ADR, or the ADR has another status
  - a `[test: PATH]` citation names a file that does not exist
  - a gate whose status reads live is cited nowhere on the page
  - a claim block (### heading under `## 2.`) lacks Claims, Backed by or Not claimed
  - a row of the not-backed table (`| U<n> |`) has no disposition
    (open, tests only, partly backed) in its last column

Exit status:
  0  the page is true to the repository
  1  at least one finding
  2  usage error or the check could not run
";

/// One citation the page makes.
#[derive(Debug, PartialEq, Eq)]
enum Cite {
    Gate(String),
    Adr {
        number: String,
        status: String,
    },
    Test(String),
    /// An `[ADR-..]` citation that is not `ADR-NNNN status`.
    MalformedAdr(String),
}

/// Every `[gate: ..]`, `[ADR-NNNN status]` and `[test: ..]` in `text`.
fn cites(text: &str) -> Vec<Cite> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        rest = &rest[open + 1..];
        let Some(close) = rest.find(']') else { break };
        let inner = &rest[..close];
        if let Some(name) = inner.strip_prefix("gate: ") {
            out.push(Cite::Gate(name.trim().to_string()));
        } else if let Some(path) = inner.strip_prefix("test: ") {
            out.push(Cite::Test(path.trim().to_string()));
        } else if let Some(tail) = inner.strip_prefix("ADR-") {
            match tail.split_once(' ') {
                Some((number, status))
                    if number.len() == 4
                        && number.bytes().all(|b| b.is_ascii_digit())
                        && !status.trim().is_empty() =>
                {
                    out.push(Cite::Adr {
                        number: number.to_string(),
                        status: status.trim().to_string(),
                    });
                }
                _ => out.push(Cite::MalformedAdr(inner.to_string())),
            }
        }
        rest = &rest[close + 1..];
    }
    out
}

/// The rows of the gates table: (name, status).
fn gate_rows(table: &str) -> Result<Vec<(String, String)>, String> {
    // Only the table under `## The gates`: another table in the file is not
    // a gate row. A missing or renamed heading is a failure, never an empty
    // table (which would pass every citation check vacuously).
    let section = table.split("\n## The gates").nth(1).ok_or_else(|| {
        format!("{GATES}: no `## The gates` heading: the gate table cannot be read")
    })?;
    let section = section.split("\n## ").next().unwrap_or("");
    let mut rows: Vec<(String, String)> = Vec::new();
    for line in section.lines() {
        if !line.starts_with("| ") || line.starts_with("| ---") || line.starts_with("| Gate |") {
            continue;
        }
        let mut cells = line.trim_matches('|').split('|').map(str::trim);
        match (cells.next(), cells.next()) {
            (Some(name), Some(status)) => rows.push((name.to_string(), status.to_string())),
            _ => {
                return Err(format!(
                    "{GATES}: a gate row needs a name and a status cell: {line}"
                ))
            }
        }
    }
    if rows.is_empty() {
        return Err(format!("{GATES}: the `## The gates` table has no rows"));
    }
    Ok(rows)
}

/// The YAML frontmatter of a markdown file, with the vault reader's fence
/// rules (`relate_markdown::yaml::split_frontmatter`): an opening `---`
/// line, closed by a lone `---` line; an unclosed fence is no frontmatter.
/// Re-spelled here because `xtask` carries no engine dependency (it must
/// build before the engine does).
fn frontmatter(text: &str) -> &str {
    let Some(rest) = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
    else {
        return "";
    };
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end_matches(['\n', '\r']) == "---" {
            return &rest[..offset];
        }
        offset += line.len();
    }
    ""
}

/// The `status:` of ADR `number`, or `None` when no such ADR file exists.
fn adr_status(root: &Path, number: &str) -> Result<Option<String>, String> {
    let dir = root.join(ADR_DIR);
    let prefix = format!("{number}-");
    let entries = fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(&prefix) && name.ends_with(".md") {
            let text = fs::read_to_string(entry.path())
                .map_err(|e| format!("{}: {e}", entry.path().display()))?;
            let status = frontmatter(&text)
                .lines()
                .find_map(|l| l.strip_prefix("status:"))
                .map(|s| s.trim().to_string())
                .ok_or_else(|| format!("{name}: no frontmatter status"))?;
            return Ok(Some(status));
        }
    }
    Ok(None)
}

/// The blocks of section 2: (heading, body).
fn blocks(page: &str) -> Vec<(String, String)> {
    let Some(start) = page.find("\n## 2.") else {
        return Vec::new();
    };
    let section = &page[start + 1..];
    let end = section[3..].find("\n## ").map_or(section.len(), |i| i + 3);
    let mut out: Vec<(String, String)> = Vec::new();
    for line in section[..end].lines().skip(1) {
        if let Some(title) = line.strip_prefix("### ") {
            out.push((title.to_string(), String::new()));
        } else if let Some((_, body)) = out.last_mut() {
            body.push_str(line);
            body.push('\n');
        }
    }
    out
}

fn check(root: &Path) -> Result<Verdict, String> {
    let page_path = root.join(PAGE);
    let page =
        fs::read_to_string(&page_path).map_err(|e| format!("{}: {e}", page_path.display()))?;
    let table_path = root.join(GATES);
    let table =
        fs::read_to_string(&table_path).map_err(|e| format!("{}: {e}", table_path.display()))?;
    let rows = gate_rows(&table)?;
    let mut violations = Vec::new();
    let mut cited_gates: Vec<String> = Vec::new();
    for cite in cites(&page) {
        match cite {
            Cite::Gate(name) => {
                if !rows.iter().any(|(n, _)| *n == name) {
                    violations.push(format!(
                        "{PAGE}: cites gate '{name}', which is not a row of {GATES}"
                    ));
                }
                cited_gates.push(name);
            }
            Cite::Adr { number, status } => match adr_status(root, &number)? {
                None => {
                    violations.push(format!("{PAGE}: cites ADR-{number}, which does not exist"))
                }
                Some(actual) if actual != status => violations.push(format!(
                    "{PAGE}: prints ADR-{number} as {status}, its status is {actual}"
                )),
                Some(_) => {}
            },
            Cite::MalformedAdr(inner) => violations.push(format!(
                "{PAGE}: citation '[{inner}]' is not `[ADR-NNNN status]`"
            )),
            Cite::Test(path) => {
                if !root.join(&path).exists() {
                    violations.push(format!(
                        "{PAGE}: cites test path '{path}', which does not exist"
                    ));
                }
            }
        }
    }
    for (name, status) in &rows {
        if status.starts_with("live") && !cited_gates.contains(name) {
            violations.push(format!(
                "{GATES}: gate '{name}' is live but {PAGE} cites it nowhere: cite gate '{name}' in {PAGE} under '## 2. Claim blocks' by adding `[gate: {name}]` to the 'Backed by.' line of the block it backs (the 'Repository process' block for a repository rule). Why: every live gate is a promise the page makes to a user, so a gate nobody cites is a promise nobody reads; see the note under 'The gates' in {GATES}"
            ));
        }
    }
    if !page.contains("\n## 2.") {
        violations.push(format!(
            "{PAGE}: no `## 2.` section: the claim blocks cannot be checked without it"
        ));
    }
    let claim_blocks = blocks(&page);
    if claim_blocks.is_empty() {
        violations.push(format!(
            "{PAGE}: section 2 has no `###` claim block: a page with no claims backs nothing"
        ));
    }
    for (title, body) in claim_blocks {
        for heading in HEADINGS {
            if !body.contains(heading) {
                violations.push(format!("{PAGE}: block '{title}' lacks {heading}"));
            }
        }
    }
    for line in page.lines().filter(|l| l.starts_with("| U")) {
        let id = line.split('|').nth(1).map_or("", str::trim);
        let last = line
            .trim_end()
            .trim_end_matches('|')
            .rsplit('|')
            .next()
            .map_or("", str::trim);
        if !DISPOSITIONS.contains(&last) {
            violations.push(format!(
                "{PAGE}: row {id} has no disposition (one of: {})",
                DISPOSITIONS.join(", ")
            ));
        }
    }
    Ok(Verdict {
        opening: format!(
            "check-claims: {} gate rows, {} citations",
            rows.len(),
            cited_gates.len()
        ),
        violations,
    })
}

/// The `check-claims` command body; `main` wraps it in the shared
/// single-verb dispatch (help, unexpected-argument error).
pub(crate) fn run() -> ExitCode {
    report(check(&workspace_root())).exit_code()
}

#[cfg(test)]
mod tests;
