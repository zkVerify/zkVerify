// Copyright 2026, Horizen Labs, Inc.

// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with this program. If not, see <https://www.gnu.org/licenses/>.

//! A deadline on the execution of the imported blocks.
//!
//! A block authored by another node is executed by the client when it's imported, without any
//! limit: a block that takes forever halts the node. [`DeadlineBlockImport`] sits in front of the
//! import pipeline of the blocks coming from the network and runs the import with a wall-clock
//! deadline on the calls into the runtime (see `sc_executor_wasmtime::deadline`, a zkVerify
//! patch): a call that exceeds it traps.
//!
//! - If the import completes in time, nothing changes.
//! - If the deadline expires, the block is *deferred*: it's left out, together with its
//!   descendants, but not banned. The deadline is not deterministic and other nodes could have
//!   accepted the block, so when its fork is some blocks ahead of our best block it's queued again
//!   for import, with a longer deadline. The block is kept for this, because asking it again to
//!   the peers gets the node banned.
//!
//! Only the time spent in the runtime (wasm) is interrupted: the native host functions run to
//! completion. The blocks authored by this node don't pass through here.

mod import;
mod ledger;

pub use import::{DeadlineBlockImport, RetryQueue};

use std::time::Duration;

/// Log target.
const LOG_TARGET: &str = "import-deadline";

/// The block import deadline configuration.
#[derive(Debug, Clone)]
pub struct ImportDeadlineConfig {
    /// The maximum wall-clock time to execute a block.
    pub timeout: Duration,
    /// The maximum wall-clock time to execute a block that was deferred, or that comes from the
    /// initial sync.
    pub retry_timeout: Duration,
    /// How many blocks the fork of a deferred block should be ahead of our best block to execute
    /// it again.
    pub defer_lead: u32,
}

impl ImportDeadlineConfig {
    /// The default timeout: twice the maximum block weight (2 s of reference hardware) and below
    /// the slot duration (6 s).
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(4000);
    /// The default timeout of the retries.
    pub const DEFAULT_RETRY_TIMEOUT: Duration = Duration::from_millis(60000);
    /// The default lead. The sync considers the node as major syncing when the peers are more
    /// than 5 blocks ahead: keep it below.
    pub const DEFAULT_DEFER_LEAD: u32 = 4;
}
