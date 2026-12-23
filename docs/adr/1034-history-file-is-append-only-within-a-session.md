---
type: adr
area: cli
claim: ba3a669804427d55142df2c8e402ad8445f1625d
date: 2026-12-23
deciders: Relate maintainers
name: 1034-history-file-is-append-only-within-a-session
status: proposed
status_note: replaces one sentence of ADR-0945 section 7
tags:
  - cli
  - history
  - repl
title: The history file is only appended to during a session, and compacted at exit only when it has grown past twice its bound
REFERENCES:
  - "[[adr/0945-repl-history-dot-command]]"
---

# 1034: The history file is only appended to during a session, and compacted at exit only when it has grown past twice its bound

## Context

[ADR-0945](./0945-repl-history-dot-command.md) section 7 appends each entry
to the history file as it is entered, and also rewrites the whole file from
the session's in-memory list at exit. Two interactive shells open on the same
file each load the list at start. The one that exits last rewrites the file
from a list that never saw the other's entries, so the earlier session's
history is silently lost. A reproduction with two sessions that each record
one entry and exit ends with a file holding only the later session's entry.

The append already keeps what a killed session ran. The exit rewrite adds
only the bound (the 1000 most recent distinct entries) and the removal of
earlier duplicates, and it is the one step that reads the file's content from
a stale copy.

## Decision

1. **Append only.** During a session the file is only ever appended to, as
   each entry is entered. Exit writes nothing to a file that is within its
   bound. A duplicate entry is appended again; the reader already collapses
   duplicates to the latest use and keeps the most recent distinct entries up
   to the bound, so the visible list is what ADR-0945 sections 3 and 7
   describe.
2. **Clear still truncates.** `.history clear` truncates the file, as before.
3. **Compaction at exit, only past twice the bound.** The file now holds
   duplicates until compacted, so exit compacts it only when it holds more
   than twice the bound in lines. Compaction re-reads the file immediately
   before it rewrites it, and writes the result atomically (a temporary file
   in the same directory, renamed over the original), so it never starts from
   the session's start-up copy and a crash leaves the old or the new file,
   never a torn one.
4. **Unchanged.** The on-disk format, the location rule, `--history`,
   `RELATE_HISTORY`, the permissions, the quiet-failure rule and every help
   and output text.

This replaces the sentence of ADR-0945 section 7 that says the file is
rewritten with the list at exit. The rest of that record stands.

## Consequences

- Entries from concurrently running sessions are all kept; the loss
  described above no longer happens.
- The file can hold repeated lines between compactions, bounded at twice the
  entry bound; the one reader-side collapse already exists.
- A session that is killed keeps everything it ran, as before.
- The compaction window is narrowed, not closed: an entry another session
  appends between the compaction's re-read and its rename is lost. It needs
  a session exit on a file over twice its bound and an append inside a
  window of milliseconds.

## Alternatives considered

- **A file lock around the exit rewrite.** Closes the window, and rejected for
  now: the shell would gain platform-specific locking (and a failure mode
  on network and virtual file systems) to guard a history file whose loss
  costs a recalled statement. An open question for a later record if the
  residual window is ever observed.
- **Merge at exit: re-read, union with the session list, rewrite.** Rejected:
  it keeps an unconditional exit rewrite, so it has the same window on every
  exit, not only on a file past its bound.
- **Never compact.** Rejected: the file would grow without bound across
  years of sessions.
- **One file per session.** Rejected: a new file layout and a merge on every
  start for a problem the append already solves.
