/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Fat hashes: a blob identity is its size plus a set of digests.
//! SHA-256 is always present; CIDv1, SHA-512, BLAKE3 and SHA-1 are
//! optional named digests. Every digest parses into a newtype at the
//! boundary, so downstream code never re-validates strings.

use std::fmt;
use std::str::FromStr;

use serde::de;
use serde::de::Deserialize;
use serde::de::Deserializer;
use serde::ser::Serialize;
use serde::ser::Serializer;

use crate::error::DigestParseError;
use crate::error::FetchError;
use crate::error::Result;
use crate::hasher::ComputedDigests;

fn parse_hex<const N: usize>(
    algorithm: &'static str,
    text: &str,
) -> std::result::Result<[u8; N], DigestParseError> {
    if text.len() != N * 2 {
        return Err(DigestParseError::new(
            algorithm,
            format!(
                "expected {} lowercase hex characters, got {}",
                N * 2,
                text.len()
            ),
        ));
    }
    let mut out = [0u8; N];
    let bytes = text.as_bytes();
    for i in 0..N {
        let hi = hex_nibble(algorithm, bytes[2 * i])?;
        let lo = hex_nibble(algorithm, bytes[2 * i + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(algorithm: &'static str, byte: u8) -> std::result::Result<u8, DigestParseError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => Err(DigestParseError::new(
            algorithm,
            format!("character {:?} is not lowercase hex", byte as char),
        )),
    }
}

fn write_hex(bytes: &[u8], f: &mut fmt::Formatter<'_>) -> fmt::Result {
    for byte in bytes {
        write!(f, "{byte:02x}")?;
    }
    Ok(())
}

macro_rules! digest_type {
    ($name:ident, $len:literal, $algorithm:literal, $doc:literal) => {
        #[doc = $doc]
        #[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
        pub struct $name([u8; $len]);

        impl $name {
            pub fn from_bytes(bytes: [u8; $len]) -> Self {
                $name(bytes)
            }

            pub fn as_bytes(&self) -> &[u8; $len] {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write_hex(&self.0, f)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write_hex(&self.0, f)
            }
        }

        impl FromStr for $name {
            type Err = DigestParseError;

            fn from_str(text: &str) -> std::result::Result<Self, Self::Err> {
                Ok($name(parse_hex($algorithm, text)?))
            }
        }

        impl Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                serializer.serialize_str(&self.to_string())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                let text = String::deserialize(deserializer)?;
                $name::from_str(&text).map_err(de::Error::custom)
            }
        }
    };
}

digest_type!(Sha256Digest, 32, "sha256", "A SHA-256 digest.");
digest_type!(Sha512Digest, 64, "sha512", "A SHA-512 digest.");
digest_type!(Blake3Digest, 32, "blake3", "A BLAKE3 digest.");
digest_type!(Sha1Digest, 20, "sha1", "A SHA-1 digest.");

/// Multicodec raw leaf.
pub const CODEC_RAW: u64 = 0x55;
/// Multicodec dag-pb (chunked UnixFS root).
pub const CODEC_DAG_PB: u64 = 0x70;
const MULTIHASH_SHA2_256: u64 = 0x12;

const BASE32_ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

fn base32_encode(data: &[u8]) -> String {
    let mut out = String::new();
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for byte in data {
        acc = (acc << 8) | u32::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(BASE32_ALPHABET[((acc >> bits) & 0x1f) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(BASE32_ALPHABET[((acc << (5 - bits)) & 0x1f) as usize] as char);
    }
    out
}

fn base32_decode(text: &str) -> std::result::Result<Vec<u8>, DigestParseError> {
    let mut out = Vec::new();
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for byte in text.bytes() {
        let value = match byte {
            b'a'..=b'z' => u32::from(byte - b'a'),
            b'2'..=b'7' => u32::from(byte - b'2') + 26,
            _ => {
                return Err(DigestParseError::new(
                    "cidv1",
                    format!("character {:?} is not base32", byte as char),
                ));
            }
        };
        acc = (acc << 5) | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
        }
    }
    if bits >= 5 || (acc & ((1u32 << bits) - 1)) != 0 {
        return Err(DigestParseError::new(
            "cidv1",
            "non-zero base32 padding bits",
        ));
    }
    Ok(out)
}

fn read_varint(data: &[u8], pos: &mut usize) -> std::result::Result<u64, DigestParseError> {
    let mut value: u64 = 0;
    let mut shift = 0u32;
    loop {
        let byte = *data
            .get(*pos)
            .ok_or_else(|| DigestParseError::new("cidv1", "truncated varint"))?;
        *pos += 1;
        if shift == 63 && byte > 1 {
            return Err(DigestParseError::new("cidv1", "varint overflows u64"));
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            if shift > 0 && (byte & 0x7f) == 0 && value >> shift == 0 {
                return Err(DigestParseError::new("cidv1", "non-minimal varint"));
            }
            return Ok(value);
        }
        shift += 7;
        if shift >= 64 {
            return Err(DigestParseError::new("cidv1", "varint too long"));
        }
    }
}

/// A CIDv1 with a sha2-256 multihash: a raw leaf or a chunked-DAG root.
/// A raw CID names the same bytes as its embedded SHA-256; a dag-pb CID
/// is a store address whose whole-file check still uses SHA-256.
#[derive(Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
pub struct CidV1 {
    codec: u64,
    digest: Sha256Digest,
    text: String,
}

impl CidV1 {
    /// The raw-leaf CIDv1 naming `digest` as a single block.
    pub fn raw(digest: Sha256Digest) -> Self {
        let mut bytes = vec![0x01, CODEC_RAW as u8, MULTIHASH_SHA2_256 as u8, 0x20];
        bytes.extend_from_slice(digest.as_bytes());
        CidV1 {
            codec: CODEC_RAW,
            digest,
            text: format!("b{}", base32_encode(&bytes)),
        }
    }

    pub fn codec(&self) -> u64 {
        self.codec
    }

    pub fn digest(&self) -> Sha256Digest {
        self.digest
    }

    pub fn is_raw(&self) -> bool {
        self.codec == CODEC_RAW
    }
}

impl fmt::Display for CidV1 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl fmt::Debug for CidV1 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl FromStr for CidV1 {
    type Err = DigestParseError;

    fn from_str(text: &str) -> std::result::Result<Self, Self::Err> {
        let body = text.strip_prefix('b').ok_or_else(|| {
            DigestParseError::new("cidv1", "expected multibase 'b' (base32) prefix")
        })?;
        let bytes = base32_decode(body)?;
        let mut pos = 0usize;
        let version = read_varint(&bytes, &mut pos)?;
        if version != 1 {
            return Err(DigestParseError::new(
                "cidv1",
                format!("expected CID version 1, got {version}"),
            ));
        }
        let codec = read_varint(&bytes, &mut pos)?;
        if codec != CODEC_RAW && codec != CODEC_DAG_PB {
            return Err(DigestParseError::new(
                "cidv1",
                format!("unsupported codec {codec:#x}"),
            ));
        }
        let hash_code = read_varint(&bytes, &mut pos)?;
        if hash_code != MULTIHASH_SHA2_256 {
            return Err(DigestParseError::new(
                "cidv1",
                format!("unsupported hash function {hash_code:#x}"),
            ));
        }
        let hash_len = read_varint(&bytes, &mut pos)?;
        if hash_len != 32 {
            return Err(DigestParseError::new(
                "cidv1",
                format!("expected 32-byte sha2-256 digest, got {hash_len}"),
            ));
        }
        let digest_bytes = bytes
            .get(pos..pos + 32)
            .ok_or_else(|| DigestParseError::new("cidv1", "truncated digest"))?;
        if pos + 32 != bytes.len() {
            return Err(DigestParseError::new(
                "cidv1",
                "trailing bytes after digest",
            ));
        }
        let mut digest = [0u8; 32];
        digest.copy_from_slice(digest_bytes);
        let cid = CidV1 {
            codec,
            digest: Sha256Digest::from_bytes(digest),
            text: text.to_string(),
        };
        if codec == CODEC_RAW && CidV1::raw(cid.digest).text != text {
            return Err(DigestParseError::new(
                "cidv1",
                "non-canonical base32 encoding",
            ));
        }
        Ok(cid)
    }
}

impl Serialize for CidV1 {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.text)
    }
}

impl<'de> Deserialize<'de> for CidV1 {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let text = String::deserialize(deserializer)?;
        CidV1::from_str(&text).map_err(de::Error::custom)
    }
}

/// The set of digests naming one blob. SHA-256 is always present.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DigestSet {
    pub sha256: Sha256Digest,
    pub cidv1: Option<CidV1>,
    pub sha512: Option<Sha512Digest>,
    pub blake3: Option<Blake3Digest>,
    pub sha1: Option<Sha1Digest>,
}

impl DigestSet {
    pub fn sha256_only(sha256: Sha256Digest) -> Self {
        DigestSet {
            sha256,
            cidv1: None,
            sha512: None,
            blake3: None,
            sha1: None,
        }
    }
}

/// A blob identity: exact size plus its digest set.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FatHash {
    pub size: u64,
    pub digests: DigestSet,
}

/// Outcome of checking computed digests against a fat hash.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum CheckOutcome {
    /// Every digest in the set matched, CID included.
    Verified,
    /// Every whole-file digest matched; a dag-pb CID still needs its
    /// chunked-DAG check from the source that supplied the bytes.
    VerifiedCidDeferred,
}

impl FatHash {
    /// Refuse a fat hash whose size and digests cannot describe the
    /// same bytes: the size-0 pairing and its converse for every
    /// digest, and a raw CIDv1 whose embedded digest differs from
    /// the set's SHA-256 (definitional for raw leaves). A dag-pb
    /// CID is a chunked-DAG root and is never equality-checked here.
    pub fn validate(&self) -> Result<()> {
        let empty = crate::hasher::compute_all(b"");
        let is_empty_sha256 = self.digests.sha256 == empty.sha256;
        if self.size == 0 && !is_empty_sha256 {
            return Err(FetchError::DigestMismatch {
                algorithm: "sha256",
                expected: empty.sha256.to_string(),
                actual: self.digests.sha256.to_string(),
            });
        }
        if self.size != 0 && is_empty_sha256 {
            return Err(FetchError::SizeMismatch {
                expected: 0,
                actual: self.size,
            });
        }
        if let Some(cid) = &self.digests.cidv1
            && cid.is_raw()
            && cid.digest() != self.digests.sha256
        {
            return Err(FetchError::DigestMismatch {
                algorithm: "cidv1",
                expected: CidV1::raw(self.digests.sha256).to_string(),
                actual: cid.to_string(),
            });
        }
        if self.size != 0 {
            let empty_optional = (self.digests.sha512.is_some()
                && self.digests.sha512 == empty.sha512)
                || (self.digests.blake3.is_some() && self.digests.blake3 == empty.blake3)
                || (self.digests.sha1.is_some() && self.digests.sha1 == empty.sha1);
            if empty_optional {
                return Err(FetchError::SizeMismatch {
                    expected: 0,
                    actual: self.size,
                });
            }
        }
        if self.size == 0 {
            if let Some(sha512) = self.digests.sha512
                && Some(sha512) != empty.sha512
            {
                return Err(FetchError::DigestMismatch {
                    algorithm: "sha512",
                    expected: empty.sha512.expect("compute_all fills sha512").to_string(),
                    actual: sha512.to_string(),
                });
            }
            if let Some(blake3) = self.digests.blake3
                && Some(blake3) != empty.blake3
            {
                return Err(FetchError::DigestMismatch {
                    algorithm: "blake3",
                    expected: empty.blake3.expect("compute_all fills blake3").to_string(),
                    actual: blake3.to_string(),
                });
            }
            if let Some(sha1) = self.digests.sha1
                && Some(sha1) != empty.sha1
            {
                return Err(FetchError::DigestMismatch {
                    algorithm: "sha1",
                    expected: empty.sha1.expect("compute_all fills sha1").to_string(),
                    actual: sha1.to_string(),
                });
            }
        }
        Ok(())
    }

    /// Check digests computed over spooled bytes against this fat hash.
    /// Size is checked first, then every digest in the set.
    pub fn check(&self, computed: &ComputedDigests) -> Result<CheckOutcome> {
        if computed.size != self.size {
            return Err(FetchError::SizeMismatch {
                expected: self.size,
                actual: computed.size,
            });
        }
        if computed.sha256 != self.digests.sha256 {
            return Err(FetchError::DigestMismatch {
                algorithm: "sha256",
                expected: self.digests.sha256.to_string(),
                actual: computed.sha256.to_string(),
            });
        }
        if let Some(expected) = self.digests.sha512 {
            let actual = computed.sha512.ok_or_else(|| FetchError::DigestMismatch {
                algorithm: "sha512",
                expected: expected.to_string(),
                actual: "not computed".to_string(),
            })?;
            if actual != expected {
                return Err(FetchError::DigestMismatch {
                    algorithm: "sha512",
                    expected: expected.to_string(),
                    actual: actual.to_string(),
                });
            }
        }
        if let Some(expected) = self.digests.blake3 {
            let actual = computed.blake3.ok_or_else(|| FetchError::DigestMismatch {
                algorithm: "blake3",
                expected: expected.to_string(),
                actual: "not computed".to_string(),
            })?;
            if actual != expected {
                return Err(FetchError::DigestMismatch {
                    algorithm: "blake3",
                    expected: expected.to_string(),
                    actual: actual.to_string(),
                });
            }
        }
        if let Some(expected) = self.digests.sha1 {
            let actual = computed.sha1.ok_or_else(|| FetchError::DigestMismatch {
                algorithm: "sha1",
                expected: expected.to_string(),
                actual: "not computed".to_string(),
            })?;
            if actual != expected {
                return Err(FetchError::DigestMismatch {
                    algorithm: "sha1",
                    expected: expected.to_string(),
                    actual: actual.to_string(),
                });
            }
        }
        match &self.digests.cidv1 {
            None => Ok(CheckOutcome::Verified),
            Some(cid) if cid.is_raw() => {
                if cid.digest() == computed.sha256 {
                    Ok(CheckOutcome::Verified)
                } else {
                    Err(FetchError::DigestMismatch {
                        algorithm: "cidv1",
                        expected: cid.to_string(),
                        actual: CidV1::raw(computed.sha256).to_string(),
                    })
                }
            }
            Some(_) => Ok(CheckOutcome::VerifiedCidDeferred),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hasher::compute_all;

    #[test]
    fn sha256_parses_only_lowercase_hex() {
        let digest = Sha256Digest::from_str(
            "b1fbeefc23e6a149a6f7d0c2fb635bfc78f7ddc2da963ea9c6a63eb324260e6d",
        )
        .expect("lowercase hex parses");
        assert_eq!(
            digest.to_string(),
            "b1fbeefc23e6a149a6f7d0c2fb635bfc78f7ddc2da963ea9c6a63eb324260e6d"
        );
        assert!(
            Sha256Digest::from_str(
                "B1FBEEFC23E6A149A6F7D0C2FB635BFC78F7DDC2DA963EA9C6A63EB324260E6D"
            )
            .is_err(),
            "uppercase hex must refuse"
        );
        assert!(
            Sha256Digest::from_str("abcd").is_err(),
            "short hex must refuse"
        );
    }

    #[test]
    fn empty_raw_cid_is_the_known_vector() {
        // The well-known CIDv1 raw-leaf identity of the empty input.
        let cid = CidV1::from_str("bafkreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyku")
            .expect("known empty CID parses");
        assert!(cid.is_raw());
        assert_eq!(cid.digest(), compute_all(b"").sha256);
        assert_eq!(CidV1::raw(cid.digest()).to_string(), cid.to_string());
    }

    #[test]
    fn cid_rejects_bad_shapes() {
        assert!(CidV1::from_str("").is_err());
        assert!(
            CidV1::from_str("bafkreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyk").is_err(),
            "truncated"
        );
        assert!(
            CidV1::from_str("Bafkreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyku").is_err(),
            "no multibase b"
        );
    }

    #[test]
    fn check_compares_size_then_every_digest() {
        let computed = compute_all(b"abc");
        let fat = FatHash {
            size: 3,
            digests: DigestSet {
                sha256: computed.sha256,
                cidv1: Some(CidV1::raw(computed.sha256)),
                sha512: computed.sha512,
                blake3: computed.blake3,
                sha1: computed.sha1,
            },
        };
        assert_eq!(
            fat.check(&computed).expect("matching digests verify"),
            CheckOutcome::Verified
        );
        let wrong = compute_all(b"abd");
        assert!(matches!(
            fat.check(&wrong),
            Err(FetchError::DigestMismatch {
                algorithm: "sha256",
                ..
            })
        ));
        let short = FatHash {
            size: 4,
            ..fat.clone()
        };
        assert!(matches!(
            short.check(&computed),
            Err(FetchError::SizeMismatch {
                expected: 4,
                actual: 3
            })
        ));
    }

    #[test]
    fn validate_enforces_size_zero_pairing() {
        let empty = compute_all(b"");
        let good = FatHash {
            size: 0,
            digests: DigestSet::sha256_only(empty.sha256),
        };
        assert!(good.validate().is_ok());
        let bad_size = FatHash {
            size: 1,
            digests: DigestSet::sha256_only(empty.sha256),
        };
        assert!(
            bad_size.validate().is_err(),
            "nonzero size with empty digest refuses"
        );
        let bad_digest = FatHash {
            size: 0,
            digests: DigestSet::sha256_only(compute_all(b"x").sha256),
        };
        assert!(
            bad_digest.validate().is_err(),
            "size 0 with non-empty digest refuses"
        );
    }

    #[test]
    fn validate_refuses_raw_cid_digest_mismatch() {
        let computed = compute_all(b"abc");
        let fat = FatHash {
            size: 3,
            digests: DigestSet {
                cidv1: Some(CidV1::raw(compute_all(b"xyz").sha256)),
                ..DigestSet::sha256_only(computed.sha256)
            },
        };
        assert!(matches!(
            fat.validate(),
            Err(FetchError::DigestMismatch {
                algorithm: "cidv1",
                ..
            })
        ));
        let coherent = FatHash {
            size: 3,
            digests: DigestSet {
                cidv1: Some(CidV1::raw(computed.sha256)),
                ..DigestSet::sha256_only(computed.sha256)
            },
        };
        assert!(coherent.validate().is_ok(), "matching raw CID validates");
    }

    #[test]
    fn validate_refuses_empty_optional_digest_at_nonzero_size() {
        let computed = compute_all(b"abc");
        let empty = compute_all(b"");
        for digests in [
            DigestSet {
                sha512: empty.sha512,
                ..DigestSet::sha256_only(computed.sha256)
            },
            DigestSet {
                blake3: empty.blake3,
                ..DigestSet::sha256_only(computed.sha256)
            },
            DigestSet {
                sha1: empty.sha1,
                ..DigestSet::sha256_only(computed.sha256)
            },
        ] {
            let fat = FatHash { size: 3, digests };
            assert!(
                matches!(
                    fat.validate(),
                    Err(FetchError::SizeMismatch {
                        expected: 0,
                        actual: 3
                    })
                ),
                "an empty optional digest cannot describe 3 bytes"
            );
        }
    }

    fn dag_pb_cid(root: Sha256Digest) -> CidV1 {
        let mut bytes = vec![0x01, CODEC_DAG_PB as u8, MULTIHASH_SHA2_256 as u8, 0x20];
        bytes.extend_from_slice(root.as_bytes());
        CidV1::from_str(&format!("b{}", base32_encode(&bytes))).expect("dag-pb CID parses")
    }

    #[test]
    fn dag_pb_cid_defers_and_still_checks_sha256() {
        let computed = compute_all(b"abc");
        let cid = dag_pb_cid(compute_all(b"chunk root").sha256);
        assert!(!cid.is_raw());
        let fat = FatHash {
            size: 3,
            digests: DigestSet {
                cidv1: Some(cid),
                ..DigestSet::sha256_only(computed.sha256)
            },
        };
        assert!(
            fat.validate().is_ok(),
            "a dag-pb CID is not equality-checked at validate"
        );
        assert_eq!(
            fat.check(&computed).expect("whole-file digests verify"),
            CheckOutcome::VerifiedCidDeferred
        );
        assert!(matches!(
            fat.check(&compute_all(b"abd")),
            Err(FetchError::DigestMismatch {
                algorithm: "sha256",
                ..
            })
        ));
    }

    #[test]
    fn check_refuses_each_optional_digest_mismatch() {
        let computed = compute_all(b"abc");
        let other = compute_all(b"xyz");
        for (algorithm, digests) in [
            (
                "sha512",
                DigestSet {
                    sha512: other.sha512,
                    ..DigestSet::sha256_only(computed.sha256)
                },
            ),
            (
                "blake3",
                DigestSet {
                    blake3: other.blake3,
                    ..DigestSet::sha256_only(computed.sha256)
                },
            ),
            (
                "sha1",
                DigestSet {
                    sha1: other.sha1,
                    ..DigestSet::sha256_only(computed.sha256)
                },
            ),
        ] {
            let fat = FatHash { size: 3, digests };
            assert!(
                matches!(
                    fat.check(&computed),
                    Err(FetchError::DigestMismatch {
                        algorithm: got,
                        ..
                    }) if got == algorithm
                ),
                "{algorithm} mismatch must refuse"
            );
        }
    }

    #[test]
    fn check_refuses_named_but_not_computed_digest() {
        let computed = compute_all(b"abc");
        let fat = FatHash {
            size: 3,
            digests: DigestSet {
                sha512: computed.sha512,
                ..DigestSet::sha256_only(computed.sha256)
            },
        };
        let mut hasher =
            crate::hasher::MultiHasher::for_set(&DigestSet::sha256_only(computed.sha256));
        hasher.update(b"abc");
        assert!(matches!(
            fat.check(&hasher.finish()),
            Err(FetchError::DigestMismatch {
                algorithm: "sha512",
                ..
            })
        ));
    }
}
