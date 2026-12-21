Already gated by CI — do NOT report these classes (a failing check repeats them):
- File over 1000 lines or an allowlisted file that grew; `pub mod x` re-exported by `pub use x::…` — `cargo xtask shape`.
- Crate without `unsafe` lacking `#![forbid(unsafe_code)]`; unsafe op in `unsafe fn` outside a block; unsafe block without `// SAFETY:`; missing `# Safety`; several unsafe ops in one block — `cargo xtask check-unsafe` plus the clippy table.
- Workspace clippy table and defaults, also with all features (`ptr_arg` for `&String`/`&Vec<T>` params, `needless_return`, `single_match`, `too_many_arguments`, `clone_on_ref_ptr`, `implicit_clone`, `todo`).
- New or raised `#[expect]` — `cargo xtask lint-baseline`. Crate dependency direction — `cargo xtask check-boundaries`. Formatting — `cargo fmt --all --check`.
- ADR numbering, mint proof, cited-ADR status, `CIP-` references — `scripts/check_adr_numbers.py`. Workflow security (zizmor offline audits) beyond the baseline — `scripts/zizmor_ratchet.py`. Secrets in commits — `scripts/gitleaks-scan.sh`.
Still yours: soundness of unsafe code, whether an existing waiver's reason is true, growth below the limits, design and error-handling judgment, anything not named here.
