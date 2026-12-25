### Notes

- The cadence red-streak alert now quotes the cause lines of a crashed or panicked test run (`has overflowed its stack`, `STATUS_*` exit codes, an unwrapped `Err`), not only the cargo wrapper lines around them; tested on two real Windows job logs.
