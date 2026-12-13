### Changed

- A safe-mode refusal (`SafeModeViolation`) is now a semantic error, not a
  syntax error: a policy the store was opened under is not a grammar failure,
  and the refusal of a write on a read-only session was already semantic. The
  Rust error is `Error::Semantic` (was `Error::Syntax`), the CLI JSON `kind` is
  `semantic` (was `syntax`; exit 6 and `validation_error` are unchanged), Bolt
  reports `Neo.ClientError.Statement.SemanticError` (was `SyntaxError`), and
  HTTP answers 400 with `42000` (was `42N06`). The `SafeModeViolation` token in
  the message is unchanged and still tells a policy refusal apart.
