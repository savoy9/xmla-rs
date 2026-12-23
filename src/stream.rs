//! Results that arrive piece by piece.

use crate::{
    Column, Error, Result, ServerError, ServerMessage, Severity, Value,
    reply::{ReplyEvent, ReplyReader},
};
use std::io::Read;

/// The next piece of a [`ResultStream`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum ResultEvent {
    /// A rowset begins, with these columns. Its rows follow.
    RowsetStart(Vec<Column>),
    /// A row of the current rowset, with one value per column.
    Row(Vec<Value>),
    /// The current rowset is complete.
    RowsetEnd,
    /// The engine sent a warning. The request goes on.
    Warning(ServerMessage),
}

/// The results of one request, read from the network as you ask for them.
///
/// Only the current row is held in memory. A failure is the last item, and it can come after rows
/// that already looked fine: a rowset is complete only once its
/// [`RowsetEnd`](ResultEvent::RowsetEnd) arrives. The error's
/// [`completed`](crate::ServerError::completed) is then empty, because the rows before it were
/// already handed over.
///
/// You can drop a stream before its end. That closes the network connection, and the next request
/// opens another one in the same session.
#[must_use = "rows arrive only as the stream is read"]
pub struct ResultStream<'a> {
    reader: ReplyReader<Box<dyn Read + 'a>>,
    messages: Vec<ServerMessage>,
    impersonated: bool,
    has_failed: bool,
    is_done: bool,
}

impl<'a> ResultStream<'a> {
    pub(crate) fn new(reply: impl Into<crate::transport::Body<'a>>, impersonated: bool) -> Self {
        Self {
            reader: match reply.into() {
                crate::transport::Body::Text(input) => ReplyReader::new(input),
                crate::transport::Body::Binary(input) => ReplyReader::binary(input),
            },
            messages: Vec::new(),
            impersonated,
            has_failed: false,
            is_done: false,
        }
    }

    /// The session the reply belongs to, once that part of it has been read.
    pub(crate) fn session_id(&mut self) -> Option<String> {
        self.reader.session_id.take()
    }

    fn read_event(&mut self) -> Result<Option<ResultEvent>> {
        while let Some(event) = self.reader.next()? {
            let event = match event {
                ReplyEvent::RowsetStart(columns) => ResultEvent::RowsetStart(columns),
                ReplyEvent::Row(row) => ResultEvent::Row(row),
                ReplyEvent::RowsetEnd { complete: true } => ResultEvent::RowsetEnd,
                ReplyEvent::RowsetEnd { complete: false } => {
                    self.has_failed = true;
                    continue;
                }
                ReplyEvent::Message(mut message) => {
                    // The engine can quote either the caller or the simulated identity.
                    if self.impersonated {
                        message.text = "engine message withheld during impersonation".into();
                    }
                    self.messages.push(message.clone());
                    self.has_failed |= message.severity == Severity::Error;
                    ResultEvent::Warning(message)
                }
            };
            // What follows a failure can only explain it.
            if !self.has_failed {
                return Ok(Some(event));
            }
        }
        match self.has_failed {
            true => Err(Error::Server(ServerError {
                messages: std::mem::take(&mut self.messages),
                completed: Vec::new(),
            })),
            false => Ok(None),
        }
    }
}

impl Iterator for ResultStream<'_> {
    type Item = Result<ResultEvent>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.is_done {
            return None;
        }
        let event = match self.read_event() {
            // Parser diagnostics can include names from the response schema.
            Err(Error::Protocol(_)) if self.impersonated => Some(Err(Error::Protocol(
                "invalid reply during impersonation".into(),
            ))),
            other => other.transpose(),
        };
        self.is_done = !matches!(event, Some(Ok(_)));
        event
    }
}

impl std::iter::FusedIterator for ResultStream<'_> {}
