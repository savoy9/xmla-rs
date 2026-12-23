//! What a connection needs from the network, whichever engine is at the other end.

use crate::{Result, ResultStream, reply::Reply, retry::Attempts, soap::Request};
use std::io::Read;

/// Sends requests one at a time.
pub(crate) trait Transport: Send {
    /// Sends a request. If the transport can tell that it was refused, that is an error.
    fn send(&mut self, request: &Request) -> Result<()>;

    /// Returns the reply to the request just sent. It is decrypted and decompressed as it is read,
    /// so callers can use rows while later ones are still on their way.
    fn reply(&mut self) -> Result<Box<dyn Read + '_>>;

    /// Whether another request can be sent. If not, open a new transport.
    fn is_ready(&self) -> bool {
        true
    }
}

/// A way to reach an engine, which can be used more than once. Cancelling needs a second
/// connection while the first is busy.
pub(crate) trait Route: Send + Sync {
    fn open(&self) -> Result<Box<dyn Transport>>;
}

/// Sends a request, more than once if `attempts` allows it, and reads the whole reply.
pub(crate) fn exchange(
    transport: &mut dyn Transport,
    request: &Request,
    mut attempts: Attempts<'_>,
) -> Result<Reply> {
    loop {
        let result = transport.send(request);
        match result.and_then(|()| Reply::read(transport.reply()?, request.impersonated)) {
            Ok(reply) => return Ok(reply),
            Err(e) => attempts.after(e)?,
        }
    }
}

/// Sends a request and returns its reply as a stream. Once the reply has started, nothing is sent
/// again, because the caller may already have used some rows.
pub(crate) fn stream<'a>(
    transport: &'a mut dyn Transport,
    request: &Request,
    mut attempts: Attempts<'_>,
) -> Result<ResultStream<'a>> {
    while let Err(e) = transport.send(request) {
        attempts.after(e)?;
    }
    Ok(ResultStream::new(transport.reply()?, request.impersonated))
}
