#![no_main]

use libfuzzer_sys::fuzz_target;

// The lane's proof that it can see both failures. NEVER ships: the feature is
// off in every build but this lane's seeded leg.
//   "PAN..." panics; "OOM..." holds one allocation just above the bound floor.
fuzz_target!(|data: &[u8]| {
    relate_open_fuzz::bounded(data.len(), || match data {
        [b'P', b'A', b'N', ..] => panic!("seeded defect reached"),
        [b'O', b'O', b'M', ..] => {
            let mut hog = vec![0u8; relate_open_fuzz::just_over_bound(data.len())];
            hog[0] = data[0];
            std::hint::black_box(&hog);
        }
        _ => {}
    });
});
