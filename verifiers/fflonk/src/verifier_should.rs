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

#![cfg(test)]

use sp_core::U256;

use super::*;
include!("resources.rs");

#[test]
fn verify_valid_proof() {
    let vk = fflonk_key();

    assert!(Fflonk::verify_proof(&vk, &VALID_PROOF, &VALID_PUBS).is_ok());
}

#[test]
fn return_the_same_bytes_as_public_inputs() {
    // We use some other bytes to be sure that the pubs are not hardcoded
    let data: [u8; 32] = VALID_PROOF[0..32].try_into().unwrap();
    assert_eq!(Fflonk::pubs_bytes(&data).as_ref(), &data);
}

#[test]
fn validate_valid_vk() {
    let vk = fflonk_key();
    assert!(Fflonk::validate_vk(&vk).is_ok())
}

/// The vk hash is the keccak of the SCALE encoded `Vk`: it must not change, since registered keys
/// and statements already reference it.
#[test]
fn keep_the_vk_hash_stable() {
    let vk = fflonk_key();

    assert_eq!(codec::Encode::encode(&vk).len(), 513);
    assert_eq!(
        Fflonk::vk_hash(&vk),
        sp_core::H256(hex_literal::hex!(
            "6fc9745758412a2fd89c21be8542239c860a076620d44a8c7ee933539c0581f7"
        ))
    );
}

#[test]
fn reject_malformed_vk() {
    let mut vk = fflonk_key();

    *vk.mut_c0_x() = U256::zero();

    assert_eq!(
        Fflonk::validate_vk(&vk),
        Err(VerifyError::InvalidVerificationKey)
    );
}

mod reject_vk_with_a_non_canonical_scalar {
    use super::*;

    /// The BN254 scalar field order `r`.
    fn r() -> U256 {
        U256::from_big_endian(&hex_literal::hex!(
            "30644e72e131a029b85045b68181585d2833e84879b9709143e1f593f0000001"
        ))
    }

    /// `v + r` is the same field element as `v` but a different encoding, and so a different
    /// vk hash: it must be rejected both on registration and on verification.
    fn assert_rejected(vk: crate::vk::Vk) {
        assert_eq!(
            Fflonk::validate_vk(&vk),
            Err(VerifyError::InvalidVerificationKey)
        );
        assert_eq!(
            Fflonk::verify_proof(&vk, &VALID_PROOF, &VALID_PUBS),
            Err(VerifyError::InvalidVerificationKey)
        );
    }

    fn with_scalar_plus_r(index: usize) {
        let mut vk = fflonk_key();
        let scalar = vk.mut_scalars().into_iter().nth(index).unwrap();
        *scalar = *scalar + r();

        assert_rejected(vk);
    }

    #[test]
    fn k1() {
        with_scalar_plus_r(0)
    }

    #[test]
    fn k2() {
        with_scalar_plus_r(1)
    }

    #[test]
    fn w() {
        with_scalar_plus_r(2)
    }

    #[test]
    fn w3() {
        with_scalar_plus_r(3)
    }

    #[test]
    fn w4() {
        with_scalar_plus_r(4)
    }

    #[test]
    fn w8() {
        with_scalar_plus_r(5)
    }

    #[test]
    fn wr() {
        with_scalar_plus_r(6)
    }

    #[test]
    fn all_of_them() {
        let mut vk = fflonk_key();
        let r = r();
        for scalar in vk.mut_scalars() {
            *scalar = *scalar + r;
        }

        assert_rejected(vk);
    }

    #[test]
    fn equal_to_r() {
        let mut vk = fflonk_key();
        *vk.mut_k1() = r();

        assert_rejected(vk);
    }

    #[test]
    fn but_accept_the_largest_canonical_one() {
        let mut vk = fflonk_key();
        *vk.mut_k1() = r() - U256::one();

        // A canonical but wrong value: the key is well formed, the proof just doesn't verify
        assert_eq!(Fflonk::validate_vk(&vk), Ok(()));
        assert_eq!(
            Fflonk::verify_proof(&vk, &VALID_PROOF, &VALID_PUBS),
            Err(VerifyError::VerifyError)
        );
    }
}

mod reject {

    use super::*;

    /// `v + k*r` is the same field element as `v` but a different statement.
    #[test]
    fn non_canonical_pubs() {
        let vk = fflonk_key();
        let r = U256::from_big_endian(&hex_literal::hex!(
            "30644e72e131a029b85045b68181585d2833e84879b9709143e1f593f0000001"
        ));
        let valid = U256::from_big_endian(&VALID_PUBS);
        let mut k = 1;
        while let Some(value) = r
            .checked_mul(U256::from(k))
            .and_then(|kr| kr.checked_add(valid))
        {
            assert_eq!(
                Fflonk::verify_proof(&vk, &VALID_PROOF, &value.to_big_endian()),
                Err(VerifyError::InvalidInput),
                "pubs + {k}*r"
            );
            k += 1;
        }
        assert!(k > 1);
    }

    #[test]
    fn pubs_equal_to_r_or_above() {
        let vk = fflonk_key();
        let r =
            hex_literal::hex!("30644e72e131a029b85045b68181585d2833e84879b9709143e1f593f0000001");

        for pubs in [r, [0xff; 32]] {
            assert_eq!(
                Fflonk::verify_proof(&vk, &VALID_PROOF, &pubs),
                Err(VerifyError::InvalidInput)
            );
        }
    }

    /// The largest canonical value is well formed: it's just not the statement this proof is for.
    #[test]
    fn not_the_largest_canonical_pubs() {
        let vk = fflonk_key();
        let r_minus_one =
            hex_literal::hex!("30644e72e131a029b85045b68181585d2833e84879b9709143e1f593f0000000");

        assert_eq!(
            Fflonk::verify_proof(&vk, &VALID_PROOF, &r_minus_one),
            Err(VerifyError::VerifyError)
        );
    }

    #[test]
    fn invalid_pubs() {
        let vk = fflonk_key();
        let mut invalid_pubs = VALID_PUBS;
        invalid_pubs[0] = invalid_pubs[0].wrapping_add(1);

        assert_eq!(
            Fflonk::verify_proof(&vk, &VALID_PROOF, &invalid_pubs),
            Err(VerifyError::VerifyError)
        );
    }

    #[test]
    fn invalid_proof() {
        let vk = fflonk_key();
        let mut invalid_proof: Proof = VALID_PROOF;
        // last byte changed from '0x06' to '0x00' (public inputs)
        invalid_proof[invalid_proof.len() - 1] = 0x00;

        assert_eq!(
            Fflonk::verify_proof(&vk, &invalid_proof, &VALID_PUBS),
            Err(VerifyError::VerifyError)
        );
    }

    #[test]
    fn reject_malformed_proof() {
        let vk = fflonk_key();
        let mut malformed_proof: Proof = VALID_PROOF;
        // first byte changed from '0x17' to '0x07' (raw proof data)
        malformed_proof[0] = 0x07;

        assert_eq!(
            Fflonk::verify_proof(&vk, &malformed_proof, &VALID_PUBS),
            Err(VerifyError::InvalidProofData)
        );
    }
}
