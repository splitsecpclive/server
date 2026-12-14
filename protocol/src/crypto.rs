//! The primitives Quazal builds on. None of them are secure by modern
//! standards; they are what the game speaks.

use hmac::{Hmac, Mac};
use md5::{Digest, Md5};

/// The default PRUDP payload key, verified against the game's Login request.
const PAYLOAD_KEY: &[u8] = b"CD&ML";

pub fn rc4(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut s: [u8; 256] = std::array::from_fn(|i| i as u8);
    let mut j = 0u8;
    for i in 0..256 {
        j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
        s.swap(i, usize::from(j));
    }
    let (mut i, mut j) = (0u8, 0u8);
    data.iter()
        .map(|&byte| {
            i = i.wrapping_add(1);
            j = j.wrapping_add(s[usize::from(i)]);
            s.swap(usize::from(i), usize::from(j));
            byte ^ s[usize::from(s[usize::from(i)].wrapping_add(s[usize::from(j)]))]
        })
        .collect()
}

/// Every DATA payload is encrypted on its own. Symmetric.
pub fn payload_cipher(data: &[u8]) -> Vec<u8> {
    rc4(PAYLOAD_KEY, data)
}

/// The password hashed `65000` times, as the game sends it when creating an
/// account.
pub fn password_hash(password: &[u8]) -> [u8; 16] {
    let mut hash: [u8; 16] = Md5::digest(password).into();
    for _ in 1..65000 {
        hash = Md5::digest(hash).into();
    }
    hash
}

/// The Kerberos key of a user: the password, hashed `65000 + pid % 1024` times.
pub fn derive_key(password: &[u8], pid: u32) -> [u8; 16] {
    principal_key(pid, password_hash(password))
}

/// The same, from the password already hashed 65000 times, which is what the
/// game sends when it creates an account.
pub fn principal_key(pid: u32, mut hash: [u8; 16]) -> [u8; 16] {
    for _ in 0..pid % 1024 {
        hash = Md5::digest(hash).into();
    }
    hash
}

fn mac(key: &[u8], data: &[u8]) -> Hmac<Md5> {
    let mut mac = Hmac::<Md5>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(data);
    mac
}

/// RC4, followed by an HMAC-MD5 of the encrypted data.
pub fn seal(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut out = rc4(key, data);
    let tag = mac(key, &out).finalize().into_bytes();
    out.extend_from_slice(&tag);
    out
}

/// Reverses [`seal`], or returns `None` if the key is wrong.
pub fn open(key: &[u8], data: &[u8]) -> Option<Vec<u8>> {
    let (encrypted, tag) = data.split_at_checked(data.len().checked_sub(16)?)?;
    mac(key, encrypted).verify_slice(tag).ok()?;
    Some(rc4(key, encrypted))
}

pub fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).expect("the OS random generator failed");
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rc4_matches_a_known_vector() {
        assert_eq!(
            rc4(b"Key", b"Plaintext"),
            [0xbb, 0xf3, 0x16, 0xe8, 0xd9, 0x40, 0xaf, 0x0a, 0xd3]
        );
    }

    #[test]
    fn sealed_data_needs_the_same_key() {
        let sealed = seal(b"right", b"ticket");
        assert_eq!(open(b"right", &sealed).unwrap(), b"ticket");
        assert_eq!(open(b"wrong", &sealed), None);
        assert_eq!(open(b"right", &sealed[..10]), None);
    }
}
