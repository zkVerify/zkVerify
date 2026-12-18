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
use crate::precheck::{extract as try_extract, index, verifier_names, verify};
use codec::Encode;
use frame_support::{traits::GetCallMetadata, BoundedVec};
use pallet_verifiers::VkOrHash;
use sp_core::H256;
use sp_runtime::{AccountId32, MultiAddress};
use verifier_precheck_runtime_api::{
    ExtractError, PrecheckError, PrecheckInput, PrecheckOp, PrecheckWork,
};

/// The jobs of a call whose keys are all known, as the worker runs them.
fn extract(call: &RuntimeCall) -> Vec<PrecheckInput> {
    inputs(&try_extract(call).expect("known vk"))
}

fn inputs(work: &PrecheckWork) -> Vec<PrecheckInput> {
    work.jobs
        .iter()
        .map(|job| work.input(job).expect("the key is in the work"))
        .collect()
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

fn unknown_sp1_vk() -> Result<PrecheckWork, ExtractError> {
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
        // The registration must come first.
        assert_eq!(
            try_extract(&batch(vec![submit.clone(), sp1_register()])),
            unknown_sp1_vk()
        );
        // Same key and same encoding, but registered in another pallet.
        assert_eq!(
            try_extract(&batch(vec![risc0_register(SP1_VK), submit])),
            unknown_sp1_vk()
        );
    });
}

#[test]
fn carry_a_key_registered_in_the_extrinsic_once_for_all_its_proofs() {
    test().execute_with(|| {
        let hash = sp1_vk_hash();
        // The registration is visible from the other branches of the extrinsic.
        let sudo = RuntimeCall::Sudo(pallet_sudo::Call::sudo {
            call: Box::new(batch(vec![sp1_register()])),
        });
        let call = batch(vec![
            risc0_submit(),
            sudo,
            sp1_submit_by_hash(hash),
            batch(vec![sp1_submit_by_hash(hash), sp1_submit_by_hash(hash)]),
        ]);

        let work = try_extract(&call).expect("known vk");
        assert_eq!(
            work.vks,
            vec![H256::repeat_byte(1).encode(), SP1_VK.encode()]
        );
        assert_eq!(work.jobs.len(), 5);
        assert!(work.jobs[1..].iter().all(|job| job.vk == 1));
        let inputs = inputs(&work);
        assert_eq!(inputs[1].op, PrecheckOp::RegisterVk);
        // Validated by the registration, and by every proof that uses it before it's in effect.
        assert!(inputs[2..].iter().all(|input| {
            input.verifier == index::<SettlementSp1Pallet>()
                && input.op == PrecheckOp::SubmitProof { validate_vk: true }
                && input.vk == SP1_VK.encode()
        }));
    });
}

#[test]
fn carry_a_key_in_the_state_once_for_all_its_proofs() {
    test().execute_with(|| {
        let hash = sp1_vk_hash();
        pallet_verifiers::Vks::<Runtime, pallet_sp1_verifier::Sp1<Runtime>>::insert(
            hash,
            pallet_verifiers::VkEntry::new(SP1_VK),
        );
        // Also registered in the extrinsic: the key in the state wins, as at dispatch.
        let call = batch(vec![
            sp1_register(),
            sp1_submit_by_hash(hash),
            sp1_submit_by_hash(hash),
        ]);

        let work = try_extract(&call).expect("known vk");
        assert_eq!(work.vks, vec![SP1_VK.encode(), SP1_VK.encode()]);
        assert_eq!(work.jobs[1].vk, 1);
        assert_eq!(work.jobs[2].vk, 1);
        assert!(inputs(&work)[1..]
            .iter()
            .all(|input| input.op == PrecheckOp::SubmitProof { validate_vk: false }));
    });
}

/// A TEE key, unsigned but of the largest size.
fn tee_large_vk() -> pallet_tee_verifier::Vk {
    let len = pallet_tee_verifier::MAX_VK_LENGTH as usize;
    pallet_tee_verifier::Vk::Intel {
        tcb_response: vec![0xaa; len],
        certificates: vec![0xbb; len],
    }
}

fn tee_submit_by_hash(hash: H256) -> RuntimeCall {
    RuntimeCall::SettlementTeePallet(pallet_verifiers::Call::submit_proof {
        vk_or_hash: VkOrHash::from_hash(hash),
        proof: Box::default(),
        pubs: Box::default(),
        domain_id: None,
    })
}

#[test]
fn not_grow_the_work_faster_than_the_extrinsic() {
    test().execute_with(|| {
        pallet_timestamp::Now::<Runtime>::put(TEE_NOW);
        let revoked = pallet_crl::RevokedInfo {
            issuer: vec![1; 256].try_into().unwrap(),
            serial: vec![2; 32].try_into().unwrap(),
        };
        pallet_crl::Revoked::<Runtime>::insert(
            tee_ca(),
            BoundedVec::truncate_from(vec![revoked; 100]),
        );
        use pallet_verifiers::traits::Verifier;
        let hash = pallet_tee_verifier::Tee::<Runtime>::vk_hash(&tee_large_vk());
        // Behind an `as_multi` that never dispatches it, so its weight leaves out the proofs.
        let mut calls = vec![RuntimeCall::SettlementTeePallet(
            pallet_verifiers::Call::register_vk {
                vk: Box::new(tee_large_vk()),
            },
        )];
        calls.extend((0..2_000).map(|_| tee_submit_by_hash(hash)));
        let call = RuntimeCall::Multisig(pallet_multisig::Call::as_multi {
            threshold: 2,
            other_signatories: vec![AccountId32::new([1; 32])],
            maybe_timepoint: None,
            call: Box::new(batch(calls)),
            max_weight: Default::default(),
        });

        let work = try_extract(&call).expect("known vk");
        assert_eq!(work.jobs.len(), 2_001);
        assert_eq!(work.vks.len(), 1);
        // The time and the CRL, once.
        assert_eq!(work.state.len(), 2);
        let crl = pallet_crl::Revoked::<Runtime>::get(tee_ca())
            .unwrap()
            .encoded_size();
        assert!(work.encoded_size() < call.encoded_size() + crl);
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
fn not_verify_a_job_of_an_unknown_verifier() {
    test().execute_with(|| {
        let mut input = extract(&risc0_submit()).remove(0);
        input.verifier = 0;
        assert_eq!(verify(&input), Err(PrecheckError::UnknownVerifier));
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
