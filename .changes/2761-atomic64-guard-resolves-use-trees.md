### Notes

- The 64-bit atomics seam guard (ADR-1026) now resolves `use` trees and module aliases to the full path instead of matching textual forms, so a nested braced import, `use std::sync::{atomic::AtomicI64, ..}`, a module import followed by `atomic::AtomicU64`, an `as` alias and a module glob are refused like the plain spelling, each with a seeded test; the gate row says so.
