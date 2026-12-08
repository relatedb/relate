### Fixed

- `datetime.truncate` on a named-zone datetime now takes the offset the
  zone has at the truncated time, so truncating across a DST change no
  longer keeps the input's offset (`2024-03-10T00:00-05:00`, not `-04:00`).
