### Security

- A markdown vault file that adds a label through its `labels:`
  frontmatter now carries that label's key property mirroring its
  filename: a mismatched or missing key refuses the open naming the
  file, a `(label, key)` pair held by two files refuses naming both,
  and a wikilink onto a claimed identity refuses instead of stubbing a
  second node. The checkpoint refuses the same shapes over the graph
  (ADR-0806). A key-choice refusal — a key value that disagrees with
  its filename, or a property of the wrong shape — now names the fix
  on the load too: the same committed-ontology remedy suffix
  (`pin another property by declaring key: true …`) the checkpoint
  refusal carries. A `labels:` claim on a label only a wikilink stub
  carries (no directory of its own) enforces at the open too —
  against the key the stub itself materializes — so a vault that
  would open and strand its first checkpoint now refuses the open
  there.
