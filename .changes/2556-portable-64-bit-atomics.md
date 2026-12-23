### Notes

- 64-bit atomics now come from one `relate_core::atomic64` seam: std's types on native and wasm32 (unchanged), `portable-atomic` on targets without them, the first step of ESP-IDF (ESP32-S3) support (ADR-1026).
