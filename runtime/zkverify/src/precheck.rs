// Copyright 2026, Horizen Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//      http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Implementation of `VerifierPrecheckApi`: used only by the node's transaction pool, never
//! during block execution.

use crate::{
    Runtime, RuntimeCall, SettlementEzklPallet, SettlementFFlonkPallet, SettlementGroth16Pallet,
    SettlementPlonky2Pallet, SettlementRisc0Pallet, SettlementSp1Pallet, SettlementTeePallet,
    SettlementUltrahonkPallet, SettlementUltraplonkPallet, TeeCaNames,
};
use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};
use codec::DecodeAll;
use frame_support::traits::PalletInfoAccess;
use pallet_tee_verifier::CaNameProvider;
use pallet_verifiers::precheck::{PrecheckCall, PrecheckVk};
use sp_core::H256;
use verifier_precheck_runtime_api::{
    ExtractError, PrecheckError, PrecheckInput, PrecheckJob, PrecheckOp, PrecheckWork,
};

/// Collect the verification work contained in `call`.
pub fn extract(call: &RuntimeCall) -> Result<PrecheckWork, ExtractError> {
    let mut collector = Collector::default();
    collector.collect(call)?;
    Ok(collector.finish())
}

/// Call `$m!` with the given arguments, in square brackets, followed by the verifier pallets
/// that support the pre-check.
///
/// `tests::precheck::every_verifier_pallet_is_prechecked` checks that it lists all of them.
macro_rules! for_each_verifier {
    ($m:ident $(, $($args:tt)+)?) => {
        $m!(
            [$($($args)+)?]
            SettlementGroth16Pallet,
            SettlementRisc0Pallet,
            SettlementUltraplonkPallet,
            SettlementPlonky2Pallet,
            SettlementFFlonkPallet,
            SettlementSp1Pallet,
            SettlementUltrahonkPallet,
            SettlementEzklPallet,
            SettlementTeePallet,
        )
    };
}

/// Return the result of `$method($arg)` of the verifier pallet with index `$verifier`, if any.
macro_rules! return_by_index {
    ([$verifier:expr, $method:ident, $arg:expr] $($pallet:ident),+ $(,)?) => {
        $(
            if $verifier == index::<$pallet>() {
                return $pallet::$method($arg);
            }
        )+
    };
}

/// Run a job collected by [`extract`].
pub fn verify(input: &PrecheckInput) -> Result<(), PrecheckError> {
    for_each_verifier!(return_by_index, input.verifier, precheck_run, input);
    Err(PrecheckError::UnknownVerifier)
}

pub(crate) fn index<P: PalletInfoAccess>() -> u8 {
    u8::try_from(P::index()).expect("construct_runtime pallet indices are u8; qed")
}

/// The names of the pallets listed by [`for_each_verifier`].
#[cfg(test)]
pub(crate) fn verifier_names() -> Vec<&'static str> {
    macro_rules! names {
        ([] $($pallet:ident),+ $(,)?) => {
            Vec::from([$(<$pallet as PalletInfoAccess>::name()),+])
        };
    }
    for_each_verifier!(names)
}

/// The hash that identifies the SCALE encoded `vk` in the verifier pallet with index `verifier`.
fn vk_hash(verifier: u8, vk: &[u8]) -> Option<H256> {
    for_each_verifier!(return_by_index, verifier, precheck_vk_hash, vk);
    None
}

/// The SCALE encoded key registered with `hash` in the state of the verifier pallet with index
/// `verifier`.
fn stored_vk(verifier: u8, hash: &H256) -> Option<Vec<u8>> {
    for_each_verifier!(return_by_index, verifier, precheck_stored_vk, hash);
    None
}

/// The index of the verifier pallet that `call` belongs to, and its verification work, if any.
fn verifier_call(call: &RuntimeCall) -> Option<(u8, PrecheckCall)> {
    macro_rules! extract {
        ([] $($pallet:ident),+ $(,)?) => {
            $(
                if let RuntimeCall::$pallet(c) = call {
                    return $pallet::precheck_extract(c).map(|work| (index::<$pallet>(), work));
                }
            )+
        };
    }
    for_each_verifier!(extract);
    None
}

/// The work collected so far while walking an extrinsic. The keys and the storage entries are
/// stored once, however many jobs use them: the extrinsic pays for the jobs it contains, but
/// not for the copies of the data they share, and the wrapper calls whose weight leaves out the
/// wrapped call (as `as_multi` with a low `max_weight`) don't even pay for the jobs.
#[derive(Default)]
struct Collector {
    work: PrecheckWork,
    /// The keys resolved so far by hash: their index in `work.vks`, and if the job must validate
    /// them, by verifier and hash.
    resolved: BTreeMap<(u8, H256), (u32, bool)>,
    /// The keys registered by the calls walked so far, whose hash has been computed: their index
    /// in `work.vks`, by verifier and hash.
    registered: BTreeMap<(u8, H256), u32>,
    /// The keys registered by the calls walked so far, whose hash has not been computed yet: the
    /// verifier and their index in `work.vks`.
    unhashed: Vec<(u8, u32)>,
    /// The storage entries read so far, also the missing ones.
    state: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    /// The keys whose TEE state has been read.
    tee_vks: BTreeSet<u32>,
}

impl Collector {
    /// Walk into the same wrapper calls (batch, proxy, multisig, sudo) that the dispatch
    /// recurses through: the nesting is bounded by `frame_support::MAX_EXTRINSIC_DEPTH`,
    /// enforced when the extrinsic is decoded by `validate_transaction`.
    fn collect(&mut self, call: &RuntimeCall) -> Result<(), ExtractError> {
        match call {
            RuntimeCall::Utility(
                pallet_utility::Call::batch { calls }
                | pallet_utility::Call::batch_all { calls }
                | pallet_utility::Call::force_batch { calls },
            ) => calls.iter().try_for_each(|c| self.collect(c)),
            RuntimeCall::Utility(
                pallet_utility::Call::as_derivative { call, .. }
                | pallet_utility::Call::dispatch_as { call, .. }
                | pallet_utility::Call::dispatch_as_fallible { call, .. }
                | pallet_utility::Call::with_weight { call, .. },
            ) => self.collect(call),
            RuntimeCall::Utility(pallet_utility::Call::if_else { main, fallback }) => {
                self.collect(main)?;
                self.collect(fallback)
            }
            RuntimeCall::Proxy(
                pallet_proxy::Call::proxy { call, .. }
                | pallet_proxy::Call::proxy_announced { call, .. },
            ) => self.collect(call),
            RuntimeCall::Multisig(
                pallet_multisig::Call::as_multi { call, .. }
                | pallet_multisig::Call::as_multi_threshold_1 { call, .. },
            ) => self.collect(call),
            RuntimeCall::Sudo(
                pallet_sudo::Call::sudo { call }
                | pallet_sudo::Call::sudo_unchecked_weight { call, .. }
                | pallet_sudo::Call::sudo_as { call, .. },
            ) => self.collect(call),
            _ => match verifier_call(call) {
                Some((verifier, work)) => self.push(verifier, work),
                None => Ok(()),
            },
        }
    }

    /// Add the job of a verifier call.
    fn push(&mut self, verifier: u8, call: PrecheckCall) -> Result<(), ExtractError> {
        let (op, vk, proof, pubs) = match call {
            PrecheckCall::RegisterVk { vk } => {
                let vk = self.add_vk(vk);
                self.unhashed.push((verifier, vk));
                (PrecheckOp::RegisterVk, vk, Vec::new(), Vec::new())
            }
            PrecheckCall::SubmitProof { vk, proof, pubs } => {
                let (vk, validate_vk) = match vk {
                    PrecheckVk::Inline(vk) => (self.add_vk(vk), true),
                    PrecheckVk::Hash(hash) => self.resolve(verifier, hash)?,
                };
                (PrecheckOp::SubmitProof { validate_vk }, vk, proof, pubs)
            }
        };
        if verifier == index::<SettlementTeePallet>() {
            self.read_tee_state(vk);
        }
        self.work.jobs.push(PrecheckJob {
            verifier,
            op,
            vk,
            proof,
            pubs,
        });
        Ok(())
    }

    /// Store a new key, and return its index.
    fn add_vk(&mut self, vk: Vec<u8>) -> u32 {
        let index = u32::try_from(self.work.vks.len())
            .expect("each key comes from a call of the extrinsic, far fewer than u32::MAX; qed");
        self.work.vks.push(vk);
        index
    }

    /// The key with the given hash in the verifier pallet with index `verifier`, and if the job
    /// must validate it. Fails if it's neither registered in the state nor by a call walked so
    /// far.
    fn resolve(&mut self, verifier: u8, hash: H256) -> Result<(u32, bool), ExtractError> {
        if let Some(resolved) = self.resolved.get(&(verifier, hash)) {
            return Ok(*resolved);
        }
        let resolved = match stored_vk(verifier, &hash) {
            Some(vk) => (self.add_vk(vk), false),
            // The registration validates the key before the proof is verified: do the same,
            // the key has not been validated yet.
            None => (
                self.registered_vk(verifier, &hash)
                    .ok_or(ExtractError::UnknownVk { verifier, hash })?,
                true,
            ),
        };
        self.resolved.insert((verifier, hash), resolved);
        Ok(resolved)
    }

    /// The index of the key with the given hash, if a call walked so far registers it in the
    /// pallet with index `verifier`. Each key is hashed at most once.
    ///
    /// The registration may not be in effect when the proof is dispatched (it failed, or it was
    /// in a branch that was rolled back): the proof then fails before any verification, and
    /// pre-checking it anyway is harmless, since the hash identifies the key.
    fn registered_vk(&mut self, verifier: u8, hash: &H256) -> Option<u32> {
        for (v, index) in self.unhashed.drain(..) {
            let vk = usize::try_from(index)
                .ok()
                .and_then(|i| self.work.vks.get(i));
            if let Some(h) = vk.and_then(|vk| vk_hash(v, vk)) {
                // The first registration wins, as it would at dispatch.
                self.registered.entry((v, h)).or_insert(index);
            }
        }
        self.registered.get(&(verifier, *hash)).copied()
    }

    /// The TEE verifier reads the current time and the CRL of the CA of the key with index
    /// `vk`: read the raw storage entries, once for all the jobs.
    fn read_tee_state(&mut self, vk: u32) {
        if !self.tee_vks.insert(vk) {
            return;
        }
        let mut keys = Vec::from([pallet_timestamp::Now::<Runtime>::hashed_key().to_vec()]);
        let vk = usize::try_from(vk)
            .ok()
            .and_then(|i| self.work.vks.get(i))
            .and_then(|vk| pallet_tee_verifier::Vk::decode_all(&mut &vk[..]).ok());
        if let Some(vk) = vk {
            let name: Result<pallet_crl::CaName<Runtime>, _> =
                TeeCaNames::ca_name_for(&vk).as_bytes().to_vec().try_into();
            if let Ok(name) = name {
                keys.push(pallet_crl::Revoked::<Runtime>::hashed_key_for(&name));
            }
        }
        for key in keys {
            self.state
                .entry(key)
                .or_insert_with_key(|k| sp_io::storage::get(k).map(|v| v.to_vec()));
        }
    }

    /// The work collected, with the storage entries that exist.
    fn finish(mut self) -> PrecheckWork {
        self.work.state = self
            .state
            .into_iter()
            .filter_map(|(k, v)| v.map(|v| (k, v)))
            .collect();
        self.work
    }
}
