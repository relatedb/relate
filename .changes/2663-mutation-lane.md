### Notes

- A weekly mutation lane (ADR-1014, now accepted) runs cargo-mutants over the safe-mode validator and the WAL and fails on a missed mutant that is not on the shrink-only `scripts/mutation-known-missed.txt`, and on a listed mutant that is now caught; it runs on a schedule and on dispatch, never per pull request.
