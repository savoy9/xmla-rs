//! Reads a reply envelope as a stream of events, so rows can be used before the reply ends.

use crate::{
    Column, ColumnType, Error, Location, Result, ResultEvent, ResultStream, Rowset, ServerMessage,
    Severity, Value,
};
use quick_xml::{
    NsReader, Writer, XmlVersion,
    events::{BytesEnd, BytesStart, Event},
    name::PrefixDeclaration,
};
use std::{
    io::{BufReader, Read},
    sync::Arc,
};

mod sx;

#[cfg(feature = "arrow")]
pub(crate) mod batches;

/// Tags the engine puts around model names and customer content in messages.
const PRIVACY_TAGS: [&str; 8] = [
    "<ccon>", "</ccon>", "<oii>", "</oii>", "<pii>", "</pii>", "<eupi>", "</eupi>",
];

#[derive(Debug, PartialEq)]
pub(crate) enum ReplyEvent<S, T> {
    RowsetStart(S),
    Row(T),
    /// `complete` is false when the engine failed while producing the rowset.
    RowsetEnd {
        complete: bool,
    },
    Message(ServerMessage),
}

pub(crate) type EventFor<O> = ReplyEvent<<O as Output>::Schema, <O as Output>::Row>;

/// The envelope and cell order are common to both result formats.
pub(crate) trait Output {
    type Schema;
    type Row;

    fn start(&mut self, fields: &[Field]) -> Result<Self::Schema>;
    fn row<R: Read>(&mut self, xml: &mut Xml<R>, fields: &[Field]) -> Result<Self::Row>;
}

pub(crate) struct Rows;

impl Output for Rows {
    type Schema = Vec<Column>;
    type Row = Vec<Value>;

    fn start(&mut self, fields: &[Field]) -> Result<Self::Schema> {
        Ok(fields.iter().map(|f| f.column.clone()).collect())
    }

    fn row<R: Read>(&mut self, xml: &mut Xml<R>, fields: &[Field]) -> Result<Self::Row> {
        read_row(xml, fields)
    }
}

pub(crate) struct ReplyReader<R> {
    xml: Xml<R>,
    fields: Option<Vec<Field>>,
    rowset_failed: bool,
    pub(crate) session_id: Option<String>,
    fault: Option<Fault>,
    envelope: Envelope,
}

#[derive(Clone, Copy, PartialEq)]
enum Envelope {
    Expected,
    Open,
    Header(usize),
    AfterHeader,
    Body,
    Response,
    AfterResponse,
    AfterBody,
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
        Self::with_xml(Xml::new(input))
    }

    pub(crate) fn binary(input: R) -> Self {
        Self::with_xml(Xml::Binary(Box::new(sx::Reader::new(input))))
    }

    fn with_xml(xml: Xml<R>) -> Self {
        Self {
            xml,
            fields: None,
            rowset_failed: false,
            session_id: None,
            fault: None,
            envelope: Envelope::Expected,
        }
    }

    /// Returns `None` once the whole reply has been read and was well formed.
    pub(crate) fn next<O: Output>(&mut self, output: &mut O) -> Result<Option<EventFor<O>>> {
        loop {
            let event = self.xml.next()?;
            match event {
                Event::Start(e) => {
                    let name = e.local_name().as_ref().to_owned();
                    self.envelope = match (self.envelope, name.as_str()) {
                        (Envelope::Expected, "Envelope") => Envelope::Open,
                        (Envelope::Open, "Header") => Envelope::Header(0),
                        (Envelope::Header(depth), _) => {
                            if name == "Session" {
                                self.session_id = attribute(&e, "SessionId")?;
                            }
                            Envelope::Header(depth + 1)
                        }
                        (Envelope::Open | Envelope::AfterHeader, "Body") => Envelope::Body,
                        (Envelope::Body, "DiscoverResponse" | "ExecuteResponse" | "Fault") => {
                            Envelope::Response
                        }
                        (Envelope::Response, _) => Envelope::Response,
                        _ => return Err(protocol("unexpected SOAP envelope structure")),
                    };
                    if self.envelope != Envelope::Response {
                        continue;
                    }
                    match name.as_str() {
                        "root" => self.rowset_failed = false,
                        "schema" => {
                            if self.fields.is_some() {
                                return Err(protocol("a second schema before the rowset ended"));
                            }
                            let fields = read_schema(&mut self.xml)?;
                            let columns = output.start(&fields)?;
                            self.fields = Some(fields);
                            return Ok(Some(ReplyEvent::RowsetStart(columns)));
                        }
                        "row" => {
                            let fields = self.fields.as_deref();
                            let fields =
                                fields.ok_or_else(|| protocol("a row before its schema"))?;
                            let row = output.row(&mut self.xml, fields)?;
                            if let Xml::Binary(reader) = &mut self.xml {
                                reader.end_row();
                            }
                            return Ok(Some(ReplyEvent::Row(row)));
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
                    _ if matches!(self.envelope, Envelope::Header(_)) => {
                        self.envelope = match self.envelope {
                            Envelope::Header(0) => Envelope::AfterHeader,
                            Envelope::Header(n) => Envelope::Header(n - 1),
                            _ => unreachable!(),
                        };
                    }
                    "ExecuteResponse" | "DiscoverResponse"
                        if self.envelope == Envelope::Response =>
                    {
                        self.envelope = Envelope::AfterResponse;
                    }
                    "Body" if self.envelope == Envelope::AfterResponse => {
                        self.envelope = Envelope::AfterBody
                    }
                    "Envelope" if self.envelope == Envelope::AfterBody => {
                        self.envelope = Envelope::Closed
                    }
                    "Body" | "Envelope" => return Err(protocol("missing XMLA response or fault")),
                    "root" if self.fields.take().is_some() => {
                        return Ok(Some(ReplyEvent::RowsetEnd {
                            complete: !self.rowset_failed,
                        }));
                    }
                    "Fault" => {
                        self.envelope = Envelope::AfterResponse;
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
                    _ => {}
                },
                Event::Eof => {
                    return match self.envelope {
                        Envelope::Closed if self.fields.is_some() => {
                            Err(protocol("unclosed rowset"))
                        }
                        Envelope::Closed => Ok(None),
                        Envelope::Expected => Err(protocol("the reply is not a SOAP envelope")),
                        _ => Err(protocol("the reply ended early")),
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
    pub(crate) fn read<'a>(
        input: impl Into<crate::transport::Body<'a>>,
        redact: bool,
    ) -> Result<Self> {
        let mut stream = ResultStream::new(input, redact);
        let (mut rowsets, mut warnings) = (Vec::new(), Vec::new());
        let mut current = Rowset::default();
        for event in stream.by_ref() {
            match event {
                Ok(ResultEvent::RowsetStart(columns)) => {
                    current = Rowset {
                        columns,
                        rows: Vec::new(),
                    }
                }
                Ok(ResultEvent::Row(row)) => current.rows.push(row),
                Ok(ResultEvent::RowsetEnd) => rowsets.push(std::mem::take(&mut current)),
                Ok(ResultEvent::Warning(m)) => warnings.push(m),
                Err(Error::Server(mut e)) => {
                    e.completed = rowsets;
                    return Err(Error::Server(e));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(Self {
            rowsets,
            warnings,
            session_id: stream.session_id(),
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
pub(crate) enum Xml<R> {
    Text {
        reader: Box<NsReader<BufReader<R>>>,
        buf: Vec<u8>,
    },
    Binary(Box<sx::Reader<R>>),
}

impl<R: Read> Xml<R> {
    fn new(input: R) -> Self {
        let mut reader = NsReader::from_reader(BufReader::with_capacity(1 << 16, input));
        // `<a/>` then arrives as a start and an end, like `<a></a>`.
        reader.config_mut().expand_empty_elements = true;
        Self::Text {
            reader: Box::new(reader),
            buf: Vec::new(),
        }
    }

    fn next(&mut self) -> Result<Event<'_>> {
        let (reader, buf) = match self {
            Self::Binary(reader) => return reader.next(),
            Self::Text { reader, buf } => (reader, buf),
        };
        buf.clear();
        reader.read_event_into(buf).map_err(|e| match e {
            // The transport's own errors come through here. The reader keeps no other reference.
            quick_xml::Error::Io(e) => match Arc::try_unwrap(e) {
                Ok(e) => e.into(),
                Err(e) => Error::Io(std::io::Error::new(e.kind(), e.to_string())),
            },
            // Its other messages can quote the document, which may hold business data.
            _ => protocol("the reply is not well-formed XML"),
        })
    }

    /// Reads the text of the element just started, through its end tag.
    fn text(&mut self) -> Result<String> {
        if let Self::Binary(reader) = self {
            return reader.text();
        }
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

    /// Copies the element just started, including its inherited namespace bindings.
    fn outer_xml(&mut self, start: &BytesStart<'_>) -> Result<String> {
        let binary = matches!(self, Self::Binary(_));
        if let Self::Binary(reader) = self {
            reader.embedded = true;
        }
        let name = start.name().as_ref().to_owned();
        let mut out = Writer::new(Vec::new());
        let mut outer = BytesStart::new(&name);
        for a in start.attributes() {
            outer.push_attribute(a.map_err(|_| protocol("a malformed attribute"))?);
        }
        if let Self::Binary(reader) = self {
            reader.inherit_namespaces(&mut outer)?;
        } else if let Self::Text { reader, .. } = self {
            for (prefix, uri) in reader.resolver().bindings() {
                let key = match prefix {
                    PrefixDeclaration::Default => "xmlns".to_owned(),
                    PrefixDeclaration::Named(p) => format!("xmlns:{p}"),
                };
                if !start.attributes().flatten().any(|a| a.key.as_ref() == key) {
                    let value = quick_xml::escape::unescape(uri.0)
                        .map_err(|_| protocol("invalid namespace URI"))?;
                    outer.push_attribute((key.as_str(), value));
                }
            }
        }
        out.write_event(Event::Start(outer))?;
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
            if binary && out.get_ref().len() > sx::MAX_BYTES {
                return Err(protocol("oversize XML cell"));
            }
        }
        if let Self::Binary(reader) = self {
            reader.embedded = false;
        }
        out.write_event(Event::End(BytesEnd::new(&name)))?;
        String::from_utf8(out.into_inner()).map_err(|_| protocol("text that is not UTF-8"))
    }
}

fn attribute(e: &BytesStart<'_>, local_name: &str) -> Result<Option<String>> {
    for a in e.attributes() {
        let a = a.map_err(|_| protocol("a malformed attribute"))?;
        if a.key.local_name().as_ref() == local_name && !a.key.as_ref().starts_with("xmlns:") {
            let value = a.normalized_value(XmlVersion::Implicit1_0);
            let value = value.map_err(|_| protocol("a malformed attribute"))?;
            return Ok(Some(value.into_owned()));
        }
    }
    Ok(None)
}

pub(crate) struct Field {
    element: String,
    declared: Option<String>,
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
                    if fields.is_some() {
                        return Err(protocol("duplicate row type"));
                    }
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
    let mut elements = std::collections::HashSet::new();
    let mut depth = 0;
    loop {
        match xml.next()? {
            Event::Start(e) if e.local_name().as_ref() == "element" => {
                let element =
                    attribute(&e, "name")?.ok_or_else(|| protocol("a nameless column"))?;
                let name = attribute(&e, "field")?.unwrap_or_else(|| element.clone());
                let declared = attribute(&e, "type")?;
                let repeats = attribute(&e, "maxOccurs")?.as_deref() == Some("unbounded");
                if let Xml::Binary(reader) = xml {
                    if fields.len() >= 16_384 || !elements.insert(element.clone()) {
                        return Err(protocol("duplicate or excessive columns"));
                    }
                    if let Some(t) = &declared {
                        reader.validate_type(t)?;
                    }
                }
                let (data_type, nested) = match (read_nested(xml)?, declared.as_deref()) {
                    (Some(nested), _) => (ColumnType::Table, nested),
                    (None, Some(t)) => (ColumnType::from_schema(t), Vec::new()),
                    (None, None) => (ColumnType::Variant, Vec::new()),
                };
                let is_list = repeats && data_type != ColumnType::Table;
                let mut field = Field {
                    declared,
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
                        declared: None,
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
                if nested.is_some() {
                    return Err(protocol("duplicate nested type"));
                }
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
    if let Xml::Binary(reader) = xml {
        reader.charge(std::mem::size_of::<Value>() * fields.len())?;
    }
    let mut row = vec![Value::Blank; fields.len()];
    let mut nils = Vec::new();
    read_cells(xml, fields, |xml, i, field, e| {
        if field.column.data_type == ColumnType::Table {
            let nested = if field.is_list {
                vec![read_cell(xml, e, &field.nested[0])?]
            } else {
                read_row(xml, &field.nested)?
            };
            // A nested table repeats its element once per row.
            if let Value::Table(table) = &mut row[i] {
                table.rows.push(nested);
            } else {
                if let Xml::Binary(reader) = xml {
                    for f in &field.nested {
                        reader.charge(f.column.name.len() + std::mem::size_of::<Column>())?;
                    }
                }
                let columns = field.nested.iter().map(|f| f.column.clone()).collect();
                row[i] = Value::Table(Rowset {
                    columns,
                    rows: vec![nested],
                });
            }
        } else if row[i] == Value::Blank && !nils.get(i).copied().unwrap_or(false) {
            row[i] = read_cell(xml, e, field)?;
            if row[i] == Value::Blank {
                nils.resize(fields.len(), false);
                nils[i] = true;
            }
        } else {
            return Err(protocol("a scalar column repeats"));
        }
        Ok(())
    })?;
    Ok(row)
}

fn read_cells<R: Read>(
    xml: &mut Xml<R>,
    fields: &[Field],
    mut cell: impl FnMut(&mut Xml<R>, usize, &Field, &BytesStart<'_>) -> Result<()>,
) -> Result<()> {
    let binary = matches!(xml, Xml::Binary(_));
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
                cell(xml, i, &fields[i], &e)?;
            }
            Event::End(_) => return Ok(()),
            Event::Text(t) if binary => {
                // Binary markup escapes carriage returns for embedded XML.
                if !t
                    .split("&#13;")
                    .all(|s| s.trim_matches([' ', '\t', '\r', '\n']).is_empty())
                {
                    return Err(protocol("a value outside a cell"));
                }
            }
            Event::Eof => return Err(protocol("the reply ended early")),
            _ => {}
        }
    }
}

/// Reads one plain value, through its end tag.
fn read_cell<R: Read>(xml: &mut Xml<R>, start: &BytesStart<'_>, field: &Field) -> Result<Value> {
    if let Xml::Binary(reader) = xml {
        if reader.is_nil(start)? {
            return Ok(Value::Blank);
        }
        let own = reader.cell_type(start, field)?;
        if field.column.data_type == ColumnType::Xml
            || own
                .as_deref()
                .is_some_and(|t| ColumnType::from_schema(t) == ColumnType::Xml)
        {
            return Ok(Value::Xml(xml.outer_xml(start)?));
        }
        return reader.cell(own, field);
    }
    let column = &field.column;
    if attribute(start, "nil")?.is_some_and(|v| v == "true" || v == "1") {
        xml.text()?;
        return Ok(Value::Blank);
    }
    let own = attribute(start, "type")?;
    let own_type = own.as_deref().map(ColumnType::from_schema);
    match own_type.as_ref().unwrap_or(&column.data_type) {
        ColumnType::Xml => Ok(Value::Xml(xml.outer_xml(start)?)),
        ColumnType::Double => {
            let schema = own.as_deref().or(field.declared.as_deref()).unwrap();
            crate::value::parse_double(schema, xml.text()?.trim())
                .map(Value::Double)
                .map_err(|_| protocol("invalid floating-point number"))
        }
        scalar => scalar.parse(xml.text()?).ok_or_else(|| {
            protocol(format!(
                "a value in column {:?} does not fit type {scalar:?}",
                column.name
            ))
        }),
    }
}

fn fits_integer(schema: &str, n: i64) -> bool {
    match schema {
        "byte" => i8::try_from(n).is_ok(),
        "short" => i16::try_from(n).is_ok(),
        "int" => i32::try_from(n).is_ok(),
        "long" | "integer" => true,
        "unsignedByte" => u8::try_from(n).is_ok(),
        "unsignedShort" => u16::try_from(n).is_ok(),
        "unsignedInt" => u32::try_from(n).is_ok(),
        "unsignedLong" => n >= 0,
        _ => false,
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
