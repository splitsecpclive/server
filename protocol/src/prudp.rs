//! The subset of PRUDP v0, as spoken by Split/Second, that is understood so far.
//!
//! Layout: source, destination, type|flags, session ID, packet signature (4),
//! sequence ID (2, LE), type specific data and payload, checksum.

/// Source, destination, type, session, signature, sequence and checksum.
const MIN_LEN: usize = 11;

/// Derived from captured packets; comes from the game's Quazal access key.
const CHECKSUM_KEY: u8 = 0xd2;

pub const TYPE_SYN: u8 = 0;
pub const TYPE_CONNECT: u8 = 1;
pub const TYPE_DATA: u8 = 2;
pub const TYPE_DISCONNECT: u8 = 3;
pub const TYPE_PING: u8 = 4;

pub const FLAG_ACK: u8 = 0x1;
pub const FLAG_RELIABLE: u8 = 0x2;
pub const FLAG_NEED_ACK: u8 = 0x4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub source: u8,
    pub destination: u8,
    pub kind: u8,
    pub flags: u8,
    pub session: u8,
    pub signature: [u8; 4],
    pub sequence: u16,
    /// Everything between the sequence ID and the checksum.
    pub body: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ParseError {
    TooShort,
    BadChecksum { expected: u8, actual: u8 },
}

pub fn checksum(data: &[u8]) -> u8 {
    checksum_with(CHECKSUM_KEY, data)
}

/// The same with another key: race traffic's is 0.
pub fn checksum_with(key: u8, data: &[u8]) -> u8 {
    let (words, remainder) = data.as_chunks::<4>();
    let sum = words
        .iter()
        .fold(0u32, |sum, &w| sum.wrapping_add(u32::from_le_bytes(w)));
    remainder
        .iter()
        .chain(sum.to_le_bytes().iter())
        .fold(key, |acc, &b| acc.wrapping_add(b))
}

impl Packet {
    pub fn parse(data: &[u8]) -> Result<Self, ParseError> {
        Self::parse_with(CHECKSUM_KEY, data)
    }

    pub fn parse_with(key: u8, data: &[u8]) -> Result<Self, ParseError> {
        if data.len() < MIN_LEN {
            return Err(ParseError::TooShort);
        }
        let (content, actual) = (&data[..data.len() - 1], data[data.len() - 1]);
        let expected = checksum_with(key, content);
        if expected != actual {
            return Err(ParseError::BadChecksum { expected, actual });
        }
        Ok(Packet {
            source: content[0],
            destination: content[1],
            kind: content[2] & 0x7,
            flags: content[2] >> 3,
            session: content[3],
            signature: [content[4], content[5], content[6], content[7]],
            sequence: u16::from_le_bytes([content[8], content[9]]),
            body: content[10..].to_vec(),
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        self.encode_with(CHECKSUM_KEY)
    }

    pub fn encode_with(&self, key: u8) -> Vec<u8> {
        let mut out = vec![
            self.source,
            self.destination,
            self.kind | (self.flags << 3),
            self.session,
        ];
        out.extend_from_slice(&self.signature);
        out.extend_from_slice(&self.sequence.to_le_bytes());
        out.extend_from_slice(&self.body);
        out.push(checksum_with(key, &out));
        out
    }
}

/// Parses the hex strings used by the captures and tests.
pub fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Packets sent by the game.
    const CAPTURES: [&str; 7] = [
        "3f3120000000000000000000000062",
        "3f310800000000000000503b4c7697",
        "3f31310d503b4c760100503b4c761b",
        "3f3108000000000000002bc037bd29",
        "3f3131222bc037bd01002bc037bd54",
        "3f31080000000000000004eb55f684",
        "3f31310c04eb55f6010004eb55f6f5",
    ];

    #[test]
    fn captures_round_trip() {
        for capture in CAPTURES {
            let data = hex(capture);
            assert_eq!(Packet::parse(&data).unwrap().encode(), data, "{capture}");
        }
    }

    #[test]
    fn rejects_damaged_packets() {
        assert_eq!(Packet::parse(&[0; 10]), Err(ParseError::TooShort));
        assert!(matches!(
            Packet::parse(&hex("3f3120000000000000000000000063")),
            Err(ParseError::BadChecksum { .. })
        ));
    }
}
