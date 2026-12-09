### Fixed

- Conflicting leaf-plan hints on the same variable within a query graph (such as
  `USING INDEX` paired with `USING SCAN`, or competing `USING INDEX` hints under
  conjunction) and unfulfillable `USING SCAN` hints are now rejected with `42N76`
  (`SyntaxError`) instead of running silently.
