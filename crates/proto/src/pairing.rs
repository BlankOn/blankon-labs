//! Joining with a 6-digit PIN.
//!
//! SPAKE2 turns the PIN into a shared key without revealing it: someone
//! watching the network can't test PINs offline, and each online guess costs
//! one attempt (the master gives up on a PIN after a few wrong ones). Both
//! sides then prove they hold the key with an HMAC over what they send, so
//! the agent can trust the lab CA it receives and the master can trust the
//! certificate request.

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};

const IDENTITY: &[u8] = b"blankon-labs pair v1";

pub struct Exchange(Spake2<Ed25519Group>);

/// Starts an exchange; send the returned message to the other side.
pub fn start(pin: &str) -> (Exchange, Vec<u8>) {
    let (s, msg) = Spake2::<Ed25519Group>::start_symmetric(&Password::new(pin.as_bytes()), &Identity::new(IDENTITY));
    (Exchange(s), msg)
}

impl Exchange {
    /// The shared key. A wrong PIN still gives a key, just a different one:
    /// the MACs are what fail.
    pub fn finish(self, peer: &[u8]) -> Result<Key, String> {
        self.0.finish(peer).map(Key).map_err(|e| format!("bad pairing message: {e:?}"))
    }
}

pub struct Key(Vec<u8>);

impl Key {
    fn hmac(&self, label: &str, parts: &[&[u8]]) -> Hmac<Sha256> {
        let mut m = Hmac::<Sha256>::new_from_slice(&self.0).expect("hmac takes any key length");
        for p in std::iter::once(label.as_bytes()).chain(parts.iter().copied()) {
            m.update(&(p.len() as u64).to_be_bytes());
            m.update(p);
        }
        m
    }

    pub fn mac(&self, label: &str, parts: &[&[u8]]) -> Vec<u8> {
        self.hmac(label, parts).finalize().into_bytes().to_vec()
    }

    /// Constant-time check.
    pub fn verify(&self, label: &str, parts: &[&[u8]], mac: &[u8]) -> bool {
        self.hmac(label, parts).verify_slice(mac).is_ok()
    }
}

/// A new random 6-digit PIN.
pub fn new_pin() -> String {
    let mut b = [0u8; 8];
    getrandom::getrandom(&mut b).expect("random numbers");
    format!("{:06}", u64::from_le_bytes(b) % 1_000_000)
}

pub fn valid_pin(pin: &str) -> bool {
    pin.len() == 6 && pin.bytes().all(|c| c.is_ascii_digit())
}

/// Identifies a lab CA in discovery replies (hex SHA-256 of its PEM).
pub fn ca_fingerprint(ca_pem: &str) -> String {
    Sha256::digest(ca_pem.trim().as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(a: &str, b: &str) -> (Key, Key) {
        let (ea, ma) = start(a);
        let (eb, mb) = start(b);
        (ea.finish(&mb).unwrap(), eb.finish(&ma).unwrap())
    }

    #[test]
    fn same_pin_agrees() {
        let (a, b) = pair("482913", "482913");
        let mac = a.mac("agent", &[b"csr"]);
        assert!(b.verify("agent", &[b"csr"], &mac));
        assert!(!b.verify("master", &[b"csr"], &mac), "labels are bound");
        assert!(!b.verify("agent", &[b"cs", b"r"], &mac), "parts are length-prefixed");
    }

    #[test]
    fn wrong_pin_fails() {
        let (a, b) = pair("482913", "482914");
        assert!(!b.verify("agent", &[b"csr"], &a.mac("agent", &[b"csr"])));
    }

    #[test]
    fn pins() {
        for _ in 0..100 {
            assert!(valid_pin(&new_pin()));
        }
        assert!(!valid_pin("12345") && !valid_pin("12345a") && !valid_pin("1234567"));
    }
}
