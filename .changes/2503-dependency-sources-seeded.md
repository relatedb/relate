### Notes

- The dependency-sources gate now has a checked-in seeded-failure proof, `scripts/tests/test_cargo_deny_sources.sh`:
  a git dependency in a scratch crate must fail `cargo deny check sources` under `deny.toml`, and the
  cargo-deny workflow runs it.
