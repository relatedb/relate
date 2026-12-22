//! The guard against a planted tree: a gates table, two ADRs, a test file and
//! a claims page, with one planted failure per rule.

use std::fs;
use std::path::Path;

use super::*;

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

const TABLE: &str = "# Gates\n\n## The gates\n\n| Gate | Status | Checks |\n| --- | --- | --- |\n\
| Crash model | live on main | x |\n| Pending thing | pending #1 | x |\n";

const PAGE_OK: &str = "# Claims\n\n## 1. Not backed\n\n| # | Claim | Exists | Why | Disposition |\n| --- | --- | --- | --- | --- |\n\
| U1 | a claim [ADR-0001 accepted] | [test: t.rs] | because | open |\n\n## 2. Blocks\n\n### Storage\n\
**Claims.** x.\n**Backed by.** [gate: Crash model].\n**Not claimed.** y.\n\n## 3. End\n";

fn tree(page: &str) -> tempfile::TempDir {
    let dir = crate::scratch_dir().unwrap();
    write(dir.path(), GATES, TABLE);
    write(
        dir.path(),
        "docs/adr/0001-first.md",
        "---\nstatus: accepted\n---\n# one\n",
    );
    write(dir.path(), "t.rs", "");
    write(dir.path(), PAGE, page);
    dir
}

fn findings(dir: &tempfile::TempDir) -> Vec<String> {
    check(dir.path()).unwrap().violations
}

#[test]
fn a_true_page_is_clean() {
    assert_eq!(findings(&tree(PAGE_OK)), Vec::<String>::new());
}

#[test]
fn a_cited_gate_that_is_not_a_row_is_red() {
    let page = PAGE_OK.replace(
        "[gate: Crash model]",
        "[gate: Crash model] [gate: Imaginary]",
    );
    let f = findings(&tree(&page));
    assert_eq!(f.len(), 1, "{f:?}");
    assert!(f[0].contains("Imaginary"));
}

#[test]
fn an_adr_with_another_status_or_none_is_red() {
    let wrong = findings(&tree(
        &PAGE_OK.replace("ADR-0001 accepted", "ADR-0001 proposed"),
    ));
    assert!(
        wrong.iter().any(|v| v.contains("its status is accepted")),
        "{wrong:?}"
    );
    let missing = findings(&tree(
        &PAGE_OK.replace("ADR-0001 accepted", "ADR-0002 accepted"),
    ));
    assert!(
        missing.iter().any(|v| v.contains("does not exist")),
        "{missing:?}"
    );
}

#[test]
fn a_missing_test_path_is_red() {
    let f = findings(&tree(&PAGE_OK.replace("t.rs", "gone.rs")));
    assert!(f.iter().any(|v| v.contains("gone.rs")), "{f:?}");
}

#[test]
fn a_live_gate_nobody_cites_is_red_and_a_pending_one_may_stay_uncited() {
    let page = PAGE_OK.replace("[gate: Crash model]", "nothing");
    let f = findings(&tree(&page));
    assert_eq!(f.len(), 1, "{f:?}");
    assert!(f[0].contains("Crash model") && f[0].contains("live"));
    // The message says exactly what to add.
    assert!(
        f[0].contains("[gate: Crash model]") && f[0].contains("Backed by."),
        "{}",
        f[0]
    );
}

#[test]
fn a_block_missing_a_heading_is_red() {
    let f = findings(&tree(&PAGE_OK.replace("**Not claimed.** y.\n", "")));
    assert_eq!(f.len(), 1, "{f:?}");
    assert!(f[0].contains("Not claimed"));
}

#[test]
fn a_not_backed_row_without_a_disposition_is_red() {
    let f = findings(&tree(
        &PAGE_OK.replace("| because | open |", "| because | maybe later |"),
    ));
    assert_eq!(f.len(), 1, "{f:?}");
    assert!(f[0].contains("U1") && f[0].contains("disposition"));
}

#[test]
fn citation_syntax_is_exact() {
    let got = cites("see [gate: A b, c (d)] and [ADR-0042 superseded] and [test: x/y.rs] and [ADR-42 accepted] and [link](u)");
    assert_eq!(
        got,
        vec![
            Cite::Gate("A b, c (d)".into()),
            Cite::Adr {
                number: "0042".into(),
                status: "superseded".into()
            },
            Cite::Test("x/y.rs".into()),
            Cite::MalformedAdr("ADR-42 accepted".into()),
        ]
    );
}

#[test]
fn an_adr_citation_without_a_status_is_red() {
    let f = findings(&tree(&PAGE_OK.replace("[ADR-0001 accepted]", "[ADR-0001]")));
    assert!(f.iter().any(|v| v.contains("ADR-0001")), "{f:?}");
}

#[test]
fn a_page_without_the_blocks_section_is_red_not_skipped() {
    let f = findings(&tree(&PAGE_OK.replace("## 2. Blocks", "## Blocks")));
    assert!(f.iter().any(|v| v.contains("## 2.")), "{f:?}");
}

#[test]
fn another_table_in_the_gates_file_is_not_a_gate_row() {
    let dir = tree(PAGE_OK);
    let extra = format!("{TABLE}\n## Other\n\n| Thing | live on main | x |\n");
    write(dir.path(), GATES, &extra);
    assert_eq!(findings(&dir), Vec::<String>::new());
}

#[test]
fn a_gates_file_without_its_heading_is_an_error_not_an_empty_table() {
    let dir = tree(PAGE_OK);
    write(
        dir.path(),
        GATES,
        "| Gate | Status |\n| --- | --- |\n| Crash model | live on main |\n",
    );
    let err = check(dir.path())
        .err()
        .expect("a missing heading must fail");
    assert!(err.contains("## The gates"), "{err}");
}

#[test]
fn only_the_frontmatter_status_counts() {
    let dir = tree(PAGE_OK);
    write(
        dir.path(),
        "docs/adr/0001-first.md",
        "---\ntitle: x\n---\n# one\n\nstatus: proposed\n",
    );
    let err = check(dir.path())
        .err()
        .expect("a body-only status must not count");
    assert!(err.contains("no frontmatter status"), "{err}");
}

#[test]
fn a_section_two_without_any_block_is_red() {
    let page = PAGE_OK.replace("### Storage\n", "Storage\n");
    let f = findings(&tree(&page));
    assert!(
        f.iter().any(|v| v.contains("no `###` claim block")),
        "{f:?}"
    );
}

#[test]
fn a_gate_row_without_a_status_cell_is_an_error() {
    let dir = tree(PAGE_OK);
    write(
        dir.path(),
        GATES,
        "# Gates\n\n## The gates\n\n| Gate | Status |\n| --- | --- |\n| Crash model |\n",
    );
    let err = check(dir.path()).err().expect("a one-cell row must fail");
    assert!(err.contains("needs a name and a status"), "{err}");
}

#[test]
fn an_unclosed_fence_is_no_frontmatter() {
    assert_eq!(super::frontmatter("---\nstatus: accepted\nno close\n"), "");
    assert_eq!(
        super::frontmatter("---\r\nstatus: x\r\n---\r\nbody"),
        "status: x\r\n"
    );
}
