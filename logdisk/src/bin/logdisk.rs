//! Serves one disk and logs what it is asked.
//!
//! ```text
//! logdisk --mib 128 --log FILE [--image FILE] [--port 3260] [--control 3261] [--trace FILE]
//! ```
//!
//! The disk starts as zeros, or as `--image`. On the control port each line
//! is an order, answered with a line once it is done: `mark NAME` marks the
//! place in the log, `counts` says what the disk was asked, `close` ends the
//! log, `show FILE` makes the disk what the file holds (the log ended),
//! `put AT LEN FROM FILE` puts that part of a file at that byte of the disk,
//! and `end` ends the log and the program. Take the disk offline before
//! `show` and `put`. Both ports are open to this machine only.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::process::ExitCode;
use std::sync::{Arc, Mutex, PoisonError};

use store_io_logdisk::disk::Disk;
use store_io_logdisk::iscsi::{Target, serve};

/// The disk's iSCSI name.
const NAME: &str = "iqn.2026-12.local.store-io:log";

type Failed = Box<dyn std::error::Error + Send + Sync>;

/// `put`'s order: where to, and what.
fn part(order: &str) -> Result<(u64, Vec<u8>), Failed> {
    let mut words = order.splitn(4, ' ');
    let mut next = || words.next().ok_or("put AT LEN FROM FILE");
    let (at, len, from) = (next()?.parse()?, next()?.parse()?, next()?.parse()?);
    let mut file = File::open(next()?)?;
    let _at = file.seek(SeekFrom::Start(from))?;
    let mut data = vec![0; len];
    file.read_exact(&mut data)?;
    Ok((at, data))
}

/// Whether the program goes on.
fn control(stream: TcpStream, target: &Target) -> Result<bool, Failed> {
    let mut to = stream.try_clone()?;
    for line in BufReader::new(stream).lines() {
        let line = line?;
        let mut disk = target.disk.lock().unwrap_or_else(PoisonError::into_inner);
        let said = match line.split_once(' ') {
            Some(("mark", name)) => {
                disk.mark(name)?;
                "marked".to_owned()
            }
            Some(("show", file)) => match disk.show(std::fs::read(file)?) {
                true => "shown".to_owned(),
                false => "refused".to_owned(),
            },
            Some(("put", order)) => {
                let (at, data) = part(order)?;
                match disk.put(at, &data) {
                    true => "put".to_owned(),
                    false => "refused".to_owned(),
                }
            }
            _ if line == "close" => {
                disk.close_log()?;
                "closed".to_owned()
            }
            _ if line == "counts" => format!("{:?}", disk.counts),
            _ if line == "end" => {
                disk.close_log()?;
                writeln!(to, "{:?}", disk.counts)?;
                return Ok(false);
            }
            _ => format!("not an order: {line}"),
        };
        writeln!(to, "{said}")?;
    }
    Ok(true)
}

fn work() -> Result<(), Failed> {
    let (mut mib, mut port, mut control_port) = (128, 3260, 3261);
    let (mut log, mut image, mut trace) = (None, None, None);
    let mut given = std::env::args().skip(1);
    while let Some(key) = given.next() {
        let value = given.next().ok_or_else(|| format!("{key}: no value"))?;
        match key.as_str() {
            "--mib" => mib = value.parse()?,
            "--port" => port = value.parse()?,
            "--control" => control_port = value.parse()?,
            "--log" => log = Some(value),
            "--image" => image = Some(value),
            "--trace" => trace = Some(File::create(value)?),
            _ => return Err(format!("{key}: not known").into()),
        }
    }
    let data = match image {
        Some(file) => std::fs::read(file)?,
        None => vec![0; mib << 20],
    };
    let mut disk = Disk::new(data);
    disk.log_to(File::create(log.ok_or("--log FILE is needed")?)?)?;
    let targets = Arc::new([Target {
        name: NAME.to_owned(),
        serial: "SIO0001".to_owned(),
        disk: Mutex::new(disk),
    }]);
    let local = Ipv4Addr::LOCALHOST;
    let listener = TcpListener::bind((local, port))?;
    let orders = TcpListener::bind((local, control_port))?;
    let trace = Arc::new(trace.map(Mutex::new));
    println!("{NAME} on {local}:{port}");

    let served = Arc::clone(&targets);
    let _server = std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (targets, trace) = (Arc::clone(&served), Arc::clone(&trace));
            let _connection = std::thread::spawn(move || {
                let note = |line: &str| {
                    if let Some(t) = &*trace {
                        let mut t = t.lock().unwrap_or_else(PoisonError::into_inner);
                        let _unwritten = writeln!(t, "{line}");
                    }
                };
                let _slower = stream.set_nodelay(true);
                let end = serve(&stream, &*targets, &format!("{local}:{port}"), &note);
                note(&format!("connection over: {end:?}"));
            });
        }
    });
    for stream in orders.incoming() {
        match control(stream?, &targets[0]) {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(e) => eprintln!("logdisk: an order failed: {e}"),
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    match work() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("logdisk: {e}");
            ExitCode::FAILURE
        }
    }
}
