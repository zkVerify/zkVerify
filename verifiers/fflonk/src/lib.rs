// Copyright 2024-2026, Horizen Labs, Inc.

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

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

use alloc::borrow::Cow;
use core::marker::PhantomData;
use frame_support::weights::Weight;
use pallet_verifiers::traits::{Verifier, VerifyError};

pub mod benchmarking;
mod verifier_should;
pub mod vk;
mod weight;

pub const PUBS_SIZE: usize = 32;
pub const PROOF_SIZE: usize = 24 * 32;
pub type Pubs = [u8; PUBS_SIZE];
pub type Proof = [u8; PROOF_SIZE];
pub use weight::WeightInfo;

#[pallet_verifiers::verifier]
pub struct Fflonk;

impl Verifier for Fflonk {
    type Proof = Proof;

    type Pubs = Pubs;

    type Vk = vk::Vk;

    fn hash_context_data() -> &'static [u8] {
        b"fflonk"
    }

    fn verify_proof(
        vk: &Self::Vk,
        raw_proof: &Self::Proof,
        raw_pubs: &Self::Pubs,
    ) -> Result<Option<Weight>, VerifyError> {
        // Every key reaching here passed `validate_vk` (on registration or inline submission): skip
        // its costly point checks, but keep rejecting any scalar >= r or coordinate >= q.
        let vk = fflonk_verifier::VerificationKey::try_from_validated(&vk.into())
            .map_err(|e| log::debug!("Invalid Vk: {e:?}"))
            .map_err(|_| VerifyError::InvalidVerificationKey)?;
        let pubs = fflonk_verifier::Public::try_from(*raw_pubs)
            .map_err(|e| log::debug!("Invalid public input: {e:?}"))
            .map_err(|_| VerifyError::InvalidInput)?;
        let proof = fflonk_verifier::Proof::try_from(raw_proof)
            .map_err(|e| log::debug!("Cannot extract raw proof data: {e:?}"))
            .map_err(|_| VerifyError::InvalidProofData)?;
        log::trace!(
            "Extracted public inputs [{:?}...{:?}] and proof data [{:?}...{:?}]",
            raw_pubs[0],
            raw_pubs[PUBS_SIZE - 1],
            raw_proof[0],
            raw_proof[PROOF_SIZE - 1]
        );

        fflonk_verifier::verify(&vk, &proof, &pubs)
            .inspect_err(|e| log::debug!("Proof verification failed: {e:?}"))
            .map_err(|_| VerifyError::VerifyError)
            .map(|_| None)
    }

    fn validate_vk(vk: &Self::Vk) -> Result<(), VerifyError> {
        fflonk_verifier::VerificationKey::try_from(vk)
            .map_err(|e| log::debug!("Invalid Vk: {e:?}"))
            .map_err(|_| VerifyError::InvalidVerificationKey)?;
        Ok(())
    }

    fn pubs_bytes(pubs: &Self::Pubs) -> Cow<'_, [u8]> {
        Cow::Borrowed(pubs)
    }
}

/// The struct to use in runtime pallet configuration to map the weight computed by this crate
/// benchmarks to the weight needed by the `pallet-verifiers`.
/// In this case the implementation doesn't depends from the kind of proof or public input and
/// the crate's benchmarks are mapped 1-1 to the `pallet-verifiers`'s one.
pub struct FflonkWeight<W: WeightInfo>(PhantomData<W>);

impl<W: WeightInfo> pallet_verifiers::WeightInfo<Fflonk> for FflonkWeight<W> {
    fn register_vk(_vk: &<Fflonk as Verifier>::Vk) -> Weight {
        W::register_vk()
    }

    fn unregister_vk() -> Weight {
        W::unregister_vk()
    }

    fn verify_proof(
        _proof: &<Fflonk as Verifier>::Proof,
        _pubs: &<Fflonk as Verifier>::Pubs,
    ) -> Weight {
        W::verify_proof()
    }

    fn get_vk() -> Weight {
        W::get_vk()
    }

    fn validate_vk(_vk: &<Fflonk as Verifier>::Vk) -> Weight {
        W::validate_vk()
    }

    fn compute_statement_hash(
        _proof: &<Fflonk as Verifier>::Proof,
        _pubs: &<Fflonk as Verifier>::Pubs,
    ) -> Weight {
        W::compute_statement_hash()
    }
}
