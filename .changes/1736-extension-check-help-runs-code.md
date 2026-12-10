### Changed

- `relate extension check --help` and the extension docs no longer call
  the check "safe before installing": the check starts the package's own
  executable (the `spawn` to `tools/list` stages) as the calling user,
  with no sandbox, so they now say to check only a package you would
  run. The check still opens no store, fetches nothing and runs no
  tool; its behaviour is unchanged.
