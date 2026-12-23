### Changed

- Bolt and the Python client accept values nested up to the engine's 500
  levels (they refused 129 to 500). A request nested past 500 now answers a
  recoverable `Neo.ClientError.Request.Invalid` FAILURE, and a message over
  16 MiB answers the same FAILURE before the connection closes, where both
  used to drop the connection with no reply.
