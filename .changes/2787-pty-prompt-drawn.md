### Notes

- The interactive-history PTY test driver types a line only once the line editor has redrawn its prompt, which removes a rare lost-input failure of the test under load; the REPL is unchanged.
