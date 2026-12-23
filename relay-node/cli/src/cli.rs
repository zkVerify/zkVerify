// Copyright 2024-2026, Horizen Labs, Inc.
// Copyright (C) Parity Technologies (UK) Ltd.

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

//! zkVerify CLI library.

/// Node version **Should be the same of the one in `relay-node/Cargo.toml`**.
pub const NODE_VERSION: &str = "2.1.0";

use clap::Parser;
use std::path::PathBuf;

#[allow(missing_docs)]
#[derive(Debug, Parser)]
#[allow(clippy::large_enum_variant)]
pub enum Subcommand {
    /// Build a chain specification.
    BuildSpec(sc_cli::BuildSpecCmd),

    /// Validate blocks.
    CheckBlock(sc_cli::CheckBlockCmd),

    /// Export blocks.
    ExportBlocks(sc_cli::ExportBlocksCmd),

    /// Export the state of a given block into a chain spec.
    ExportState(sc_cli::ExportStateCmd),

    /// Import blocks.
    ImportBlocks(sc_cli::ImportBlocksCmd),

    /// Remove the whole chain.
    PurgeChain(sc_cli::PurgeChainCmd),

    /// Revert the chain to a previous state.
    Revert(sc_cli::RevertCmd),

    /// Sub-commands concerned with benchmarking.
    /// The pallet benchmarking moved to the `pallet` sub-command.
    #[command(subcommand)]
    Benchmark(frame_benchmarking_cli::BenchmarkCmd),

    /// Key management CLI utilities
    #[command(subcommand)]
    Key(sc_cli::KeySubcommand),

    /// Db meta columns information.
    ChainInfo(sc_cli::ChainInfoCmd),

    /// Internal: serve the proof pre-check requests of the node. Spawned by the node itself.
    #[command(name = service::precheck::WORKER_SUBCOMMAND, hide = true)]
    PrecheckWorker,
}

/// When to run a precheck, before pool admission or on block import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum PrecheckMode {
    /// Only on validators: the nodes that author blocks and that the chain relies on to progress.
    Auto,
    /// Always.
    On,
    /// Never.
    Off,
}

impl PrecheckMode {
    /// The precheck runs on a node with the given role.
    pub fn enabled(self, is_authority: bool) -> bool {
        match self {
            Self::Auto => is_authority,
            Self::On => true,
            Self::Off => false,
        }
    }
}

#[allow(missing_docs)]
#[derive(Debug, Parser)]
#[group(skip)]
pub struct RunCmd {
    #[clap(flatten)]
    pub base: sc_cli::RunCmd,

    /// Allows a validator to run insecurely outside of Secure Validator Mode. Security features
    /// are still enabled on a best-effort basis, but missing features are no longer required. For
    /// more information see <https://github.com/w3f/polkadot-wiki/issues/4881>.
    #[arg(long = "insecure-validator-i-know-what-i-do", requires = "validator")]
    pub insecure_validator: bool,

    /// Enable the block authoring backoff that is triggered when finality is lagging.
    #[arg(long)]
    pub force_authoring_backoff: bool,

    /// Add the destination address to the `pyroscope` agent.
    ///
    /// Must be valid socket address, of format `IP:Port` (commonly `127.0.0.1:4040`).
    #[arg(long)]
    pub pyroscope_server: Option<String>,

    /// Disable automatic hardware benchmarks.
    ///
    /// By default these benchmarks are automatically ran at startup and measure
    /// the CPU speed, the memory bandwidth and the disk speed.
    ///
    /// The results are then printed out in the logs, and also sent as part of
    /// telemetry, if telemetry is enabled.
    #[arg(long)]
    pub no_hardware_benchmarks: bool,

    /// Overseer message capacity override.
    ///
    /// **Dangerous!** Do not touch unless explicitly advised to.
    #[arg(long)]
    pub overseer_channel_capacity_override: Option<usize>,

    /// Path to the directory where auxiliary worker binaries reside.
    ///
    /// If not specified, the main binary's directory is searched first, then
    /// `/usr/lib/polkadot` is searched.
    ///
    /// TESTING ONLY: if the path points to an executable rather then directory,
    /// that executable is used both as preparation and execution worker.
    #[arg(long, value_name = "PATH")]
    pub workers_path: Option<PathBuf>,

    /// TESTING ONLY: disable the version check between nodes and workers.
    #[arg(long, hide = true)]
    pub disable_worker_version_check: bool,

    /// Verify the proofs contained in the extrinsics in a sandboxed worker process, under a time
    /// limit, before admitting them in the transaction pool: extrinsics that exceed the limit are
    /// rejected, so that they never reach a block authored by this node.
    #[arg(long, value_enum, default_value_t = PrecheckMode::Auto)]
    pub proof_precheck: PrecheckMode,

    /// The maximum time, in milliseconds, to verify all the proofs contained in an extrinsic
    /// during the pre-check.
    #[arg(
        long,
        default_value_t = service::precheck::PrecheckConfig::DEFAULT_TIMEOUT.as_millis() as u64
    )]
    pub proof_precheck_timeout_ms: u64,

    /// The number of proof pre-check worker processes.
    #[arg(long, default_value_t = service::precheck::PrecheckConfig::DEFAULT_WORKERS)]
    pub proof_precheck_workers: usize,

    /// Interrupt the execution of a block coming from the network when it exceeds a time limit:
    /// the block is left out until its fork is ahead of the best block of this node. Only the
    /// time spent in the runtime (wasm) code is interrupted.
    #[arg(long, value_enum, default_value_t = PrecheckMode::Auto)]
    pub block_import_deadline: PrecheckMode,

    /// The maximum time, in milliseconds, to execute an imported block.
    #[arg(
        long,
        default_value_t =
            service::import_deadline::ImportDeadlineConfig::DEFAULT_TIMEOUT.as_millis() as u64
    )]
    pub block_import_timeout_ms: u64,

    /// The maximum time, in milliseconds, to execute an imported block that already exceeded
    /// the limit, or that comes from the initial sync.
    #[arg(
        long,
        default_value_t =
            service::import_deadline::ImportDeadlineConfig::DEFAULT_RETRY_TIMEOUT.as_millis() as u64
    )]
    pub block_import_retry_timeout_ms: u64,

    /// How many blocks the fork of a block left out for exceeding the time limit should be ahead
    /// of the best block of this node to execute it again.
    #[arg(
        long,
        default_value_t = service::import_deadline::ImportDeadlineConfig::DEFAULT_DEFER_LEAD,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    pub block_import_defer_lead: u32,
}

#[allow(missing_docs)]
#[derive(Debug, Parser)]
pub struct Cli {
    #[command(subcommand)]
    pub subcommand: Option<Subcommand>,

    #[clap(flatten)]
    pub run: RunCmd,

    #[clap(flatten)]
    pub storage_monitor: sc_storage_monitor::StorageMonitorParams,
}
