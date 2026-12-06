### Notes
- `relate import` builds each node and relationship property map once from the decoded spill record (`PropertyMap::from_entries`) instead of inserting property by property; the checkpoint phase of a 5.4M-node import is about 9% faster with identical output.
