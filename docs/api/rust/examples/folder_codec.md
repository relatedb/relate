# Example: a folder of foreign files as a live store

Run the [compiled Rust example](../../../../relate/relate/examples/folder_codec.rs)
from the repository root:

```bash
cargo run -p relate --example folder_codec
```

It implements `relate::folder_codec::FolderCodec` for a toy format — one
`<key> <name>` line per node in `*.names` files, a line it cannot read a
`CodecError::malformed` refusal — and opens a temporary folder holding
`people.names` and `more.names` with `OpenOptions { folder_codec: Some(Arc::new(Names)), ..Default::default() }`.
The three lines load as three `:Person` nodes; a `SET`, a `DELETE` and a
`CREATE` then a checkpoint rewrite the files through the codec's `encode`:
each node stays in the file that holds it, the new node joins
`people.names` under the key the codec reports in `FolderPatch.keys`, and the file
the `DELETE` emptied is in `FolderPatch.deletes`. The reopen reads the
three names back. A `CREATE` whose name is not a string fails at commit with
`Error::CodecRefused` — the codec's encode refused the state the commit would
leave, so nothing reached the WAL (ADR-0837). The `.relate/` sidecar records `codec_name: "names"`, so a
later open without the codec refuses instead of guessing (ADR-0834).
