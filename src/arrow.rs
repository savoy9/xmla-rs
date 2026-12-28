//! Query results as Apache Arrow record batches.

use crate::{
    Error, Result, ResultStream, ServerMessage,
    reply::{ReplyEvent, batches::Batches},
    transport::Body,
};
use arrow_array::RecordBatch;
use arrow_schema::SchemaRef;

/// The buffered result of [`Connection::query_arrow`](crate::Connection::query_arrow).
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct ArrowResult {
    /// One rowset per `EVALUATE`, in order.
    pub rowsets: Vec<ArrowRowset>,
    /// Warnings the engine sent with the results.
    pub warnings: Vec<ServerMessage>,
}

/// One result set. All fields are nullable and use the engine's column names.
///
/// Whole numbers are Int64, decimal numbers Float64, currency Decimal128(19, 4),
/// dates and times Timestamp(Millisecond, None) rounded to the nearest millisecond,
/// true/false Boolean and text Utf8. Blanks are null, not empty strings.
/// Variants use a dense union with a separate Null child for blanks. The type IDs
/// are 0 blank, 1 integer, 2 double, 3 currency, 4 datetime, 5 boolean and 6 text.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct ArrowRowset {
    /// The declared schema, even if there are no rows.
    pub schema: SchemaRef,
    /// Nonempty batches in order, all sharing this schema.
    pub batches: Vec<RecordBatch>,
}

/// The next piece of an [`ArrowStream`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum ArrowEvent {
    /// A rowset begins, with this schema.
    RowsetStart(SchemaRef),
    /// Up to 4,096 rows of the current rowset.
    Batch(RecordBatch),
    /// The current rowset is complete, even if there were no batches.
    RowsetEnd,
    /// The engine sent a warning. The request goes on.
    Warning(ServerMessage),
}

/// A query read one batch at a time, using the types described by [`ArrowRowset`].
///
/// Read through the last item to detect failures. Batches are provisional until
/// [`ArrowEvent::RowsetEnd`]. An error ends the stream without completing the
/// failed rowset. Dropping the stream works as for [`ResultStream`].
#[must_use = "batches arrive only as the stream is read"]
pub struct ArrowStream<'a> {
    stream: ResultStream<'a>,
    output: Batches,
    pending: Option<Result<ArrowEvent>>,
    done: bool,
}

impl<'a> ArrowStream<'a> {
    pub(crate) fn new(stream: ResultStream<'a>) -> Self {
        Self {
            stream,
            output: Batches::new(),
            pending: None,
            done: false,
        }
    }

    fn read_event(&mut self) -> Result<Option<ArrowEvent>> {
        if let Some(event) = self.pending.take() {
            return event.map(Some);
        }
        loop {
            let event = match self.stream.next_event(&mut self.output) {
                Some(Ok(ReplyEvent::RowsetStart(schema))) => {
                    return Ok(Some(ArrowEvent::RowsetStart(schema)));
                }
                Some(Ok(ReplyEvent::Row(()))) => {
                    if self.output.full() {
                        return Ok(self.output.flush()?.map(ArrowEvent::Batch));
                    }
                    continue;
                }
                Some(Ok(ReplyEvent::RowsetEnd { .. })) => Ok(ArrowEvent::RowsetEnd),
                Some(Ok(ReplyEvent::Message(m))) => Ok(ArrowEvent::Warning(m)),
                Some(Err(error)) => Err(error),
                None => return Ok(None),
            };
            // Preserve the order of rows, warnings and even a terminal error.
            if let Some(batch) = self.output.flush()? {
                self.pending = Some(event);
                return Ok(Some(ArrowEvent::Batch(batch)));
            }
            return event.map(Some);
        }
    }
}

impl Iterator for ArrowStream<'_> {
    type Item = Result<ArrowEvent>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let item = self.read_event().transpose();
        self.done = !matches!(item, Some(Ok(_)));
        item
    }
}

impl std::iter::FusedIterator for ArrowStream<'_> {}

impl ArrowResult {
    pub(crate) fn read(body: Body<'_>, impersonated: bool) -> Result<Self> {
        let mut result = Self::default();
        let mut current = None;
        for event in ArrowStream::new(ResultStream::new(body, impersonated)) {
            match event {
                Ok(ArrowEvent::RowsetStart(schema)) => {
                    current = Some(ArrowRowset {
                        schema,
                        batches: Vec::new(),
                    });
                }
                Ok(ArrowEvent::Batch(batch)) => current.as_mut().unwrap().batches.push(batch),
                Ok(ArrowEvent::RowsetEnd) => result.rowsets.push(current.take().unwrap()),
                Ok(ArrowEvent::Warning(m)) => result.warnings.push(m),
                Err(Error::Server(mut e)) => {
                    e.completed_arrow = result.rowsets;
                    return Err(Error::Server(e));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(result)
    }
}
