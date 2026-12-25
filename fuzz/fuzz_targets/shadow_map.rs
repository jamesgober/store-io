//! A shadow map page on hostile bytes (`docs/FORMAT.md` section 22).
//!
//! Input: `pages`, `physical` and the page's index as three `u32`s, then a
//! mode byte, then the page (4 KiB, the input zero-padded or cut to it).
//! Mode bit 0 names the page with the CRC of its own bytes and the version
//! its header claims (so decoding gets past the CRC); otherwise the next 12
//! bytes after the mode give the naming entry's version and CRC.
//! Properties, beyond never panicking: whatever the decoder accepts encodes
//! back to exactly the page it read, with the CRC the naming entry gave;
//! every entry names a page inside N at a version no newer than the page.

#![no_main]

use libfuzzer_sys::fuzz_target;

#[path = "shadow_page.rs"]
mod shadow_page;

fuzz_target!(|data: &[u8]| {
    shadow_page::check(data, store_io_format::shadow::Level::Map);
});
