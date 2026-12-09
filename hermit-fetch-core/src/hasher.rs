/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Streaming multi-hasher: one pass over the bytes computes every
//! digest a fat hash names, plus the byte count.

use sha2::Digest as _;

use crate::fathash::Blake3Digest;
use crate::fathash::DigestSet;
use crate::fathash::Sha1Digest;
use crate::fathash::Sha256Digest;
use crate::fathash::Sha512Digest;

/// Digests computed over one byte stream.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ComputedDigests {
    pub size: u64,
    pub sha256: Sha256Digest,
    pub sha512: Option<Sha512Digest>,
    pub blake3: Option<Blake3Digest>,
    pub sha1: Option<Sha1Digest>,
}

/// Computes the digests in a [`DigestSet`] (SHA-256 always) in one pass.
pub struct MultiHasher {
    size: u64,
    sha256: sha2::Sha256,
    sha512: Option<sha2::Sha512>,
    blake3: Option<blake3::Hasher>,
    sha1: Option<sha1::Sha1>,
}

impl MultiHasher {
    /// A hasher computing exactly the digests `set` names.
    pub fn for_set(set: &DigestSet) -> Self {
        MultiHasher {
            size: 0,
            sha256: sha2::Sha256::new(),
            sha512: set.sha512.map(|_| sha2::Sha512::new()),
            blake3: set.blake3.map(|_| blake3::Hasher::new()),
            sha1: set.sha1.map(|_| sha1::Sha1::new()),
        }
    }

    /// A hasher computing every supported digest.
    pub fn all() -> Self {
        MultiHasher {
            size: 0,
            sha256: sha2::Sha256::new(),
            sha512: Some(sha2::Sha512::new()),
            blake3: Some(blake3::Hasher::new()),
            sha1: Some(sha1::Sha1::new()),
        }
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.size += bytes.len() as u64;
        self.sha256.update(bytes);
        if let Some(hasher) = &mut self.sha512 {
            hasher.update(bytes);
        }
        if let Some(hasher) = &mut self.blake3 {
            hasher.update(bytes);
        }
        if let Some(hasher) = &mut self.sha1 {
            hasher.update(bytes);
        }
    }

    /// Bytes counted so far.
    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn finish(self) -> ComputedDigests {
        let mut sha256 = [0u8; 32];
        sha256.copy_from_slice(&self.sha256.finalize());
        let sha512 = self.sha512.map(|hasher| {
            let mut out = [0u8; 64];
            out.copy_from_slice(&hasher.finalize());
            Sha512Digest::from_bytes(out)
        });
        ComputedDigests {
            size: self.size,
            sha256: Sha256Digest::from_bytes(sha256),
            sha512,
            // Inherent finalize, named explicitly: with the
            // digest trait in scope (fbsource blake3 enables
            // it), bare .finalize() resolves to the by-value
            // Digest::finalize, whose GenericArray has no
            // as_bytes. blake3::Hasher::finalize returns Hash.
            blake3: self.blake3.map(|hasher| {
                Blake3Digest::from_bytes(*blake3::Hasher::finalize(&hasher).as_bytes())
            }),
            sha1: self.sha1.map(|hasher| {
                let mut out = [0u8; 20];
                out.copy_from_slice(&hasher.finalize());
                Sha1Digest::from_bytes(out)
            }),
        }
    }
}

/// Compute every supported digest over `bytes` in one pass.
pub fn compute_all(bytes: &[u8]) -> ComputedDigests {
    let mut hasher = MultiHasher::all();
    hasher.update(bytes);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_answer_vectors() {
        // NIST/FIPS-180 vectors for "" and "abc", as in detcore's digest
        // tests, plus the published BLAKE3 and SHA-1 empty/abc values.
        let empty = compute_all(b"");
        assert_eq!(
            empty.sha256.to_string(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            empty.sha512.expect("sha512 computed").to_string(),
            "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e"
        );
        assert_eq!(
            empty.blake3.expect("blake3 computed").to_string(),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
        assert_eq!(
            empty.sha1.expect("sha1 computed").to_string(),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        let abc = compute_all(b"abc");
        assert_eq!(
            abc.sha256.to_string(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // BLAKE3("abc") pins the inherent finalize path: a
        // wrong-method resolution cannot produce this value.
        assert_eq!(
            abc.blake3.expect("blake3 computed").to_string(),
            "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
        );
        assert_eq!(abc.size, 3);
    }

    #[test]
    fn known_answer_sha256_abc() {
        assert_eq!(
            compute_all(b"abc").sha256.to_string(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn known_answer_sha512_abc() {
        assert_eq!(
            compute_all(b"abc")
                .sha512
                .expect("sha512 computed")
                .to_string(),
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        );
    }

    #[test]
    fn known_answer_sha1_abc() {
        assert_eq!(
            compute_all(b"abc").sha1.expect("sha1 computed").to_string(),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
    }

    #[test]
    fn known_answer_blake3_abc() {
        assert_eq!(
            compute_all(b"abc")
                .blake3
                .expect("blake3 computed")
                .to_string(),
            "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
        );
    }

    #[test]
    fn streaming_equals_one_shot() {
        let pattern: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let one_shot = compute_all(&pattern);
        let mut hasher = MultiHasher::all();
        for chunk in pattern.chunks(65_537) {
            hasher.update(chunk);
        }
        assert_eq!(hasher.finish(), one_shot);
    }

    #[test]
    fn for_set_computes_only_named_digests() {
        let set = DigestSet::sha256_only(compute_all(b"x").sha256);
        let mut hasher = MultiHasher::for_set(&set);
        hasher.update(b"x");
        let computed = hasher.finish();
        assert!(computed.sha512.is_none() && computed.blake3.is_none() && computed.sha1.is_none());
    }
}
