//! The requests of the engines, from the socket to the store. One thread a connection; an engine keeps its own open.

mod pages;

use crate::log;
use crate::store::{Ask, Content, Put, Refusal, Store};
use crate::tiers::{self, Id};
use crate::wire::{self, Fields, Frame};
use serde_json::json;
use std::fs::{self, File, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// The longest an engine can wait for a content in one request.
const LONGEST_WAIT: u64 = 60_000;

const OPS: &[&str] =
    &["reserve", "commit", "find", "reserve_pages", "commit_pages", "find_pages", "open", "forget", "stats"];

/// What is sent back: the fields, the body, and the descriptor of a content.
type Answer = (Fields, Vec<u8>, Option<Arc<File>>);

/// The socket of a daemon; one left by a daemon that stopped is replaced.
pub fn listen(path: &Path) -> io::Result<UnixListener> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    if UnixStream::connect(path).is_ok() {
        return Err(io::Error::new(io::ErrorKind::AddrInUse, "another daemon answers on this socket"));
    }
    let _ = fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, Permissions::from_mode(0o660))?;
    Ok(listener)
}

pub fn serve(listener: &UnixListener, store: &Arc<Store>) {
    for (number, engine) in listener.incoming().enumerate() {
        let store = store.clone();
        let started = engine.and_then(|engine| {
            thread::Builder::new().name(format!("engine {number}")).spawn(move || {
                let mut connection = Connection { store: &store, number, tickets: Vec::new() };
                if let Err(error) = connection.run(&engine) {
                    log::warn("a connection ended on an error", json!({ "connection": number, "error": error.to_string() }));
                }
            })
        });
        if let Err(error) = started {
            log::error("a connection was lost", json!({ "error": error.to_string() }));
        }
    }
}

struct Connection<'a> {
    store: &'a Store,
    number: usize,
    /// Reserved and not written yet: given back when the engine goes.
    tickets: Vec<Id>,
}

impl Drop for Connection<'_> {
    fn drop(&mut self) {
        self.tickets.iter().for_each(|ticket| self.store.release(*ticket));
    }
}

impl Connection<'_> {
    fn run(&mut self, engine: &UnixStream) -> io::Result<()> {
        let mut count = 0;
        while let Some(frame) = wire::receive(engine)? {
            count += 1;
            let request = format!("{}-{count}", self.number);
            let started = Instant::now();
            let op = OPS.iter().copied().find(|op| *op == frame.fields.text("op")).unwrap_or("unknown");
            let (fields, body, file) = self.answer(op, &frame, &request);
            self.store.metrics.requests.with_label_values(&[op]).observe(started.elapsed().as_secs_f64());
            wire::send(engine, &fields, &body, file.as_deref())?;
        }
        Ok(())
    }

    fn answer(&mut self, op: &str, frame: &Frame, request: &str) -> Answer {
        let fields = &frame.fields;
        let answer = match op {
            "reserve" => self.reserve(fields),
            "commit" => self.commit(frame, request),
            "find" => Ok(self.find(frame, request)),
            "reserve_pages" => self.reserve_pages(frame),
            "commit_pages" => self.commit_pages(frame, request),
            "find_pages" => self.find_pages(frame, request),
            "open" => self.open(fields),
            "forget" => {
                let forgotten = self.store.forget(fields.text("owner"));
                log::info("a user was forgotten", json!({ "requestId": request, "entries": forgotten }));
                Ok((Fields::default().with("forgotten", forgotten), Vec::new(), None))
            }
            "stats" => Ok((Fields::default(), serde_json::to_vec(&self.store.stats()).unwrap_or_default(), None)),
            _ => Err(Refusal::Invalid),
        };
        answer.unwrap_or_else(|refusal| {
            let why = match refusal {
                Refusal::TooShort => "too short",
                Refusal::TooLarge => "too large",
                Refusal::NoRoom => "no room",
                Refusal::Invalid => "invalid request",
            };
            log::warn("a request was refused", json!({ "requestId": request, "op": op, "why": why }));
            (Fields::default().with("refused", why), Vec::new(), None)
        })
    }

    fn reserve(&mut self, fields: &Fields) -> Result<Answer, Refusal> {
        let bytes = fields.number("bytes").ok_or(Refusal::Invalid)?;
        Ok(self.give(self.store.reserve(fields.number("tokens").ok_or(Refusal::Invalid)?, bytes)?))
    }

    /// A reservation, which the connection holds until it is used up.
    fn give(&mut self, (ticket, file): (Id, File)) -> Answer {
        self.tickets.push(ticket);
        (Fields::default().with("ticket", tiers::name(ticket)), Vec::new(), Some(Arc::new(file)))
    }

    fn commit(&mut self, frame: &Frame, request: &str) -> Result<Answer, Refusal> {
        let fields = &frame.fields;
        let ticket = self.ticket(fields)?;
        let put = Put {
            space: fields.text("space").into(),
            owner: fields.text("owner").into(),
            shared: fields.text("shared") == "1",
            points: fields.text("points").split(',').filter_map(|point| point.parse().ok()).collect(),
            turn: fields.number("turn"),
            keep: milliseconds(fields, "keep"),
            read_seconds: fields.number("read_seconds").unwrap_or(0.0),
        };
        let shared = put.shared;
        let kept_until = self.store.commit(ticket, put, &frame.body)?;
        log::info("kept", json!({
            "requestId": request, "id": tiers::name(ticket), "tokens": frame.body.len() / 4, "shared": shared,
            "guaranteed_until": kept_until,
        }));
        let fields = Fields::default().with("id", tiers::name(ticket)).with("guaranteed_until", kept_until);
        Ok((fields, Vec::new(), None))
    }

    /// The reservation that a request uses up.
    fn ticket(&mut self, fields: &Fields) -> Result<Id, Refusal> {
        let ticket = tiers::id(fields.text("ticket")).ok_or(Refusal::Invalid)?;
        let at = self.tickets.iter().position(|ours| *ours == ticket).ok_or(Refusal::Invalid)?;
        Ok(self.tickets.swap_remove(at))
    }

    fn find(&self, frame: &Frame, request: &str) -> Answer {
        let fields = &frame.fields;
        let ask = Ask {
            space: fields.text("space").into(),
            floor: fields.number("floor").unwrap_or(0),
            limit: fields.number("limit").unwrap_or(u64::MAX),
            tokens_per_second: fields.number("tokens_per_second").unwrap_or(0.0),
            keep: milliseconds(fields, "keep"),
        };
        let Some(found) = self.store.find(&ask, &frame.body) else { return (Fields::default(), Vec::new(), None) };
        log::info("found", json!({
            "requestId": request, "id": tiers::name(found.id), "tokens": frame.body.len() / 4, "at": found.at,
            "tier": found.level.name(), "wait_seconds": found.wait,
        }));
        let fields = Fields::default()
            .with("id", tiers::name(found.id))
            .with("at", found.at)
            .with("tokens", found.tokens)
            .with("bytes", found.bytes)
            .with("level", found.level.name())
            .with("wait", found.wait);
        (fields, Vec::new(), None)
    }

    fn open(&self, fields: &Fields) -> Result<Answer, Refusal> {
        let id = tiers::id(fields.text("id")).ok_or(Refusal::Invalid)?;
        let wait = Duration::from_millis(fields.number("wait_ms").unwrap_or(0).min(LONGEST_WAIT));
        Ok(match self.store.content(id, wait) {
            Content::Ready(file, bytes) => {
                (Fields::default().with("state", "ready").with("bytes", bytes), Vec::new(), Some(file))
            }
            Content::Coming => (Fields::default().with("state", "coming"), Vec::new(), None),
            Content::Gone => (Fields::default().with("state", "gone"), Vec::new(), None),
        })
    }
}

/// A duration in seconds on the wire.
fn milliseconds(fields: &Fields, name: &str) -> Option<u64> {
    fields.number::<f64>(name).filter(|seconds| *seconds >= 0.0).map(|seconds| (seconds * 1e3) as u64)
}
