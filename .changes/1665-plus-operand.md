### Fixed

- `+`'s operand error now types statically wherever written, matching the
  reference's four sentences by left domain: a numeric left wants
  `Float, Integer, String or List<T>`, a duration left
  `String, Duration, Date, Time, LocalTime, LocalDateTime, DateTime or
  List<T>`, an instant left `String, Duration or List<T>`, and any other
  decided left `String or List<T>` — `WHERE true + 1` and
  `RETURN 1 + true` reject at compile time instead of answering
  silently. A String, List or Map (the CIP map merge) on either side
  still rescues, and undecided operands keep their runtime answers
  (REL8-2891).
