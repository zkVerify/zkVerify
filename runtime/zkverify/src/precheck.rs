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
use verifier_precheck_runtime_api::{PrecheckError, PrecheckInput};

/// Collect the verification work contained in `call`.
pub fn extract(call: &RuntimeCall) -> Vec<PrecheckInput> {
    let mut inputs = Vec::new();
    collect(call, &mut inputs);
    inputs
}

/// Call `$m!` with the verifier pallets that support the pre-check.
///
/// `tests::precheck::every_verifier_pallet_is_prechecked` checks that it lists all of them.
macro_rules! for_each_verifier {
    ($m:ident) => {
        $m!(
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

/// Run a job collected by [`extract`].
pub fn verify(input: &PrecheckInput) -> Result<(), PrecheckError> {
    macro_rules! dispatch {
        ($($pallet:ident),+ $(,)?) => {
            $(
                if input.verifier == index::<$pallet>() {
                    return $pallet::precheck_run(input);
                }
            )+
        };
    }
    for_each_verifier!(dispatch);
    Err(PrecheckError::UnknownVerifier)
}

pub(crate) fn index<P: PalletInfoAccess>() -> u8 {
    u8::try_from(P::index()).expect("construct_runtime pallet indices are u8; qed")
}

/// The names of the pallets listed by [`for_each_verifier`].
#[cfg(test)]
pub(crate) fn verifier_names() -> Vec<&'static str> {
    macro_rules! names {
        ($($pallet:ident),+ $(,)?) => {
            Vec::from([$(<$pallet as PalletInfoAccess>::name()),+])
        };
    }
    for_each_verifier!(names)
}

/// Walk into the same wrapper calls (batch, proxy, multisig, sudo) that the dispatch recurses
/// through: the nesting is bounded by `frame_support::MAX_EXTRINSIC_DEPTH`, enforced when the
/// extrinsic is decoded by `validate_transaction`.
fn collect(call: &RuntimeCall, inputs: &mut Vec<PrecheckInput>) {
    match call {
        RuntimeCall::Utility(
            pallet_utility::Call::batch { calls }
            | pallet_utility::Call::batch_all { calls }
            | pallet_utility::Call::force_batch { calls },
        ) => calls.iter().for_each(|c| collect(c, inputs)),
        RuntimeCall::Utility(
            pallet_utility::Call::as_derivative { call, .. }
            | pallet_utility::Call::dispatch_as { call, .. }
            | pallet_utility::Call::dispatch_as_fallible { call, .. }
            | pallet_utility::Call::with_weight { call, .. },
        ) => collect(call, inputs),
        RuntimeCall::Utility(pallet_utility::Call::if_else { main, fallback }) => {
            collect(main, inputs);
            collect(fallback, inputs);
        }
        RuntimeCall::Proxy(
            pallet_proxy::Call::proxy { call, .. }
            | pallet_proxy::Call::proxy_announced { call, .. },
        ) => collect(call, inputs),
        RuntimeCall::Multisig(
            pallet_multisig::Call::as_multi { call, .. }
            | pallet_multisig::Call::as_multi_threshold_1 { call, .. },
        ) => collect(call, inputs),
        RuntimeCall::Sudo(
            pallet_sudo::Call::sudo { call }
            | pallet_sudo::Call::sudo_unchecked_weight { call, .. }
            | pallet_sudo::Call::sudo_as { call, .. },
        ) => collect(call, inputs),
        _ => {
            if let Some(mut input) = verifier_input(call) {
                if matches!(call, RuntimeCall::SettlementTeePallet(_)) {
                    input.state = tee_state(&input.vk);
                }
                inputs.push(input);
            }
        }
    }
}

/// The verification work of `call`, if it's a verifier call.
fn verifier_input(call: &RuntimeCall) -> Option<PrecheckInput> {
    macro_rules! extract {
        ($($pallet:ident),+ $(,)?) => {
            $(
                if let RuntimeCall::$pallet(c) = call {
                    return $pallet::precheck_extract(index::<$pallet>(), c);
                }
            )+
        };
    }
    for_each_verifier!(extract);
    None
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
