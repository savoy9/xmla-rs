//! What a connection needs from the network, whichever engine is at the other end.

use crate::{
    Encoding, Error, Result, ResultStream, reply::Reply, retry::Attempts, soap::Request,
    xpress::XpressReader,
};
use std::io::Read;

pub(crate) enum Body<'a> {
    Text(Box<dyn Read + 'a>),
    Binary(Box<dyn Read + 'a>),
}

impl Encoding {
    pub(crate) fn from_content_type(content_type: &str) -> Result<Self> {
        let mime = content_type.split(';').next().unwrap_or_default().trim();
        match mime.to_ascii_lowercase().as_str() {
            "text/xml" | "application/xml" => Ok(Self::Plain),
            "application/xml+xpress" => Ok(Self::Xpress),
            "application/sx" => Ok(Self::Sx),
            "application/sx+xpress" => Ok(Self::SxXpress),
            _ => Err(Error::Protocol("unsupported XMLA content type".into())),
        }
    }
}

impl<'a> Body<'a> {
    pub(crate) fn decode(encoding: Encoding, input: impl Read + 'a) -> Self {
        match encoding {
            Encoding::Plain => input.into(),
            Encoding::Xpress => XpressReader::new(input).into(),
            Encoding::Sx => Self::Binary(Box::new(input)),
            Encoding::SxXpress => Self::Binary(Box::new(XpressReader::new(input))),
        }
    }
}

impl<'a, R: Read + 'a> From<R> for Body<'a> {
    fn from(reader: R) -> Self {
        Self::Text(Box::new(reader))
    }
}

/// Sends requests one at a time.
pub(crate) trait Transport: Send {
    /// Sends a request. If the transport can tell that it was refused, that is an error.
    fn send(&mut self, request: &Request) -> Result<()>;

    /// Returns the reply to the request just sent. It is decrypted and decompressed as it is read,
    /// so callers can use rows while later ones are still on their way.
    fn reply(&mut self) -> Result<Body<'_>>;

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
    attempts: Attempts<'_>,
) -> Result<Reply> {
    exchange_with(transport, request, attempts, |body, impersonated| {
        Reply::read(body, impersonated)
    })
}

pub(crate) fn exchange_with<T>(
    transport: &mut dyn Transport,
    request: &Request,
    mut attempts: Attempts<'_>,
    read: impl Fn(Body<'_>, bool) -> Result<T>,
) -> Result<T> {
    loop {
        let result = transport.send(request);
        match result.and_then(|()| read(transport.reply()?, request.impersonated)) {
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
