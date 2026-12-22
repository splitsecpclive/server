//! The hello an overlay sends to the server's own ports before asking it for
//! anything else. Custom datagrams on a race tunnel port are only safe with a
//! server that takes them out: an older one passes them on to the other
//! player. On the auth and secure ports an older server drops them.
//!
//! Both ways: `SSHI`, version 1, kind (1 hello, 2 reply), count, then `count`
//! entries of a four-byte packet type and its version. The overlay lists what
//! it understands; the reply lists which of those this server answers. It is
//! never longer than the hello, so it cannot amplify.

const MAGIC: &[u8] = b"SSHI\x01";
const HELLO: u8 = 1;
const REPLY: u8 = 2;
const ENTRY: usize = 5;

/// The reply to `datagram` if it is a hello, given the packet types (with
/// their versions) this server answers.
pub fn reply(datagram: &[u8], answered: &[[u8; ENTRY]]) -> Option<Vec<u8>> {
    let rest = datagram.strip_prefix(MAGIC)?.strip_prefix(&[HELLO])?;
    let (&count, entries) = rest.split_first()?;
    if entries.len() != usize::from(count) * ENTRY {
        return None;
    }
    let mut shared: Vec<&[u8]> = Vec::new();
    for entry in entries.as_chunks::<ENTRY>().0 {
        if answered.iter().any(|known| known == entry) && !shared.contains(&entry.as_slice()) {
            shared.push(entry.as_slice());
        }
    }
    let mut out = MAGIC.to_vec();
    out.extend_from_slice(&[REPLY, shared.len() as u8]);
    out.extend(shared.concat());
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_only_what_both_sides_know() {
        let answered = [*b"SSMP\x01"];
        let hello = b"SSHI\x01\x01\x03SSMP\x01SSMP\x02SSMP\x01";
        let reply = reply(hello, &answered).expect("a reply");
        assert_eq!(reply, b"SSHI\x01\x02\x01SSMP\x01");
        assert!(reply.len() <= hello.len());
        assert_eq!(
            super::reply(b"SSHI\x01\x01\x00", &answered),
            Some(b"SSHI\x01\x02\x00".to_vec())
        );
    }

    #[test]
    fn ignores_anything_else() {
        assert_eq!(reply(b"SSHI\x01\x01\x02SSMP\x01", &[]), None);
        assert_eq!(reply(b"SSHI\x01\x02\x00", &[]), None);
        assert_eq!(reply(b"\x3f\x31\x00", &[]), None);
    }
}
