### Added

- `relate::query_result_wire_rows(&QueryResult)` returns a result's rows as
  the named wire rows the envelope carries, so a host builds them without
  re-spelling the positional-to-named chain. The envelope's rows are
  unchanged.
