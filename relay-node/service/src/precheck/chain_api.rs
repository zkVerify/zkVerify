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
    collections::HashSet,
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
type CodeCache = Option<(Vec<u8>, Arc<Vec<u8>>)>;

/// How many extrinsics each of the two sets of [`Passed`] holds: the default limit of the
/// pool's ready set.
const PASSED_CAPACITY: usize = 8_192;

/// An extrinsic and the hash of the runtime code that pre-checked it.
type PassedKey = (Hash, Hash);

/// The extrinsics that passed the pre-check lately.
///
/// They are recorded in `current` until it's full: it then becomes `previous`, whose content
/// is forgotten. So an extrinsic is remembered for at least `capacity` other ones after its
/// last pass, and the two sets, allocated once, never hold more than `2 * capacity` entries.
struct Passed {
    current: HashSet<PassedKey>,
    previous: HashSet<PassedKey>,
    capacity: usize,
}

impl Passed {
    fn new(capacity: usize) -> Self {
        Self {
            current: HashSet::with_capacity(capacity),
            previous: HashSet::with_capacity(capacity),
            capacity,
        }
    }

    fn contains(&self, key: &PassedKey) -> bool {
        self.current.contains(key) || self.previous.contains(key)
    }

    fn insert(&mut self, key: PassedKey) {
        if self.current.contains(&key) {
            return;
        }
        if self.current.len() >= self.capacity {
            core::mem::swap(&mut self.current, &mut self.previous);
            // Keeps the allocation.
            self.current.clear();
        }
        let _ = self.current.insert(key);
    }

    fn remove(&mut self, key: &PassedKey) {
        let _ = self.current.remove(key);
        let _ = self.previous.remove(key);
    }

    /// Record the pre-check `outcome` of `key` and tell if `key` is known to have passed.
    fn record(&mut self, key: PassedKey, outcome: &Outcome) -> bool {
        match outcome {
            // A proof that fails quickly passes as well: see `rejection`.
            Outcome::Valid | Outcome::Invalid(_) => {
                self.insert(key);
                true
            }
            Outcome::Trapped(_) | Outcome::Timeout | Outcome::Crashed => {
                self.remove(&key);
                false
            }
            // The pre-check didn't run: nothing new is known.
            Outcome::Unavailable(_) | Outcome::Busy => self.contains(&key),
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

    /// The pre-check job for `uxt` at `at`, if the stock validation accepted it. `None` if
    /// there's nothing to check. Fails if the work of `uxt` cannot be collected.
    fn job(
        &self,
        at: Hash,
        validity: &TransactionValidity,
        uxt: &Extrinsic,
    ) -> Result<Option<Job>, ExtractError> {
        // Keep it before `prepare`: the stock validation enforces `MAX_EXTRINSIC_DEPTH`, which
        // bounds the nesting walked by `VerifierPrecheckApi::extract`.
        if validity.is_err() {
            return Ok(None);
        }
        self.prepare(at, uxt)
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
        let start = Instant::now();
        let job = match self.job(at, &validity, uxt) {
            Ok(Some(job)) => job,
            Ok(None) => return validity,
            Err(e) => {
                log::debug!(
                    target: LOG_TARGET,
                    "dropping extrinsic {:?}: {e:?}",
                    self.inner.hash_and_length(uxt).0,
                );
                return Err(extract_rejection(&e));
            }
        };
        let prepared = start.elapsed();
        let jobs = job.inputs.len();
        let hash = self.inner.hash_and_length(uxt).0;
        // `Self::runtime_code` gets the code hash from a `Hash`, so `from_slice` cannot panic.
        let key = (hash, Hash::from_slice(&job.code_hash));
        let outcome = self.precheck.check(job).await;
        log::debug!(
            target: LOG_TARGET,
            "precheck-stat kind=tx tx={hash:?} at={at:?} source={source:?} path={path} \
             jobs={jobs} prepare_us={} total_us={} outcome={outcome:?}",
            prepared.as_micros(),
            start.elapsed().as_micros(),
        );
        let passed = self
            .passed
            .lock()
            .expect("poisoned only on panic; qed")
            .record(key, &outcome);
        self.apply(validity, hash, outcome, passed)
    }

    /// Build the pre-check job for `uxt` at `at`. `None` if there's nothing to check. Fails if
    /// the work of `uxt` cannot be collected.
    fn prepare(&self, at: Hash, uxt: &Extrinsic) -> Result<Option<Job>, ExtractError> {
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
        Ok(match self.runtime_code(at) {
            Ok((code_hash, code, heap_pages)) => Some(Job {
                code_hash,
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

    fn runtime_code(
        &self,
        at: Hash,
    ) -> Result<(Vec<u8>, Arc<Vec<u8>>, Option<u64>), sp_blockchain::Error> {
        let code_key = StorageKey(well_known_keys::CODE.to_vec());
        let code_hash = self
            .client
            .storage_hash(at, &code_key)?
            .ok_or_else(|| sp_blockchain::Error::Backend("no runtime code".into()))?
            .as_ref()
            .to_vec();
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
                        .storage(at, &code_key)?
                        .ok_or_else(|| sp_blockchain::Error::Backend("no runtime code".into()))?
                        .0,
                );
                *cache = Some((code_hash.clone(), code.clone()));
                code
            }
        };
        Ok((code_hash, code, heap_pages))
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
        assert!(!passed.record(key(1), &Outcome::Busy));
        assert!(passed.record(key(1), &Outcome::Valid));
        assert!(passed.record(key(2), &Outcome::Invalid("wrong proof".into())));
        for outcome in [Outcome::Busy, Outcome::Unavailable("no worker".into())] {
            assert!(passed.record(key(1), &outcome));
            assert!(passed.record(key(2), &outcome));
            assert!(!passed.record(key(3), &outcome));
        }
    }

    #[test]
    fn not_remember_an_extrinsic_checked_by_another_runtime() {
        let mut passed = Passed::new(8);
        assert!(passed.record(key(1), &Outcome::Valid));
        let other_runtime = (key(1).0, Hash::repeat_byte(2));
        assert!(!passed.record(other_runtime, &Outcome::Busy));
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
                assert!(passed.record(key(tx), &Outcome::Valid));
            }
            for tx in [1, 2] {
                assert!(!passed.record(key(tx), &failure));
                assert!(!passed.record(key(tx), &Outcome::Busy));
            }
        }
    }

    #[test]
    fn forget_the_extrinsics_that_passed_long_ago() {
        let mut passed = Passed::new(2);
        for tx in [1, 2, 3] {
            assert!(passed.record(key(tx), &Outcome::Valid));
        }
        // Remembered for at least `capacity` other extrinsics.
        assert!(passed.contains(&key(1)));
        for tx in [4, 5] {
            assert!(passed.record(key(tx), &Outcome::Valid));
        }
        for tx in [1, 2] {
            assert!(!passed.contains(&key(tx)));
        }
        for tx in [3, 4, 5] {
            assert!(passed.contains(&key(tx)));
        }
    }

    #[test]
    fn remember_longer_the_extrinsics_that_pass_again() {
        let mut passed = Passed::new(2);
        for tx in [1, 2, 3, 1, 4] {
            assert!(passed.record(key(tx), &Outcome::Valid));
        }
        assert!(passed.contains(&key(1)));
        assert!(!passed.contains(&key(2)));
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
