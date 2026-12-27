//! The agent's side of one connection: it says hello, does as ordered, and
//! writes until the power goes.
//!
//! | The agent says | The controller answers |
//! |---|---|
//! | `hello <boot> <cycles> <unsafe shutdowns> <build>` (`-`: not known) | `make <sizes>` or `look <sizes>` |
//! | after `make`: its changes, then what is there; after `look`: what a reader finds | `open`, `finish`, `again` or `stop` |
//! | `drive <what it is>`, then what a writer finds | `work <next change> <seed> <scene> <flaw> <idle ms> [<region> <end>]...` or `stop` |
//! | its changes | `k` for each attempt, once kept |

use std::io::{BufRead, BufReader, Error, ErrorKind, Write};
use std::net::TcpStream;
use std::sync::Mutex;
use std::time::Duration;

use store_io_engine::{Directory, Store};
use store_io_platform::Platform;

use crate::agent::{Agent, Flaw, Orders, Scene, Site, Sizes, Stop, Witness};
use crate::log::{Event, line};
use crate::model::{Model, Seen};
use crate::rule::Counters;
use crate::wire::seen_text;

/// The connection, and the number of the next line of the log.
#[derive(Debug)]
struct Link(Mutex<(BufReader<TcpStream>, u64)>);

impl Link {
    fn say(&self, text: &str) -> std::io::Result<()> {
        let mut l = self.0.lock().map_err(|_| Error::other("a panic"))?;
        l.0.get_mut().write_all(text.as_bytes())
    }

    fn hear(&self) -> std::io::Result<String> {
        let mut l = self.0.lock().map_err(|_| Error::other("a panic"))?;
        hear(&mut l.0)
    }
}

fn hear(from: &mut BufReader<TcpStream>) -> std::io::Result<String> {
    let mut text = String::new();
    let _n = from.read_line(&mut text)?;
    match text.strip_suffix('\n') {
        Some(line) => Ok(line.to_owned()),
        None => Err(ErrorKind::UnexpectedEof.into()),
    }
}

impl Witness for Link {
    /// An attempt is waited for: were it lost with this machine, what it
    /// wrote would look like nobody's. A receipt lost only makes the judge
    /// ask for less.
    fn note(&self, e: &Event) -> std::io::Result<()> {
        let mut l = self.0.lock().map_err(|_| Error::other("a panic"))?;
        let text = line(l.1, e);
        l.0.get_mut().write_all(text.as_bytes())?;
        l.1 += 1;
        if matches!(e, Event::Try { .. }) && hear(&mut l.0)? != "k" {
            return Err(Error::other("the attempt was not kept"));
        }
        Ok(())
    }
}

/// Who says hello.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    /// Another one after every start of the machine.
    pub boot: Option<String>,
    pub counters: Option<Counters>,
    /// The agent's program: another one is another store-io.
    pub build: String,
}

impl std::fmt::Display for Hello {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "hello {}", self.boot.as_deref().unwrap_or("-"))?;
        match self.counters {
            Some(c) => write!(f, " {} {}", c.cycles, c.unsafe_shutdowns)?,
            None => write!(f, " - -")?,
        }
        write!(f, " {}", self.build)
    }
}

impl Hello {
    /// Reads one back.
    #[must_use]
    pub fn parse(line: &str) -> Option<Self> {
        let ["hello", boot, cycles, unsafe_shutdowns, build] =
            line.split(' ').collect::<Vec<_>>()[..]
        else {
            return None;
        };
        Some(Self {
            boot: (boot != "-").then(|| boot.to_owned()),
            counters: match (cycles, unsafe_shutdowns) {
                ("-", "-") => None,
                (c, u) => Some(Counters {
                    cycles: c.parse().ok()?,
                    unsafe_shutdowns: u.parse().ok()?,
                }),
            },
            build: build.to_owned(),
        })
    }
}

/// How a session ended.
#[derive(Debug)]
pub enum End {
    /// Connect again.
    Again,
    /// The campaign is over.
    Over,
    /// The writing stopped: on the rig, the cut.
    Stopped(Stop),
}

fn odd(line: &str) -> Error {
    Error::new(ErrorKind::InvalidData, format!("not an order: {line:?}"))
}

/// One connection, from hello to its end.
///
/// # Errors
///
/// The connection failed, or the controller said what it should not.
pub fn run<P>(site: &Site<P>, stream: TcpStream, hello: &Hello) -> std::io::Result<End>
where
    P: Platform + Clone + Sync,
    P::Queue: Send,
    Store<P>: Sync,
    Directory<P>: Sync,
{
    stream.set_nodelay(true)?;
    let link = Link(Mutex::new((BufReader::new(stream), 0)));
    link.say(&format!("{hello}\n"))?;
    let order = link.hear()?;
    let (what, sizes) = order.split_once(' ').ok_or_else(|| odd(&order))?;
    let sizes = Sizes::named(sizes).ok_or_else(|| odd(&order))?;
    match what {
        "make" => {
            if let Err(stop) = make(site, &link, sizes) {
                return stopped(&link, stop);
            }
        }
        "look" if !site.is_there() => {
            let why = "the site is not there: is the drive mounted?";
            return stopped(&link, Stop::Site(why.to_owned()));
        }
        "look" => {}
        _ => return Err(odd(&order)),
    }
    link.say(&seen_text(&site.peek()))?;

    let finish = match link.hear()?.as_str() {
        "open" => false,
        "finish" => true,
        "again" => return Ok(End::Again),
        "stop" => return Ok(End::Over),
        other => return Err(odd(other)),
    };
    let opened = match site.open(finish) {
        Ok(o) => o,
        Err(e) => {
            link.say(&seen_text(&Seen {
                trouble: vec![format!("the site does not open for writing: {e}")],
                ..Seen::default()
            }))?;
            // What is left to hear is `stop`.
            let _stop = link.hear()?;
            return Ok(End::Over);
        }
    };
    link.say(&format!("drive {}\n", opened.drive()))?;
    let seen = opened.look();
    link.say(&seen_text(&seen))?;

    let order = link.hear()?;
    if order == "stop" {
        return Ok(End::Over);
    }
    let (mut model, orders) = work(&order, &seen, sizes).ok_or_else(|| odd(&order))?;
    let mut agent = Agent::new(site, opened, &mut model, &link, orders);
    let stop = agent.work();
    drop(agent);
    stopped(&link, stop)
}

/// Says why the writing stopped, if anyone still listens.
fn stopped(link: &Link, stop: Stop) -> std::io::Result<End> {
    let why = format!("{stop:?}").replace(['\n', '\r'], " ");
    let _unheard = link.say(&format!("stopped {why}\n"));
    Ok(End::Stopped(stop))
}

fn make<P>(site: &Site<P>, link: &Link, sizes: Sizes) -> Result<(), Stop>
where
    P: Platform + Clone + Sync,
    P::Queue: Send,
    Store<P>: Sync,
    Directory<P>: Sync,
{
    let mut model = Model::new();
    let orders = Orders {
        seed: 0,
        scene: Scene::Idle,
        flaw: None,
        sizes,
        idle: Duration::ZERO,
    };
    Agent::new(site, site.create()?, &mut model, link, orders).found()
}

fn work(order: &str, seen: &Seen, sizes: Sizes) -> Option<(Model, Orders)> {
    let words: Vec<&str> = order.split(' ').collect();
    let ["work", next, seed, scene, flaw, idle, tails @ ..] = &words[..] else {
        return None;
    };
    let tails = tails.chunks(2).map(|t| match t {
        [name, end] => Some(((*name).to_owned(), end.parse().ok()?)),
        _ => None,
    });
    let tails = tails.collect::<Option<Vec<_>>>()?;
    let orders = Orders {
        seed: seed.parse().ok()?,
        scene: Scene::named(scene)?,
        flaw: match *flaw {
            "-" => None,
            name => Some(Flaw::named(name)?),
        },
        sizes,
        idle: Duration::from_millis(idle.parse().ok()?),
    };
    Some((Model::resume(seen, &tails, next.parse().ok()?), orders))
}
