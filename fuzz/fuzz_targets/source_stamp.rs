//! The source stamp (`store.sio.source`) on hostile bytes.
//!
//! Properties, beyond never panicking: whatever the decoder accepts encodes
//! back to exactly the bytes it read (no field or reserved byte is accepted
//! and then dropped).

#![no_main]

use libfuzzer_sys::fuzz_target;
use store_io_format::stamp::decode;

fuzz_target!(|data: &[u8]| {
    if let Ok(s) = decode(data) {
        let out = s.encode().expect("an accepted stamp encodes");
        assert_eq!(&out[..], data, "stamp not canonical");
    }
});
