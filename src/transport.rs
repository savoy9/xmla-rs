//! What a connection needs from the network, whichever engine is at the other end.

use crate::{Error, Result, reply::Reply, soap::Request};
use std::io::Read;

/// Sends requests one at a time.
pub(crate) trait Transport: Send {
    /// Sends a request and returns once the reply starts. The body is decrypted and decompressed as
    /// it is read, so callers can use rows while later ones are still on their way.
    fn send(&mut self, request: &Request) -> Result<RawReply<'_>>;
}

/// A way to reach an engine, which can be used more than once. Cancelling needs a second
/// connection while the first is busy.
pub(crate) trait Route: Send + Sync {
    fn open(&self) -> Result<Box<dyn Transport>>;
}

pub(crate) struct RawReply<'a> {
    /// The HTTP status, for transports that have one.
    pub(crate) status: Option<u16>,
    pub(crate) body: Box<dyn Read + 'a>,
}

/// Sends a request and reads the whole reply.
pub(crate) fn exchange(transport: &mut dyn Transport, request: &Request) -> Result<Reply> {
    let raw = transport.send(request)?;
    let reply = Reply::read(raw.body);
    match (raw.status, reply) {
        // The engine's own explanation is more useful than the status.
        (_, Err(Error::Server(e))) => Err(Error::Server(e)),
        (Some(status), _) if !(200..300).contains(&status) => Err(Error::Http {
            step: "XMLA request",
            status,
        }),
        (_, reply) => reply,
    }
}
