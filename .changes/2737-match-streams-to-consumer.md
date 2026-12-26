### Changed

- A `MATCH ... RETURN` answered over the HTTP Query API v2 or Bolt now streams
  its rows to the client as the walk produces them instead of holding the
  whole answer first, so large answers hold much less memory under concurrent
  load. Results are unchanged. `DISTINCT`, `ORDER BY` and aggregation still
  collect.
