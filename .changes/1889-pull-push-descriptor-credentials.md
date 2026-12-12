### Fixed

- `pull --from` and `push --to` no longer print a false "group/world-readable"
  warning when the credentials path is a pipe or descriptor (`/dev/stdin`,
  `/dev/fd/N`, process substitution); a regular group/world-readable file
  still warns. These paths pass the password to a subprocess without a file
  or the environment, and are now documented (Unix only; Windows has no
  descriptor path).
