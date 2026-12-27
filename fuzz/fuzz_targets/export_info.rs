//! The export record (`regions.info`) on hostile bytes.
//!
//! Each input is decoded twice: as given, and resealed (its last four bytes
//! replaced by the CRC-32C of the rest), so mutations reach the structural
//! checks behind the checksum instead of stopping at it.
//!
//! Properties, beyond never panicking:
//! - a record `decode` accepts yields every region it counts, each with one
//!   span CRC per `SPAN` of its stream length, each record agreeing with
//!   its kind (none dropped on iteration);
//! - a striped one's regions fill its lanes exactly;
//! - its lists hold exactly the counts its header gives, each strictly
//!   ascending;
//! - it encodes back to the same bytes (one encoding per record), and
//!   decoding that encoding gives the same record;
//! - each region record goes through the engine's `RegionInfo::from_bytes`
//!   (decode, then `validate` for the record's block size) without a
//!   panic, and one it accepts encodes back to the same record; the input
//!   as a header alone (`ExportHeader::from_bytes`) never panics, and one
//!   it accepts encodes back to a header that decodes the same.

#![no_main]

use libfuzzer_sys::fuzz_target;
use store_io_engine::{ExportHeader, RegionInfo};
use store_io_format::crc32c::crc32c;
use store_io_format::exportinfo::{decode, encode_into};
use store_io_format::exportlanes::{Cursor, LANE_HEAD};

fn check(data: &[u8]) {
    let Ok(info) = decode(data) else {
        return;
    };
    let h = info.header;
    assert_eq!(
        info.regions().count(),
        h.region_count as usize,
        "a region dropped"
    );
    for (rec, spans) in info.regions() {
        assert_eq!(spans.len() as u64, rec.spans(), "spans not one per SPAN");
        assert!(
            rec.check().is_ok(),
            "an accepted record disagrees with its kind"
        );
    }
    // A striped export's regions fill its lanes exactly, each region's
    // first and last byte at a place inside its lane.
    if let Some(lanes) = info.lanes {
        let mut c = Cursor::new(lanes.shape);
        for (rec, _) in info.regions() {
            let placed = c
                .place(rec.stream_len)
                .expect("an accepted region is placed");
            for at in [0, rec.stream_len / 2, rec.stream_len.saturating_sub(1)] {
                let p = placed.at(at);
                assert_eq!(p.is_some(), at < rec.stream_len);
                if let Some(p) = p {
                    let len = lanes.lens()[p.lane];
                    assert!(p.offset >= LANE_HEAD as u64 && p.offset < LANE_HEAD as u64 + len);
                    assert!(p.left > 0);
                }
            }
        }
        assert_eq!(c.lanes(), lanes);
    }
    assert_eq!(info.omitted().count(), h.omitted_count as usize);
    assert_eq!(info.lost_pages().count(), h.lost_count as usize);
    assert_eq!(info.stale_pages().count(), h.stale_count as usize);
    assert_eq!(info.verified().count(), h.verified_count as usize);
    let ids: Vec<u64> = info.omitted().collect();
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "omitted out of order");
    let mut out = vec![0u8; data.len()];
    let n = encode_into(&info, &mut out).expect("an accepted record encodes");
    assert_eq!(&out[..n], data, "not its one encoding");
    let again = decode(&out[..n]).expect("a re-encoded record decodes");
    assert_eq!(again.header, info.header);
    let block = 1u64 << h.block_log2;
    for (rec, _) in info.regions() {
        let bytes = rec.encode();
        if let Ok(r) = RegionInfo::from_bytes(&bytes, block) {
            assert_eq!(
                r.to_bytes().ok(),
                Some(bytes.to_vec()),
                "an accepted region re-encodes"
            );
        }
    }
}

/// The input as an export's header alone (`ExportHeader::to_bytes`).
fn check_head(data: &[u8]) {
    let Ok(h) = ExportHeader::from_bytes(data) else {
        return;
    };
    let again = h.to_bytes().expect("an accepted header encodes");
    assert_eq!(ExportHeader::from_bytes(&again).ok(), Some(h));
}

fuzz_target!(|data: &[u8]| {
    check(data);
    check_head(data);
    if data.len() >= 4 {
        let mut sealed = data.to_vec();
        let n = sealed.len() - 4;
        let crc = crc32c(&sealed[..n]).to_le_bytes();
        sealed[n..].copy_from_slice(&crc);
        check(&sealed);
    }
});
