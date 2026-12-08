//! Encryption at rest for what the server keeps between restarts (`server_state`), which holds the
//! addresses of signed-in games. ChaCha20-Poly1305 with the key in `SPLITSECPC_STATE_KEY` (64 hex
//! digits). Without a key the state is stored as it is, with a warning at start: fine on a
//! developer's machine, never in production.

use std::sync::OnceLock;

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};

/// Marks sealed data, so state saved before a key was set is still recognised.
const MARK: u8 = 0xE5;
const NONCE: usize = 12;

pub type StateKey = [u8; 32];

/// The key from `SPLITSECPC_STATE_KEY`, read once.
pub fn key() -> Option<&'static StateKey> {
    static KEY: OnceLock<Option<StateKey>> = OnceLock::new();
    KEY.get_or_init(|| {
        let hex = std::env::var("SPLITSECPC_STATE_KEY").ok()?;
        match parse(hex.trim()) {
            Some(key) => Some(key),
            None => {
                splitsecpclive_protocol::log_warn!(
                    "SPLITSECPC_STATE_KEY must be 64 hex digits; saved state stays unencrypted"
                );
                None
            }
        }
    })
    .as_ref()
}

fn parse(hex: &str) -> Option<StateKey> {
    if hex.len() != 64 {
        return None;
    }
    let mut key = [0; 32];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(key)
}

/// `data` sealed with `key`: the mark, a random nonce, then the ciphertext and its tag. Unchanged
/// without a key.
pub fn seal(key: Option<&StateKey>, data: &[u8]) -> Vec<u8> {
    let Some(key) = key else {
        return data.to_vec();
    };
    let mut nonce = [0; NONCE];
    getrandom::fill(&mut nonce).expect("the OS random generator failed");
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    let sealed = cipher
        .encrypt(Nonce::from_slice(&nonce), data)
        .expect("ChaCha20-Poly1305 encrypts any length the state has");
    let mut out = Vec::with_capacity(1 + NONCE + sealed.len());
    out.push(MARK);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&sealed);
    out
}

/// What [`seal`] made, or `None` if it was changed or sealed with another key. State saved without
/// a key passes through unchanged, so turning the key on keeps the games of that one restart.
pub fn open(key: Option<&StateKey>, data: &[u8]) -> Option<Vec<u8>> {
    match (key, data.split_first()) {
        (Some(key), Some((&MARK, rest))) if rest.len() > NONCE => {
            let (nonce, sealed) = rest.split_at(NONCE);
            ChaCha20Poly1305::new(Key::from_slice(key))
                .decrypt(Nonce::from_slice(nonce), sealed)
                .ok()
        }
        // Sealed, but this server has no key to open it.
        (None, Some((&MARK, _))) => None,
        _ => Some(data.to_vec()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: StateKey = [7; 32];

    #[test]
    fn sealed_state_opens_with_its_key_only() {
        let data = b"192.0.2.1:3074 and the rest of the state";
        let sealed = seal(Some(&KEY), data);
        assert!(!sealed.windows(9).any(|w| w == b"192.0.2.1"));
        assert_eq!(open(Some(&KEY), &sealed).as_deref(), Some(&data[..]));
        assert_eq!(open(Some(&[8; 32]), &sealed), None);
        assert_eq!(open(None, &sealed), None);

        let mut changed = sealed.clone();
        *changed.last_mut().unwrap() ^= 1;
        assert_eq!(open(Some(&KEY), &changed), None);
    }

    #[test]
    fn state_saved_without_a_key_still_opens() {
        let data = b"\x07plain state";
        assert_eq!(seal(None, data), data);
        assert_eq!(open(Some(&KEY), data).as_deref(), Some(&data[..]));
        assert_eq!(open(None, data).as_deref(), Some(&data[..]));
    }

    #[test]
    fn the_key_is_64_hex_digits() {
        assert_eq!(parse(&"0a".repeat(32)), Some([10; 32]));
        assert_eq!(parse("0a"), None);
        assert_eq!(parse(&"zz".repeat(32)), None);
    }
}
