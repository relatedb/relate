### Fixed

- Opening a folder that holds files but no store of any release (a folder of markdown notes, a folder with only a `.txt`) now fails with `<path> holds files but is not a relate store; …`, naming `--snapshot-format markdown` and a new directory as the ways forward, instead of the misleading `ambiguous legacy storage role … explicit offline migration required`. A directory holding store data from an older release keeps the migration wording.
