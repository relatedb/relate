### Notes

- CI: the Linux test shards (light, engine, storage, examples) restore their own full-codegen dependency cache, one key per shard and saved only from `main`; `main-compiles` and `merge-compiles` move to a `check-v1` key so `cargo check` output no longer fills the shared `dev` entry. No product change.
