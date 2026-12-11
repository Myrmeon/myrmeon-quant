//! SHA-256, HMAC-SHA-256 and PBKDF2-HMAC-SHA-256.
//!
//! R08: these primitives are provided by the mature, audited RustCrypto crates
//! `sha2`, `hmac` and `pbkdf2` instead of local hand-written implementations.
//! The crate-level API (`sha256`, streaming `Sha256`, `hmac_sha256`,
//! `pbkdf2_sha256`, `hex`, `constant_time_eq`, `Digest32`) is unchanged, because the
//! outputs are a persisted identity contract: canonical JSON digests (`Digest32`),
//! domain event ids, logical order ids, journal and durable state digests must stay
//! byte-identical for journals written by earlier builds.
//!
//! Compatibility is pinned by `tests/crypto_compat.rs`, which reproduces a frozen
//! fixture captured from the previous implementation (FIPS-180 vectors, RFC 4231 HMAC
//! vectors, PBKDF2 vectors, canonical JSON documents, identity records and a real
//! economic-kernel journal), plus the evidence in `evidence/crypto/`.

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256 as Sha2Sha256};

pub type Digest32 = [u8; 32];

/// Streaming SHA-256 state.
#[derive(Clone, Default)]
pub struct Sha256 {
    inner: Sha2Sha256,
}

impl Sha256 {
    pub fn new() -> Self {
        Sha256 {
            inner: Sha2Sha256::new(),
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    pub fn finalize(self) -> Digest32 {
        self.inner.finalize().into()
    }
}

pub fn sha256(data: &[u8]) -> Digest32 {
    Sha2Sha256::digest(data).into()
}

pub fn hmac_sha256(key: &[u8], message: &[u8]) -> Digest32 {
    // HMAC accepts keys of any length (long keys are hashed, per RFC 2104).
    let mut mac = Hmac::<Sha2Sha256>::new_from_slice(key)
        .expect("HMAC-SHA-256 accepts keys of any length");
    mac.update(message);
    mac.finalize().into_bytes().into()
}

/// PBKDF2-HMAC-SHA-256 producing one 32-byte block (sufficient for SCRAM-SHA-256).
///
/// The legacy contract of this API treats iteration counts below 1 as one iteration
/// (`pbkdf2_hmac` itself also yields U1 for `rounds == 0`).
pub fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32) -> Digest32 {
    let mut output = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha2Sha256>(password, salt, iterations.max(1), &mut output);
    output
}

pub fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fips_vectors() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let million = vec![b'a'; 1_000_000];
        assert_eq!(
            hex(&sha256(&million)),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn hmac_rfc4231_vector_1() {
        let key = [0x0bu8; 20];
        let msg = b"Hi There";
        assert_eq!(
            hex(&hmac_sha256(&key, msg)),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn pbkdf2_vector() {
        assert_eq!(
            hex(&pbkdf2_sha256(b"password", b"salt", 1)),
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
        );
        assert_eq!(
            hex(&pbkdf2_sha256(b"password", b"salt", 4096)),
            "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a"
        );
    }

    #[test]
    fn incremental_matches_one_shot() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        let mut h = Sha256::new();
        for chunk in data.chunks(37) {
            h.update(chunk);
        }
        assert_eq!(h.finalize(), sha256(&data));
    }
}
