//! Limit constants outside the limits table (ADR-0996): an integer `const`
//! (module, impl or trait item) in an engine or surface crate whose name
//! carries `MAX`, `CAP` or `LIMIT` as a whole word, or ends in `BYTES`,
//! `DEPTH` or `PASSES`, is a limit whose number belongs in a row of
//! `relate-model/src/limits.rs`.
//! Existing ones are baselined in the allowlist, which only shrinks; a new
//! one is a violation. Detected on the parsed syntax tree; items under
//! `#[cfg(test)]` and files in test directories are skipped.

use std::collections::BTreeSet;

use syn::{Item, Type};

use super::allowlist::Allowlist;
use crate::cfg_test::is_cfg_test;
use crate::committed_list;
use crate::ratchet::Source;

/// The one file allowed to declare limit numbers.
const TABLE: &str = "relate/relate-model/src/limits.rs";

const INTEGERS: [&str; 12] = [
    "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize",
];

/// Words that make a name a limit wherever they stand in it.
const LIMIT_WORDS: [&str; 3] = ["MAX", "CAP", "LIMIT"];
/// Unit words that make a name a limit when they end it.
const UNIT_SUFFIXES: [&str; 3] = ["BYTES", "DEPTH", "PASSES"];

fn is_limit_name(name: &str) -> bool {
    let mut words = name.split('_');
    words.clone().any(|w| LIMIT_WORDS.contains(&w))
        || words
            .next_back()
            .is_some_and(|w| UNIT_SUFFIXES.contains(&w))
}

fn is_integer(ty: &Type) -> bool {
    matches!(ty, Type::Path(p) if p.path.get_ident().is_some_and(|i| INTEGERS.contains(&i.to_string().as_str())))
}

/// Whether an initializer reads the table: a path through `limits`.
fn reads_the_table(expr: &syn::Expr) -> bool {
    struct Finder(bool);
    impl<'a> syn::visit::Visit<'a> for Finder {
        fn visit_path_segment(&mut self, seg: &'a syn::PathSegment) {
            self.0 |= seg.ident == "limits";
            syn::visit::visit_path_segment(self, seg);
        }
    }
    let mut finder = Finder(false);
    syn::visit::Visit::visit_expr(&mut finder, expr);
    finder.0
}

fn in_scope(path: &str) -> bool {
    (path.starts_with("relate/") || path.starts_with("surfaces/"))
        && path != TABLE
        && !path.contains("/tests/")
        && !path.ends_with("/tests.rs")
        && !path.ends_with("_tests.rs")
}

/// Record a const item's name when it is an untabled limit.
fn note(
    attrs: &[syn::Attribute],
    ident: &syn::Ident,
    ty: &Type,
    expr: &syn::Expr,
    out: &mut Vec<String>,
) -> Result<(), String> {
    let name = ident.to_string();
    if !is_cfg_test(attrs)? && is_integer(ty) && is_limit_name(&name) && !reads_the_table(expr) {
        out.push(name);
    }
    Ok(())
}

fn collect(items: &[Item], out: &mut Vec<String>) -> Result<(), String> {
    for item in items {
        match item {
            Item::Const(c) => note(&c.attrs, &c.ident, &c.ty, &c.expr, out)?,
            Item::Impl(i) if !is_cfg_test(&i.attrs)? => {
                for member in &i.items {
                    if let syn::ImplItem::Const(c) = member {
                        note(&c.attrs, &c.ident, &c.ty, &c.expr, out)?;
                    }
                }
            }
            Item::Trait(t) if !is_cfg_test(&t.attrs)? => {
                for member in &t.items {
                    if let syn::TraitItem::Const(c) = member {
                        if let Some((_, expr)) = &c.default {
                            note(&c.attrs, &c.ident, &c.ty, expr, out)?;
                        }
                    }
                }
            }
            Item::Mod(m) if !is_cfg_test(&m.attrs)? => {
                if let Some((_, inner)) = &m.content {
                    collect(inner, out)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// The limit constants of `src`, by name.
fn sites(src: &str) -> Result<Vec<String>, String> {
    let file = syn::parse_file(src).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    collect(&file.items, &mut out)?;
    Ok(out)
}

/// Every limit constant of the scanned sources as `<file>::<NAME>`.
pub(super) fn scan(sources: &[Source]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for Source { path, text } in sources.iter().filter(|s| in_scope(&s.path)) {
        let names = sites(text).map_err(|e| format!("{path}: cannot parse: {e}"))?;
        out.extend(names.into_iter().map(|n| format!("{path}::{n}")));
    }
    Ok(out)
}

/// The violations: a limit constant the allowlist does not baseline, and a
/// baselined one that is gone (so the baseline only shrinks).
pub(super) fn check(sites: &[String], allow: &Allowlist) -> Vec<String> {
    let actual: BTreeSet<String> = sites.iter().cloned().collect();
    let baselined: BTreeSet<String> = allow.limit_const.union(&allow.not_limit).cloned().collect();
    committed_list::diff_sets(
        &actual,
        &baselined,
        |s| {
            format!(
                "{s}: limit constant outside the limits table (add a row to relate-model/src/limits.rs and read it)"
            )
        },
        |s| format!("{s}: allowlisted limit constant is gone; remove its entry"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_unit_suffix_or_a_limit_word_anywhere_is_flagged() {
        let src = "const WAL_PAYLOAD_CAP_BYTES: u64 = 1;\nconst DEFAULT_MAX: u32 = 2;\nconst NEST_DEPTH: u32 = 3;\nconst NESTED_PASSES: u64 = 4;\nconst CAP_TOTAL: u8 = 5;\nconst HARD_LIMIT_A: u8 = 6;";
        assert_eq!(
            sites(src).unwrap(),
            [
                "WAL_PAYLOAD_CAP_BYTES",
                "DEFAULT_MAX",
                "NEST_DEPTH",
                "NESTED_PASSES",
                "CAP_TOTAL",
                "HARD_LIMIT_A"
            ]
        );
    }

    #[test]
    fn impl_and_trait_consts_are_scanned() {
        let src = "struct E; impl E { pub const WAL_CAP: u64 = 1; #[cfg(test)] const T_CAP: u8 = 1; }\ntrait T { const MAX_X: usize = 3; const MAX_NODEFAULT: usize; }";
        assert_eq!(sites(src).unwrap(), ["WAL_CAP", "MAX_X"]);
    }

    #[test]
    fn the_three_name_shapes_are_flagged() {
        let src = "const MAX_A: usize = 1;\npub const B_CAP: u32 = 2;\npub(crate) const C_LIMIT: u64 = 3;";
        assert_eq!(sites(src).unwrap(), ["MAX_A", "B_CAP", "C_LIMIT"]);
    }

    #[test]
    fn other_constants_and_types_are_clean() {
        for src in [
            "const MAXIMUM: usize = 1;",
            "const SCAPE: usize = 1;",
            "const PAGE_BYTES_PER: usize = 1;",
            "const MAX_NAME: &str = \"x\";",
            "const CAPACITY: usize = 1;",
            "#[cfg(test)]\nconst MAX_A: usize = 1;",
            "#[cfg(test)]\nmod t { const MAX_A: usize = 1; }",
            "static MAX_A: usize = 1;",
            "pub const MAX_A: u32 = relate_model::limits::A;",
            "const MAX_A: usize = limits::A as usize;",
        ] {
            assert!(sites(src).unwrap().is_empty(), "flagged: {src}");
        }
    }

    #[test]
    fn inline_modules_are_scanned() {
        assert_eq!(
            sites("mod m { pub const MAX_A: u8 = 1; }").unwrap(),
            ["MAX_A"]
        );
    }

    #[test]
    fn the_table_and_test_files_are_out_of_scope() {
        assert!(!in_scope(TABLE));
        assert!(!in_scope("relate/relate/tests/integration/x.rs"));
        assert!(!in_scope("relate/relate-core/src/tests.rs"));
        assert!(!in_scope("testing/relate-test-support/src/x.rs"));
        assert!(in_scope("surfaces/relate-bolt/src/framing.rs"));
    }

    #[test]
    fn check_flags_new_sites_and_gone_baselines() {
        let allow = Allowlist::parse("limit-const f.rs::MAX_GONE -- r", "l").unwrap();
        let found = check(&["f.rs::MAX_NEW".to_string()], &allow);
        assert_eq!(found.len(), 2, "{found:?}");
    }
}
