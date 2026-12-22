### Notes

- The crash VFS gains an opt-in `OutOfOrder` persistence kind (ADR-1025: a later unsynced write persists while an earlier one in the same file reads as zeros), enumerated by `out_of_order_choices`, and a pinned reproduction test asserts that the WAL open still refuses the resulting segment (a zero frame header followed by data). The exhaustive sweep does not enumerate the kind yet.
