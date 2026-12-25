//! # store-io-buf
//!
//! Aligned I/O buffers for store-io.
//!
//! A [`BufPool`] maps one page-aligned arena at creation and carves it into
//! power-of-two size classes. [`BufPool::take`] pops a free slot from the
//! class's lock-free free list: no allocation, no lock, no system call, ever
//! blocking. An [`IoBuf`] owns its slot exclusively, moves into an I/O and
//! back out in the completion, and returns to its class when dropped.
//!
//! [`BufPool::slots`] makes a fixed set of buffers, each claimed with its
//! own busy mark ([`Slots`]): for a caller that claims a mark for the
//! operation anyway, the buffer comes with the claim.
//!
//! A pool configured as sensitive wipes every buffer on return ([`wipe`]),
//! and locks its arena in RAM and out of core dumps where the OS allows it.
//!
//! [`BufPool::with_placement`] places the arena on a NUMA node before
//! anything touches it, and tells a [`Registrar`] of every arena the pool
//! maps, once, and again before it is unmapped ([`Placement`]).

#![deny(warnings)]
#![deny(unsafe_op_in_unsafe_fn)]

pub mod arena;
mod pad;
pub mod pool;
mod queue;
mod registrar;
pub mod slots;
mod stack;
mod sync;
mod wait;
mod wipe;

pub use arena::NodeBinding;
pub use pad::CachePadded;
pub use pool::{BufPool, ClassSpec, Exhausted, IoBuf, Placement, PoolConfig, PoolError};
pub use queue::IndexQueue;
pub use registrar::Registrar;
pub use slots::{Slot, Slots};
pub use stack::IndexStack;
pub use wait::WaitWord;
pub use wipe::wipe;
