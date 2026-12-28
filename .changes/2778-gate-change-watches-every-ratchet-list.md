### Notes

- `cargo xtask gate-change` now also reports an added line in the vocabulary allowlist, the mutation known-missed list, the unchecked-invariants expected failures and the shard exemptions, and a finding id added to or a count raised in the zizmor baseline (each with a planted-addition test); it watched four lists before.
- The `relate-query-latency` crate's tests, including the perf-det seeded proof (`counts`), now run in the `storage` test shard (149 tests, about 33 s), and its line leaves the shard exemptions.
