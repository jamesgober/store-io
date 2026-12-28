//! A whole session as an initiator sees it, and the log it leaves.

use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::sync::Mutex;

use store_io_logdisk::disk::{Disk, FLUSH, FUA, HELD, LEFT, MAGIC, MARK, SECTOR};
use store_io_logdisk::iscsi::{Pdu, Target, serve};

const NAME: &str = "iqn.test:disk";

struct Initiator {
    stream: TcpStream,
    command: u32,
    /// The number of the status it waits for next.
    status: u32,
}

impl Initiator {
    fn say(&mut self, mut p: Pdu) {
        p.set(24, self.command);
        p.set(28, self.status);
        if p.head[0] & 0x40 == 0 && p.kind() != 0x05 {
            self.command += 1;
        }
        p.write(&mut self.stream).unwrap();
    }

    fn hear(&mut self, kind: u8) -> Pdu {
        let p = Pdu::read(&mut self.stream).unwrap().expect("an answer");
        assert_eq!(p.kind(), kind, "{p:?}");
        // Data has a status only where it says so; a wish for data none.
        if kind != 0x31 && (kind != 0x25 || p.head[1] & 1 != 0) {
            self.status = p.word(24) + 1;
        }
        p
    }

    fn login(&mut self, text: &str) -> Pdu {
        // Straight from the operational stage to the full one.
        let mut p = Pdu::new(0x43, 0x87);
        p.data = text.replace('\n', "\0").into_bytes();
        self.say(p);
        self.hear(0x23)
    }

    fn command(&mut self, tag: u32, flags: u8, cdb: &[u8], expects: u32, data: &[u8]) {
        let mut p = Pdu::new(0x01, 0x80 | flags);
        p.set(16, tag);
        p.set(20, expects);
        p.head[32..32 + cdb.len()].copy_from_slice(cdb);
        p.data = data.to_vec();
        self.say(p);
    }

    fn data_out(&mut self, r2t: &Pdu, all: &[u8]) {
        let (at, len) = (r2t.word(40) as usize, r2t.word(44) as usize);
        for (i, piece) in all[at..at + len].chunks(100_000).enumerate() {
            let mut d = Pdu::new(0x05, 0);
            d.set(16, r2t.word(16));
            d.set(40, (at + i * 100_000) as u32);
            d.data = piece.to_vec();
            self.say(d);
        }
    }
}

/// Runs `with` as the initiator of a disk of 8 MiB, and returns the log.
fn session(name: &str, with: impl FnOnce(&mut Initiator)) -> Vec<u8> {
    let log = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let mut disk = Disk::new(vec![0; 8 << 20]);
    disk.log_to(std::fs::File::create(&log).unwrap()).unwrap();
    let targets = [Target {
        name: NAME.to_owned(),
        serial: "1".to_owned(),
        disk: Mutex::new(disk),
    }];
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    std::thread::scope(|s| {
        let served = s.spawn(|| {
            let (stream, _) = listener.accept().unwrap();
            serve(&stream, &targets, "127.0.0.1:1", &|_| ())
        });
        let mut i = Initiator {
            stream,
            command: 7,
            status: 0,
        };
        with(&mut i);
        drop(i);
        served.join().unwrap().unwrap();
    });
    let mut disk = targets[0].disk.lock().unwrap();
    disk.mark("the end").unwrap();
    disk.close_log().unwrap();
    std::fs::read(&log).unwrap()
}

/// Sector, sectors, flags and name of every entry.
fn entries(log: &[u8]) -> Vec<(u64, u64, u64, String)> {
    let n = |at: usize| u64::from_le_bytes(log[at..at + 8].try_into().unwrap());
    assert_eq!((n(0), n(8)), (MAGIC, 1));
    let mut at = SECTOR;
    let mut out = Vec::new();
    for _ in 0..n(16) {
        let name = &log[at + 32..at + 32 + n(at + 24) as usize];
        out.push((
            n(at),
            n(at + 8),
            n(at + 16),
            String::from_utf8_lossy(name).into_owned(),
        ));
        at += SECTOR + n(at + 8) as usize * SECTOR;
    }
    assert_eq!(at, log.len());
    out
}

#[test]
fn test_a_session_writes_reads_and_leaves_its_log() {
    let big: Vec<u8> = (0..3 << 20).map(|i: u32| (i % 251) as u8).collect();
    let log = session("session.log", |i| {
        let said = i.login(&format!(
            "InitiatorName=a\nSessionType=Normal\nTargetName={NAME}\nInitialR2T=No\n\
             MaxRecvDataSegmentLength=65536\nMaxBurstLength=1000000\nX-odd=1\n"
        ));
        assert_eq!(
            (said.head[1] & 0x83, said.head[36], said.head[15]),
            (0x83, 0, 1)
        );
        let text = String::from_utf8(said.data).unwrap();
        for has in [
            "TargetPortalGroupTag=1\0",
            "InitialR2T=Yes\0",
            "MaxBurstLength=1000000\0",
            "X-odd=NotUnderstood\0",
        ] {
            assert!(text.contains(has), "{text:?}");
        }

        // A small write brings its data, a durable one.
        let write = [0x2A, 8, 0, 0, 0, 9, 0, 0, 1];
        i.command(1, 0x20, &write, 512, &[5; 512]);
        let done = i.hear(0x21);
        assert_eq!((done.word(16), done.head[3], done.word(44)), (1, 0, 0));

        // A big one is asked for in pieces. Another command comes between.
        let write = [0x2A, 0, 0, 0, 1, 0, 0, 0x18, 0];
        i.command(2, 0x20, &write, big.len() as u32, &big[..1000]);
        let first = i.hear(0x31);
        assert_eq!((first.word(40), first.word(44)), (1000, 1_000_000));
        i.command(3, 0, &[0x35], 0, &[]);
        i.data_out(&first, &big);
        for _ in 0..3 {
            let r = i.hear(0x31);
            i.data_out(&r, &big);
        }
        assert_eq!(i.hear(0x21).word(16), 2);
        // The flush: sent before the write was answered, so not of it.
        assert_eq!(i.hear(0x21).word(16), 3);
        i.command(9, 0, &[0x35], 0, &[]);
        assert_eq!(i.hear(0x21).word(16), 9);

        // Read back, in pieces the initiator takes; the last has the status.
        i.command(
            4,
            0x40,
            &[0x28, 0, 0, 0, 1, 0, 0, 0x18, 0],
            big.len() as u32,
            &[],
        );
        let mut back = Vec::new();
        while back.len() < big.len() {
            let d = i.hear(0x25);
            assert_eq!(d.word(40) as usize, back.len());
            back.extend(d.data);
            let ends = back.len() % 1_000_000 == 0;
            let whole = back.len() == big.len();
            assert_eq!(d.head[1], u8::from(whole) | (u8::from(ends || whole) << 7));
        }
        assert!(back == big);

        // Less than expected, more than expected, and a refusal.
        i.command(5, 0x40, &[0x12, 0, 0, 0, 255], 255, &[]);
        let d = i.hear(0x25);
        assert_eq!((d.data.len(), d.head[1], d.word(44)), (36, 0x83, 219));
        i.command(6, 0x40, &[0x25], 4, &[]);
        let d = i.hear(0x25);
        assert_eq!((d.data.len(), d.head[1], d.word(44)), (4, 0x85, 4));
        i.command(7, 0, &[0x5E], 0, &[]);
        let no = i.hear(0x21);
        assert_eq!((no.head[3], no.data[4], no.data[14]), (2, 5, 0x20));

        // Are you there, and good-bye.
        let mut ping = Pdu::new(0x40, 0x80);
        ping.set(16, 8);
        ping.data = b"hello".to_vec();
        i.say(ping);
        assert_eq!(i.hear(0x20).data, b"hello");
        i.say(Pdu::new(0x06, 0x80));
        let _bye = i.hear(0x26);
    });
    let name = |n: &str| n.to_owned();
    assert_eq!(
        entries(&log),
        [
            (9, 1, HELD | FUA, name("")),
            (9, 1, FUA, name("")),
            (256, 6144, HELD, name("")),
            (0, 0, FLUSH | LEFT, name("")),
            (256, 6144, 0, name("")),
            (0, 0, FLUSH, name("")),
            (0, 0, MARK, name("the end")),
        ]
    );
    assert_eq!(&log[2 * SECTOR..3 * SECTOR], [5; SECTOR]);
}

#[test]
fn test_the_targets_are_told_and_an_unknown_one_is_refused() {
    let _log = session("discovery.log", |i| {
        let _said = i.login("InitiatorName=a\nSessionType=Discovery\n");
        let mut ask = Pdu::new(0x04, 0x80);
        ask.data = b"SendTargets=All\0".to_vec();
        i.say(ask);
        let said = String::from_utf8(i.hear(0x24).data).unwrap();
        assert_eq!(
            said,
            format!("TargetName={NAME}\0TargetAddress=127.0.0.1:1,1\0")
        );
    });
    let _log = session("unknown.log", |i| {
        let said = i.login("InitiatorName=a\nTargetName=iqn.other\n");
        assert_eq!(said.head[36..38], [2, 3]);
    });
}

#[test]
fn test_what_is_not_iscsi_ends_the_connection() {
    let targets = [Target {
        name: NAME.to_owned(),
        serial: "1".to_owned(),
        disk: Mutex::new(Disk::new(vec![0; 1 << 20])),
    }];
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    stream.write_all(&[0x47; 48]).unwrap();
    let (served, _) = listener.accept().unwrap();
    assert!(serve(&served, &targets, "", &|_| ()).is_err());
}
