### Notes

- The WAL reference model now kills the process inside a checkpoint's
  publication and recycle, and holds the recovered pin to the old or the new
  value, with every acknowledged commit surviving either way. A proof test
  shows a model that decides the pin wrongly is caught.
