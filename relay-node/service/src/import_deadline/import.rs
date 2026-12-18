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

//! The [`BlockImport`] that imports the blocks with a deadline on their execution.

use super::{
    ledger::{Check, Ledger},
    ImportDeadlineConfig, LOG_TARGET,
};
use crate::{Block, FullClient};
use parking_lot::Mutex;
use prometheus_endpoint::{register, CounterVec, Opts, PrometheusError, Registry, U64};
use sc_consensus::{
    import_queue::ImportQueueService, BlockCheckParams, BlockImport, BlockImportParams,
    ImportResult, IncomingBlock, StateAction,
};
use sc_executor_wasmtime::deadline::Scope;
use sp_blockchain::HeaderBackend;
use sp_consensus::{BlockOrigin, BlockStatus, Error as ConsensusError};
use sp_core::H256;
use sp_runtime::traits::Header as HeaderT;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

/// What the wrapper needs to know about the chain.
pub trait Chain: Send + Sync {
    /// The numbers of the best and of the finalized block.
    fn best_and_finalized(&self) -> (u32, u32);
    /// The block is imported and its state is available.
    fn has_state(&self, hash: H256) -> bool;
    /// The header of the block is known.
    fn has_header(&self, hash: H256) -> bool;
    /// Compile the runtime of the state of `at`, if it's not cached yet.
    fn load_runtime(&self, at: H256);
}

impl Chain for Arc<FullClient> {
    fn best_and_finalized(&self) -> (u32, u32) {
        let info = self.info();
        (info.best_number, info.finalized_number)
    }

    fn has_state(&self, hash: H256) -> bool {
        matches!(self.block_status(hash), Ok(BlockStatus::InChainWithState))
    }

    fn has_header(&self, hash: H256) -> bool {
        // On error let the client decide.
        !matches!(self.status(hash), Ok(sp_blockchain::BlockStatus::Unknown))
    }

    fn load_runtime(&self, at: H256) {
        // On error the import reports it.
        if let Err(e) = self.runtime_version_at(at) {
            log::debug!(target: LOG_TARGET, "cannot load the runtime at {at:?}: {e}");
        }
    }
}

/// A deferred block, as the import queue takes it.
type DeferredBlock = (BlockOrigin, IncomingBlock<Block>);

/// Where the deferred blocks are imported again: the import queue that the wrapper belongs to.
/// It's set once the queue is built.
#[derive(Clone, Default)]
pub struct RetryQueue(Arc<Mutex<Option<Box<dyn ImportQueueService<Block>>>>>);

impl RetryQueue {
    /// Set the import queue.
    pub fn set(&self, queue: Box<dyn ImportQueueService<Block>>) {
        *self.0.lock() = Some(queue);
    }

    fn import(&self, (origin, block): DeferredBlock) {
        match self.0.lock().as_mut() {
            Some(queue) => queue.import_blocks(origin, vec![block]),
            None => log::error!(target: LOG_TARGET, "no import queue to retry a block"),
        }
    }
}

/// Imports the blocks with a deadline on their execution: see [`crate::import_deadline`].
pub struct DeadlineBlockImport<I, C = Arc<FullClient>> {
    inner: I,
    chain: C,
    timeout: Duration,
    retry_timeout: Duration,
    ledger: Mutex<Ledger<H256, DeferredBlock>>,
    retries: RetryQueue,
    outcomes: Option<CounterVec<U64>>,
}

impl<I, C: Chain> DeadlineBlockImport<I, C> {
    /// Wrap `inner`. The deferred blocks are imported again through `retries`.
    pub fn new(
        inner: I,
        chain: C,
        config: ImportDeadlineConfig,
        retries: RetryQueue,
        registry: Option<&Registry>,
    ) -> Self {
        log::info!(
            target: LOG_TARGET,
            "Importing the blocks with a deadline on their execution: {:?}, {:?} on retry",
            config.timeout,
            config.retry_timeout,
        );
        let outcomes = registry.and_then(|r| match register_outcomes(r) {
            Ok(outcomes) => Some(outcomes),
            Err(e) => {
                log::warn!(target: LOG_TARGET, "cannot register metrics: {e}");
                None
            }
        });
        Self {
            inner,
            chain,
            timeout: config.timeout,
            retry_timeout: config.retry_timeout,
            ledger: Mutex::new(Ledger::new(config.defer_lead)),
            retries,
            outcomes,
        }
    }

    /// The client is going to execute the block.
    fn is_executed(&self, block: &BlockImportParams<Block>) -> bool {
        matches!(
            block.state_action,
            StateAction::Execute | StateAction::ExecuteIfPossible
        ) && block.body.is_some()
            && self.chain.has_state(*block.header.parent_hash())
    }
}

fn register_outcomes(registry: &Registry) -> Result<CounterVec<U64>, PrometheusError> {
    register(
        CounterVec::new(
            Opts::new(
                "zkv_import_deadline_outcomes_total",
                "Blocks imported with a deadline on their execution, by outcome",
            ),
            &["outcome"],
        )?,
        registry,
    )
}

#[async_trait::async_trait]
impl<I, C> BlockImport<Block> for DeadlineBlockImport<I, C>
where
    I: BlockImport<Block, Error = ConsensusError> + Send + Sync,
    C: Chain,
{
    type Error = ConsensusError;

    async fn check_block(
        &self,
        block: BlockCheckParams<Block>,
    ) -> Result<ImportResult, Self::Error> {
        // The usual case: don't query the client for nothing.
        if self.ledger.lock().is_empty() {
            return self.inner.check_block(block).await;
        }
        let (best, finalized) = self.chain.best_and_finalized();
        let parent_known = self.chain.has_header(block.parent_hash);
        let check = {
            let mut ledger = self.ledger.lock();
            ledger.prune(finalized);
            ledger.check(block.hash, block.number, parent_known, best)
        };
        match check {
            Check::Proceed => self.inner.check_block(block).await,
            Check::Hold(retries) => {
                for deferred in retries {
                    log::info!(
                        target: LOG_TARGET,
                        "A fork reached #{} above the deferred block {:?}: executing it again",
                        block.number,
                        deferred.1.hash,
                    );
                    // It's queued after the blocks that the import queue is working on.
                    self.retries.import(deferred);
                }
                // Not an error for the sync: the peers that sent the block are not punished
                // and the sync doesn't start again.
                Ok(ImportResult::MissingState)
            }
        }
    }

    async fn import_block(
        &self,
        block: BlockImportParams<Block>,
    ) -> Result<ImportResult, Self::Error> {
        if !self.is_executed(&block) {
            return self.inner.import_block(block).await;
        }
        let hash = block.post_hash();
        let number = *block.header.number();
        let retry = self.ledger.lock().is_retry(&hash);
        // The initial sync imports blocks that the network already built on.
        let patient = retry
            || matches!(
                block.origin,
                BlockOrigin::NetworkInitialSync | BlockOrigin::File
            );
        let timeout = if patient {
            self.retry_timeout
        } else {
            self.timeout
        };
        // Kept in case the block is deferred: the inner import takes the block.
        let deferred = (block.origin, incoming(hash, &block));
        // The block runs with the code of its parent: compile it now, so that the deadline
        // doesn't count it (the first block after a runtime upgrade or a restart).
        self.chain.load_runtime(*block.header.parent_hash());
        let started = Instant::now();
        let deadline = started + timeout;
        let mut expired = false;
        let mut import = self.inner.import_block(block);
        // The deadline is set only while the import is polled, on the thread that polls it.
        let res = futures::future::poll_fn(|cx| {
            let scope = Scope::enter(deadline);
            let polled = import.as_mut().poll(cx);
            expired |= scope.expired();
            polled
        })
        .await;
        let run_us = started.elapsed().as_micros();
        let (outcome, res) = match res {
            Err(e) if expired => {
                log::warn!(
                    target: LOG_TARGET,
                    "Deferring block #{number} ({hash:?}): its execution exceeded {timeout:?}{}: \
                     {e}",
                    if retry { " again" } else { "" },
                );
                self.ledger.lock().defer(hash, number, deferred);
                // The client didn't import it, and BABE restored its epochs.
                ("expired", Ok(ImportResult::MissingState))
            }
            Err(e) => {
                self.ledger.lock().executed(&hash);
                ("failed", Err(e))
            }
            Ok(imported) => {
                if retry {
                    log::info!(
                        target: LOG_TARGET,
                        "The deferred block #{number} ({hash:?}) is executed: importing it"
                    );
                }
                self.ledger.lock().executed(&hash);
                ("imported", Ok(imported))
            }
        };
        log::debug!(
            target: LOG_TARGET,
            "import-deadline-stat number={number} hash={hash:?} run_us={run_us} outcome={outcome}",
        );
        if let Some(outcomes) = &self.outcomes {
            outcomes.with_label_values(&[outcome]).inc();
        }
        res
    }
}

/// The block as it was given to the import queue, before the verification moved the seal out of
/// the header.
fn incoming(hash: H256, block: &BlockImportParams<Block>) -> IncomingBlock<Block> {
    IncomingBlock {
        hash,
        header: Some(block.post_header()),
        body: block.body.clone(),
        indexed_body: block.indexed_body.clone(),
        justifications: block.justifications.clone(),
        // Nobody to blame for the retry.
        origin: None,
        allow_missing_state: matches!(block.state_action, StateAction::ExecuteIfPossible),
        skip_execution: false,
        import_existing: block.import_existing,
        state: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sc_executor_common::{
        runtime_blob::RuntimeBlob,
        wasm_runtime::{WasmModule, DEFAULT_HEAP_ALLOC_STRATEGY},
    };
    use sc_executor_wasmtime::{Config, InstantiationStrategy, Semantics};
    use sp_runtime::{generic::Digest, traits::Block as BlockT, OpaqueExtrinsic};
    use std::{
        collections::HashSet,
        sync::atomic::{AtomicU32, AtomicUsize, Ordering},
    };

    type Header = <Block as BlockT>::Header;

    /// A runtime whose `run` loops a million times.
    const WAT: &str = r#"
        (module
            (memory (export "memory") 17)
            (global (export "__heap_base") i32 (i32.const 1048576))
            (func (export "run") (param i32 i32) (result i64)
                (local $i i32)
                (loop $l
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br_if $l (i32.lt_u (local.get $i) (i32.const 1000000))))
                (i64.const 0)))
    "#;

    fn runtime() -> Arc<dyn WasmModule> {
        sc_executor_wasmtime::deadline::enable();
        let blob = RuntimeBlob::uncompress_if_needed(&wat::parse_str(WAT).unwrap()).unwrap();
        let runtime = sc_executor_wasmtime::create_runtime::<()>(
            blob,
            Config {
                allow_missing_func_imports: true,
                cache_path: None,
                semantics: Semantics {
                    instantiation_strategy: InstantiationStrategy::RecreateInstance,
                    deterministic_stack_limit: None,
                    canonicalize_nans: false,
                    parallel_compilation: true,
                    heap_alloc_strategy: DEFAULT_HEAP_ALLOC_STRATEGY,
                    wasm_multi_value: false,
                    wasm_bulk_memory: false,
                    wasm_reference_types: false,
                    wasm_simd: false,
                },
            },
        )
        .unwrap();
        Arc::new(runtime)
    }

    #[derive(Clone, Default)]
    struct TestChain {
        best: Arc<AtomicU32>,
        stateless: bool,
        /// The blocks that the client doesn't have.
        unknown: Arc<Mutex<Vec<H256>>>,
        /// The time to compile a runtime.
        load: Duration,
        /// The blocks whose runtime was loaded.
        loaded: Arc<Mutex<Vec<H256>>>,
    }

    impl Chain for TestChain {
        fn best_and_finalized(&self) -> (u32, u32) {
            (self.best.load(Ordering::Relaxed), 0)
        }

        fn has_state(&self, _: H256) -> bool {
            !self.stateless
        }

        fn has_header(&self, hash: H256) -> bool {
            !self.unknown.lock().contains(&hash)
        }

        fn load_runtime(&self, at: H256) {
            std::thread::sleep(self.load);
            self.loaded.lock().push(at);
        }
    }

    /// The client: it calls into the runtime to import a block, after spending some time in
    /// native code for the slow ones.
    #[derive(Clone)]
    struct Inner {
        runtime: Arc<dyn WasmModule>,
        /// The blocks that spend `SLOW` in native code before calling into the runtime.
        slow: Arc<Mutex<HashSet<H256>>>,
        /// The blocks that are invalid.
        invalid: Arc<Mutex<HashSet<H256>>>,
        checked: Arc<AtomicUsize>,
        imported: Arc<AtomicUsize>,
    }

    impl Inner {
        fn new() -> Self {
            Self {
                runtime: runtime(),
                slow: Default::default(),
                invalid: Default::default(),
                checked: Default::default(),
                imported: Default::default(),
            }
        }

        /// Call into the runtime.
        fn run(&self) -> Result<Vec<u8>, sc_executor_common::error::Error> {
            self.runtime
                .new_instance()
                .and_then(|mut instance| instance.call("run", &[]))
        }
    }

    #[async_trait::async_trait]
    impl BlockImport<Block> for Inner {
        type Error = ConsensusError;

        async fn check_block(
            &self,
            _: BlockCheckParams<Block>,
        ) -> Result<ImportResult, Self::Error> {
            let _ = self.checked.fetch_add(1, Ordering::Relaxed);
            Ok(ImportResult::imported(false))
        }

        async fn import_block(
            &self,
            block: BlockImportParams<Block>,
        ) -> Result<ImportResult, Self::Error> {
            let hash = block.post_hash();
            if self.slow.lock().contains(&hash) {
                // Not interrupted: the deadline expires meanwhile.
                std::thread::sleep(SLOW);
            }
            if self.invalid.lock().contains(&hash) {
                return Err(ConsensusError::ClientImport("invalid".into()));
            }
            let _ = self
                .run()
                .map_err(|e| ConsensusError::ClientImport(e.to_string()))?;
            let _ = self.imported.fetch_add(1, Ordering::Relaxed);
            Ok(ImportResult::imported(true))
        }
    }

    /// Collects the blocks to import again.
    #[derive(Clone, Default)]
    struct Queue(Arc<Mutex<Vec<DeferredBlock>>>);

    impl ImportQueueService<Block> for Queue {
        fn import_blocks(&mut self, origin: BlockOrigin, blocks: Vec<IncomingBlock<Block>>) {
            let mut queue = self.0.lock();
            queue.extend(blocks.into_iter().map(|b| (origin, b)));
        }

        fn import_justifications(
            &mut self,
            _: sc_consensus::import_queue::RuntimeOrigin,
            _: H256,
            _: u32,
            _: sp_runtime::Justifications,
        ) {
        }
    }

    const TIMEOUT: Duration = Duration::from_millis(100);
    const SLOW: Duration = Duration::from_millis(300);

    struct Test {
        import: DeadlineBlockImport<Inner, TestChain>,
        inner: Inner,
        chain: TestChain,
        queue: Queue,
    }

    fn test(chain: TestChain) -> Test {
        let config = ImportDeadlineConfig {
            timeout: TIMEOUT,
            retry_timeout: Duration::from_secs(10),
            defer_lead: 2,
        };
        let inner = Inner::new();
        let queue = Queue::default();
        let retries = RetryQueue::default();
        retries.set(Box::new(queue.clone()));
        Test {
            import: DeadlineBlockImport::new(inner.clone(), chain.clone(), config, retries, None),
            inner,
            chain,
            queue,
        }
    }

    fn header(number: u32, parent: H256) -> Header {
        Header::new(
            number,
            H256::zero(),
            H256::zero(),
            parent,
            Digest::default(),
        )
    }

    fn params(header: &Header, origin: BlockOrigin) -> BlockImportParams<Block> {
        let mut params = BlockImportParams::new(origin, header.clone());
        params.body = Some(vec![
            OpaqueExtrinsic::try_from_encoded_extrinsic(&[4, 0]).unwrap()
        ]);
        params
    }

    fn check(header: &Header) -> BlockCheckParams<Block> {
        BlockCheckParams {
            hash: header.hash(),
            number: *header.number(),
            parent_hash: *header.parent_hash(),
            allow_missing_state: false,
            allow_missing_parent: false,
            import_existing: false,
        }
    }

    impl Test {
        fn import(
            &self,
            header: &Header,
            origin: BlockOrigin,
        ) -> Result<ImportResult, ConsensusError> {
            futures::executor::block_on(self.import.import_block(params(header, origin)))
        }

        fn check(&self, header: &Header) -> ImportResult {
            futures::executor::block_on(self.import.check_block(check(header))).unwrap()
        }

        fn imported(&self) -> usize {
            self.inner.imported.load(Ordering::Relaxed)
        }

        fn slow(&self, header: &Header) {
            let _ = self.inner.slow.lock().insert(header.hash());
        }
    }

    #[test]
    fn import_a_block_executed_in_time() {
        let t = test(TestChain::default());
        let block = header(1, H256::zero());
        assert!(matches!(t.check(&block), ImportResult::Imported(_)));
        assert!(matches!(
            t.import(&block, BlockOrigin::NetworkBroadcast),
            Ok(ImportResult::Imported(_))
        ));
        assert_eq!(t.imported(), 1);
    }

    #[test]
    fn not_count_the_runtime_compilation() {
        let t = test(TestChain {
            load: SLOW,
            ..Default::default()
        });
        let parent = H256::repeat_byte(1);
        let block = header(1, parent);
        assert!(matches!(
            t.import(&block, BlockOrigin::NetworkBroadcast),
            Ok(ImportResult::Imported(_))
        ));
        assert_eq!(*t.chain.loaded.lock(), vec![parent]);
    }

    #[test]
    fn pass_through_what_the_client_does_not_execute() {
        let t = test(TestChain::default());
        let block = header(1, H256::zero());
        // These would be deferred, if they were executed.
        t.slow(&block);
        let mut skipped = params(&block, BlockOrigin::NetworkBroadcast);
        skipped.state_action = StateAction::Skip;
        let mut no_body = params(&block, BlockOrigin::NetworkBroadcast);
        no_body.body = None;
        for params in [skipped, no_body] {
            let res = futures::executor::block_on(t.import.import_block(params));
            assert!(matches!(res, Ok(ImportResult::Imported(_))));
        }
        let stateless = TestChain {
            stateless: true,
            ..Default::default()
        };
        let t = test(stateless);
        t.slow(&block);
        assert!(matches!(
            t.import(&block, BlockOrigin::NetworkBroadcast),
            Ok(ImportResult::Imported(_))
        ));
    }

    #[test]
    fn keep_the_error_of_an_invalid_block() {
        let t = test(TestChain::default());
        let block = header(1, H256::zero());
        let _ = t.inner.invalid.lock().insert(block.hash());
        assert!(t.import(&block, BlockOrigin::NetworkBroadcast).is_err());
        // Not deferred.
        assert!(matches!(t.check(&block), ImportResult::Imported(_)));
    }

    #[test]
    fn defer_a_slow_block_and_retry_it_when_its_fork_is_ahead() {
        let t = test(TestChain::default());
        let mut slow = header(11, H256::repeat_byte(1));
        let seal = sp_runtime::DigestItem::Seal(*b"BABE", vec![1, 2, 3]);
        slow.digest_mut().push(seal.clone());
        let sealed = slow.hash();
        // The verification moves the seal out of the header.
        let _ = slow.digest_mut().pop();
        let _ = t.inner.slow.lock().insert(sealed);
        let import_slow = |t: &Test| {
            let mut params = params(&slow, BlockOrigin::NetworkBroadcast);
            params.post_digests.push(seal.clone());
            params.post_hash = Some(sealed);
            futures::executor::block_on(t.import.import_block(params)).unwrap()
        };
        let check_slow = |t: &Test| {
            let mut check = check(&slow);
            check.hash = sealed;
            futures::executor::block_on(t.import.check_block(check)).unwrap()
        };
        let child = header(12, sealed);
        let grandchild = header(13, child.hash());
        t.chain.best.store(11, Ordering::Relaxed);
        *t.chain.unknown.lock() = vec![sealed, child.hash()];

        assert_eq!(import_slow(&t), ImportResult::MissingState);
        assert_eq!(t.imported(), 0);
        // The block and its descendants are held, without reaching the client.
        assert_eq!(check_slow(&t), ImportResult::MissingState);
        assert_eq!(t.check(&child), ImportResult::MissingState);
        assert_eq!(t.inner.checked.load(Ordering::Relaxed), 0);
        assert!(t.queue.0.lock().is_empty());
        // The fork is two blocks ahead of our best block, which is on another fork: the
        // deferred block is queued again, as it came.
        assert_eq!(t.check(&grandchild), ImportResult::MissingState);
        let (origin, queued) = t.queue.0.lock().pop().unwrap();
        assert_eq!(origin, BlockOrigin::NetworkBroadcast);
        assert_eq!(queued.hash, sealed);
        assert_eq!(queued.header.as_ref().unwrap().hash(), sealed);
        assert_eq!(queued.body, params(&slow, origin).body);
        assert_eq!(queued.origin, None);
        // This time it has the time to complete.
        assert!(matches!(check_slow(&t), ImportResult::Imported(_)));
        assert!(matches!(import_slow(&t), ImportResult::Imported(_)));
        assert_eq!(t.imported(), 1);
        t.chain.unknown.lock().clear();
        assert!(matches!(t.check(&child), ImportResult::Imported(_)));
        assert!(t.queue.0.lock().is_empty());
    }

    #[test]
    fn be_patient_during_the_initial_sync() {
        let t = test(TestChain::default());
        let block = header(1, H256::zero());
        t.slow(&block);
        assert!(matches!(
            t.import(&block, BlockOrigin::NetworkInitialSync),
            Ok(ImportResult::Imported(_))
        ));
    }

    #[test]
    fn do_not_leak_the_deadline_to_other_calls() {
        let t = test(TestChain::default());
        let block = header(1, H256::zero());
        t.slow(&block);
        assert_eq!(
            t.import(&block, BlockOrigin::NetworkBroadcast).unwrap(),
            ImportResult::MissingState
        );
        // The same thread, outside the import: no deadline.
        std::thread::sleep(SLOW);
        assert!(t.inner.run().is_ok());
    }
}
