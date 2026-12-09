### Notes
- `relate import` allocates less per row when decoding spilled properties and serializing a checkpoint row's residual column (ranked-key sort, pre-sized property maps, a borrowed residual view); the stored checkpoint is unchanged.
