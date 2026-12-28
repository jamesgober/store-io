//! A disk served over iSCSI that logs what it is asked, in the order it did
//! it.
//!
//! Windows has an iSCSI initiator of its own, so it can format and mount
//! such a disk with its real NTFS. The log has the format of Linux's
//! `dm-log-writes`, which the crash replay (`tests/crash.rs`) reads.
//!
//! The disk has a write cache and says so: a write is durable once a flush
//! ended that was sent after the write was answered, or was
//! answered itself, if it asked to be durable (FUA). Commands are performed one at a time. So the log's
//! order is one the initiator allowed. Unlike `dm-log-writes`, the log also
//! says when the cache took a write ([`disk::HELD`]): what it held at any
//! point is what a power cut there might have lost, or kept.
//!
//! Only what Windows asks of a disk is answered (RFC 7143, SPC-4, SBC-3):
//! one connection a session, no digests, no authentication.

#![deny(warnings)]
#![deny(missing_docs)]
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used)]

pub mod disk;
pub mod iscsi;
pub mod scsi;
