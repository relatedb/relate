//! Helpers shared across the `relate` integration-test crates (each
//! file directly under `tests/` is its own crate; this module holds the
//! general-purpose helpers they share, and one submodule per family):
//! `rows` (the statement runners, row/result readers and error-class
//! assertions), `values` (the `Value`/parameter constructors and
//! expected-text builders), `fixtures` (the connection/store/env
//! builders and shared statement constants), `builtin_arguments` (the
//! statically-typed builtin-argument suites' compile-time-rejection
//! assertion), `ce_errors` (the pinned CE error texts), `namespace`
//! (the hidden-namespace contract assertion, ADR-0830), `ontology` (the
//! `ontology` preview opt-in and the `db.ontology.*` document helpers),
//! `store` (WAL segment readers, the frame encoder, the crash-seeded
//! store fixtures, the test-store open policy), `checkpoint` (the
//! ADR-0120 format-marker assertion), `env_seam` (the reentrant lock
//! every env pin and test store open runs under), `exists_matrix`
//! (REL8-2951's committed exists-matrix stores, seeded through Cypher
//! from the one edge-list definition the unit fixtures render too),
//! `show_variants` (the
//! CIP-275 display-variant fixtures), `fulltext` (the fulltext family's
//! scaffolding), `companion` (the vector companion's test switch), `plan`
//! (the plan-tree probes and wire-arg readers), `vault` (the
//! markdown-vault fixtures) and `vector` (the vector-SEARCH statement
//! fixtures and answer readers). Callers name the submodule
//! (`common::store::opts`); nothing is re-exported here.
//!
//! Each including test crate uses a different subset of these helpers, so
//! the ones it does not use would warn as dead code — allow it module-wide.
#![allow(dead_code)]

pub mod builtin_arguments;
pub mod bundle_bytes;
pub mod ce_errors;
pub mod checkpoint;
pub mod companion;
pub mod env_seam;
pub mod exists_matrix;
pub mod fixtures;
pub mod fulltext;
pub mod namespace;
pub mod ontology;
pub mod plan;
pub mod rows;
pub mod show_variants;
pub mod store;
pub mod values;
pub mod vault;
pub mod vector;
