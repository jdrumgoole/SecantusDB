//! What a gateway and a keeper say to each other: frames of
//! `length(4) crc32(4) body`, integers little-endian. Requests are answered in
//! order, one reply to each.

use std::fmt;
use std::io;
use std::sync::Arc;

/// Who may write: the higher wins, and no two gateways have the same.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ballot {
    pub round: u64,
    pub id: [u8; 16],
}

impl fmt::Display for Ballot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}-{}", self.round, hex(&self.id))
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Drawn when a keeper's disk is first used.
pub type KeeperId = [u8; 16];

/// Drawn when a store is first used with keepers. A keeper has the log of one
/// store: two whose gateways used the same keepers would give up each other's
/// writes.
pub type StoreId = [u8; 16];
pub const NO_STORE: StoreId = [0; 16];

pub type Segment = Arc<Vec<u8>>;

/// What a keeper holds of one volume: the segments `base+1..=end`, as `ballot`
/// had them. Everything up to `base` is in the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Extent {
    pub ballot: Ballot,
    pub base: u64,
    pub end: u64,
}

/// Every one but `Look` is refused if its ballot is lower than one the
/// keeper has seen.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Request {
    /// The highest ballot seen, and whose log it is.
    Look,
    Promise {
        ballot: Ballot,
        store: StoreId,
    },
    Fetch {
        ballot: Ballot,
        volume: String,
    },
    /// Hold these segments, `base+1` and on, in place of what is held of the
    /// volume.
    Start {
        ballot: Ballot,
        volume: String,
        base: u64,
        segments: Vec<Segment>,
    },
    Append {
        ballot: Ballot,
        volume: String,
        base: u64,
        seq: u64,
        segment: Segment,
    },
    Trim {
        ballot: Ballot,
        volume: String,
        upto: u64,
    },
    Forget {
        ballot: Ballot,
        volume: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Reply {
    Seen {
        ballot: Ballot,
        store: StoreId,
    },
    Promised {
        volumes: Vec<(String, Extent)>,
    },
    Fetched {
        volume: String,
        held: Option<(Ballot, u64, Vec<Segment>)>,
    },
    /// What of the volume is on the keeper's disk at the asker's ballot.
    Holds {
        volume: String,
        base: u64,
        end: u64,
    },
    /// It lacks what comes before: it is to be sent a `Start`.
    Behind {
        volume: String,
    },
    Forgotten {
        volume: String,
    },
    Refused {
        ballot: Ballot,
    },
    /// A promise that was not given: it has the log of another store.
    Other {
        store: StoreId,
    },
}

/// The longest frame either side takes: what may wait of one volume, and the
/// segment that went over.
pub const LONGEST: usize = 256 << 20;
pub const HEAD: usize = 8;

pub(super) fn damaged(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_owned())
}

/// Fields into a byte string.
#[derive(Default)]
pub(super) struct Writer(pub Vec<u8>);

impl Writer {
    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn ballot(&mut self, b: &Ballot) -> &mut Self {
        self.u64(b.round);
        self.0.extend_from_slice(&b.id);
        self
    }
    pub fn str(&mut self, s: &str) -> &mut Self {
        self.bytes(s.as_bytes())
    }
    pub fn bytes(&mut self, b: &[u8]) -> &mut Self {
        self.u32(b.len() as u32);
        self.0.extend_from_slice(b);
        self
    }
    pub fn segments(&mut self, all: &[Segment]) -> &mut Self {
        self.u32(all.len() as u32);
        for one in all {
            self.bytes(one);
        }
        self
    }
}

/// And out of one.
pub(super) struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(rest: &'a [u8]) -> Self {
        Reader { rest }
    }
    pub fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let (head, rest) = self
            .rest
            .split_at_checked(n)
            .ok_or_else(|| damaged("a message ends early"))?;
        self.rest = rest;
        Ok(head)
    }
    pub fn array<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let mut out = [0; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }
    pub fn u8(&mut self) -> io::Result<u8> {
        Ok(self.array::<1>()?[0])
    }
    pub fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    pub fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }
    pub fn ballot(&mut self) -> io::Result<Ballot> {
        Ok(Ballot {
            round: self.u64()?,
            id: self.array()?,
        })
    }
    pub fn bytes(&mut self) -> io::Result<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }
    pub fn str(&mut self) -> io::Result<String> {
        String::from_utf8(self.bytes()?.to_vec()).map_err(|_| damaged("a name that is not UTF-8"))
    }
    pub fn segments(&mut self) -> io::Result<Vec<Segment>> {
        (0..self.u32()?)
            .map(|_| Ok(Arc::new(self.bytes()?.to_vec())))
            .collect()
    }
    /// How many bytes are left.
    pub fn left(&self) -> usize {
        self.rest.len()
    }
    pub fn end(self) -> io::Result<()> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(damaged("a message is longer than it says"))
        }
    }
}

/// A body as it goes over the wire.
fn frame(w: Writer) -> Vec<u8> {
    let mut out = w.0;
    let len = (out.len() - HEAD) as u32;
    let crc = crc32fast::hash(&out[HEAD..]);
    out[..4].copy_from_slice(&len.to_le_bytes());
    out[4..HEAD].copy_from_slice(&crc.to_le_bytes());
    out
}

/// The length and checksum a frame begins with.
pub(super) fn head(bytes: [u8; HEAD]) -> io::Result<(usize, u32)> {
    let mut r = Reader::new(&bytes);
    let (len, crc) = (r.u32()? as usize, r.u32()?);
    if len > LONGEST {
        return Err(damaged("a message too long"));
    }
    Ok((len, crc))
}

pub(super) fn whole(body: &[u8], crc: u32) -> io::Result<()> {
    if crc32fast::hash(body) == crc {
        Ok(())
    } else {
        Err(damaged("a message fails its checksum"))
    }
}

impl Request {
    /// Whose request it is. Anybody may look.
    pub fn ballot(&self) -> Option<Ballot> {
        match self {
            Request::Look => None,
            Request::Promise { ballot, .. }
            | Request::Fetch { ballot, .. }
            | Request::Start { ballot, .. }
            | Request::Append { ballot, .. }
            | Request::Trim { ballot, .. }
            | Request::Forget { ballot, .. } => Some(*ballot),
        }
    }

    /// The one volume it is about, if it is.
    pub fn volume(&self) -> Option<&str> {
        match self {
            Request::Look | Request::Promise { .. } => None,
            Request::Fetch { volume, .. }
            | Request::Start { volume, .. }
            | Request::Append { volume, .. }
            | Request::Trim { volume, .. }
            | Request::Forget { volume, .. } => Some(volume),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer(vec![0; HEAD]);
        match self {
            Request::Look => {
                w.u8(0);
            }
            Request::Promise { ballot, store } => {
                w.u8(1).ballot(ballot).0.extend_from_slice(store);
            }
            Request::Fetch { ballot, volume } => {
                w.u8(2).ballot(ballot).str(volume);
            }
            Request::Start {
                ballot,
                volume,
                base,
                segments,
            } => {
                w.u8(3).ballot(ballot).str(volume).u64(*base);
                w.segments(segments);
            }
            Request::Append {
                ballot,
                volume,
                base,
                seq,
                segment,
            } => {
                w.u8(4).ballot(ballot).str(volume).u64(*base).u64(*seq);
                w.bytes(segment);
            }
            Request::Trim {
                ballot,
                volume,
                upto,
            } => {
                w.u8(5).ballot(ballot).str(volume).u64(*upto);
            }
            Request::Forget { ballot, volume } => {
                w.u8(6).ballot(ballot).str(volume);
            }
        }
        frame(w)
    }

    pub fn decode(body: &[u8]) -> io::Result<Request> {
        let mut r = Reader::new(body);
        let out = match r.u8()? {
            0 => Request::Look,
            1 => Request::Promise {
                ballot: r.ballot()?,
                store: r.array()?,
            },
            2 => Request::Fetch {
                ballot: r.ballot()?,
                volume: r.str()?,
            },
            3 => Request::Start {
                ballot: r.ballot()?,
                volume: r.str()?,
                base: r.u64()?,
                segments: r.segments()?,
            },
            4 => Request::Append {
                ballot: r.ballot()?,
                volume: r.str()?,
                base: r.u64()?,
                seq: r.u64()?,
                segment: Arc::new(r.bytes()?.to_vec()),
            },
            5 => Request::Trim {
                ballot: r.ballot()?,
                volume: r.str()?,
                upto: r.u64()?,
            },
            6 => Request::Forget {
                ballot: r.ballot()?,
                volume: r.str()?,
            },
            _ => return Err(damaged("an unknown request")),
        };
        r.end()?;
        Ok(out)
    }

    /// About how much memory it takes while it waits to be sent.
    pub fn size(&self) -> usize {
        match self {
            Request::Start { segments, .. } => segments.iter().map(|s| s.len()).sum(),
            Request::Append { segment, .. } => segment.len(),
            _ => 0,
        }
    }
}

impl Reply {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer(vec![0; HEAD]);
        match self {
            Reply::Seen { ballot, store } => {
                w.u8(0).ballot(ballot).0.extend_from_slice(store);
            }
            Reply::Promised { volumes } => {
                w.u8(1).u32(volumes.len() as u32);
                for (volume, e) in volumes {
                    w.str(volume).ballot(&e.ballot).u64(e.base).u64(e.end);
                }
            }
            Reply::Fetched { volume, held } => {
                w.u8(2).str(volume).u8(u8::from(held.is_some()));
                if let Some((ballot, base, segments)) = held {
                    w.ballot(ballot).u64(*base).segments(segments);
                }
            }
            Reply::Holds { volume, base, end } => {
                w.u8(3).str(volume).u64(*base).u64(*end);
            }
            Reply::Behind { volume } => {
                w.u8(4).str(volume);
            }
            Reply::Forgotten { volume } => {
                w.u8(5).str(volume);
            }
            Reply::Refused { ballot } => {
                w.u8(6).ballot(ballot);
            }
            Reply::Other { store } => {
                w.u8(7).0.extend_from_slice(store);
            }
        }
        frame(w)
    }

    pub fn decode(body: &[u8]) -> io::Result<Reply> {
        let mut r = Reader::new(body);
        let out = match r.u8()? {
            0 => Reply::Seen {
                ballot: r.ballot()?,
                store: r.array()?,
            },
            1 => Reply::Promised {
                volumes: (0..r.u32()?)
                    .map(|_| {
                        let volume = r.str()?;
                        let (ballot, base, end) = (r.ballot()?, r.u64()?, r.u64()?);
                        Ok((volume, Extent { ballot, base, end }))
                    })
                    .collect::<io::Result<_>>()?,
            },
            2 => Reply::Fetched {
                volume: r.str()?,
                held: match r.u8()? {
                    0 => None,
                    _ => Some((r.ballot()?, r.u64()?, r.segments()?)),
                },
            },
            3 => Reply::Holds {
                volume: r.str()?,
                base: r.u64()?,
                end: r.u64()?,
            },
            4 => Reply::Behind { volume: r.str()? },
            5 => Reply::Forgotten { volume: r.str()? },
            6 => Reply::Refused {
                ballot: r.ballot()?,
            },
            7 => Reply::Other { store: r.array()? },
            _ => return Err(damaged("an unknown reply")),
        };
        r.end()?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_said_is_what_is_heard() {
        let ballot = Ballot {
            round: 7,
            id: [9; 16],
        };
        let volume = || "a-volume".to_string();
        let segment = Arc::new(vec![1, 2, 3]);
        let requests = [
            Request::Look,
            Request::Promise {
                ballot,
                store: [3; 16],
            },
            Request::Fetch {
                ballot,
                volume: volume(),
            },
            Request::Start {
                ballot,
                volume: volume(),
                base: 4,
                segments: vec![segment.clone(), Arc::default()],
            },
            Request::Append {
                ballot,
                volume: volume(),
                base: 4,
                seq: 5,
                segment: segment.clone(),
            },
            Request::Trim {
                ballot,
                volume: volume(),
                upto: 5,
            },
            Request::Forget {
                ballot,
                volume: volume(),
            },
        ];
        let parts = |bytes: &[u8]| {
            let (len, crc) = head(bytes[..HEAD].try_into().unwrap()).unwrap();
            assert_eq!(bytes.len(), HEAD + len);
            whole(&bytes[HEAD..], crc).unwrap();
            assert!(whole(&bytes[HEAD..], crc ^ 1).is_err());
            bytes[HEAD..].to_vec()
        };
        for request in requests {
            let body = parts(&request.encode());
            assert_eq!(Request::decode(&body).unwrap(), request);
            for cut in 0..body.len() {
                assert!(Request::decode(&body[..cut]).is_err(), "{request:?}");
            }
        }
        let extent = Extent {
            ballot,
            base: 1,
            end: 2,
        };
        let replies = [
            Reply::Seen {
                ballot,
                store: [3; 16],
            },
            Reply::Other { store: [3; 16] },
            Reply::Promised {
                volumes: vec![(volume(), extent), (volume(), extent)],
            },
            Reply::Fetched {
                volume: volume(),
                held: None,
            },
            Reply::Fetched {
                volume: volume(),
                held: Some((ballot, 3, vec![segment])),
            },
            Reply::Holds {
                volume: volume(),
                base: 1,
                end: 2,
            },
            Reply::Behind { volume: volume() },
            Reply::Forgotten { volume: volume() },
            Reply::Refused { ballot },
        ];
        for reply in replies {
            let body = parts(&reply.encode());
            assert_eq!(Reply::decode(&body).unwrap(), reply);
            for cut in 0..body.len() {
                assert!(Reply::decode(&body[..cut]).is_err(), "{reply:?}");
            }
        }
    }
}
