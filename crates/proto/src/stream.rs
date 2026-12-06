//! Image stream encryption (see `InstallImage` in lab.proto).
//!
//! Image streams are sent by multicast, which anyone on the lab network can
//! receive, and they hold password hashes and whatever else the image has.
//! So the file is encrypted with ChaCha20 under a fresh key per file; the
//! key goes to each node in its job, over TLS. Integrity is checked with the
//! file's sha256 (also in the job) and by `btrfs receive` itself.

use chacha20::cipher::{KeyIvInit, StreamCipher, StreamCipherSeek};
use sha2::{Digest, Sha256};

pub const KEY_LEN: usize = 32;
pub const NONCE_LEN: usize = 12;

/// ChaCha20 keystream for one file. Encrypting and decrypting are the same.
pub struct Cipher(chacha20::ChaCha20);

impl Cipher {
    pub fn new(key: &[u8], nonce: &[u8]) -> Result<Cipher, String> {
        if key.len() != KEY_LEN || nonce.len() != NONCE_LEN {
            return Err(format!("bad stream key ({} bytes) or nonce ({} bytes)", key.len(), nonce.len()));
        }
        Ok(Cipher(chacha20::ChaCha20::new(key.into(), nonce.into())))
    }

    /// Starts at byte `offset` of the file (to resume a transfer).
    pub fn seek(&mut self, offset: u64) {
        self.0.seek(offset);
    }

    pub fn apply(&mut self, buf: &mut [u8]) {
        self.0.apply_keystream(buf);
    }
}

/// A new random key and nonce.
pub fn new_key() -> ([u8; KEY_LEN], [u8; NONCE_LEN]) {
    let mut k = [0u8; KEY_LEN];
    let mut n = [0u8; NONCE_LEN];
    getrandom::getrandom(&mut k).expect("random");
    getrandom::getrandom(&mut n).expect("random");
    (k, n)
}

/// Running sha256 of a stream file.
#[derive(Default, Clone)]
pub struct Hasher(Sha256);

impl Hasher {
    pub fn update(&mut self, b: &[u8]) {
        self.0.update(b);
    }
    pub fn finish(self) -> [u8; 32] {
        self.0.finalize().into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_seek() {
        let (k, n) = new_key();
        let plain: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let mut enc = plain.clone();
        Cipher::new(&k, &n).unwrap().apply(&mut enc);
        assert_ne!(enc, plain);
        // Decrypt in two pieces, the second after a seek.
        let mut a = enc[..4000].to_vec();
        Cipher::new(&k, &n).unwrap().apply(&mut a);
        let mut b = enc[4000..].to_vec();
        let mut c = Cipher::new(&k, &n).unwrap();
        c.seek(4000);
        c.apply(&mut b);
        a.extend(b);
        assert_eq!(a, plain);
        assert!(Cipher::new(&k[..16], &n).is_err());
    }
}
