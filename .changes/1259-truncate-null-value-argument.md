### Fixed

- The temporal `truncate` builtins (`date`, `localdatetime`, `datetime`,
  `localtime`, `time`) now reject a null value argument with
  `ProcedureError: Invalid call signature for Truncate`
  (`Neo.ClientError.Procedure.ProcedureCallFailed`, GQLSTATUS `42001`),
  matching Neo4j. Previously `<kind>.truncate(unit, null)` returned
  `null`.
