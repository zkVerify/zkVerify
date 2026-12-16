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

use super::*;
use crate::precheck::{index, verifier_names, verify};
use codec::Encode;
use frame_support::{traits::GetCallMetadata, BoundedVec};
use pallet_verifiers::VkOrHash;
use sp_core::H256;
use sp_runtime::{AccountId32, MultiAddress};
use verifier_precheck_runtime_api::{ExtractError, PrecheckError, PrecheckInput, PrecheckOp};

/// The work of a call whose keys are all known.
fn extract(call: &RuntimeCall) -> Vec<PrecheckInput> {
    try_extract(call).expect("known vk")
}

fn try_extract(call: &RuntimeCall) -> Result<Vec<PrecheckInput>, ExtractError> {
    crate::precheck::extract(call)
}

const SP1_VK: H256 = H256::repeat_byte(2);

fn sp1_vk_hash() -> H256 {
    use pallet_verifiers::traits::Verifier;
    pallet_sp1_verifier::Sp1::<Runtime>::vk_hash(&SP1_VK)
}

fn sp1_submit_by_hash(hash: H256) -> RuntimeCall {
    RuntimeCall::SettlementSp1Pallet(pallet_verifiers::Call::submit_proof {
        vk_or_hash: VkOrHash::from_hash(hash),
        proof: Box::default(),
        pubs: Box::default(),
        domain_id: None,
    })
}

fn risc0_register(vk: H256) -> RuntimeCall {
    RuntimeCall::SettlementRisc0Pallet(pallet_verifiers::Call::register_vk { vk: Box::new(vk) })
}

fn unknown_sp1_vk() -> Result<Vec<PrecheckInput>, ExtractError> {
    Err(ExtractError::UnknownVk {
        verifier: index::<SettlementSp1Pallet>(),
        hash: sp1_vk_hash(),
    })
}

fn risc0_submit() -> RuntimeCall {
    RuntimeCall::SettlementRisc0Pallet(pallet_verifiers::Call::submit_proof {
        vk_or_hash: VkOrHash::from_vk(H256::repeat_byte(1)),
        proof: Box::new(pallet_risc0_verifier::Proof::V2_1(vec![])),
        pubs: Box::new(vec![]),
        domain_id: None,
    })
}

fn sp1_register() -> RuntimeCall {
    RuntimeCall::SettlementSp1Pallet(pallet_verifiers::Call::register_vk {
        vk: Box::new(SP1_VK),
    })
}

/// A time, in ms, at which the TCB info and the certificates of the Intel quote are valid.
const TEE_NOW: u64 = 1_769_092_187_000;

/// A valid Intel quote, submitted along with its verification key.
fn tee_submit() -> RuntimeCall {
    macro_rules! resource {
        ($name:literal) => {
            include_bytes!(concat!(
                "../../../../verifiers/tee/src/resources/intel/",
                $name
            ))
            .to_vec()
        };
    }
    let vk = pallet_tee_verifier::Vk::Intel {
        tcb_response: resource!("valid_tcbinfo.json")
            .try_into()
            .expect("fits in a vk"),
        certificates: resource!("valid_tcbinfo_certs.pem")
            .try_into()
            .expect("fits in a vk"),
    };
    RuntimeCall::SettlementTeePallet(pallet_verifiers::Call::submit_proof {
        vk_or_hash: VkOrHash::from_vk(vk),
        proof: Box::new(resource!("valid_quote.dat")),
        pubs: Box::new(vec![]),
        domain_id: None,
    })
}

fn tee_ca() -> pallet_crl::CaName<Runtime> {
    b"Intel_SGX_Processor".to_vec().try_into().unwrap()
}

fn batch(calls: Vec<RuntimeCall>) -> RuntimeCall {
    RuntimeCall::Utility(pallet_utility::Call::batch { calls })
}

#[test]
fn extract_nothing_from_other_calls() {
    test().execute_with(|| {
        let remark = RuntimeCall::System(frame_system::Call::remark { remark: vec![1] });
        assert_eq!(extract(&remark), vec![]);
        assert_eq!(extract(&batch(vec![remark])), vec![]);
    });
}

#[test]
fn extract_the_verifier_work_with_the_pallet_index() {
    test().execute_with(|| {
        let inputs = extract(&risc0_submit());
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].verifier, index::<SettlementRisc0Pallet>());
        assert_eq!(inputs[0].op, PrecheckOp::SubmitProof { validate_vk: true });
        assert_eq!(inputs[0].vk, H256::repeat_byte(1).encode());

        let inputs = extract(&sp1_register());
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].verifier, index::<SettlementSp1Pallet>());
        assert_eq!(inputs[0].op, PrecheckOp::RegisterVk);
    });
}

#[test]
fn extract_nested_calls() {
    test().execute_with(|| {
        let sudo = RuntimeCall::Sudo(pallet_sudo::Call::sudo {
            call: Box::new(sp1_register()),
        });
        let multisig = RuntimeCall::Multisig(pallet_multisig::Call::as_multi_threshold_1 {
            other_signatories: vec![AccountId32::new([1; 32])],
            call: Box::new(sudo),
        });
        let proxy = RuntimeCall::Proxy(pallet_proxy::Call::proxy {
            real: MultiAddress::Id(AccountId32::new([2; 32])),
            force_proxy_type: None,
            call: Box::new(multisig),
        });
        let call = RuntimeCall::Utility(pallet_utility::Call::batch_all {
            calls: vec![risc0_submit(), proxy, risc0_submit()],
        });

        let verifiers = extract(&call)
            .into_iter()
            .map(|i| i.verifier)
            .collect::<Vec<_>>();
        assert_eq!(
            verifiers,
            vec![
                index::<SettlementRisc0Pallet>(),
                index::<SettlementSp1Pallet>(),
                index::<SettlementRisc0Pallet>()
            ]
        );
    });
}

#[test]
fn fail_on_a_vk_hash_that_is_not_registered() {
    test().execute_with(|| {
        let submit = sp1_submit_by_hash(sp1_vk_hash());
        assert_eq!(try_extract(&submit), unknown_sp1_vk());
        assert_eq!(
            try_extract(&batch(vec![risc0_submit(), submit.clone()])),
            unknown_sp1_vk()
        );
        // The registration must come first.
        assert_eq!(
            try_extract(&batch(vec![submit, sp1_register()])),
            unknown_sp1_vk()
        );
    });
}

#[test]
fn resolve_a_vk_hash_registered_earlier_in_the_extrinsic() {
    test().execute_with(|| {
        let sudo = RuntimeCall::Sudo(pallet_sudo::Call::sudo {
            call: Box::new(batch(vec![sp1_register()])),
        });
        let call = batch(vec![
            risc0_submit(),
            sudo,
            batch(vec![sp1_submit_by_hash(sp1_vk_hash())]),
        ]);

        let inputs = extract(&call);
        assert_eq!(inputs.len(), 3);
        assert_eq!(inputs[1].op, PrecheckOp::RegisterVk);
        assert_eq!(inputs[2].verifier, index::<SettlementSp1Pallet>());
        assert_eq!(inputs[2].op, PrecheckOp::SubmitProof { validate_vk: true });
        assert_eq!(inputs[2].vk, SP1_VK.encode());
    });
}

#[test]
fn not_resolve_a_vk_hash_registered_in_another_verifier() {
    test().execute_with(|| {
        // Same key and same encoding, but another pallet.
        let call = batch(vec![
            risc0_register(SP1_VK),
            sp1_submit_by_hash(sp1_vk_hash()),
        ]);
        assert_eq!(try_extract(&call), unknown_sp1_vk());
    });
}

#[test]
fn extract_deeply_nested_calls() {
    test().execute_with(|| {
        let nested = (0..32).fold(risc0_submit(), |call, _| batch(vec![call]));
        assert_eq!(extract(&nested).len(), 1);
    });
}

#[test]
fn not_extract_from_disabled_verifier() {
    test().execute_with(|| {
        pallet_verifiers::Disabled::<Runtime, pallet_risc0_verifier::Risc0<Runtime>>::put(true);
        assert_eq!(extract(&risc0_submit()), vec![]);
    });
}

#[test]
fn ship_the_tee_state() {
    let mut ext = test();
    let input = ext.execute_with(|| {
        pallet_timestamp::Now::<Runtime>::put(TEE_NOW);
        pallet_crl::Revoked::<Runtime>::insert(tee_ca(), BoundedVec::default());

        let inputs = extract(&tee_submit());
        assert_eq!(inputs.len(), 1);
        let state = &inputs[0].state;
        assert!(state.contains(&(
            pallet_timestamp::Now::<Runtime>::hashed_key().to_vec(),
            TEE_NOW.encode()
        )));
        assert!(state.contains(&(
            pallet_crl::Revoked::<Runtime>::hashed_key_for(tee_ca()),
            pallet_crl::Revoked::<Runtime>::get(tee_ca())
                .unwrap()
                .encode()
        )));
        inputs[0].clone()
    });

    // The job runs against the shipped state only, as in the sandbox.
    let run_sandboxed = |input: &PrecheckInput| {
        sp_io::TestExternalities::new(sp_runtime::Storage {
            top: input.state.iter().cloned().collect(),
            children_default: Default::default(),
        })
        .execute_with(|| verify(input))
    };
    assert_eq!(run_sandboxed(&input), Ok(()));
    let without_state = PrecheckInput {
        state: vec![],
        ..input
    };
    assert_eq!(run_sandboxed(&without_state), Err(PrecheckError::Rejected));
}

#[test]
fn verify_routes_by_pallet_index() {
    test().execute_with(|| {
        let mut input = extract(&risc0_submit()).remove(0);
        input.verifier = 0;
        assert_eq!(verify(&input), Err(PrecheckError::UnknownVerifier));
        input.verifier = index::<SettlementRisc0Pallet>();
        input.vk = vec![1, 2, 3];
        assert_eq!(verify(&input), Err(PrecheckError::Decode));
    });
}

#[test]
fn verify_agrees_with_dispatch() {
    test().execute_with(|| {
        let input = extract(&risc0_submit()).remove(0);
        assert_eq!(verify(&input), Err(PrecheckError::Rejected));
        assert!(SettlementRisc0Pallet::submit_proof(
            RuntimeOrigin::signed(AccountId32::new([0; 32])),
            VkOrHash::from_vk(H256::repeat_byte(1)),
            Box::new(pallet_risc0_verifier::Proof::V2_1(vec![])),
            Box::new(vec![]),
            None,
        )
        .is_err());
    });
}

#[test]
fn every_verifier_pallet_is_prechecked() {
    let mut verifiers = RuntimeCall::get_module_names()
        .iter()
        .copied()
        .filter(|m| {
            let calls = RuntimeCall::get_call_names(m);
            calls.contains(&"submit_proof") && calls.contains(&"register_vk")
        })
        .collect::<Vec<_>>();
    let mut listed = verifier_names();
    verifiers.sort_unstable();
    listed.sort_unstable();
    assert_eq!(
        listed, verifiers,
        "update `for_each_verifier` in runtime/zkverify/src/precheck.rs"
    );
}
