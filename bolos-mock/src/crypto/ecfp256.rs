/*******************************************************************************
 *   (c) 2022 Zondax AG
 *
 *  Licensed under the Apache License, Version 2.0 (the "License");
 *  you may not use this file except in compliance with the License.
 *  You may obtain a copy of the License at
 *
 *      http://www.apache.org/licenses/LICENSE-2.0
 *
 *  Unless required by applicable law or agreed to in writing, software
 *  distributed under the License is distributed on an "AS IS" BASIS,
 *  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 *  See the License for the specific language governing permissions and
 *  limitations under the License.
 ********************************************************************************/
use bolos_common::hash::HasherId;
use core::mem::MaybeUninit;

use crate::Error;

use super::{bip32::BIP32Path, Curve, Mode, CHAIN_CODE_LEN};

pub use enumflags2::BitFlags;

/// Returned when a caller-provided output buffer is too small
///
/// On device this is `CX_INVALID_PARAMETER_SIZE`, which doesn't fit
/// the mock's `u16` error code, so `EXCEPTION_OVERFLOW` is used instead
const BUFFER_TOO_SMALL: u16 = 0x7;

#[enumflags2::bitflags]
#[repr(u8)]
#[derive(Clone, Copy, PartialEq)]
#[cfg_attr(test, derive(Debug))]
pub enum ECCInfo {
    /// Tells wheter the Y component as even (0) or odd (1)
    ParityOdd,
    /// Tells wheter the X component was greater than the curve order
    XGTn,
}

#[derive(Clone, Copy)]
pub struct PublicKey {
    curve: Curve,
    len: usize,
    data: [u8; 65],
}

impl PublicKey {
    pub fn compress(&mut self) -> Result<(), Error> {
        match self.curve {
            Curve::Secp256K1 => {
                let point = k256::Sec1Point::from_bytes(&self.data[..self.len]).unwrap();
                let compressed = point.compress();

                self.len = 33;
                self.data[..33].copy_from_slice(compressed.as_ref());
                Ok(())
            }
            Curve::Secp256R1 => {
                let point = p256::Sec1Point::from_bytes(&self.data[..self.len]).unwrap();
                let compressed = point.compress();

                self.len = 33;
                self.data[..33].copy_from_slice(compressed.as_ref());
                Ok(())
            }
            _ => Ok(()),
        }
    }

    pub fn curve(&self) -> Curve {
        self.curve
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl AsRef<[u8]> for PublicKey {
    fn as_ref(&self) -> &[u8] {
        &self.data[..self.len]
    }
}

pub struct SecretKey<const B: usize> {
    curve: Curve,
    bytes: [u8; 32],
}

impl<const B: usize> SecretKey<B> {
    /// RNG seeded with the path, so a path always gets the same key
    fn rng(path: BIP32Path<B>) -> rand_chacha::ChaCha8Rng {
        use rand_chacha::rand_core::SeedableRng;

        let mut seed = [0u8; 32];
        for (chunk, c) in seed.chunks_exact_mut(4).zip(path.components()) {
            chunk.copy_from_slice(&c.to_ne_bytes());
        }

        rand_chacha::ChaCha8Rng::from_seed(seed)
    }

    pub fn new(_: Mode, curve: Curve, path: BIP32Path<B>) -> Self {
        use rand_chacha::rand_core::RngCore;

        let mut rng = Self::rng(path);
        let mut bytes = [0u8; 32];

        //draw 32 bytes at a time until they are a valid secret for the curve
        //
        //the secret is taken straight from the RNG rather than from the curve
        //crates' own key generation, so the keys don't change with their version
        loop {
            rng.fill_bytes(&mut bytes);

            let valid = match curve {
                Curve::Secp256K1 => k256::ecdsa::SigningKey::from_slice(&bytes).is_ok(),
                Curve::Secp256R1 => p256::ecdsa::SigningKey::from_slice(&bytes).is_ok(),
                Curve::Ed25519 => true,
                Curve::Stark256 => {
                    panic!("invalid curve passed to ecfp256 new")
                }
            };

            if valid {
                break;
            }
        }

        Self { curve, bytes }
    }

    pub const fn curve(&self) -> Curve {
        self.curve
    }

    pub fn public(&self) -> Result<PublicKey, Error> {
        let (data, len) = match self.curve {
            Curve::Secp256K1 => {
                let secret = k256::ecdsa::SigningKey::from_slice(&self.bytes[..]).unwrap();

                let public = secret.verifying_key();
                //when we encode we don't compress the point right away
                let uncompressed_point = public.to_sec1_point(false);
                let uncompressed_point = uncompressed_point.as_bytes();

                let mut bytes = [0; 65];
                bytes[..uncompressed_point.len()].copy_from_slice(uncompressed_point);

                (bytes, uncompressed_point.len())
            }
            Curve::Secp256R1 => {
                let secret = p256::ecdsa::SigningKey::from_slice(&self.bytes[..]).unwrap();

                let public = secret.verifying_key();
                //when we encode we don't compress the point right away
                let uncompressed_point = public.to_sec1_point(false);
                let uncompressed_point = uncompressed_point.as_ref();

                let mut bytes = [0; 65];
                bytes[..uncompressed_point.len()].copy_from_slice(uncompressed_point);

                (bytes, uncompressed_point.len())
            }
            Curve::Ed25519 => {
                let secret = ed25519_dalek::SigningKey::from_bytes(&self.bytes);
                let public = secret.verifying_key();
                let mut bytes = [0; 65];
                bytes[..32].copy_from_slice(public.as_bytes());
                (bytes, 32)
            }
            _ => unreachable!(),
        };

        Ok(PublicKey {
            curve: self.curve,
            data,
            len,
        })
    }

    pub fn public_into(
        &self,
        _: Option<&mut [u8; CHAIN_CODE_LEN]>,
        out: &mut MaybeUninit<PublicKey>,
    ) -> Result<(), Error> {
        let pk = self.public()?;

        *out = MaybeUninit::new(pk);

        Ok(())
    }

    /// Signs the given data, writing the signature into `out`
    ///
    /// Like on device, `out` must be able to hold the largest signature for the curve
    /// (the DER encoding for ECDSA, `R || S` for EdDSA), otherwise an error
    /// is returned and `out` is left untouched
    pub fn sign<H>(&self, data: &[u8], out: &mut [u8]) -> Result<(BitFlags<ECCInfo>, usize), Error>
    where
        H: HasherId,
        H::Id: Into<u8>,
    {
        let max_sig_len = match self.curve {
            //largest DER signature for a 32 bytes domain
            Curve::Secp256K1 | Curve::Secp256R1 => 6 + 2 * (32 + 1),
            Curve::Ed25519 => 64,
            _ => unreachable!(),
        };

        if out.len() < max_sig_len {
            return Err(Error::from(BUFFER_TOO_SMALL));
        }

        match self.curve {
            Curve::Secp256K1 => {
                use k256::ecdsa::{signature::Signer, Signature};

                let secret = k256::ecdsa::SigningKey::from_slice(&self.bytes[..]).unwrap();

                let sig: Signature = secret.sign(data);
                let sig = sig.to_der();
                let sig = sig.as_ref();

                out[..sig.len()].copy_from_slice(sig);
                Ok((Default::default(), sig.len()))
            }
            Curve::Secp256R1 => {
                use p256::ecdsa::{signature::Signer, Signature};

                let secret = p256::ecdsa::SigningKey::from_slice(&self.bytes[..]).unwrap();
                let sig: Signature = secret.sign(data);
                let sig = sig.to_der();
                let sig = sig.as_ref();

                out[..sig.len()].copy_from_slice(sig);
                Ok((Default::default(), sig.len()))
            }
            Curve::Ed25519 => {
                use ed25519_dalek::Signer;
                let secret = ed25519_dalek::SigningKey::from_bytes(&self.bytes);
                let sig = secret.sign(data);
                out[..64].copy_from_slice(&sig.to_bytes()[..]);
                Ok((Default::default(), 64))
            }
            _ => unreachable!(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{errors::SyscallError, hash::Sha256};

    const MSG: &[u8] = b"zondax";

    fn sk(curve: Curve) -> SecretKey<5> {
        let path = BIP32Path::new([0x8000_002c, 0x8000_0000, 0x8000_0000, 0, 0]).unwrap();
        SecretKey::new(Mode::BIP32, curve, path)
    }

    fn assert_too_small(curve: Curve, len: usize) {
        let mut out = std::vec![0xAA; len];
        let r = sk(curve).sign::<Sha256>(MSG, &mut out);

        assert!(matches!(r, Err(SyscallError::Code(BUFFER_TOO_SMALL))));
        //nothing should have been written
        assert!(out.iter().all(|&b| b == 0xAA));
    }

    fn sign_len(curve: Curve, len: usize) -> usize {
        let mut out = std::vec![0; len];
        let (_, sig_len) = sk(curve).sign::<Sha256>(MSG, &mut out).unwrap();

        sig_len
    }

    #[test]
    fn sign_rejects_undersized_buffer() {
        for curve in [Curve::Secp256K1, Curve::Secp256R1] {
            assert_too_small(curve, 0);
            assert_too_small(curve, 64);
            assert_too_small(curve, 71);
        }

        assert_too_small(Curve::Ed25519, 0);
        assert_too_small(Curve::Ed25519, 32);
        assert_too_small(Curve::Ed25519, 63);
    }

    #[test]
    //actual signing is too slow under miri
    #[cfg_attr(miri, ignore)]
    fn sign_accepts_exact_and_oversized_buffer() {
        for curve in [Curve::Secp256K1, Curve::Secp256R1] {
            assert!(sign_len(curve, 72) <= 72);
            assert!(sign_len(curve, 100) <= 72);
        }

        assert_eq!(sign_len(Curve::Ed25519, 64), 64);
        assert_eq!(sign_len(Curve::Ed25519, 100), 64);
    }

    fn hex(bytes: &[u8]) -> std::string::String {
        bytes.iter().map(|b| std::format!("{b:02x}")).collect()
    }

    #[test]
    //actual signing is too slow under miri
    #[cfg_attr(miri, ignore)]
    fn keys_and_signatures_are_stable() {
        //apps compare against keys and signatures made by this mock,
        //so they must stay the same when the crypto crates are updated
        //
        //(curve, path, public key, signature of MSG)
        let vectors: [(Curve, [u32; 5], &str, &str); 6] = [
            (
                Curve::Secp256K1,
                [0x8000_002c, 0x8000_0000, 0x8000_0000, 0, 0],
                "045f091ad499b1cfd8f87e8c6ef89f88910c51903dc31aa2e54d1940c30b478374d5402fe0d381a5a27496b55f7d0b9208beaf7957b3eee7b5842a9bff9e312acd",
                "30440220555343ce5d17c61152e97c7e7f89ae7c1ac7d315b11a43636963efe97595011b0220171d9d75904dd90a545dcddefd6c24ea5c1a517f7174dbef194674ee40d18c9c",
            ),
            (
                Curve::Secp256K1,
                [0x8000_002c, 0x8000_2328, 0x8000_0000, 0, 5],
                "04de6b36ce06e40ef3e8e5b2454b1944ea5ad77e543970304747e0a2d0d7a9dd4e5e2608cc03804695dc1f6a4107b2a23d8038d2d2ede3de5a21a559178bc0c81b",
                "3044022056baa74b8914a1635b8313ec5b9ca0da0f16945fa0d09ae9d94b191a68bec565022075733bb3d3046b5fce2bdde9959dac5c0ef416636b60d80e3cba950ecd90e6a2",
            ),
            (
                Curve::Secp256R1,
                [0x8000_002c, 0x8000_0000, 0x8000_0000, 0, 0],
                "048cb2975b8db75704cfdf76a81db4cea10bc6a579a097fa95dd4243882f4a96728ef173db338071f71f87f10914da667f504ad99f38a0b8199d2c8fa0e600b8a6",
                "304502207ca86a148a97fabad0cc0db2faaebd7c6279a127b412d8f957327262995106c7022100ba0bc7ee8e7ac0f2c3d13ce15fa5b23cbf56c59f392f393e928059208710a14f",
            ),
            (
                Curve::Secp256R1,
                [0x8000_002c, 0x8000_2328, 0x8000_0000, 0, 5],
                "04cbdce8636be627509315287d3f75e9e35a1d7dafcad919a02c1358f83ff3ba0e74ef23e73e524e460abe03cf146d42f8025f04262e2d49321e8b741d6bee1970",
                "304402203625b41e68faea0b0490bbfe28ddd20c65c62c575c024b1bcdd4a317be54cf8502206ef4d38743c880a58f0e8eec5325d742d0bb5a22b4658a2442da72ce76682199",
            ),
            (
                Curve::Ed25519,
                [0x8000_002c, 0x8000_0000, 0x8000_0000, 0, 0],
                "4dc157a747234d5ef36dd0072a053375e74f9f94a77a730ba602839e0f45368f",
                "19416702c5e366cd5dfc7ac5d1a28ddc99eaf54f27dc874813d461aa3f22a6ad2f90364ba9eec85fd06958bb663ca3fa824f9f08401f0ef940d9faf19a68fa08",
            ),
            (
                Curve::Ed25519,
                [0x8000_002c, 0x8000_2328, 0x8000_0000, 0, 5],
                "a96f9f089a1d4d332c6eb78f5d02db1b12b7831640233b475666216a27111284",
                "e61f4b620cb9b5e24de9e0e5a0b61a20d5e44c75b0dbc75b918e1298a2bec1e823e6016fec8bab37d85b99bdd4ff48d0a5f2c6924c40a1729106cd64a54b7d01",
            ),
        ];

        for (curve, path, public, signature) in vectors {
            let sk: SecretKey<5> =
                SecretKey::new(Mode::BIP32, curve, BIP32Path::new(path).unwrap());
            assert_eq!(hex(sk.public().unwrap().as_ref()), public);

            let mut out = [0; 100];
            let (_, len) = sk.sign::<Sha256>(MSG, &mut out).unwrap();
            assert_eq!(hex(&out[..len]), signature);
        }
    }
}
