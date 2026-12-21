#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    relate_open_fuzz::open_dir_with("tail-full", "wal/00000002.log", data);
});
