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

//! Sandboxed pre-check of the verifier extrinsics in the transaction pool.
//!
//! Block authors only include transactions from their own pool, and every transaction enters
//! the pool through `ChainApi::validate_transaction`. [`PrecheckChainApi`] wraps the stock
//! [`sc_transaction_pool::FullChainApi`]: after the usual validation it extracts the verification
//! work contained in the extrinsic (`VerifierPrecheckApi::extract`) and runs it in a separate
//! worker process ([`run_worker`]) under a wall-clock limit. Extrinsics that exceed the limit, or
//! crash the worker, are rejected, so a slow proof never reaches the author's block.
//!
//! This only protects honest authors: block import executes whatever a block contains.

mod chain_api;
mod protocol;
mod supervisor;
mod worker;

pub use chain_api::PrecheckChainApi;
pub use supervisor::{Job, Outcome, Precheck};
pub use worker::run_worker;

use crate::{Block, FullClient};
use prometheus_endpoint::Registry;
use sc_client_api::UsageProvider;
use sc_service::SpawnEssentialTaskHandle;
use sc_transaction_pool::{
    ForkAwareTxPool, FullChainApi, Options, PoolLimit, TransactionPoolHandle,
    TransactionPoolWrapper,
};
use std::{path::PathBuf, sync::Arc, time::Duration};

/// The hidden `zkv-relay` subcommand that runs [`run_worker`].
pub const WORKER_SUBCOMMAND: &str = "precheck-worker";

/// Log target.
const LOG_TARGET: &str = "proof-precheck";

/// The pre-check configuration.
#[derive(Debug, Clone)]
pub struct PrecheckConfig {
    /// The maximum wall-clock time to verify all the proofs contained in an extrinsic.
    pub timeout: Duration,
    /// The number of worker processes, i.e. how many extrinsics are pre-checked in parallel.
    pub workers: usize,
    /// How many extrinsics may wait for a worker: more are rejected as busy.
    pub queue_capacity: usize,
    /// How long an extrinsic may wait for a worker before it's rejected as busy, not counting
    /// the time that the worker spent loading a runtime.
    pub max_queue_wait: Duration,
    /// The program to run as worker and its arguments.
    pub worker_command: (PathBuf, Vec<String>),
    /// Where the workers cache the compiled runtimes.
    pub cache_path: Option<PathBuf>,
    /// The default heap pages used when the runtime doesn't define them.
    pub default_heap_pages: Option<u64>,
}

impl PrecheckConfig {
    /// The default timeout: above the maximum weight of a normal extrinsic (1.5 s of reference
    /// hardware) and below the block proposal time (4 s).
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(2000);
    /// The default number of workers.
    pub const DEFAULT_WORKERS: usize = 2;
    /// The default queue capacity.
    pub const DEFAULT_QUEUE_CAPACITY: usize = 64;

    /// Run the workers as `<current executable> precheck-worker`. An extrinsic may wait for a
    /// worker as long as it may run.
    pub fn with_current_exe(
        timeout: Duration,
        workers: usize,
        cache_path: Option<PathBuf>,
        default_heap_pages: Option<u64>,
    ) -> std::io::Result<Self> {
        Ok(Self {
            timeout,
            workers,
            queue_capacity: Self::DEFAULT_QUEUE_CAPACITY,
            max_queue_wait: timeout,
            worker_command: (
                std::env::current_exe()?,
                vec![WORKER_SUBCOMMAND.to_string()],
            ),
            cache_path,
            default_heap_pages,
        })
    }
}

/// What the service needs to enable the pre-check.
#[derive(Debug)]
pub struct ProofPrecheckParams {
    /// The pre-check configuration.
    pub config: PrecheckConfig,
    /// The transaction pool options: the stock `TransactionPoolOptions` doesn't expose them.
    pub pool_options: Options,
}

/// The transaction pool options, computed like `sc_transaction_pool::TransactionPoolOptions`
/// does from the same CLI parameters.
pub fn pool_options(
    pool_limit: usize,
    pool_bytes: usize,
    tx_ban_seconds: Option<u64>,
    is_dev: bool,
) -> Options {
    const FUTURE_FACTOR: usize = 10;
    Options {
        ready: PoolLimit {
            count: pool_limit,
            total_bytes: pool_bytes,
        },
        future: PoolLimit {
            count: pool_limit / FUTURE_FACTOR,
            total_bytes: pool_bytes / FUTURE_FACTOR,
        },
        ban_time: match tx_ban_seconds {
            Some(s) => Duration::from_secs(s),
            None if is_dev => Duration::ZERO,
            None => Duration::from_secs(30 * 60),
        },
        ..Default::default()
    }
}

/// Build a fork-aware transaction pool that pre-checks the verifier extrinsics. It's what
/// `sc_transaction_pool::Builder` does, with [`PrecheckChainApi`] wrapping the stock
/// [`FullChainApi`].
pub fn new_transaction_pool(
    params: ProofPrecheckParams,
    spawner: SpawnEssentialTaskHandle,
    client: Arc<FullClient>,
    is_authority: bool,
    prometheus: Option<&Registry>,
) -> TransactionPoolHandle<Block, FullClient> {
    log::info!(
        target: LOG_TARGET,
        "Pre-checking the verifier extrinsics: {} workers, {:?} timeout, {} queued at most for {:?}",
        params.config.workers,
        params.config.timeout,
        params.config.queue_capacity,
        params.config.max_queue_wait,
    );
    let api = Arc::new(PrecheckChainApi::new(
        FullChainApi::new(client.clone(), prometheus, &spawner),
        client.clone(),
        Precheck::new(params.config),
        params.pool_options.ready.count,
    ));
    let info = client.usage_info();
    TransactionPoolWrapper(Box::new(ForkAwareTxPool::new_with_background_worker(
        params.pool_options,
        is_authority.into(),
        api,
        prometheus,
        spawner,
        info.chain.best_hash,
        info.chain.finalized_hash,
    )))
}
