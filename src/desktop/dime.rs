//! DIME framing, which wraps each message sent over TCP. See [MS-SSAS] 2.1.1.

use crate::Error;
use std::io::{self, Read};

const VERSION: u8 = 1;
const FIRST: u8 = 4;
const LAST: u8 = 2;

/// Set in the options once the two sides have agreed on capabilities.
pub(super) const NEGOTIATED: u8 = 1;
/// Set in the options to ask for binary XML replies.
pub(super) const SX_REPLY: u8 = 8;
/// Set in the options to ask for compressed replies.
pub(super) const XPRESS_REPLY: u8 = 16;

fn padding(len: usize) -> usize {
    len.wrapping_neg() % 4
}

/// Frames an XML message as a single record.
pub(super) fn frame(options: u8, data: &[u8]) -> io::Result<Vec<u8>> {
    const KIND: &[u8] = b"text/xml";
    let len =
        u32::try_from(data.len()).map_err(|_| io::Error::other("the request is too large"))?;
    let mut out = vec![
        VERSION << 3 | FIRST | LAST,
        0x10,
        0,
        4,
        0,
        0,
        0,
        KIND.len() as u8,
    ];
    out.extend(len.to_be_bytes());
    out.extend([options, 0, 0, 0]);
    out.extend(KIND);
    out.extend(data);
    out.resize(out.len() + padding(out.len()), 0);
    Ok(out)
}

/// Reads the data of one message, which the engine can split into several records.
pub(super) struct MessageReader<'a, S> {
    stream: &'a mut S,
    /// Set once the message has been read to its end, so the next one can follow.
    finished: &'a mut bool,
    kind: String,
    is_last: bool,
    remaining: usize,
    padding: usize,
}

impl<'a, S: Read> MessageReader<'a, S> {
    pub(super) fn new(stream: &'a mut S, finished: &'a mut bool) -> io::Result<Self> {
        let mut reader = Self {
            stream,
            finished,
            kind: String::new(),
            is_last: false,
            remaining: 0,
            padding: 0,
        };
        let kind = reader.next_record(true)?;
        reader.kind = String::from_utf8_lossy(&kind).into_owned();
        Ok(reader)
    }

    /// The content type, such as `text/xml`.
    pub(super) fn kind(&self) -> &str {
        &self.kind
    }

    fn next_record(&mut self, is_first: bool) -> io::Result<Vec<u8>> {
        let mut header = [0; 12];
        self.stream.read_exact(&mut header)?;
        if header[0] >> 3 != VERSION || (header[0] & FIRST != 0) != is_first {
            return Err(Error::Protocol("bad DIME record".into()).into());
        }
        let len = |at: usize| usize::from(u16::from_be_bytes([header[at], header[at + 1]]));
        let (options, id, kind) = (self.part(len(2))?, self.part(len(4))?, self.part(len(6))?);
        let _ = (options, id);
        self.is_last = header[0] & LAST != 0;
        self.remaining =
            u32::from_be_bytes([header[8], header[9], header[10], header[11]]) as usize;
        self.padding = padding(self.remaining);
        Ok(kind)
    }

    fn part(&mut self, len: usize) -> io::Result<Vec<u8>> {
        let mut bytes = vec![0; len + padding(len)];
        self.stream.read_exact(&mut bytes)?;
        bytes.truncate(len);
        Ok(bytes)
    }
}

impl<S: Read> Read for MessageReader<'_, S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || *self.finished {
            return Ok(0);
        }
        while self.remaining == 0 {
            let padding = std::mem::take(&mut self.padding);
            self.stream.read_exact(&mut [0; 3][..padding])?;
            if self.is_last {
                *self.finished = true;
                return Ok(0);
            }
            self.next_record(false)?;
        }
        let limit = buf.len().min(self.remaining);
        let n = self.stream.read(&mut buf[..limit])?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.remaining -= n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(mut wire: &[u8]) -> io::Result<(String, String, usize)> {
        let mut finished = false;
        let mut reader = MessageReader::new(&mut wire, &mut finished)?;
        let kind = reader.kind().to_owned();
        let mut text = String::new();
        reader.read_to_string(&mut text)?;
        assert!(finished);
        Ok((kind, text, wire.len()))
    }

    #[test]
    fn frames_are_padded_and_read_back() {
        for text in ["", "a", "abcd", "abcdefg"] {
            let mut wire = frame(NEGOTIATED, text.as_bytes()).unwrap();
            assert_eq!(wire.len() % 4, 0);
            wire.extend(b"next");
            assert_eq!(read(&wire).unwrap(), ("text/xml".into(), text.into(), 4));
        }
    }

    #[test]
    fn records_are_joined() {
        let mut wire = frame(0, b"first").unwrap();
        wire[0] &= !LAST;
        // A middle record has neither options nor a type.
        wire.extend([
            VERSION << 3,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            2,
            b'-',
            b'-',
            0,
            0,
        ]);
        let mut last = frame(0, b"last").unwrap();
        last[0] &= !FIRST;
        wire.extend(last);
        assert_eq!(read(&wire).unwrap().1, "first--last");
        assert!(read(&wire[..wire.len() - 6]).is_err(), "cut short");
    }
}
