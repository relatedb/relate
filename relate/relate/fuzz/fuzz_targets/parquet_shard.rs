#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    relate_open_fuzz::open_dir_with(
        "tail-full",
        "nodes/0-262144-2d5f5078076ac309b7e9d252a31afe04.parquet",
        data,
    );
});
