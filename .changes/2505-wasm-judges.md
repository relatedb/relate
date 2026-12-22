### Notes

- The wasm host-stack and dead-module tests judge through one module, `judges.mjs`, whose failures end with the remediation block (why, how to fix, escalation), and a bundle-free `judges.test.mjs` proves each judge fails on a seeded fixture (a live export after a trap, an overflow at the cap, a budget that never refuses).
