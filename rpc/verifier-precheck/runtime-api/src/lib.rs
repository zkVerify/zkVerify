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

//! Runtime API used by the node to run the verification work contained in an extrinsic in a
//! sandbox, with a wall-clock limit, before admitting it in the transaction pool.
//!
//! - [`VerifierPrecheckApi::extract`] runs in the node against the chain state and collects the
//!   [`PrecheckWork`] of an extrinsic, which carries the keys and the storage entries once.
//! - [`VerifierPrecheckApi::verify`] runs in a separate worker process, without any chain state
//!   but the storage entries of the work: each job is run as a [`PrecheckInput`], built by
//!   [`PrecheckWork::input`], on a state made of [`PrecheckWork::state`] only.

#![cfg_attr(not(feature = "std"), no_std)]

pub use pallet_verifiers::precheck::{
    ExtractError, PrecheckError, PrecheckInput, PrecheckJob, PrecheckOp, PrecheckWork,
};

/// The name of the runtime function that implements [`VerifierPrecheckApi::verify`].
pub const VERIFY_METHOD: &str = "VerifierPrecheckApi_verify";

/// `InvalidTransaction::Custom` code used when the pre-check exceeds its time limit or crashes.
pub const PRECHECK_TIMEOUT: u8 = 200;
/// `InvalidTransaction::Custom` code used when the pre-check traps.
pub const PRECHECK_TRAPPED: u8 = 201;
/// `UnknownTransaction::Custom` code used when the pre-check is overloaded: the extrinsic is
/// dropped without being banned, so it can be submitted again later.
pub const PRECHECK_BUSY: u8 = 202;
/// `UnknownTransaction::Custom` code used when a proof references a verification key that is
/// not registered yet: the extrinsic is dropped without being banned, so it can be submitted
/// again once the key is registered.
pub const PRECHECK_UNKNOWN_VK: u8 = 203;
/// `UnknownTransaction::Custom` code used when `extract` fails to run: the extrinsic can cause
/// it (e.g. by running the runtime out of heap), so it's not admitted without a pre-check, but
/// it's dropped without being banned, since the cause can also be unrelated to the extrinsic.
pub const PRECHECK_EXTRACT_FAILED: u8 = 204;

sp_api::decl_runtime_apis! {
    #[api_version(1)]
    pub trait VerifierPrecheckApi {
        /// Collect the verification work contained in the extrinsic, also when nested in
        /// batch, proxy, multisig or sudo calls. No jobs if there is nothing to verify.
        ///
        /// Fails if a proof references a verification key that is neither registered in the
        /// state nor registered earlier in the same extrinsic: the extrinsic must not be
        /// admitted, because the key can be registered later and the proof would then be
        /// verified without having been pre-checked.
        ///
        /// Call it only on an extrinsic that passed `TaggedTransactionQueue::validate_transaction`:
        /// the runtime API arguments are decoded without a depth limit, and the walk into the
        /// nested calls relies on `frame_support::MAX_EXTRINSIC_DEPTH` being already enforced.
        fn extract(xt: Block::Extrinsic) -> Result<PrecheckWork, ExtractError>;

        /// Run a job of the work returned by `extract`, built by [`PrecheckWork::input`]. The
        /// caller runs it on a state made of [`PrecheckWork::state`] only: it must not depend
        /// on anything else.
        fn verify(input: PrecheckInput) -> Result<(), PrecheckError>;
    }
}
