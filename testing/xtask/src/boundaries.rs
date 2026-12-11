use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::workspace::{DepKind, Package};

const TEST_SUPPORT_DIR: &str = "testing/relate-test-support";
/// The wire kit (ADR-0430's shared half: the bounded reads and the v1
/// wire facts) — the one `extensions/*` package a surface may link (the
/// CLI host's own dep); the importer children are spawn-only, never
/// linkable into a product binary (ADR-0431 §11).
const WIRE_KIT_DIR: &str = "extensions/relate-wire";
/// Write-engine crates own durability. They talk to a query engine only
/// through `relate-engine-api` (GraphExport / GraphImport), so a normal or
/// build edge onto a query-engine crate is an R8 refusal.
const WRITE_ENGINE_DIRS: &[&str] = &["relate/relate-storage", "relate/relate-write-local"];
/// Query-engine crates own execution and the live graph layout.
const QUERY_ENGINE_DIRS: &[&str] = &["relate/relate-executor"];
/// Built-in folder codec crates (ADR-0877): each reaches only the leaf
/// crates its trait and values live in and the vault grammar
/// (`CODEC_DEP_DIRS`), so the same implementation runs in the host's
/// process or behind `relate-codec/1`.
const CODEC_DIRS: &[&str] = &["relate/relate-codec-markdown"];
const CODEC_DEP_DIRS: &[&str] = &[
    "relate/relate-core",
    "relate/relate-model",
    "relate/relate-markdown",
];

/// The engine leaf crates an `extensions/*` child may link (ADR-0434: "the
/// engine's leaf crates only — a first-party child carries no `Database`").
/// Every other `relate/*` member — the `Database` crate itself above
/// all — is an R7 refusal: a child linking it is exactly the direction the
/// group exists to prevent. `relate-markdown` is the vault grammar and the
/// YAML core-schema scalar toolkit (ADR-0896): it links only `relate-core`
/// and `relate-model`.
const LEAF_ENGINE_DIRS: &[&str] = &[
    "relate/relate-core",
    "relate/relate-model",
    "relate/relate-markdown",
    "relate/relate-error",
    "relate/relate-parser",
    "relate/relate-splitter",
    "relate/relate-catalog",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Group {
    Engine,
    Surfaces,
    Testing,
    /// The first-party extension crates (ADR-0431 §11): the importer
    /// children — subprocesses the CLI host spawns, never libraries the
    /// engine or a surface links into a product binary — and the wire kit,
    /// the one group member a surface links on the product path
    /// (`WIRE_KIT_DIR` above).
    Extensions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    R1,
    R2,
    R3,
    /// `extensions/*` dependency directions (ADR-0431 §11's placement
    /// rules): a first-party extension child may reach the engine's leaf
    /// crates and its own group's kit, and no further — never a surface
    /// (the host is not linkable into a child, ADR-0430 §6's trust shape)
    /// and never the testing group beyond test-support dev deps.
    R7,
    R5,
    /// A write-engine crate (the storage toolkit and a local or future
    /// clustering write engine) must not take a normal or build dependency
    /// on a query-engine crate. The shared contracts live in
    /// `relate-engine-api`. A dev dependency is allowed so the toolkit's
    /// tests can build the in-memory graph.
    R8,
    /// A built-in folder codec crate takes normal and build dependencies
    /// on `CODEC_DEP_DIRS` only.
    R9,
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Rule::R1 => "R1",
            Rule::R2 => "R2",
            Rule::R3 => "R3",
            Rule::R7 => "R7",
            Rule::R5 => "R5",
            Rule::R8 => "R8",
            Rule::R9 => "R9",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Violation {
    Edge {
        from: String,
        to: String,
        kind: DepKind,
        rule: Rule,
    },
    Misplaced {
        package: String,
        dir: String,
    },
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Violation::Edge {
                from,
                to,
                kind,
                rule,
            } => write!(f, "{from} -> {to} ({kind}): {rule}"),
            Violation::Misplaced { package, dir } => {
                write!(f, "{package} ({dir}): {}", Rule::R5)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub packages: usize,
    pub edges: usize,
    pub violations: Vec<Violation>,
}

/// Where the package at `dir` sits, or `None` when it is not directly
/// under one of the four groups (the group is `Placement::group`).
fn classify(dir: &str) -> Option<Placement> {
    let mut parts = dir.split('/');
    let group = match parts.next()? {
        "relate" => Group::Engine,
        "surfaces" => Group::Surfaces,
        "testing" => Group::Testing,
        "extensions" => Group::Extensions,
        _ => return None,
    };
    match (parts.next(), parts.next()) {
        (Some(name), None) if !name.is_empty() => Some(Placement::of(group, dir)),
        _ => None,
    }
}

/// Where a dependency target sits: its group, with the three named
/// special cases the rules single out resolved once from its directory
/// rather than re-derived from the path inside every rule arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placement {
    /// An engine crate outside the leaf set.
    Engine,
    /// An engine leaf crate (`LEAF_ENGINE_DIRS`, ADR-0434).
    LeafEngine,
    Surface,
    /// A testing crate other than the shared test-support one.
    Testing,
    /// `testing/relate-test-support` (`TEST_SUPPORT_DIR`).
    TestSupport,
    /// An extensions crate other than the wire kit.
    Extension,
    /// The one extensions-group package a surface may link
    /// (`WIRE_KIT_DIR`).
    WireKit,
}

impl Placement {
    fn of(group: Group, dir: &str) -> Self {
        match group {
            Group::Engine if LEAF_ENGINE_DIRS.contains(&dir) => Self::LeafEngine,
            Group::Engine => Self::Engine,
            Group::Surfaces => Self::Surface,
            Group::Testing if dir == TEST_SUPPORT_DIR => Self::TestSupport,
            Group::Testing => Self::Testing,
            Group::Extensions if dir == WIRE_KIT_DIR => Self::WireKit,
            Group::Extensions => Self::Extension,
        }
    }

    fn group(self) -> Group {
        match self {
            Self::Engine | Self::LeafEngine => Group::Engine,
            Self::Surface => Group::Surfaces,
            Self::Testing | Self::TestSupport => Group::Testing,
            Self::Extension | Self::WireKit => Group::Extensions,
        }
    }
}

fn rule_for(from: Group, kind: DepKind, to: Placement) -> Option<Rule> {
    let test_support = to == Placement::TestSupport;
    let to_group = to.group();
    match (from, kind) {
        (Group::Engine, DepKind::Normal | DepKind::Build) => {
            (to_group != Group::Engine).then_some(Rule::R1)
        }
        (Group::Engine, DepKind::Dev) => {
            (to_group != Group::Engine && !test_support).then_some(Rule::R2)
        }
        // Surfaces reach the extensions group for the wire kit only on
        // the product path (ADR-0431 §11): a surface linking an importer
        // child would re-create the compiled-in importer surface the
        // extraction retired. Dev deps are test ties — the e2e suites'
        // pins against the importer crates' own constants — and may
        // reach any member, because a dev edge never ships in a binary.
        (Group::Surfaces, DepKind::Normal | DepKind::Build) => (to_group == Group::Testing
            || (to_group == Group::Extensions && to != Placement::WireKit))
            .then_some(Rule::R3),
        (Group::Surfaces, DepKind::Dev) => {
            (to_group == Group::Testing && !test_support).then_some(Rule::R3)
        }
        // First-party children reach the engine's LEAF crates (the
        // Database-free set, `LEAF_ENGINE_DIRS`) and their own group's
        // kit, nothing further (ADR-0434).
        (Group::Extensions, DepKind::Normal | DepKind::Build) => {
            (!(to == Placement::LeafEngine || to_group == Group::Extensions)).then_some(Rule::R7)
        }
        (Group::Extensions, DepKind::Dev) => {
            (!(to == Placement::LeafEngine || to_group == Group::Extensions || test_support))
                .then_some(Rule::R7)
        }
        (Group::Testing, _) => None,
    }
}

pub fn check(packages: &[Package]) -> Report {
    let by_dir: BTreeMap<&str, &Package> = packages.iter().map(|p| (p.dir.as_str(), p)).collect();
    let mut violations = Vec::new();
    let mut edges = BTreeSet::new();

    for package in packages {
        let from_placement = classify(&package.dir);
        if from_placement.is_none() {
            violations.push(Violation::Misplaced {
                package: package.name.clone(),
                dir: package.dir.clone(),
            });
        }
        for dep in &package.deps {
            let Some(target) = dep.path.as_deref().and_then(|p| by_dir.get(p)) else {
                continue;
            };
            if edges.insert((package.name.as_str(), target.name.as_str(), dep.kind)) {
                let (Some(from), Some(to)) = (from_placement, classify(&target.dir)) else {
                    continue;
                };
                if let Some(rule) = rule_for(from.group(), dep.kind, to) {
                    violations.push(Violation::Edge {
                        from: package.name.clone(),
                        to: target.name.clone(),
                        kind: dep.kind,
                        rule,
                    });
                }
                if WRITE_ENGINE_DIRS.contains(&package.dir.as_str())
                    && QUERY_ENGINE_DIRS.contains(&target.dir.as_str())
                    && matches!(dep.kind, DepKind::Normal | DepKind::Build)
                {
                    violations.push(Violation::Edge {
                        from: package.name.clone(),
                        to: target.name.clone(),
                        kind: dep.kind,
                        rule: Rule::R8,
                    });
                }
                if CODEC_DIRS.contains(&package.dir.as_str())
                    && !CODEC_DEP_DIRS.contains(&target.dir.as_str())
                    && matches!(dep.kind, DepKind::Normal | DepKind::Build)
                {
                    violations.push(Violation::Edge {
                        from: package.name.clone(),
                        to: target.name.clone(),
                        kind: dep.kind,
                        rule: Rule::R9,
                    });
                }
            }
        }
    }

    Report {
        packages: packages.len(),
        edges: edges.len(),
        violations,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::Dep;

    fn pkg(dir: &str, deps: &[(&str, DepKind)]) -> Package {
        Package {
            id: format!("path+file:///ws/{dir}#0.1.0"),
            name: dir.rsplit('/').next().unwrap().to_string(),
            dir: dir.to_string(),
            deps: deps
                .iter()
                .map(|(path, kind)| Dep {
                    kind: *kind,
                    path: Some(path.to_string()),
                })
                .collect(),
        }
    }

    fn workspace(extra: Package) -> Vec<Package> {
        vec![
            pkg("relate/relate-core", &[]),
            pkg("relate/relate", &[("relate/relate-core", DepKind::Normal)]),
            pkg("relate/relate-executor", &[]),
            pkg("surfaces/relate-formatter", &[]),
            // The wire kit and the importer children (ADR-0431 §11): the
            // extensions group's members.
            pkg("extensions/relate-wire", &[]),
            pkg(
                "extensions/relate-git-to-graph",
                &[
                    ("extensions/relate-wire", DepKind::Normal),
                    ("relate/relate-core", DepKind::Normal),
                ],
            ),
            pkg("testing/relate-test-support", &[]),
            pkg("testing/relate-query-latency", &[]),
            extra,
        ]
    }

    fn violations(extra: Package) -> Vec<String> {
        check(&workspace(extra))
            .violations
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn engine_normal_dep_on_surface_is_rejected() {
        let v = violations(pkg(
            "relate/relate-storage",
            &[("surfaces/relate-formatter", DepKind::Normal)],
        ));
        assert_eq!(v, ["relate-storage -> relate-formatter (normal): R1"]);
    }

    #[test]
    fn engine_build_dep_on_testing_is_rejected() {
        let v = violations(pkg(
            "relate/relate-storage",
            &[("testing/relate-test-support", DepKind::Build)],
        ));
        assert_eq!(v, ["relate-storage -> relate-test-support (build): R1"]);
    }

    #[test]
    fn write_engine_normal_dep_on_query_engine_is_rejected() {
        let v = violations(pkg(
            "relate/relate-storage",
            &[("relate/relate-executor", DepKind::Normal)],
        ));
        assert_eq!(v, ["relate-storage -> relate-executor (normal): R8"]);
    }

    #[test]
    fn write_engine_dev_dep_on_query_engine_is_allowed() {
        let v = violations(pkg(
            "relate/relate-storage",
            &[("relate/relate-executor", DepKind::Dev)],
        ));
        assert!(v.is_empty(), "{v:?}");
    }

    #[test]
    fn engine_dev_dep_on_test_support_is_allowed() {
        let v = violations(pkg(
            "relate/relate-storage",
            &[
                ("testing/relate-test-support", DepKind::Dev),
                ("relate/relate-core", DepKind::Dev),
            ],
        ));
        assert!(v.is_empty(), "{v:?}");
    }

    #[test]
    fn engine_dev_dep_on_other_testing_package_is_rejected() {
        let v = violations(pkg(
            "relate/relate-storage",
            &[("testing/relate-query-latency", DepKind::Dev)],
        ));
        assert_eq!(v, ["relate-storage -> relate-query-latency (dev): R2"]);
    }

    #[test]
    fn engine_dev_dep_on_surface_is_rejected() {
        let v = violations(pkg(
            "relate/relate-storage",
            &[("surfaces/relate-formatter", DepKind::Dev)],
        ));
        assert_eq!(v, ["relate-storage -> relate-formatter (dev): R2"]);
    }

    #[test]
    fn surface_normal_dep_on_testing_is_rejected() {
        let v = violations(pkg(
            "surfaces/relate-cli",
            &[("testing/relate-test-support", DepKind::Normal)],
        ));
        assert_eq!(v, ["relate-cli -> relate-test-support (normal): R3"]);
    }

    #[test]
    fn surface_deps_on_engine_and_surfaces_are_allowed() {
        let v = violations(pkg(
            "surfaces/relate-cli",
            &[
                ("relate/relate", DepKind::Normal),
                ("surfaces/relate-formatter", DepKind::Build),
                ("testing/relate-test-support", DepKind::Dev),
            ],
        ));
        assert!(v.is_empty(), "{v:?}");
    }

    #[test]
    fn surface_dev_dep_on_other_testing_package_is_rejected() {
        let v = violations(pkg(
            "surfaces/relate-cli",
            &[("testing/relate-query-latency", DepKind::Dev)],
        ));
        assert_eq!(v, ["relate-cli -> relate-query-latency (dev): R3"]);
    }

    #[test]
    fn testing_dep_on_surface_is_allowed() {
        let v = violations(pkg(
            "testing/relate-datasets",
            &[
                ("surfaces/relate-formatter", DepKind::Normal),
                ("relate/relate", DepKind::Build),
                ("testing/relate-query-latency", DepKind::Dev),
            ],
        ));
        assert!(v.is_empty(), "{v:?}");
    }

    #[test]
    fn member_outside_the_three_folders_is_rejected() {
        let v = violations(pkg("legacy/relate-old", &[]));
        assert_eq!(v, ["relate-old (legacy/relate-old): R5"]);
    }

    #[test]
    fn member_nested_too_deep_is_rejected() {
        let v = violations(pkg("surfaces/nested/relate-deep", &[]));
        assert_eq!(v, ["relate-deep (surfaces/nested/relate-deep): R5"]);
    }

    #[test]
    fn duplicate_edges_are_counted_once() {
        let report = check(&workspace(pkg(
            "relate/relate-storage",
            &[
                ("surfaces/relate-formatter", DepKind::Normal),
                ("surfaces/relate-formatter", DepKind::Normal),
            ],
        )));
        assert_eq!(report.packages, 9);
        // The fixture's own edges (relate→core, git-to-graph→wire and
        // →core) plus the deduplicated storage→formatter pair.
        assert_eq!(report.edges, 4);
        assert_eq!(report.violations.len(), 1);
    }

    #[test]
    fn a_codec_crate_reaches_core_model_and_the_vault_grammar() {
        let v = violations(pkg(
            "relate/relate-codec-markdown",
            &[
                ("relate/relate-core", DepKind::Normal),
                ("relate/relate-model", DepKind::Normal),
                ("relate/relate-markdown", DepKind::Build),
                ("relate/relate-executor", DepKind::Dev),
                ("testing/relate-test-support", DepKind::Dev),
            ],
        ));
        assert!(v.is_empty(), "{v:?}");
    }

    #[test]
    fn a_codec_crate_linking_any_other_engine_crate_is_rejected() {
        for kind in [DepKind::Normal, DepKind::Build] {
            let v = violations(pkg(
                "relate/relate-codec-markdown",
                &[("relate/relate-executor", kind)],
            ));
            assert_eq!(
                v,
                [format!(
                    "relate-codec-markdown -> relate-executor ({kind}): R9"
                )],
                "{kind}"
            );
        }
    }

    // --- the extensions group's placement rules (ADR-0431 §11) ---

    /// A first-party child reaches the engine's leaf crates and its own
    /// group's kit — the wire kit and the sibling importer's lib — and
    /// nothing further.
    #[test]
    fn extension_children_reach_the_engine_and_their_group() {
        let v = violations(pkg(
            "extensions/relate-fs-to-graph",
            &[
                ("relate/relate-core", DepKind::Normal),
                ("extensions/relate-wire", DepKind::Normal),
                ("extensions/relate-git-to-graph", DepKind::Normal),
                ("testing/relate-test-support", DepKind::Dev),
            ],
        ));
        assert!(v.is_empty(), "{v:?}");
    }

    /// The vault grammar is a leaf an extension child links: the YAML span
    /// kit reads scalars through its core-schema toolkit, and a markdown
    /// codec child would link it whole (ADR-0896).
    #[test]
    fn extension_children_reach_the_vault_grammar() {
        let v = violations(pkg(
            "extensions/relate-codec-yaml",
            &[("relate/relate-markdown", DepKind::Normal)],
        ));
        assert!(v.is_empty(), "{v:?}");
    }

    /// A first-party child may not link a surface (the host is not
    /// linkable into a child, ADR-0430 §6) nor a testing package beyond
    /// test support.
    #[test]
    fn extension_children_never_link_surfaces_or_testing() {
        for (target, name, kind, rule) in [
            (
                "surfaces/relate-formatter",
                "relate-formatter",
                DepKind::Normal,
                "R7",
            ),
            (
                "surfaces/relate-formatter",
                "relate-formatter",
                DepKind::Build,
                "R7",
            ),
            (
                "surfaces/relate-formatter",
                "relate-formatter",
                DepKind::Dev,
                "R7",
            ),
            (
                "testing/relate-query-latency",
                "relate-query-latency",
                DepKind::Dev,
                "R7",
            ),
            (
                "testing/relate-query-latency",
                "relate-query-latency",
                DepKind::Normal,
                "R7",
            ),
            // The engine's Database crate and its non-leaf internals are
            // refusals too (ADR-0434: leaf crates only — a child carries
            // no Database).
            ("relate/relate", "relate", DepKind::Normal, "R7"),
            (
                "relate/relate-executor",
                "relate-executor",
                DepKind::Normal,
                "R7",
            ),
        ] {
            let v = violations(pkg("extensions/relate-fs-to-graph", &[(target, kind)]));
            assert_eq!(
                v,
                [format!("relate-fs-to-graph -> {name} ({kind}): {rule}")],
                "{target} ({kind})"
            );
        }
    }

    /// The one extensions-group package a surface links on the product
    /// path is the wire kit (the CLI host's dep); a surface linking an
    /// importer child would re-create the compiled-in importer surface
    /// the extraction retired. Dev deps are test ties — pins against the
    /// importer crates' own constants — and may reach any member.
    #[test]
    fn surfaces_link_only_the_wire_kit_from_the_extensions_group() {
        let v = violations(pkg(
            "surfaces/relate-cli",
            &[
                ("extensions/relate-wire", DepKind::Normal),
                ("extensions/relate-git-to-graph", DepKind::Dev),
            ],
        ));
        assert!(v.is_empty(), "{v:?}");
        for kind in [DepKind::Normal, DepKind::Build] {
            let v = violations(pkg(
                "surfaces/relate-cli",
                &[("extensions/relate-git-to-graph", kind)],
            ));
            assert_eq!(
                v,
                [format!("relate-cli -> relate-git-to-graph ({kind}): R3")],
                "{kind}"
            );
        }
    }

    #[test]
    fn an_extensions_member_nested_too_deep_is_rejected() {
        let v = violations(pkg("extensions/nested/relate-deep", &[]));
        assert_eq!(v, ["relate-deep (extensions/nested/relate-deep): R5"]);
    }

    #[test]
    fn check_reports_the_boundary_violations_it_is_given() {
        // The metadata parser's own refusals live beside it in
        // `workspace.rs`; this test owns the boundary verdict only.
        let packages = vec![
            pkg(
                "relate/a",
                &[
                    ("surfaces/b", DepKind::Normal),
                    ("surfaces/b", DepKind::Dev),
                ],
            ),
            pkg("surfaces/b", &[("relate/a", DepKind::Build)]),
        ];
        let report = check(&packages);
        assert_eq!(report.edges, 3);
        let v: Vec<String> = report.violations.iter().map(ToString::to_string).collect();
        assert_eq!(v, ["a -> b (normal): R1", "a -> b (dev): R2"]);
    }
}
