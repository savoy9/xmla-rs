//! Results that arrive piece by piece.

use crate::{
    Column, Error, Result, ServerError, ServerMessage, Severity, Value,
    reply::{EventFor, Output, ReplyEvent, ReplyReader, Rows},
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
/// You can drop a stream before its end. On Desktop the unread socket can stay open
/// until the next request replaces it in the same session or the connection is dropped.
#[must_use = "rows arrive only as the stream is read"]
pub struct ResultStream<'a> {
    reader: ReplyReader<Box<dyn Read + 'a>>,
    messages: Vec<ServerMessage>,
    redact: bool,
    is_done: bool,
    discover_seen: Option<bool>,
}

impl<'a> ResultStream<'a> {
    pub(crate) fn new(reply: impl Into<crate::transport::Body<'a>>, redact: bool) -> Self {
        Self {
            reader: match reply.into() {
                crate::transport::Body::Text(input) => ReplyReader::new(input),
                crate::transport::Body::Binary(input) => ReplyReader::binary(input),
            },
            messages: Vec::new(),
            redact,
            is_done: false,
            discover_seen: None,
        }
    }

    /// The session the reply belongs to, once that part of it has been read.
    pub(crate) fn session_id(&mut self) -> Option<String> {
        self.reader.session_id.take()
    }

    pub(crate) fn discover(mut self) -> Self {
        self.discover_seen = Some(false);
        self
    }

    fn read_event<O: Output>(&mut self, output: &mut O) -> Result<Option<EventFor<O>>> {
        let mut failed = false;
        loop {
            // After a failure collect diagnostics without writing to the caller's output.
            let event = if failed {
                match self.reader.next(&mut Rows)? {
                    Some(ReplyEvent::Message(m)) => ReplyEvent::Message(m),
                    Some(_) => continue,
                    None => break,
                }
            } else {
                match (self.reader.next(output)?, &mut self.discover_seen) {
                    (None, Some(false)) | (Some(ReplyEvent::RowsetStart(_)), Some(true)) => {
                        return Err(Error::Protocol(
                            "a Discover reply without exactly one rowset".into(),
                        ));
                    }
                    (Some(event @ ReplyEvent::RowsetStart(_)), Some(seen)) => {
                        *seen = true;
                        event
                    }
                    (Some(event), _) => event,
                    (None, _) => return Ok(None),
                }
            };
            match event {
                ReplyEvent::RowsetEnd { complete: false } => {
                    failed = true;
                }
                ReplyEvent::Message(mut message) => {
                    // The engine can quote identities or parameter values.
                    if self.redact {
                        message.text = "engine message withheld".into();
                    }
                    self.messages.push(message.clone());
                    failed |= message.severity == Severity::Error;
                    if !failed {
                        return Ok(Some(ReplyEvent::Message(message)));
                    }
                }
                _ => return Ok(Some(event)),
            }
        }
        Err(Error::Server(ServerError {
            messages: std::mem::take(&mut self.messages),
            completed: Vec::new(),
            #[cfg(feature = "arrow")]
            completed_arrow: Vec::new(),
        }))
    }

    pub(crate) fn next_event<O: Output>(&mut self, output: &mut O) -> Option<Result<EventFor<O>>> {
        if self.is_done {
            return None;
        }
        let event = match self.read_event(output) {
            // Parser diagnostics can include names from the response schema.
            Err(Error::Protocol(_)) if self.redact => Some(Err(Error::Protocol(
                "invalid reply; details withheld".into(),
            ))),
            other => other.transpose(),
        };
        self.is_done = !matches!(event, Some(Ok(_)));
        event
    }
}

impl Iterator for ResultStream<'_> {
    type Item = Result<ResultEvent>;

    fn next(&mut self) -> Option<Self::Item> {
        Some(self.next_event(&mut Rows)?.map(|event| match event {
            ReplyEvent::RowsetStart(columns) => ResultEvent::RowsetStart(columns),
            ReplyEvent::Row(row) => ResultEvent::Row(row),
            ReplyEvent::RowsetEnd { .. } => ResultEvent::RowsetEnd,
            ReplyEvent::Message(message) => ResultEvent::Warning(message),
        }))
    }
}

impl std::iter::FusedIterator for ResultStream<'_> {}
