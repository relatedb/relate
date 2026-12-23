### Notes

- `loadtest-pair.yml` can compare two named commits by hand: dispatch it with `base` and `head` (full 40-hex SHAs of commits already on main) instead of `pr`, for a change that has merged. The runner, alternating rounds, artifact and report are unchanged; a dispatch needs `pr` or both commits, never both, and a malformed or off-main commit is refused with the fix named.
