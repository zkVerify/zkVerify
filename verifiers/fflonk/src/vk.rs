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

use codec::{Decode, DecodeWithMemTracking, Encode, MaxEncodedLen};
use scale_info::TypeInfo;
use sp_core::U256;
#[derive(
    Clone, Debug, Encode, Decode, DecodeWithMemTracking, PartialEq, TypeInfo, MaxEncodedLen,
)]
pub struct Fr(pub U256);
#[derive(
    Clone, Debug, Encode, Decode, DecodeWithMemTracking, PartialEq, TypeInfo, MaxEncodedLen,
)]
pub struct Fq(pub U256);
#[derive(
    Clone, Debug, Encode, Decode, DecodeWithMemTracking, PartialEq, TypeInfo, MaxEncodedLen,
)]
pub struct Fq2(pub Fq, pub Fq);
#[derive(
    Clone, Debug, Encode, Decode, DecodeWithMemTracking, PartialEq, TypeInfo, MaxEncodedLen,
)]
pub struct G1(pub Fq, pub Fq, pub Fq);
#[derive(
    Clone, Debug, Encode, Decode, DecodeWithMemTracking, PartialEq, TypeInfo, MaxEncodedLen,
)]
pub struct G2(pub Fq2, pub Fq2, pub Fq2);

#[derive(
    Clone, Debug, Encode, Decode, DecodeWithMemTracking, PartialEq, TypeInfo, MaxEncodedLen,
)]
pub struct Vk {
    pub power: u8,
    pub k1: Fr,
    pub k2: Fr,
    pub w: Fr,
    pub w3: Fr,
    pub w4: Fr,
    pub w8: Fr,
    pub wr: Fr,
    pub x2: G2,
    pub c0: G1,
}

// The SCALE layout above is what zkVerify hashes to compute the vk hash: it must not change.
// `fflonk_verifier` rejects any scalar >= r or coordinate >= q instead of reducing it, so `v` and
// `v + r` can't be registered as two keys with different hashes. Likewise `x2` and `c0` are
// Jacobian `(x, y, z)` triples but must be affine, `z == 1` (`Fq2(1, 0)` for `x2`): any other `z`
// is another encoding, and so another hash, of the same point, and `z == 0` is the point at
// infinity. A key with `z != 1` is rejected.

impl From<&Vk> for fflonk_verifier::RawVerificationKey {
    fn from(vk: &Vk) -> Self {
        let fq2 = |v: &Fq2| [v.0 .0.to_big_endian(), v.1 .0.to_big_endian()];
        Self {
            power: vk.power,
            k1: vk.k1.0.to_big_endian(),
            k2: vk.k2.0.to_big_endian(),
            w: vk.w.0.to_big_endian(),
            w3: vk.w3.0.to_big_endian(),
            w4: vk.w4.0.to_big_endian(),
            w8: vk.w8.0.to_big_endian(),
            wr: vk.wr.0.to_big_endian(),
            x2: [fq2(&vk.x2.0), fq2(&vk.x2.1), fq2(&vk.x2.2)],
            c0: [
                vk.c0.0 .0.to_big_endian(),
                vk.c0.1 .0.to_big_endian(),
                vk.c0.2 .0.to_big_endian(),
            ],
        }
    }
}

impl TryFrom<&Vk> for fflonk_verifier::VerificationKey {
    type Error = fflonk_verifier::VerificationKeyError;

    fn try_from(vk: &Vk) -> Result<Self, Self::Error> {
        fflonk_verifier::RawVerificationKey::from(vk).try_into()
    }
}

#[cfg(any(test, feature = "runtime-benchmarks"))]
mod test_utils {
    use super::*;

    impl From<fflonk_verifier::VerificationKey> for Vk {
        fn from(value: fflonk_verifier::VerificationKey) -> Self {
            let raw = fflonk_verifier::RawVerificationKey::from(value);
            let fr = |w: [u8; 32]| Fr(U256::from_big_endian(&w));
            let fq = |w: [u8; 32]| Fq(U256::from_big_endian(&w));
            let fq2 = |[real, imaginary]: [[u8; 32]; 2]| Fq2(fq(real), fq(imaginary));
            let [x2_x, x2_y, x2_z] = raw.x2;
            let [c0_x, c0_y, c0_z] = raw.c0;
            Self {
                power: raw.power,
                k1: fr(raw.k1),
                k2: fr(raw.k2),
                w: fr(raw.w),
                w3: fr(raw.w3),
                w4: fr(raw.w4),
                w8: fr(raw.w8),
                wr: fr(raw.wr),
                x2: G2(fq2(x2_x), fq2(x2_y), fq2(x2_z)),
                c0: G1(fq(c0_x), fq(c0_y), fq(c0_z)),
            }
        }
    }

    impl AsMut<U256> for Fr {
        fn as_mut(&mut self) -> &mut U256 {
            &mut self.0
        }
    }

    impl AsMut<U256> for Fq {
        fn as_mut(&mut self) -> &mut U256 {
            &mut self.0
        }
    }

    impl Vk {
        pub fn mut_k1(&mut self) -> &mut U256 {
            self.k1.as_mut()
        }
        pub fn mut_scalars(&mut self) -> [&mut U256; 7] {
            [
                self.k1.as_mut(),
                self.k2.as_mut(),
                self.w.as_mut(),
                self.w3.as_mut(),
                self.w4.as_mut(),
                self.w8.as_mut(),
                self.wr.as_mut(),
            ]
        }
        pub fn mut_x2_x_real(&mut self) -> &mut U256 {
            &mut self.x2.0 .0 .0
        }
        pub fn mut_c0_x(&mut self) -> &mut U256 {
            &mut self.c0.0 .0
        }
    }
}
