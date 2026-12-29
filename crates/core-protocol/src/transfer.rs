use serde::{Deserialize, Serialize};

pub const FILES: u32 = 1;
pub const MAX_BYTES: u64 = 64 << 30;
pub const MAX_ENTRIES: u32 = 10_000;
pub const MAX_DEPTH: usize = 32;
pub const BLOCK: usize = 1024;
pub const WINDOW: usize = 64;

pub fn negotiate(local: bool, remote: u32) -> u32 {
    if local {
        remote & FILES
    } else {
        0
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Offer {
    pub name: String,
    pub directory: bool,
    pub bytes: u64,
    pub entries: u32,
}

#[derive(Clone, Serialize, Deserialize)]
pub enum Block {
    Entry { path: String, size: Option<u64> },
    Data(Vec<u8>),
    End([u8; 32]),
}

#[derive(Clone, Serialize, Deserialize)]
pub enum Packet {
    Offer(Offer),
    Accept,
    Refuse,
    Chunk { index: u64, block: Block },
    Ack { next: u64, mask: u64 },
    Cancel,
    Done,
}

impl Packet {
    pub fn valid(&self) -> bool {
        match self {
            Self::Offer(o) => {
                (1..=MAX_ENTRIES).contains(&o.entries)
                    && o.bytes <= MAX_BYTES
                    && (o.directory || o.entries == 1)
                    && (1..=BLOCK).contains(&o.name.len())
            }
            Self::Chunk { index, block } => {
                *index <= MAX_BYTES / BLOCK as u64 + 2 * u64::from(MAX_ENTRIES)
                    && match block {
                        Block::Entry { path, size } => {
                            path.len() <= BLOCK && size.is_none_or(|s| s <= MAX_BYTES)
                        }
                        Block::Data(data) => (1..=BLOCK).contains(&data.len()),
                        Block::End(_) => true,
                    }
            }
            _ => true,
        }
    }
}

#[test]
fn v3_bounds_capabilities_and_redaction() {
    use crate::ControlMessage;
    assert_eq!(negotiate(false, u32::MAX), 0);
    assert_eq!(negotiate(true, !FILES), 0);
    assert_eq!(negotiate(true, u32::MAX), FILES);
    for block in [
        Block::Entry {
            path: "secret".repeat(170),
            size: Some(MAX_BYTES),
        },
        Block::Data(vec![255; BLOCK]),
    ] {
        let msg = ControlMessage::Transfer {
            session_id: 7,
            id: 1,
            packet: Packet::Chunk { index: 42, block },
        };
        let mut bytes = msg.to_packet().unwrap();
        assert!(bytes.len() + 24 + 48 <= 1280);
        assert_eq!(
            ControlMessage::from_packet(&bytes).unwrap().session_id(),
            Some(7)
        );
        assert!(!format!("{msg:?}").contains("secret"));
        bytes.push(0);
        assert!(ControlMessage::from_packet(&bytes).is_err());
    }
    assert!(!Packet::Chunk {
        index: 0,
        block: Block::Data(vec![0; BLOCK + 1])
    }
    .valid());
}
