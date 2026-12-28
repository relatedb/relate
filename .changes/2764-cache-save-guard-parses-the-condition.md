### Notes

- The cache-save guard (`scripts/check_cache_save_main_only.py`) now parses the `save-if` / `if` expression instead of accepting any mention of the default branch: an inverted (`!=`), negated, comment-only or `||`-widened condition is refused. The live workflows are unchanged and pass.
