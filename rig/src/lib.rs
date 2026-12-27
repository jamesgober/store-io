//! The power-cut rig: does store-io keep, on a real drive whose power is
//! cut, everything it acknowledged?
//!
//! - [`block`]: blocks that say which write they are of, sector by sector.
//! - [`log`]: what the writer says of each change: attempted, then
//!   acknowledged. The log lives on another machine.
//! - [`model`]: the judge. It follows the log, and says what a store found
//!   after a cut may hold. It does no I/O and knows nothing of store-io.
//! - [`agent`]: draws changes from a seed, makes them on a store, and logs
//!   them; and reads back all a store holds.
//!
//! The judge and the writer are tested together against simulated cuts
//! (`tests/simulated.rs`): an honest drive must pass, and a drive or a
//! writer that lies must be caught.

pub mod agent;
pub mod block;
pub mod log;
pub mod model;
