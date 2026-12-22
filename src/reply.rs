//! Reads a reply envelope as a stream of events, so rows can be used before the reply ends.

use crate::{
    Column, ColumnType, Error, Location, Result, Rowset, ServerError, ServerMessage, Severity,
    Value,
};
use quick_xml::{
    Reader, Writer, XmlVersion,
    events::{BytesEnd, BytesStart, Event},
};
use std::io::{BufReader, Read};

/// Tags the engine puts around model names and customer content in messages.
const PRIVACY_TAGS: [&str; 6] = ["<ccon>", "</ccon>", "<oii>", "</oii>", "<pii>", "</pii>"];

#[derive(Debug, PartialEq)]
pub(crate) enum ReplyEvent {
    RowsetStart(Vec<Column>),
    Row(Vec<Value>),
    /// `complete` is false when the engine failed while producing the rowset.
    RowsetEnd {
        complete: bool,
    },
    Message(ServerMessage),
}

pub(crate) struct ReplyReader<R> {
    xml: Xml<R>,
    fields: Option<Vec<Field>>,
    rowset_failed: bool,
    session_id: Option<String>,
    fault: Option<Fault>,
    envelope: Envelope,
}

#[derive(PartialEq)]
enum Envelope {
    Expected,
    Open,
    Closed,
}

/// A SOAP fault's own code and text, used only when it lists no errors.
#[derive(Default)]
struct Fault {
    code: Option<u32>,
    text: String,
    has_errors: bool,
}

impl<R: Read> ReplyReader<R> {
    pub(crate) fn new(input: R) -> Self {
        Self {
            xml: Xml::new(input),
            fields: None,
            rowset_failed: false,
            session_id: None,
            fault: None,
            envelope: Envelope::Expected,
        }
    }

    /// Returns `None` once the whole reply has been read and was well formed.
    pub(crate) fn next(&mut self) -> Result<Option<ReplyEvent>> {
        loop {
            let event = self.xml.next()?;
            match event {
                Event::Start(e) => {
                    let name = e.local_name().as_ref().to_owned();
                    if self.envelope != Envelope::Open {
                        if self.envelope == Envelope::Expected && name == "Envelope" {
                            self.envelope = Envelope::Open;
                            continue;
                        }
                        return Err(protocol("the reply is not a SOAP envelope"));
                    }
                    match name.as_str() {
                        "Session" => self.session_id = attribute(&e, "SessionId")?,
                        "root" => self.rowset_failed = false,
                        "schema" => {
                            let fields = read_schema(&mut self.xml)?;
                            let columns = fields.iter().map(|f| f.column.clone()).collect();
                            self.fields = Some(fields);
                            return Ok(Some(ReplyEvent::RowsetStart(columns)));
                        }
                        "row" => {
                            let fields = self.fields.as_deref();
                            let fields =
                                fields.ok_or_else(|| protocol("a row before its schema"))?;
                            return Ok(Some(ReplyEvent::Row(read_row(&mut self.xml, fields)?)));
                        }
                        "Exception" => self.rowset_failed = true,
                        "Fault" => self.fault = Some(Fault::default()),
                        "faultcode" => {
                            let text = self.xml.text()?;
                            if let Some(fault) = &mut self.fault {
                                let hex = text.rsplit("0x").next().unwrap_or_default();
                                fault.code = u32::from_str_radix(hex, 16).ok();
                            }
                        }
                        "faultstring" => {
                            let text = self.xml.text()?;
                            if let Some(fault) = &mut self.fault {
                                fault.text = text;
                            }
                        }
                        "Error" => {
                            let e = e.into_owned();
                            self.rowset_failed = true;
                            if let Some(fault) = &mut self.fault {
                                fault.has_errors = true;
                            }
                            let message = read_message(&mut self.xml, &e, Severity::Error)?;
                            return Ok(Some(ReplyEvent::Message(message)));
                        }
                        "Warning" => {
                            let e = e.into_owned();
                            let message = read_message(&mut self.xml, &e, Severity::Warning)?;
                            return Ok(Some(ReplyEvent::Message(message)));
                        }
                        _ => {}
                    }
                }
                Event::End(e) => match e.local_name().as_ref() {
                    "root" if self.fields.take().is_some() => {
                        return Ok(Some(ReplyEvent::RowsetEnd {
                            complete: !self.rowset_failed,
                        }));
                    }
                    "Fault" => {
                        let fault = self.fault.take().unwrap_or_default();
                        if !fault.has_errors {
                            return Ok(Some(ReplyEvent::Message(ServerMessage {
                                severity: Severity::Error,
                                code: fault.code,
                                text: fault.text,
                                location: None,
                                is_primary: true,
                            })));
                        }
                    }
                    "Envelope" => self.envelope = Envelope::Closed,
                    _ => {}
                },
                Event::Eof => {
                    return match self.envelope {
                        Envelope::Closed => Ok(None),
                        Envelope::Open => Err(protocol("the reply ended early")),
                        Envelope::Expected => Err(protocol("the reply is not a SOAP envelope")),
                    };
                }
                _ => {}
            }
        }
    }
}

/// A whole reply held in memory.
#[derive(Debug)]
pub(crate) struct Reply {
    pub(crate) rowsets: Vec<Rowset>,
    pub(crate) warnings: Vec<ServerMessage>,
    pub(crate) session_id: Option<String>,
}

impl Reply {
    /// Reads to the end of the reply. A failure reported by the engine becomes an error.
    pub(crate) fn read(input: impl Read) -> Result<Self> {
        let mut reader = ReplyReader::new(input);
        let (mut rowsets, mut messages) = (Vec::new(), Vec::new());
        let mut current = Rowset::default();
        let mut failed = false;
        while let Some(event) = reader.next()? {
            match event {
                ReplyEvent::RowsetStart(columns) => {
                    current = Rowset {
                        columns,
                        rows: Vec::new(),
                    }
                }
                ReplyEvent::Row(row) => current.rows.push(row),
                ReplyEvent::RowsetEnd { complete: true } => {
                    rowsets.push(std::mem::take(&mut current));
                }
                ReplyEvent::RowsetEnd { complete: false } => failed = true,
                ReplyEvent::Message(m) => {
                    failed |= m.severity == Severity::Error;
                    messages.push(m);
                }
            }
        }
        if failed {
            return Err(Error::Server(ServerError {
                messages,
                completed: rowsets,
            }));
        }
        Ok(Self {
            rowsets,
            warnings: messages,
            session_id: reader.session_id,
        })
    }
}

/// Returns the text of the first element with this name, wherever it is.
#[cfg(windows)]
pub(crate) fn find_text(input: impl Read, local_name: &str) -> Result<Option<String>> {
    let mut xml = Xml::new(input);
    loop {
        match xml.next()? {
            Event::Start(e) if e.local_name().as_ref() == local_name => {
                return xml.text().map(Some);
            }
            Event::Eof => return Ok(None),
            _ => {}
        }
    }
}

fn protocol(why: impl Into<String>) -> Error {
    Error::Protocol(why.into())
}

/// The XML tokenizer and its buffer.
struct Xml<R> {
    reader: Reader<BufReader<R>>,
    buf: Vec<u8>,
}

impl<R: Read> Xml<R> {
    fn new(input: R) -> Self {
        let mut reader = Reader::from_reader(BufReader::with_capacity(1 << 16, input));
        // `<a/>` then arrives as a start and an end, like `<a></a>`.
        reader.config_mut().expand_empty_elements = true;
        Self {
            reader,
            buf: Vec::new(),
        }
    }

    fn next(&mut self) -> Result<Event<'_>> {
        self.buf.clear();
        self.reader
            .read_event_into(&mut self.buf)
            .map_err(|e| match e {
                // The reader shares I/O errors behind an `Arc`; ours are only reachable by reference.
                quick_xml::Error::Io(e) => {
                    match e.get_ref().and_then(|e| e.downcast_ref::<Error>()) {
                        Some(Error::Protocol(why)) => Error::Protocol(why.clone()),
                        Some(Error::SignIn(why)) => Error::SignIn(why.clone()),
                        _ => Error::Io(std::io::Error::new(e.kind(), e.to_string())),
                    }
                }
                // Its other messages can quote the document, which may hold business data.
                _ => protocol("the reply is not well-formed XML"),
            })
    }

    /// Reads the text of the element just started, through its end tag.
    fn text(&mut self) -> Result<String> {
        let mut out = String::new();
        loop {
            match self.next()? {
                Event::Text(t) => out.push_str(&t.xml10_content()),
                Event::CData(t) => out.push_str(&t.xml10_content()),
                Event::GeneralRef(r) => out.push(match &*r {
                    "amp" => '&',
                    "lt" => '<',
                    "gt" => '>',
                    "quot" => '"',
                    "apos" => '\'',
                    _ => r
                        .resolve_char_ref()
                        .ok()
                        .flatten()
                        .ok_or_else(|| protocol("unknown character reference"))?,
                }),
                Event::End(_) => return Ok(out),
                Event::Start(_) => return Err(protocol("an element where text was expected")),
                Event::Eof => return Err(protocol("the reply ended early")),
                _ => {}
            }
        }
    }

    /// Copies the element just started, through its end tag. The copy has no prefix on its own name,
    /// because the prefix can be declared outside it.
    fn outer_xml(&mut self, start: &BytesStart<'_>) -> Result<String> {
        let name = start.local_name().as_ref().to_owned();
        let mut out = Writer::new(Vec::new());
        let attributes = start.attributes().filter_map(|a| a.ok());
        out.write_event(Event::Start(
            BytesStart::new(&name).with_attributes(attributes),
        ))?;
        let mut depth = 0;
        loop {
            let event = self.next()?;
            match &event {
                Event::Start(_) => depth += 1,
                Event::End(_) if depth == 0 => break,
                Event::End(_) => depth -= 1,
                Event::Eof => return Err(protocol("the reply ended early")),
                _ => {}
            }
            out.write_event(event)?;
        }
        out.write_event(Event::End(BytesEnd::new(&name)))?;
        String::from_utf8(out.into_inner()).map_err(|_| protocol("text that is not UTF-8"))
    }
}

fn attribute(e: &BytesStart<'_>, local_name: &str) -> Result<Option<String>> {
    for a in e.attributes() {
        let a = a.map_err(|_| protocol("a malformed attribute"))?;
        if a.key.local_name().as_ref() == local_name {
            let value = a.normalized_value(XmlVersion::Implicit1_0);
            let value = value.map_err(|_| protocol("a malformed attribute"))?;
            return Ok(Some(value.into_owned()));
        }
    }
    Ok(None)
}

struct Field {
    element: String,
    column: Column,
    /// The columns of a nested table.
    nested: Vec<Field>,
    /// The nested table's one column is written straight into the cell, without a row around it.
    is_list: bool,
}

/// Reads an inline schema, through its end tag.
fn read_schema<R: Read>(xml: &mut Xml<R>) -> Result<Vec<Field>> {
    let mut fields = None;
    let mut depth = 0;
    loop {
        match xml.next()? {
            Event::Start(e) => {
                let is_row = e.local_name().as_ref() == "complexType"
                    && attribute(&e, "name")?.as_deref() == Some("row");
                if is_row {
                    fields = Some(read_fields(xml)?);
                } else {
                    depth += 1;
                }
            }
            Event::End(_) if depth == 0 => {
                return fields.ok_or_else(|| protocol("a schema without columns"));
            }
            Event::End(_) => depth -= 1,
            Event::Eof => return Err(protocol("the reply ended early")),
            _ => {}
        }
    }
}

/// Reads the columns in a `complexType`, through its end tag.
fn read_fields<R: Read>(xml: &mut Xml<R>) -> Result<Vec<Field>> {
    let mut fields = Vec::new();
    let mut depth = 0;
    loop {
        match xml.next()? {
            Event::Start(e) if e.local_name().as_ref() == "element" => {
                let element =
                    attribute(&e, "name")?.ok_or_else(|| protocol("a nameless column"))?;
                let name = attribute(&e, "field")?.unwrap_or_else(|| element.clone());
                let declared = attribute(&e, "type")?;
                let repeats = attribute(&e, "maxOccurs")?.as_deref() == Some("unbounded");
                let (data_type, nested) = match (read_nested(xml)?, declared) {
                    (Some(nested), _) => (ColumnType::Table, nested),
                    (None, Some(t)) => (ColumnType::from_schema(&t), Vec::new()),
                    (None, None) => (ColumnType::Variant, Vec::new()),
                };
                let is_list = repeats && data_type != ColumnType::Table;
                let mut field = Field {
                    element: element.clone(),
                    column: Column {
                        name: name.clone(),
                        data_type,
                    },
                    nested,
                    is_list: false,
                };
                if is_list {
                    let column = Column {
                        name,
                        data_type: ColumnType::Table,
                    };
                    field = Field {
                        element,
                        column,
                        nested: vec![field],
                        is_list,
                    };
                }
                fields.push(field);
            }
            Event::Start(_) => depth += 1,
            Event::End(_) if depth == 0 => return Ok(fields),
            Event::End(_) => depth -= 1,
            Event::Eof => return Err(protocol("the reply ended early")),
            _ => {}
        }
    }
}

/// Reads the rest of a column's declaration, which holds a type only for nested tables.
fn read_nested<R: Read>(xml: &mut Xml<R>) -> Result<Option<Vec<Field>>> {
    let mut nested = None;
    let mut depth = 0;
    loop {
        match xml.next()? {
            Event::Start(e) if e.local_name().as_ref() == "complexType" => {
                nested = Some(read_fields(xml)?);
            }
            Event::Start(_) => depth += 1,
            Event::End(_) if depth == 0 => return Ok(nested),
            Event::End(_) => depth -= 1,
            Event::Eof => return Err(protocol("the reply ended early")),
            _ => {}
        }
    }
}

/// Reads the cells of a row, through its end tag. A missing cell is blank.
fn read_row<R: Read>(xml: &mut Xml<R>, fields: &[Field]) -> Result<Vec<Value>> {
    let mut row = vec![Value::Blank; fields.len()];
    let mut expected = 0;
    loop {
        match xml.next()? {
            Event::Start(e) => {
                let e = e.into_owned();
                let name = e.local_name();
                let is_match = |f: &Field| f.element == name.as_ref();
                // Cells arrive in column order, so the search rarely looks past the first one.
                let i = fields[expected..]
                    .iter()
                    .position(is_match)
                    .map(|i| i + expected)
                    .or_else(|| fields[..expected].iter().position(is_match))
                    .ok_or_else(|| protocol("a cell without a column"))?;
                expected = i;
                let field = &fields[i];
                if field.column.data_type == ColumnType::Table {
                    let nested = if field.is_list {
                        vec![read_cell(xml, &e, &field.nested[0].column)?]
                    } else {
                        read_row(xml, &field.nested)?
                    };
                    // A nested table repeats its element once per row.
                    if let Value::Table(table) = &mut row[i] {
                        table.rows.push(nested);
                    } else {
                        let columns = field.nested.iter().map(|f| f.column.clone()).collect();
                        row[i] = Value::Table(Rowset {
                            columns,
                            rows: vec![nested],
                        });
                    }
                } else if row[i] == Value::Blank {
                    row[i] = read_cell(xml, &e, &field.column)?;
                } else {
                    return Err(protocol(format!("column {:?} repeats", field.column.name)));
                }
            }
            Event::End(_) => return Ok(row),
            Event::Eof => return Err(protocol("the reply ended early")),
            _ => {}
        }
    }
}

/// Reads one plain value, through its end tag.
fn read_cell<R: Read>(xml: &mut Xml<R>, start: &BytesStart<'_>, column: &Column) -> Result<Value> {
    if attribute(start, "nil")?.is_some_and(|v| v == "true" || v == "1") {
        xml.text()?;
        return Ok(Value::Blank);
    }
    let own_type = attribute(start, "type")?.map(|t| ColumnType::from_schema(&t));
    match own_type.as_ref().unwrap_or(&column.data_type) {
        ColumnType::Xml => Ok(Value::Xml(xml.outer_xml(start)?)),
        scalar => scalar.parse(xml.text()?).ok_or_else(|| {
            protocol(format!(
                "a value in column {:?} does not fit type {scalar:?}",
                column.name
            ))
        }),
    }
}
/// Reads an `Error` or `Warning`, through its end tag.
fn read_message<R: Read>(
    xml: &mut Xml<R>,
    start: &BytesStart<'_>,
    severity: Severity,
) -> Result<ServerMessage> {
    let code = match severity {
        Severity::Error => attribute(start, "ErrorCode")?,
        Severity::Warning => attribute(start, "WarningCode")?,
    };
    let mut text = attribute(start, "Description")?.unwrap_or_default();
    for tag in PRIVACY_TAGS {
        text = text.replace(tag, "");
    }
    let mut span = [0; 4];
    let mut end = 0;
    let mut is_primary = false;
    let mut depth = 0;
    loop {
        match xml.next()? {
            Event::Start(e) => match e.local_name().as_ref() {
                name @ ("Line" | "Column") => {
                    let i = end + usize::from(name == "Column");
                    span[i] = xml.text()?.trim().parse().unwrap_or(0);
                }
                "isprimary" => is_primary = xml.text()?.trim() == "true",
                name => {
                    if name == "End" {
                        end = 2;
                    }
                    depth += 1;
                }
            },
            Event::End(_) if depth == 0 => break,
            Event::End(_) => depth -= 1,
            Event::Eof => return Err(protocol("the reply ended early")),
            _ => {}
        }
    }
    let [start_line, start_column, end_line, end_column] = span;
    Ok(ServerMessage {
        severity,
        // Some codes are written as negative 32-bit numbers.
        code: code
            .and_then(|c| c.trim().parse::<i64>().ok())
            .map(|c| c as u32),
        text,
        location: (start_line > 0).then_some(Location {
            start_line,
            start_column,
            end_line,
            end_column,
        }),
        is_primary,
    })
}

#[cfg(test)]
mod tests;
