use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, Zeroizing};

use crate::vault::Vault;

pub const DEFAULT_PBKDF2_ITERATIONS: u32 = 120_000;
pub const MAX_PBKDF2_ITERATIONS: u32 = 2_000_000;

// One SHA-256 output block is the entire 32-byte derived key.
fn derive(password: &[u8], salt: &[u8], iterations: u32) -> Zeroizing<[u8; 32]> {
    let mut pad = Zeroizing::new([0u8; 64]);
    if password.len() > pad.len() {
        let mut digest = Sha256::digest(password);
        pad[..32].copy_from_slice(&digest);
        digest.as_mut_slice().zeroize();
    } else {
        pad[..password.len()].copy_from_slice(password);
    }
    for byte in pad.iter_mut() {
        *byte ^= 0x36;
    }
    let mut inner = Sha256::new_with_prefix(pad.as_slice());
    for byte in pad.iter_mut() {
        *byte ^= 0x36 ^ 0x5c;
    }
    let mut outer = Sha256::new_with_prefix(pad.as_slice());
    let hmac = |message: &[u8], suffix: &[u8]| {
        let mut inner_hasher = inner.clone();
        inner_hasher.update(message);
        inner_hasher.update(suffix);
        let mut digest = inner_hasher.finalize_reset();
        Digest::reset(&mut inner_hasher);

        let mut outer_hasher = outer.clone();
        outer_hasher.update(&digest);
        let result = outer_hasher.finalize_reset();
        Digest::reset(&mut outer_hasher);

        digest.as_mut_slice().zeroize();
        result
    };
    let mut u = hmac(salt, &1u32.to_be_bytes());
    let mut result = Zeroizing::new([0u8; 32]);
    result.copy_from_slice(&u);
    for _ in 1..iterations {
        u = hmac(&u, &[]);
        for (byte, previous) in result.iter_mut().zip(&u) {
            *byte ^= previous;
        }
    }
    u.as_mut_slice().zeroize();
    Digest::reset(&mut inner);
    Digest::reset(&mut outer);
    result
}

pub fn hash_password(password: &str, iterations: u32) -> Result<(String, String)> {
    ensure!(
        iterations != 0 && iterations <= MAX_PBKDF2_ITERATIONS,
        "invalid password work factor"
    );
    let random = Vault::generate_key();
    let salt = &random[..16];
    let hash = derive(password.as_bytes(), salt, iterations);
    Ok((hex::encode(salt), hex::encode(hash.as_slice())))
}

pub fn verify_password(password: &str, salt_hex: &str, hash_hex: &str, iterations: u32) -> bool {
    if iterations == 0
        || iterations > MAX_PBKDF2_ITERATIONS
        || !(32..=128).contains(&salt_hex.len())
        || hash_hex.len() != 64
    {
        return false;
    }
    let mut salt = Zeroizing::new(vec![0; salt_hex.len() / 2]);
    let mut expected = Zeroizing::new([0u8; 32]);
    if hex::decode_to_slice(salt_hex, &mut salt).is_err()
        || hex::decode_to_slice(hash_hex, expected.as_mut_slice()).is_err()
    {
        return false;
    }
    let actual = derive(password.as_bytes(), &salt, iterations);
    let diff = actual
        .iter()
        .zip(expected.iter())
        .fold(0u8, |diff, (a, b)| std::hint::black_box(diff | (a ^ b)));
    std::hint::black_box(diff) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pbkdf2_sha256_vectors() {
        // RFC 7914 §11 (first block), then RFC 6070 inputs with the SHA-256 PRF.
        for (password, salt, rounds, expected) in [
            (
                "passwd",
                "salt",
                1,
                "55ac046e56e3089fec1691c22544b605f94185216dde0465e68b9d57c20dacbc",
            ),
            (
                "Password",
                "NaCl",
                80000,
                "4ddcd8f60b98be21830cee5ef22701f9641a4418d04c0414aeff08876b34ab56",
            ),
            (
                "password",
                "salt",
                2,
                "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43",
            ),
            (
                "password",
                "salt",
                4096,
                "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a",
            ),
        ] {
            assert_eq!(
                hex::encode(derive(password.as_bytes(), salt.as_bytes(), rounds).as_slice()),
                expected
            );
        }
    }

    #[test]
    fn default_round_trip_and_invalid_inputs() -> Result<()> {
        let password = "口令".repeat(40);
        let (salt, hash) = hash_password(&password, DEFAULT_PBKDF2_ITERATIONS)?;
        assert!(verify_password(
            &password,
            &salt,
            &hash,
            DEFAULT_PBKDF2_ITERATIONS
        ));
        assert!(!verify_password(
            "other",
            &salt,
            &hash,
            DEFAULT_PBKDF2_ITERATIONS
        ));
        assert!(hash_password(&password, 0).is_err());
        assert!(hash_password(&password, MAX_PBKDF2_ITERATIONS + 1).is_err());
        for (s, h, rounds) in [
            (salt.as_str(), hash.as_str(), 0),
            (salt.as_str(), hash.as_str(), MAX_PBKDF2_ITERATIONS + 1),
            (&salt[2..], &hash, 1),
            (&salt, &hash[2..], 1),
            (&"xx".repeat(16), &hash, 1),
            (&salt, &"xx".repeat(32), 1),
        ] {
            assert!(!verify_password(&password, s, h, rounds));
        }
        Ok(())
    }
}
