### Fixed

- Arrow vector columns record their coordinate kind in the field's value-type
  marker (`relate.value_type=vector-v1:FLOAT16`, `vector-v1:BFLOAT16`, and the
  other six kinds), and the decoder checks the physical Arrow dtype against it,
  so a FLOAT16 or BFLOAT16 vector no longer round-trips as FLOAT32. The older
  unkinded `vector-v1` marker still decodes, inferring the kind from the dtype;
  readers older than this change reject the new marker.
  The Arrow writer now also refuses a FLOAT16, BFLOAT16 or FLOAT32 coordinate
  its kind cannot hold exactly (an integer such as 100000 under FLOAT16)
  instead of writing a batch the reader rejects.
