### Fixed

- A statement cancelled or deadline-expired while the planner's far-node probe
  evaluated a pattern property map now aborts there, and a property map that
  blows the expression budget fails with its capacity error, instead of the
  probe silently dropping its property seeks and planning without them.
