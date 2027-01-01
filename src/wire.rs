//! Frames on the Unix socket: two lengths (unsigned 32-bit integers, little endian), a header of `name=value` lines, a
//! body of bytes, and at most one file descriptor, which comes with the first bytes.

use rustix::cmsg_space;
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer, SendAncillaryMessage, SendFlags, recvmsg,
    sendmsg,
};
use std::fmt::Display;
use std::fs::File;
use std::io::{self, ErrorKind, IoSlice, IoSliceMut, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::str::FromStr;

const LENGTHS: usize = 8;
const MAX_HEADER: usize = 64 << 10;
/// 16 million tokens.
const MAX_BODY: usize = 64 << 20;

/// The header of a frame.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Fields(Vec<(String, String)>);

impl Fields {
    pub fn op(name: &str) -> Fields {
        Fields::default().with("op", name)
    }

    pub fn with(mut self, name: &str, value: impl Display) -> Fields {
        self.0.push((name.into(), value.to_string().replace('\n', " ")));
        self
    }

    /// Empty when the field is absent.
    pub fn text(&self, name: &str) -> &str {
        self.0.iter().find(|(field, _)| field == name).map_or("", |(_, value)| value)
    }

    pub fn number<T: FromStr>(&self, name: &str) -> Option<T> {
        self.text(name).parse().ok()
    }

    fn write(&self) -> String {
        self.0.iter().map(|(name, value)| format!("{name}={value}\n")).collect()
    }

    fn read(text: &str) -> Fields {
        let fields = text.lines().filter_map(|line| line.split_once('='));
        Fields(fields.map(|(name, value)| (name.into(), value.into())).collect())
    }
}

#[derive(Debug)]
pub struct Frame {
    pub fields: Fields,
    pub body: Vec<u8>,
    pub file: Option<File>,
}

pub fn send(mut socket: &UnixStream, fields: &Fields, body: &[u8], file: Option<&File>) -> io::Result<()> {
    let header = fields.write();
    let mut start = Vec::with_capacity(LENGTHS + header.len());
    start.extend((header.len() as u32).to_le_bytes());
    start.extend((body.len() as u32).to_le_bytes());
    start.extend(header.as_bytes());
    let descriptors = file.map(|file| [file.as_fd()]);
    let mut space = [MaybeUninit::uninit(); cmsg_space!(ScmRights(1))];
    let mut ancillary = SendAncillaryBuffer::new(&mut space);
    if let Some(descriptors) = &descriptors {
        ancillary.push(SendAncillaryMessage::ScmRights(descriptors));
    }
    let sent = sendmsg(socket, &[IoSlice::new(&start)], &mut ancillary, SendFlags::NOSIGNAL)?;
    socket.write_all(&start[sent..])?;
    socket.write_all(body)
}

/// The next frame, or `None` when the other side is gone.
pub fn receive(mut socket: &UnixStream) -> io::Result<Option<Frame>> {
    let mut lengths = [0; LENGTHS];
    let mut space = [MaybeUninit::uninit(); cmsg_space!(ScmRights(1))];
    let mut ancillary = RecvAncillaryBuffer::new(&mut space);
    let read = loop {
        match recvmsg(socket, &mut [IoSliceMut::new(&mut lengths)], &mut ancillary, RecvFlags::CMSG_CLOEXEC) {
            Err(rustix::io::Errno::INTR) => continue,
            read => break read?.bytes,
        }
    };
    if read == 0 {
        return Ok(None);
    }
    let file = ancillary.drain().find_map(|message| match message {
        RecvAncillaryMessage::ScmRights(mut descriptors) => descriptors.next().map(File::from),
        _ => None,
    });
    socket.read_exact(&mut lengths[read..])?;
    let length = |at: usize| u32::from_le_bytes([lengths[at], lengths[at + 1], lengths[at + 2], lengths[at + 3]]) as usize;
    let (header, body) = (length(0), length(4));
    if header > MAX_HEADER || body > MAX_BODY {
        return Err(io::Error::new(ErrorKind::InvalidData, "a frame that is too large"));
    }
    let mut text = vec![0; header];
    socket.read_exact(&mut text)?;
    let text = String::from_utf8(text).map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
    let mut bytes = vec![0; body];
    socket.read_exact(&mut bytes)?;
    Ok(Some(Frame { fields: Fields::read(&text), body: bytes, file }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tiers::ram;
    use std::os::unix::fs::FileExt;

    #[test]
    fn a_frame_arrives_whole_with_its_descriptor() {
        let (one, other) = UnixStream::pair().unwrap();
        let content = ram::allocate(10).unwrap();
        content.write_all_at(b"0123456789", 0).unwrap();
        let fields = Fields::op("find").with("speed", 3700.5).with("text", "two\nlines=1");
        let body = vec![7; 1 << 20];
        let sender = std::thread::spawn(move || {
            send(&one, &fields, &body, Some(&content)).unwrap();
            send(&one, &Fields::default(), &[], None).unwrap();
        });
        let frame = receive(&other).unwrap().unwrap();
        assert_eq!(frame.fields.text("op"), "find");
        assert_eq!(frame.fields.number("speed"), Some(3700.5));
        assert_eq!(frame.fields.text("text"), "two lines=1");
        assert_eq!(frame.fields.number::<u64>("absent"), None);
        assert_eq!(frame.body.len(), 1 << 20);
        let mut read = [0; 4];
        frame.file.unwrap().read_exact_at(&mut read, 3).unwrap();
        assert_eq!(&read, b"3456");
        let empty = receive(&other).unwrap().unwrap();
        assert!(empty.fields == Fields::default() && empty.body.is_empty() && empty.file.is_none());
        sender.join().unwrap();
        assert!(receive(&other).unwrap().is_none());
    }

    #[test]
    fn a_frame_beyond_the_limits_is_refused() {
        let (one, other) = UnixStream::pair().unwrap();
        (&one).write_all(&[0xff; 8]).unwrap();
        assert!(receive(&other).is_err());
    }
}
