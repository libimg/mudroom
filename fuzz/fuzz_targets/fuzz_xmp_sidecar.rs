#![no_main]
#![forbid(unsafe_code)]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    mudroom_fuzz::fuzz_xmp_sidecar_bytes(data);
});
