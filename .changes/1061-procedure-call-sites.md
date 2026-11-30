### Fixed

- Procedure calls are judged by their call site exactly as Neo4j judges them. Only
  the whole statement — one clause besides a leading `USE`, with no `UNION` arm and no
  `NEXT` part — is the standalone call. A `NEXT` part or `UNION` arm can no longer
  conclude with `CALL … YIELD`, and a call without parentheses or with `YIELD *` now
  fails everywhere but the standalone call, including inside `CALL { … }`,
  `EXISTS`/`COUNT`/`COLLECT` bodies and `WHEN`/`ELSE` arms. A lone non-void call without
  `YIELD` in a `NEXT` part or `UNION` arm fails with the missing-`YIELD` error.
  `USE <graph> CALL proc() YIELD …` now runs as the standalone call instead of failing.
  Local procedures (`DEFINE PROCEDURE`, behind `RELATE_PREVIEW=local-callables`) get the
  same verdict as registered ones at every position.
