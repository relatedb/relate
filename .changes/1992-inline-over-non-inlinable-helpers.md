### Changed

- A local function whose body calls another local function that cannot be
  expanded itself (a `reduce` or comprehension body) is still expanded into
  its call site: the helper runs as a subquery only on the calls that reach
  it, so the function is no longer capped at 500,000 calls per statement
  and no longer pays the subquery cost on every call (ADR-0925).
