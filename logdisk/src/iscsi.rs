//! The connection: iSCSI (RFC 7143) as Windows' initiator speaks it.
//!
//! One connection a session, commands performed one at a time in the order
//! they come, error recovery level 0: whatever is not understood ends the
//! connection.

use std::collections::VecDeque;
use std::io::{Error, ErrorKind, Read, Result, Write};
use std::sync::{Mutex, PoisonError};

use crate::disk::Disk;
use crate::scsi::{Reply, brings, perform};

/// The most data in one PDU to this side.
const TAKES: usize = 256 << 10;
/// The most data in one go, asked for or sent.
const BURST: usize = 1 << 20;
/// That, for an initiator that does not say (RFC 7143, 13.13).
const BURST_UNSAID: usize = 256 << 10;
/// The most data of one command: more is refused.
const MOST: u64 = 64 << 20;
/// Commands the initiator may send ahead.
const AHEAD: u32 = 32;

/// A disk and the name it is found by.
#[derive(Debug)]
pub struct Target {
    /// Its iSCSI name.
    pub name: String,
    /// Its serial number.
    pub serial: String,
    /// The disk.
    pub disk: Mutex<Disk>,
}

/// One message: its header and its data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pdu {
    /// The basic header segment.
    pub head: [u8; 48],
    /// The data segment, without its padding.
    pub data: Vec<u8>,
}

impl Pdu {
    /// A message of `kind` with these flags and nothing else.
    #[must_use]
    pub const fn new(kind: u8, flags: u8) -> Self {
        let mut head = [0; 48];
        head[0] = kind;
        head[1] = flags;
        Self {
            head,
            data: Vec::new(),
        }
    }

    /// The kind of message.
    #[must_use]
    pub const fn kind(&self) -> u8 {
        self.head[0] & 0x3F
    }

    /// The number at byte `at` of the header.
    #[must_use]
    pub fn word(&self, at: usize) -> u32 {
        let mut b = [0; 4];
        b.copy_from_slice(&self.head[at..at + 4]);
        u32::from_be_bytes(b)
    }

    /// Sets the number at byte `at` of the header.
    pub fn set(&mut self, at: usize, to: u32) {
        self.head[at..at + 4].copy_from_slice(&to.to_be_bytes());
    }

    /// Copies bytes `at` of `from`'s header: a task's tag, a LUN.
    fn like(mut self, from: &Self, at: std::ops::Range<usize>) -> Self {
        self.head[at.clone()].copy_from_slice(&from.head[at]);
        self
    }

    /// Reads the next one. `None`: the other end closed between two.
    ///
    /// # Errors
    ///
    /// The connection's, or more data than was agreed.
    pub fn read(from: &mut impl Read) -> Result<Option<Self>> {
        let mut p = Self::new(0, 0);
        if from.read(&mut p.head[..1])? == 0 {
            return Ok(None);
        }
        from.read_exact(&mut p.head[1..])?;
        let len = p.word(4) as usize & 0xFF_FFFF;
        if len > TAKES {
            return Err(odd("more data than agreed"));
        }
        let mut more = vec![0; usize::from(p.head[4]) * 4];
        from.read_exact(&mut more)?;
        p.data = vec![0; len.next_multiple_of(4)];
        from.read_exact(&mut p.data)?;
        p.data.truncate(len);
        Ok(Some(p))
    }

    /// Sends it.
    ///
    /// # Errors
    ///
    /// The connection's.
    pub fn write(&self, to: &mut impl Write) -> Result<()> {
        let len = self.data.len();
        let mut all = self.head.to_vec();
        all[4] = 0;
        all[5..8].copy_from_slice(&(len as u32).to_be_bytes()[1..]);
        all.extend_from_slice(&self.data);
        all.resize(48 + len.next_multiple_of(4), 0);
        to.write_all(&all)
    }
}

fn odd(why: &str) -> Error {
    Error::new(ErrorKind::InvalidData, why)
}

/// The `key=value` pairs of a login or text message.
fn pairs(data: &[u8]) -> Result<Vec<(String, String)>> {
    let text = std::str::from_utf8(data).map_err(|_| odd("text that is none"))?;
    let lines = text.split('\0').filter(|l| !l.is_empty());
    lines
        .map(|l| {
            let (k, v) = l
                .split_once('=')
                .ok_or_else(|| odd("a key without a value"))?;
            Ok((k.to_owned(), v.to_owned()))
        })
        .collect()
}

fn say(out: &mut Vec<u8>, key: &str, value: &str) {
    out.extend_from_slice(format!("{key}={value}\0").as_bytes());
}

/// A connection.
struct Session<'a, S> {
    stream: S,
    targets: &'a [Target],
    /// Where this side is reached: told to who asks for the targets.
    address: String,
    /// The target logged into; none in a session that only asks for them.
    target: Option<&'a Target>,
    /// Commands taken: the number of the next.
    next: u32,
    /// Status sent: the number of the next.
    status: u32,
    /// The most data in one PDU to the other side.
    gives: usize,
    /// The most data in one go, both ways.
    burst: usize,
    /// The writes whose answer the initiator may not have yet: the number of
    /// that status, and the number of the write.
    written: VecDeque<(u32, u64)>,
    /// How many writes it has the answer to.
    answered: u64,
    /// Come while a command's data was waited for.
    waiting: VecDeque<Pdu>,
    /// Told of every command: its bytes and what came of it.
    trace: &'a (dyn Fn(&str) + Sync),
}

/// Serves `targets` on a connection until it ends.
///
/// # Errors
///
/// The connection's, or the initiator said what is not understood.
pub fn serve<S: Read + Write>(
    stream: S,
    targets: &[Target],
    address: &str,
    trace: &(dyn Fn(&str) + Sync),
) -> Result<()> {
    let mut s = Session {
        stream,
        targets,
        address: address.to_owned(),
        target: None,
        next: 0,
        status: 1,
        gives: 8192,
        burst: BURST_UNSAID,
        written: VecDeque::new(),
        answered: 0,
        waiting: VecDeque::new(),
        trace,
    };
    if !s.login()? {
        return Ok(());
    }
    loop {
        let p = match s.waiting.pop_front() {
            Some(p) => p,
            None => match Pdu::read(&mut s.stream)? {
                Some(p) => p,
                None => return Ok(()),
            },
        };
        if !s.answer(&p)? {
            return Ok(());
        }
    }
}

impl<S: Read + Write> Session<'_, S> {
    /// Sends `p` with this side's numbers. `ends`: it ends a command, so its
    /// status has a number of its own.
    fn send(&mut self, mut p: Pdu, ends: bool) -> Result<()> {
        p.set(24, self.status);
        p.set(28, self.next);
        p.set(32, self.next.wrapping_add(AHEAD - 1));
        self.status = self.status.wrapping_add(u32::from(ends));
        p.write(&mut self.stream)
    }

    /// Whether anything is to come after it.
    fn login(&mut self) -> Result<bool> {
        let mut target = None;
        let mut discovery = false;
        loop {
            let Some(p) = Pdu::read(&mut self.stream)? else {
                return Ok(false);
            };
            if p.kind() != 0x03 {
                return Err(odd("no login"));
            }
            self.next = p.word(24);
            let (flags, stage) = (p.head[1], (p.head[1] >> 2) & 3);
            if flags & 0x40 != 0 {
                return Err(odd("a login in pieces"));
            }
            let mut said = Vec::new();
            for (k, v) in pairs(&p.data)? {
                match k.as_str() {
                    "SessionType" => discovery = v == "Discovery",
                    "TargetName" => target = Some(v),
                    "AuthMethod" if v.split(',').any(|m| m == "None") => {
                        say(&mut said, &k, "None");
                    }
                    "AuthMethod" => return Err(odd("a login that must be proved")),
                    "MaxRecvDataSegmentLength" => {
                        let n: usize = v.parse().map_err(|_| odd("a length that is none"))?;
                        self.gives = n.clamp(512, TAKES);
                        say(&mut said, &k, &TAKES.to_string());
                    }
                    "HeaderDigest" | "DataDigest" => say(&mut said, &k, "None"),
                    // The answers with which nothing comes unasked but what
                    // is in the command itself.
                    "InitialR2T" => say(&mut said, &k, "Yes"),
                    "ImmediateData" => say(&mut said, &k, &v),
                    "MaxBurstLength" | "FirstBurstLength" => {
                        let n: usize = v.parse().map_err(|_| odd("a length that is none"))?;
                        let n = n.clamp(512, BURST);
                        if k == "MaxBurstLength" {
                            self.burst = n;
                        }
                        say(&mut said, &k, &n.to_string());
                    }
                    "DataPDUInOrder" | "DataSequenceInOrder" => say(&mut said, &k, "Yes"),
                    "MaxConnections" | "MaxOutstandingR2T" => say(&mut said, &k, "1"),
                    "ErrorRecoveryLevel" | "DefaultTime2Retain" => say(&mut said, &k, "0"),
                    "DefaultTime2Wait" => say(&mut said, &k, &v),
                    "IFMarker" | "OFMarker" => say(&mut said, &k, "No"),
                    // Told, not asked.
                    "InitiatorName" | "InitiatorAlias" => {}
                    _ => say(&mut said, &k, "NotUnderstood"),
                }
            }
            let mut r = Pdu::new(0x23, flags & 0x8F)
                .like(&p, 8..14)
                .like(&p, 16..20);
            // The session's own handle, once it is over.
            let over = flags & 0x80 != 0 && flags & 3 == 3;
            r.head[15] = u8::from(over);
            if self.target.is_none() && !discovery {
                let name = target.take().ok_or_else(|| odd("a login to nothing"))?;
                self.target = self.targets.iter().find(|t| t.name == name);
                if self.target.is_none() {
                    // Not found.
                    r.head[36..38].copy_from_slice(&[2, 3]);
                    self.send(r, true)?;
                    return Ok(false);
                }
                say(&mut said, "TargetPortalGroupTag", "1");
                // What an earlier session wrote is over.
                if let Some(t) = self.target {
                    let disk = t.disk.lock().unwrap_or_else(PoisonError::into_inner);
                    self.answered = disk.counts.writes;
                }
            }
            (self.trace)(&format!("login stage {stage}: {:?}", pairs(&p.data)?));
            r.data = said;
            self.send(r, true)?;
            if over {
                return Ok(true);
            }
        }
    }

    /// Whether the connection goes on.
    fn answer(&mut self, p: &Pdu) -> Result<bool> {
        // An immediate message has a command's number and does not use it up.
        if p.head[0] & 0x40 == 0 && matches!(p.kind(), 0x00..=0x04 | 0x06) {
            if p.word(24) != self.next {
                return Err(odd("a command out of order"));
            }
            self.next = self.next.wrapping_add(1);
        }
        match p.kind() {
            // Are you there.
            0x00 => {
                if p.word(16) != u32::MAX {
                    let mut r = Pdu::new(0x20, 0x80).like(p, 8..20);
                    r.set(20, u32::MAX);
                    r.data.clone_from(&p.data);
                    self.send(r, true)?;
                }
            }
            0x01 => self.command(p)?,
            // Forget a command: each is over before the next is looked at.
            0x02 => {
                (self.trace)(&format!("task management {}", p.head[1] & 0x7F));
                self.send(Pdu::new(0x22, 0x80).like(p, 16..20), true)?;
            }
            0x04 => {
                let mut r = Pdu::new(0x24, 0x80).like(p, 16..20);
                r.set(20, u32::MAX);
                for (k, v) in pairs(&p.data)? {
                    if k != "SendTargets" {
                        say(&mut r.data, &k, "NotUnderstood");
                        continue;
                    }
                    for t in self.targets.iter().filter(|t| v == "All" || v == t.name) {
                        say(&mut r.data, "TargetName", &t.name);
                        say(&mut r.data, "TargetAddress", &format!("{},1", self.address));
                    }
                }
                self.send(r, true)?;
            }
            0x06 => {
                self.send(Pdu::new(0x26, 0x80).like(p, 16..20), true)?;
                return Ok(false);
            }
            _ => return Err(odd("a message not known")),
        }
        Ok(true)
    }

    fn command(&mut self, p: &Pdu) -> Result<()> {
        let target = self.target.ok_or_else(|| odd("a command to no target"))?;
        let mut cdb = [0; 16];
        cdb.copy_from_slice(&p.head[32..48]);
        // The status it waits for next: it has every one before.
        while let Some(&(status, write)) = self.written.front() {
            if p.word(28).wrapping_sub(status) as i32 <= 0 {
                break;
            }
            self.answered = write;
            self.written.pop_front();
        }
        let expected = p.word(20) as usize;
        let brought = match brings(&cdb) {
            Some(n) if n <= MOST && n == expected as u64 => self.data_of(p, expected)?,
            Some(_) => return Err(odd("a write of another length than it says")),
            None if p.head[1] & 0x20 != 0 && expected > 0 => {
                // It brings what no command of ours takes, a list of
                // parameters: take it, and refuse the command.
                self.data_of(p, expected)?
            }
            None => Vec::new(),
        };
        let reply = if p.head[8..16].iter().any(|b| *b != 0) {
            match cdb[0] {
                // There is no such unit; what there is, any may ask.
                0xA0 => self.perform(target, &cdb, &brought),
                0x12 => Reply::Data([vec![0x7F, 0, 6, 0x12, 31], vec![0; 31]].concat()),
                _ => Reply::Sense(5, 0x25, 0),
            }
        } else {
            self.perform(target, &cdb, &brought)
        };
        let came = match &reply {
            Reply::Data(d) => format!("{} bytes", d.len()),
            Reply::Sense(k, a, q) => format!("REFUSED {k:x}/{a:02x}/{q:02x}"),
        };
        let bytes = format!("{:032x}", u128::from_be_bytes(cdb));
        // How it was sent: its queue attribute (2: ordered), and whether the
        // initiator had every answer before it, so knew what was over.
        let (queued, knew) = (p.head[1] & 7, p.word(28) == self.status);
        (self.trace)(&format!(
            "scsi {bytes} expects {expected}: {came}; queue {queued}, {}",
            if knew {
                "after all before it"
            } else {
                "beside others"
            }
        ));
        match reply {
            Reply::Data(d) if !d.is_empty() => self.data_in(p, &cdb, d, expected),
            Reply::Data(_) => {
                let missing = if brings(&cdb).is_some() { 0 } else { expected };
                self.respond(p, None, missing)
            }
            Reply::Sense(k, a, q) => self.respond(p, Some([k, a, q]), expected),
        }
    }

    fn perform(&mut self, t: &Target, cdb: &[u8; 16], data: &[u8]) -> Reply {
        let mut disk = t.disk.lock().unwrap_or_else(PoisonError::into_inner);
        let reply = perform(&mut disk, &t.serial, cdb, data, self.answered);
        if brings(cdb).is_some() {
            self.written.push_back((self.status, disk.counts.writes));
        }
        reply
    }

    /// A command's data: what came with it, and what is asked for now.
    fn data_of(&mut self, p: &Pdu, expected: usize) -> Result<Vec<u8>> {
        if expected as u64 > MOST {
            return Err(odd("too much data"));
        }
        let mut data = p.data.clone();
        let mut asked = 0;
        while data.len() < expected {
            let burst = (expected - data.len()).min(self.burst);
            let mut r = Pdu::new(0x31, 0x80).like(p, 8..20);
            r.set(20, asked + 1);
            r.set(36, asked);
            r.set(40, data.len() as u32);
            r.set(44, burst as u32);
            self.send(r, false)?;
            asked += 1;
            let end = data.len() + burst;
            while data.len() < end {
                let d = Pdu::read(&mut self.stream)?.ok_or(ErrorKind::UnexpectedEof)?;
                if d.kind() != 0x05 {
                    if self.waiting.len() > 2 * AHEAD as usize {
                        return Err(odd("more commands than allowed"));
                    }
                    self.waiting.push_back(d);
                    continue;
                }
                if d.word(16) != p.word(16) || d.word(40) as usize != data.len() {
                    return Err(odd("data out of order"));
                }
                data.extend_from_slice(&d.data);
            }
        }
        if data.len() != expected {
            return Err(odd("more data than asked for"));
        }
        Ok(data)
    }

    /// Sends what a command found, and its status with the last of it.
    fn data_in(&mut self, p: &Pdu, cdb: &[u8; 16], mut d: Vec<u8>, expected: usize) -> Result<()> {
        // A command that says how much it wants gets no more.
        let wanted = match cdb[0] {
            0x12 => (usize::from(cdb[3]) << 8) | usize::from(cdb[4]),
            0x03 | 0x1A => usize::from(cdb[4]),
            0x5A => (usize::from(cdb[7]) << 8) | usize::from(cdb[8]),
            0x9E => u32::from_be_bytes([cdb[10], cdb[11], cdb[12], cdb[13]]) as usize,
            0xA0 => u32::from_be_bytes([cdb[6], cdb[7], cdb[8], cdb[9]]) as usize,
            _ => usize::MAX,
        };
        d.truncate(wanted);
        let whole = d.len();
        d.truncate(expected);
        let (left, flag) = residual(whole, expected);
        if d.is_empty() {
            return self.respond(p, None, expected);
        }
        let (mut at, mut number) = (0, 0);
        while at < d.len() {
            // Each burst ends with a message that says so.
            let burst = (at / self.burst + 1) * self.burst;
            let end = (at + self.gives).min(burst).min(d.len());
            let last = end == d.len();
            let mut r = Pdu::new(0x25, if end == burst { 0x80 } else { 0 }).like(p, 16..20);
            if last {
                r.head[1] = 0x81 | flag;
                r.set(44, left);
            }
            r.set(20, u32::MAX);
            r.set(36, number);
            r.set(40, at as u32);
            r.data = d[at..end].to_vec();
            self.send(r, last)?;
            (at, number) = (end, number + 1);
        }
        Ok(())
    }

    /// Ends a command, `missing` bytes short of what it expected.
    fn respond(&mut self, p: &Pdu, sense: Option<[u8; 3]>, missing: usize) -> Result<()> {
        let mut r = Pdu::new(0x21, 0x80).like(p, 16..20);
        if missing > 0 {
            r.head[1] |= 0x02;
            r.set(44, missing as u32);
        }
        if let Some([key, code, qualifier]) = sense {
            r.head[3] = 2;
            let mut d = vec![0; 20];
            d[1] = 18;
            d[2] = 0x70;
            d[4] = key;
            d[9] = 10;
            d[14] = code;
            d[15] = qualifier;
            r.data = d;
        }
        self.send(r, true)
    }
}

/// How far `whole` bytes are from the `expected`, and the flag that says
/// on which side.
fn residual(whole: usize, expected: usize) -> (u32, u8) {
    match whole.cmp(&expected) {
        std::cmp::Ordering::Less => ((expected - whole) as u32, 0x02),
        std::cmp::Ordering::Equal => (0, 0),
        std::cmp::Ordering::Greater => ((whole - expected) as u32, 0x04),
    }
}
