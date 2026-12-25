### Notes

- The relate-bolt lib tests no longer fail on Windows: the depth-cap codec test runs on a stack derived from the connection thread's (it overflowed a fixed 256 KiB there), and the over-cap upgrade-request test no longer leaves a byte unread at close (a TCP reset could replace the 400).
