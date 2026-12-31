#![no_main]
#![forbid(unsafe_code)]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    mudroom_fuzz::fuzz_crdt_and_http_bytes(data);
});
