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
use alloc::vec::Vec;
use codec::DecodeAll;
use frame_support::traits::PalletInfoAccess;
use pallet_tee_verifier::CaNameProvider;
use sp_core::H256;
use verifier_precheck_runtime_api::{ExtractError, PrecheckError, PrecheckInput, PrecheckOp};

/// Collect the verification work contained in `call`.
pub fn extract(call: &RuntimeCall) -> Result<Vec<PrecheckInput>, ExtractError> {
    let mut collector = Collector::default();
    collector.collect(call)?;
    Ok(collector.jobs.into_iter().map(|(input, _)| input).collect())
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

/// The work collected so far while walking an extrinsic.
#[derive(Default)]
struct Collector {
    /// The jobs, in dispatch order. A `register_vk` job also carries the hash of its key once
    /// [`Self::registered_vk`] has computed it.
    jobs: Vec<(PrecheckInput, Option<H256>)>,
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
            _ => {
                if let Some(mut input) = self.verifier_input(call)? {
                    if matches!(call, RuntimeCall::SettlementTeePallet(_)) {
                        input.state = tee_state(&input.vk);
                    }
                    self.jobs.push((input, None));
                }
                Ok(())
            }
        }
    }

    /// The verification work of `call`, if it's a verifier call.
    fn verifier_input(
        &mut self,
        call: &RuntimeCall,
    ) -> Result<Option<PrecheckInput>, ExtractError> {
        macro_rules! extract {
            ([] $($pallet:ident),+ $(,)?) => {
                $(
                    if let RuntimeCall::$pallet(c) = call {
                        let verifier = index::<$pallet>();
                        return $pallet::precheck_extract(verifier, c, |hash| {
                            self.registered_vk(verifier, hash)
                        });
                    }
                )+
            };
        }
        for_each_verifier!(extract);
        Ok(None)
    }

    /// The SCALE encoded key with the given hash, if a call walked so far registers it in the
    /// pallet with index `verifier`.
    ///
    /// The registration may not be in effect when the proof is dispatched (it failed, or it was
    /// in a branch that was rolled back): the proof then fails before any verification, and
    /// pre-checking it anyway is harmless, since the hash identifies the key.
    fn registered_vk(&mut self, verifier: u8, hash: &H256) -> Option<Vec<u8>> {
        self.jobs.iter_mut().find_map(|(input, cached)| {
            if input.op != PrecheckOp::RegisterVk || input.verifier != verifier {
                return None;
            }
            if cached.is_none() {
                *cached = vk_hash(verifier, &input.vk);
            }
            (cached.as_ref() == Some(hash)).then(|| input.vk.clone())
        })
    }
}

/// The TEE verifier reads the current time and the CRL of the vk's CA: ship the raw storage
/// entries along with the job.
fn tee_state(vk: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut keys = Vec::from([pallet_timestamp::Now::<Runtime>::hashed_key().to_vec()]);
    if let Ok(vk) = pallet_tee_verifier::Vk::decode_all(&mut &vk[..]) {
        let name: Result<pallet_crl::CaName<Runtime>, _> =
            TeeCaNames::ca_name_for(&vk).as_bytes().to_vec().try_into();
        if let Ok(name) = name {
            keys.push(pallet_crl::Revoked::<Runtime>::hashed_key_for(&name));
        }
    }
    keys.into_iter()
        .filter_map(|k| sp_io::storage::get(&k).map(|v| (k, v.to_vec())))
        .collect()
}
