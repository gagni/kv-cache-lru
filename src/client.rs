//! The client side of the socket, for the command line and the tests. Engines in C++ have `clients/cpp/kv_cache_lru.hpp`.

use crate::wire::{self, Fields, Frame};
use std::io::{self, ErrorKind};
use std::os::unix::net::UnixStream;
use std::path::Path;

pub struct Client(UnixStream);

impl Client {
    pub fn connect(socket: &Path) -> io::Result<Client> {
        UnixStream::connect(socket).map(Client)
    }

    /// Sends a request and returns the answer; a refusal is an error that says why.
    pub fn call(&self, fields: &Fields, body: &[u8]) -> io::Result<Frame> {
        wire::send(&self.0, fields, body, None)?;
        let answer = wire::receive(&self.0)?.ok_or_else(|| io::Error::from(ErrorKind::UnexpectedEof))?;
        match answer.fields.text("refused") {
            "" => Ok(answer),
            why => Err(io::Error::other(why.to_string())),
        }
    }
}
