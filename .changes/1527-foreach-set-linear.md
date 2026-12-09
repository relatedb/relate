### Changed

- `FOREACH (x IN list | SET …)` now scales linearly with the list length
  instead of quadratically: a 20k-element `FOREACH … SET` drops from
  about 1.1 s to about 0.2 s, on par with the `UNWIND … SET` spelling.
