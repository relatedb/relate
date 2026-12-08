### Fixed

- A script whose first character is a UTF-8 byte-order mark now runs
  instead of failing with a syntax error — Windows PowerShell prepends
  one when piping a script, and Windows editors write `.cypher` files
  with one. A single leading U+FEFF is stripped from script input
  (`relate query` one-shot and piped stdin, `pull`/`push` `--query`,
  the script runners); a U+FEFF anywhere else is still a syntax error.
