//! Finding the master without knowing its address: an agent broadcasts a
//! question on UDP [`crate::PAIR_PORT`] and every master on the network
//! answers. Answers are hints, not trust: pairing (PIN) or TLS (lab CA)
//! decides whether the agent believes a master.

pub const QUESTION: &[u8] = b"BLANKONLABS? 1";
const ANSWER_PREFIX: &str = "BLANKONLABS! 1";

#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    /// TLS port for Session.
    pub port: u16,
    /// TCP port for Pair.
    pub pair_port: u16,
    /// A PIN is running, so new computers can join now.
    pub pairing: bool,
    /// [`crate::pairing::ca_fingerprint`] of the lab CA.
    pub ca: String,
    /// The master's host name, for messages.
    pub name: String,
}

impl Answer {
    pub fn encode(&self) -> Vec<u8> {
        format!(
            "{ANSWER_PREFIX} port={} pair={} pin={} ca={} name={}",
            self.port,
            self.pair_port,
            u8::from(self.pairing),
            self.ca,
            self.name.replace(char::is_whitespace, "_")
        )
        .into_bytes()
    }

    pub fn decode(b: &[u8]) -> Option<Answer> {
        let s = std::str::from_utf8(b).ok()?.strip_prefix(ANSWER_PREFIX)?;
        let mut a = Answer { port: 0, pair_port: 0, pairing: false, ca: String::new(), name: String::new() };
        for kv in s.split_whitespace() {
            match kv.split_once('=')? {
                ("port", v) => a.port = v.parse().ok()?,
                ("pair", v) => a.pair_port = v.parse().ok()?,
                ("pin", v) => a.pairing = v == "1",
                ("ca", v) => a.ca = v.to_string(),
                ("name", v) => a.name = v.to_string(),
                _ => {} // from a newer master
            }
        }
        (a.port != 0 && a.pair_port != 0).then_some(a)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let a = Answer { port: 7443, pair_port: 7444, pairing: true, ca: "ab12".into(), name: "t14 gen2".into() };
        let b = Answer::decode(&a.encode()).unwrap();
        assert_eq!(b, Answer { name: "t14_gen2".into(), ..a });
        assert!(Answer::decode(b"BLANKONLABS! 1 port=7443").is_none());
        assert!(Answer::decode(b"hello").is_none());
        assert!(Answer::decode(b"BLANKONLABS! 1 port=1 pair=2 future=yes").is_some());
    }
}
