// Copyright 2026, Horizen Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// 	http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Types used by the node-side sandboxed proof pre-check.
//!
//! The node extracts the verification work contained in an extrinsic (see
//! [`crate::Pallet::precheck_extract`]) and runs it (see [`crate::Pallet::precheck_run`]) in a
//! separate process with a wall-clock limit before admitting the extrinsic in the transaction
//! pool. Nothing here is used during block execution.
//!
//! The extracted [`PrecheckWork`] carries the data that more jobs can share, the verification
//! keys and the storage entries, only once: its size can't grow faster than the length of the
//! extrinsic, plus the distinct registered keys that the extrinsic references. Each job is run
//! as a self-contained [`PrecheckInput`], built by [`PrecheckWork::input`].

use alloc::vec::Vec;
use codec::{Decode, DecodeAll, Encode};
use scale_info::TypeInfo;
use sp_core::H256;

/// The verification work to pre-check.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, TypeInfo)]
pub enum PrecheckOp {
    /// `register_vk`: validate the verification key.
    RegisterVk,
    /// `submit_proof`: verify the proof, and validate the key first if it was provided inline.
    SubmitProof {
        /// The key was provided inline, so `submit_proof` also validates it.
        validate_vk: bool,
    },
}

/// Where a `submit_proof` takes its verification key from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrecheckVk {
    /// The SCALE encoded key, provided inline.
    Inline(Vec<u8>),
    /// The hash of a registered key, in the state or earlier in the same extrinsic.
    Hash(H256),
}

/// The verification work of a verifier call, before its key is resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrecheckCall {
    /// `register_vk`, with the SCALE encoded key.
    RegisterVk {
        /// The SCALE encoded key.
        vk: Vec<u8>,
    },
    /// `submit_proof`.
    SubmitProof {
        /// The key.
        vk: PrecheckVk,
        /// The SCALE encoded proof.
        proof: Vec<u8>,
        /// The SCALE encoded public inputs.
        pubs: Vec<u8>,
    },
}

/// A verification job of a [`PrecheckWork`]: it references its key in [`PrecheckWork::vks`].
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, TypeInfo)]
pub struct PrecheckJob {
    /// The index of the verifier pallet in the runtime.
    pub verifier: u8,
    /// The work to do.
    pub op: PrecheckOp,
    /// The index of the key in [`PrecheckWork::vks`].
    pub vk: u32,
    /// The SCALE encoded proof (empty for [`PrecheckOp::RegisterVk`]).
    pub proof: Vec<u8>,
    /// The SCALE encoded public inputs (empty for [`PrecheckOp::RegisterVk`]).
    pub pubs: Vec<u8>,
}

/// The verification work of an extrinsic, with the data shared by its jobs carried once.
#[derive(Debug, Clone, Default, PartialEq, Eq, Encode, Decode, TypeInfo)]
pub struct PrecheckWork {
    /// The SCALE encoded verification keys, each one once.
    pub vks: Vec<Vec<u8>>,
    /// The raw storage entries read by the verifiers, each one once.
    pub state: Vec<(Vec<u8>, Vec<u8>)>,
    /// The jobs, in dispatch order.
    pub jobs: Vec<PrecheckJob>,
}

impl PrecheckWork {
    /// The self-contained input to run `job` with, carrying the whole state. `None` if its key
    /// is not in [`Self::vks`].
    pub fn input(&self, job: &PrecheckJob) -> Option<PrecheckInput> {
        Some(PrecheckInput {
            verifier: job.verifier,
            op: job.op.clone(),
            vk: self.vks.get(usize::try_from(job.vk).ok()?)?.clone(),
            proof: job.proof.clone(),
            pubs: job.pubs.clone(),
            state: self.state.clone(),
        })
    }
}

/// A self-contained verification job: it carries everything needed to run it without access to
/// the chain state.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, TypeInfo)]
pub struct PrecheckInput {
    /// The index of the verifier pallet in the runtime.
    pub verifier: u8,
    /// The work to do.
    pub op: PrecheckOp,
    /// The SCALE encoded verification key.
    pub vk: Vec<u8>,
    /// The SCALE encoded proof (empty for [`PrecheckOp::RegisterVk`]).
    pub proof: Vec<u8>,
    /// The SCALE encoded public inputs (empty for [`PrecheckOp::RegisterVk`]).
    pub pubs: Vec<u8>,
    /// The raw storage entries read by the verifier, if any.
    pub state: Vec<(Vec<u8>, Vec<u8>)>,
}

/// Why the verification work of an extrinsic cannot be collected.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, TypeInfo)]
pub enum ExtractError {
    /// A `submit_proof` references a verification key that is neither registered in the state
    /// nor registered earlier in the same extrinsic. It could still be registered by another
    /// extrinsic of the same block, so the proof cannot be pre-checked: the node must not admit
    /// the extrinsic until the key is registered.
    UnknownVk {
        /// The index of the verifier pallet in the runtime.
        verifier: u8,
        /// The hash of the missing verification key.
        hash: H256,
    },
}

/// Why a pre-check job failed. Every variant means that the extrinsic would fail at dispatch too.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, TypeInfo)]
pub enum PrecheckError {
    /// No verifier pallet with the given index.
    UnknownVerifier,
    /// The verification key, the proof or the public inputs cannot be decoded.
    Decode,
    /// The verifier rejected the job.
    Rejected,
}

/// Decode a SCALE encoded part of a job.
pub(crate) fn decode<D: DecodeAll>(mut bytes: &[u8]) -> Result<D, PrecheckError> {
    D::decode_all(&mut bytes).map_err(|_| PrecheckError::Decode)
}
