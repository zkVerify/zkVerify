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

//! A [`ChainApi`] that adds the sandboxed pre-check to the stock transaction validation.

use super::{Job, Outcome, Precheck, LOG_TARGET};
use crate::{Block, FullClient};
use codec::Decode;
use sc_client_api::StorageProvider;
use sc_transaction_pool::{ChainApi, FullChainApi, ValidateTransactionPriority};
use sp_api::{ApiExt, ProvideRuntimeApi};
use sp_blockchain::TreeRoute;
use sp_core::storage::{well_known_keys, StorageKey};
use sp_runtime::{
    generic::BlockId,
    traits::{Block as BlockT, NumberFor},
    transaction_validity::{
        InvalidTransaction, TransactionSource, TransactionValidity, TransactionValidityError,
        UnknownTransaction,
    },
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Instant,
};
use verifier_precheck_runtime_api::{
    ExtractError, VerifierPrecheckApi, PRECHECK_BUSY, PRECHECK_TIMEOUT, PRECHECK_TRAPPED,
    PRECHECK_UNKNOWN_VK,
};

type Hash = <Block as BlockT>::Hash;
type Extrinsic = <Block as BlockT>::Extrinsic;
type Inner = FullChainApi<FullClient, Block>;

/// The last runtime code read from the state, identified by the hash of its storage value.
type CodeCache = Option<(Hash, Arc<Vec<u8>>)>;

/// How many extrinsics each of the two maps of [`Passed`] holds: the default limit of the
/// pool's ready set.
const PASSED_CAPACITY: usize = 8_192;

/// An extrinsic and the hash of the runtime code that pre-checked it.
type PassedKey = (Hash, Hash);

/// The extrinsics that passed the pre-check lately, each with a flag telling if its
/// verification work is stateless, that is if it depends only on the extrinsic and on the
/// runtime code and not on the state of the chain.
///
/// They are recorded in `current` until it's full: it then becomes `previous`, whose content
/// is forgotten. So an extrinsic is remembered for at least `capacity` other ones after its
/// last pass, and the two maps, allocated once, never hold more than `2 * capacity` entries.
struct Passed {
    current: HashMap<PassedKey, bool>,
    previous: HashMap<PassedKey, bool>,
    capacity: usize,
}

impl Passed {
    fn new(capacity: usize) -> Self {
        Self {
            current: HashMap::with_capacity(capacity),
            previous: HashMap::with_capacity(capacity),
            capacity,
        }
    }

    /// The stateless flag of `key`, if it passed.
    fn get(&self, key: &PassedKey) -> Option<bool> {
        self.current
            .get(key)
            .or_else(|| self.previous.get(key))
            .copied()
    }

    /// Tell if `key` doesn't need another pre-check: it passed and its work is stateless, so
    /// running it again would give the same result.
    fn settled(&self, key: &PassedKey) -> bool {
        self.get(key) == Some(true)
    }

    fn insert(&mut self, key: PassedKey, stateless: bool) {
        if !self.current.contains_key(&key) && self.current.len() >= self.capacity {
            core::mem::swap(&mut self.current, &mut self.previous);
            // Keeps the allocation.
            self.current.clear();
        }
        let _ = self.current.insert(key, stateless);
    }

    fn remove(&mut self, key: &PassedKey) {
        let _ = self.current.remove(key);
        let _ = self.previous.remove(key);
    }

    /// Record the pre-check `outcome` of `key`, whose work is `stateless` or not, and tell if
    /// `key` is known to have passed.
    fn record(&mut self, key: PassedKey, stateless: bool, outcome: &Outcome) -> bool {
        match outcome {
            // A proof that fails quickly passes as well: see `rejection`.
            Outcome::Valid | Outcome::Invalid(_) => {
                self.insert(key, stateless);
                true
            }
            Outcome::Trapped(_) | Outcome::Timeout | Outcome::Crashed => {
                self.remove(&key);
                false
            }
            // The pre-check didn't run: nothing new is known.
            Outcome::Unavailable(_) | Outcome::Busy => self.get(&key).is_some(),
        }
    }
}

/// Wraps [`FullChainApi`]: after the stock validation succeeds, run the verification work
/// contained in the extrinsic in a sandbox and reject the extrinsic if it takes too long.
pub struct PrecheckChainApi {
    inner: Inner,
    client: Arc<FullClient>,
    precheck: Precheck,
    code: Mutex<CodeCache>,
    passed: Mutex<Passed>,
}

impl PrecheckChainApi {
    /// Wrap `inner`.
    pub fn new(inner: Inner, client: Arc<FullClient>, precheck: Precheck) -> Self {
        Self {
            inner,
            client,
            precheck,
            code: Mutex::new(None),
            passed: Mutex::new(Passed::new(PASSED_CAPACITY)),
        }
    }

    /// Pre-check `uxt`, if it contains any verification work, and combine the outcome with the
    /// stock `validity`. `path` names the caller, for the statistics.
    async fn precheck(
        &self,
        at: Hash,
        source: TransactionSource,
        path: &str,
        validity: TransactionValidity,
        uxt: &Extrinsic,
    ) -> TransactionValidity {
        // Keep it before `prepare`: the stock validation enforces `MAX_EXTRINSIC_DEPTH`, which
        // bounds the nesting walked by `VerifierPrecheckApi::extract`.
        let valid = validity?;
        let start = Instant::now();
        let code_hash = match self.code_hash(at) {
            Ok(code_hash) => code_hash,
            Err(e) => {
                log::warn!(target: LOG_TARGET, "cannot read the runtime code hash: {e}");
                return Ok(valid);
            }
        };
        let hash = self.inner.hash_and_length(uxt).0;
        let key = (hash, code_hash);
        // The pool revalidates its extrinsics in bursts: don't let them fill the queue with
        // work whose result is already known.
        if self.passed().settled(&key) {
            log::debug!(
                target: LOG_TARGET,
                "precheck-stat kind=settled tx={hash:?} at={at:?} source={source:?} path={path}",
            );
            return Ok(valid);
        }
        let job = match self.prepare(at, code_hash, uxt) {
            Ok(Some(job)) => job,
            Ok(None) => return Ok(valid),
            Err(e) => {
                log::debug!(target: LOG_TARGET, "dropping extrinsic {hash:?}: {e:?}");
                return Err(extract_rejection(&e));
            }
        };
        let prepared = start.elapsed();
        let jobs = job.inputs.len();
        let stateless = job.inputs.iter().all(|input| input.state.is_empty());
        let outcome = self.precheck.check(job).await;
        log::debug!(
            target: LOG_TARGET,
            "precheck-stat kind=tx tx={hash:?} at={at:?} source={source:?} path={path} \
             jobs={jobs} prepare_us={} total_us={} outcome={outcome:?}",
            prepared.as_micros(),
            start.elapsed().as_micros(),
        );
        let passed = self.passed().record(key, stateless, &outcome);
        self.apply(Ok(valid), hash, outcome, passed)
    }

    fn passed(&self) -> std::sync::MutexGuard<'_, Passed> {
        self.passed.lock().expect("poisoned only on panic; qed")
    }

    /// Build the pre-check job for `uxt` at `at`, where the runtime code has hash `code_hash`.
    /// `None` if there's nothing to check. Fails if the work of `uxt` cannot be collected.
    fn prepare(
        &self,
        at: Hash,
        code_hash: Hash,
        uxt: &Extrinsic,
    ) -> Result<Option<Job>, ExtractError> {
        let api = self.client.runtime_api();
        match api.api_version::<dyn VerifierPrecheckApi<Block>>(at) {
            Ok(Some(v)) if v >= 1 => {}
            // Runtimes before the upgrade.
            Ok(_) => return Ok(None),
            Err(e) => {
                log::warn!(target: LOG_TARGET, "cannot get the runtime api version: {e}");
                return Ok(None);
            }
        }
        let inputs = match api.extract(at, uxt.clone()) {
            Ok(Ok(inputs)) if inputs.is_empty() => return Ok(None),
            Ok(Ok(inputs)) => inputs,
            Ok(Err(e)) => return Err(e),
            Err(e) => {
                log::warn!(target: LOG_TARGET, "cannot extract the proofs: {e}");
                return Ok(None);
            }
        };
        Ok(match self.runtime_code(at, code_hash) {
            Ok((code, heap_pages)) => Some(Job {
                code_hash: code_hash.as_ref().to_vec(),
                code,
                heap_pages,
                inputs: Arc::new(inputs),
            }),
            Err(e) => {
                log::warn!(target: LOG_TARGET, "cannot read the runtime code: {e}");
                None
            }
        })
    }

    /// The hash of the runtime code at `at`.
    fn code_hash(&self, at: Hash) -> Result<Hash, sp_blockchain::Error> {
        self.client
            .storage_hash(at, &StorageKey(well_known_keys::CODE.to_vec()))?
            .ok_or_else(|| sp_blockchain::Error::Backend("no runtime code".into()))
    }

    /// The runtime code at `at`, whose hash is `code_hash`, and its heap pages.
    fn runtime_code(
        &self,
        at: Hash,
        code_hash: Hash,
    ) -> Result<(Arc<Vec<u8>>, Option<u64>), sp_blockchain::Error> {
        let heap_pages = self
            .client
            .storage(at, &StorageKey(well_known_keys::HEAP_PAGES.to_vec()))?
            .and_then(|d| u64::decode(&mut d.0.as_slice()).ok());
        let mut cache = self.code.lock().expect("poisoned only on panic; qed");
        let code = match cache.as_ref() {
            Some((hash, code)) if *hash == code_hash => code.clone(),
            _ => {
                let code = Arc::new(
                    self.client
                        .storage(at, &StorageKey(well_known_keys::CODE.to_vec()))?
                        .ok_or_else(|| sp_blockchain::Error::Backend("no runtime code".into()))?
                        .0,
                );
                *cache = Some((code_hash, code.clone()));
                code
            }
        };
        Ok((code, heap_pages))
    }

    /// Combine the stock validity with the pre-check outcome of the extrinsic `hash`. `passed`
    /// tells if the extrinsic is known to have passed the pre-check.
    fn apply(
        &self,
        validity: TransactionValidity,
        hash: Hash,
        outcome: Outcome,
        passed: bool,
    ) -> TransactionValidity {
        if let Outcome::Unavailable(e) = &outcome {
            log::warn!(target: LOG_TARGET, "pre-check unavailable: {e}");
        }
        let Some(error) = rejection(&outcome, passed) else {
            return validity;
        };
        if outcome == Outcome::Busy {
            // Debug only: under a flood there's one per extrinsic.
            log::debug!(target: LOG_TARGET, "dropping extrinsic {hash:?}: pre-check busy");
        } else {
            log::info!(target: LOG_TARGET, "rejecting extrinsic {hash:?}: {outcome:?}");
        }
        Err(error)
    }
}

/// The error that rejects an extrinsic after the pre-check `outcome`, if any. `passed` tells if
/// the extrinsic is known to have passed the pre-check with the same runtime code.
fn rejection(outcome: &Outcome, passed: bool) -> Option<TransactionValidityError> {
    match outcome {
        // Proofs that fail quickly are admitted: they are included and pay their fee.
        Outcome::Valid | Outcome::Invalid(_) => None,
        Outcome::Trapped(_) => Some(InvalidTransaction::Custom(PRECHECK_TRAPPED).into()),
        Outcome::Timeout | Outcome::Crashed => {
            Some(InvalidTransaction::Custom(PRECHECK_TIMEOUT).into())
        }
        // Fail open: the pre-check could not run for reasons unrelated to the extrinsic.
        Outcome::Unavailable(_) => None,
        // It already passed the pre-check: keep it rather than let a flood evict the honest
        // extrinsics from the pool. Being in the pool is not enough: the pool revalidates also
        // extrinsics that we have never pre-checked (still waiting for their first pre-check,
        // submitted before the first view, or coming from a retracted block).
        Outcome::Busy if passed => None,
        // Fail closed, so a flood can't sneak slow proofs into our blocks, but don't ban: the
        // extrinsic can be submitted again once the flood is over.
        Outcome::Busy => Some(UnknownTransaction::Custom(PRECHECK_BUSY).into()),
    }
}

/// The error that rejects an extrinsic whose verification work cannot be collected.
fn extract_rejection(error: &ExtractError) -> TransactionValidityError {
    match error {
        // Fail closed also for the extrinsics already in the pool: the key can be registered
        // by another extrinsic of the block we author, and the proof would be verified there
        // without any pre-check. Don't ban: it can be submitted again once the key is
        // registered.
        ExtractError::UnknownVk { .. } => UnknownTransaction::Custom(PRECHECK_UNKNOWN_VK).into(),
    }
}

#[async_trait::async_trait]
impl ChainApi for PrecheckChainApi {
    type Block = Block;
    type Error = <Inner as ChainApi>::Error;

    async fn validate_transaction(
        &self,
        at: Hash,
        source: TransactionSource,
        uxt: Arc<Extrinsic>,
        validation_priority: ValidateTransactionPriority,
    ) -> Result<TransactionValidity, Self::Error> {
        let validity = self
            .inner
            .validate_transaction(at, source, uxt.clone(), validation_priority)
            .await?;
        let path = match validation_priority {
            ValidateTransactionPriority::Submitted => "submitted",
            ValidateTransactionPriority::Maintained => "maintained",
        };
        Ok(self.precheck(at, source, path, validity, &uxt).await)
    }

    fn validate_transaction_blocking(
        &self,
        at: Hash,
        source: TransactionSource,
        uxt: Arc<Extrinsic>,
    ) -> Result<TransactionValidity, Self::Error> {
        let validity = self
            .inner
            .validate_transaction_blocking(at, source, uxt.clone())?;
        Ok(futures::executor::block_on(
            self.precheck(at, source, "blocking", validity, &uxt),
        ))
    }

    fn block_id_to_number(
        &self,
        at: &BlockId<Block>,
    ) -> Result<Option<NumberFor<Block>>, Self::Error> {
        self.inner.block_id_to_number(at)
    }

    fn block_id_to_hash(&self, at: &BlockId<Block>) -> Result<Option<Hash>, Self::Error> {
        self.inner.block_id_to_hash(at)
    }

    fn hash_and_length(&self, uxt: &Extrinsic) -> (Hash, usize) {
        self.inner.hash_and_length(uxt)
    }

    async fn block_body(&self, at: Hash) -> Result<Option<Vec<Extrinsic>>, Self::Error> {
        self.inner.block_body(at).await
    }

    fn block_header(&self, at: Hash) -> Result<Option<<Block as BlockT>::Header>, Self::Error> {
        self.inner.block_header(at)
    }

    fn tree_route(&self, from: Hash, to: Hash) -> Result<TreeRoute<Block>, Self::Error> {
        self.inner.tree_route(from, to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(tx: u8) -> PassedKey {
        (Hash::repeat_byte(tx), Hash::repeat_byte(1))
    }

    #[test]
    fn remember_the_extrinsics_that_passed() {
        let mut passed = Passed::new(8);
        assert!(!passed.record(key(1), true, &Outcome::Busy));
        assert!(passed.record(key(1), true, &Outcome::Valid));
        assert!(passed.record(key(2), true, &Outcome::Invalid("wrong proof".into())));
        for outcome in [Outcome::Busy, Outcome::Unavailable("no worker".into())] {
            assert!(passed.record(key(1), true, &outcome));
            assert!(passed.record(key(2), true, &outcome));
            assert!(!passed.record(key(3), true, &outcome));
        }
    }

    #[test]
    fn settle_only_the_stateless_extrinsics_that_passed() {
        let mut passed = Passed::new(8);
        assert!(!passed.settled(&key(1)));
        assert!(passed.record(key(1), true, &Outcome::Valid));
        assert!(passed.record(key(2), false, &Outcome::Valid));
        assert!(passed.settled(&key(1)));
        // Remembered, but to be checked again.
        assert!(!passed.settled(&key(2)));
        assert!(passed.record(key(2), false, &Outcome::Busy));

        assert!(!passed.record(key(1), true, &Outcome::Timeout));
        assert!(!passed.settled(&key(1)));
    }

    #[test]
    fn not_remember_an_extrinsic_checked_by_another_runtime() {
        let mut passed = Passed::new(8);
        assert!(passed.record(key(1), true, &Outcome::Valid));
        let other_runtime = (key(1).0, Hash::repeat_byte(2));
        assert!(!passed.record(other_runtime, true, &Outcome::Busy));
    }

    #[test]
    fn forget_an_extrinsic_that_fails_later() {
        for failure in [
            Outcome::Timeout,
            Outcome::Crashed,
            Outcome::Trapped("trap".into()),
        ] {
            // The second extrinsic moves the first one to the previous set.
            let mut passed = Passed::new(1);
            for tx in [1, 2] {
                assert!(passed.record(key(tx), true, &Outcome::Valid));
            }
            for tx in [1, 2] {
                assert!(!passed.record(key(tx), true, &failure));
                assert!(!passed.record(key(tx), true, &Outcome::Busy));
            }
        }
    }

    #[test]
    fn forget_the_extrinsics_that_passed_long_ago() {
        let mut passed = Passed::new(2);
        for tx in [1, 2, 3] {
            assert!(passed.record(key(tx), true, &Outcome::Valid));
        }
        // Remembered for at least `capacity` other extrinsics.
        assert!(passed.get(&key(1)).is_some());
        for tx in [4, 5] {
            assert!(passed.record(key(tx), true, &Outcome::Valid));
        }
        for tx in [1, 2] {
            assert!(passed.get(&key(tx)).is_none());
        }
        for tx in [3, 4, 5] {
            assert!(passed.get(&key(tx)).is_some());
        }
    }

    #[test]
    fn remember_longer_the_extrinsics_that_pass_again() {
        let mut passed = Passed::new(2);
        for tx in [1, 2, 3, 1, 4] {
            assert!(passed.record(key(tx), true, &Outcome::Valid));
        }
        assert!(passed.get(&key(1)).is_some());
        assert!(passed.get(&key(2)).is_none());
    }

    #[test]
    fn drop_busy_submissions_without_banning_them() {
        assert_eq!(
            rejection(&Outcome::Busy, false),
            Some(UnknownTransaction::Custom(PRECHECK_BUSY).into())
        );
    }

    #[test]
    fn drop_proofs_with_an_unknown_vk_without_banning_them() {
        let error = ExtractError::UnknownVk {
            verifier: 1,
            hash: Default::default(),
        };
        assert_eq!(
            extract_rejection(&error),
            UnknownTransaction::Custom(PRECHECK_UNKNOWN_VK).into()
        );
    }

    #[test]
    fn keep_busy_extrinsics_that_already_passed() {
        assert_eq!(rejection(&Outcome::Busy, true), None);
    }

    #[test]
    fn ban_slow_proofs_even_when_they_passed_before() {
        for passed in [false, true] {
            assert_eq!(
                rejection(&Outcome::Timeout, passed),
                Some(InvalidTransaction::Custom(PRECHECK_TIMEOUT).into())
            );
        }
    }
}
