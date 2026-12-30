//! Streaming MS-SSAS 2.1.5 subset of MS-BINXML section 2.
//! Consume cells directly; only SOAP and schema markup need XML events.

use super::{Field, attribute, fits_integer, protocol};
use crate::soap::{SOAP, XMLA};
use crate::{ColumnType, Error, Result, Value};
use chrono::{Datelike, NaiveDate, TimeDelta};
use quick_xml::events::{BytesEnd, BytesStart, Event};
use rust_decimal::Decimal;
use std::io::{BufRead, BufReader, Read};

pub(super) const MAX_BYTES: usize = 16 << 20;
const MAX_NAMES: usize = 65536;
const MAX_NAME: usize = 8192;
const MAX_ROW: usize = 64 << 20;
const XSD: &str = "http://www.w3.org/2001/XMLSchema";
const XSI: &str = "http://www.w3.org/2001/XMLSchema-instance";
const ROWSET: &str = "urn:schemas-microsoft-com:xml-analysis:rowset";
const EXCEPTION: &str = "urn:schemas-microsoft-com:xml-analysis:exception";
const XML: &str = "http://www.w3.org/XML/1998/namespace";
const XMLNS: &str = "http://www.w3.org/2000/xmlns/";
const END: u8 = 0xf7;
const ATTR: u8 = 0xf6;
const END_ATTR: u8 = 0xf5;

pub(crate) struct Reader<R> {
    input: BufReader<R>,
    started: bool,
    has_body: bool,
    closed: bool,
    names: Vec<String>,
    qnames: Vec<QName>,
    stack: Vec<(usize, usize)>,
    bindings: Vec<(String, String)>,
    name_bytes: usize,
    budget: usize,
    envelope_budget: Option<usize>,
    pub(super) embedded: bool,
    scratch: Vec<u8>,
    discover: bool,
}

#[derive(Default)]
struct QName {
    name: String,
    uri: usize,
    prefix: usize,
    local: usize,
}

fn ncname(s: &str) -> bool {
    // XML 1.0 (Fifth Edition), productions [4] and [4a], excluding ':'.
    fn start(c: char) -> bool {
        matches!(c,
            'A'..='Z' | '_' | 'a'..='z' | '\u{c0}'..='\u{d6}' | '\u{d8}'..='\u{f6}'
            | '\u{f8}'..='\u{2ff}' | '\u{370}'..='\u{37d}' | '\u{37f}'..='\u{1fff}'
            | '\u{200c}'..='\u{200d}' | '\u{2070}'..='\u{218f}' | '\u{2c00}'..='\u{2fef}'
            | '\u{3001}'..='\u{d7ff}' | '\u{f900}'..='\u{fdcf}' | '\u{fdf0}'..='\u{fffd}'
            | '\u{10000}'..='\u{effff}'
        )
    }
    let mut chars = s.chars();
    chars.next().is_some_and(start) && chars.all(|c| {
        start(c)
            || c.is_ascii_digit()
            || matches!(c, '-' | '.' | '\u{b7}' | '\u{300}'..='\u{36f}' | '\u{203f}'..='\u{2040}')
    })
}

fn check_binding(prefix: &str, uri: &str) -> Result<()> {
    if (!prefix.is_empty() && uri.is_empty())
        || prefix == "xmlns"
        || (prefix == "xml") != (uri == XML)
        || uri == XMLNS
        || uri.len() > MAX_NAME
        || uri.chars().any(char::is_whitespace)
    {
        return Err(bad("invalid namespace binding"));
    }
    Ok(())
}

fn bad(reason: &str) -> Error {
    protocol(format!("binary XML: {reason}"))
}

impl<R: Read> Reader<R> {
    pub(super) fn new(input: R) -> Self {
        Self {
            input: BufReader::with_capacity(1 << 16, input),
            started: false,
            has_body: false,
            closed: false,
            names: vec![String::new()],
            qnames: vec![QName::default()],
            stack: Vec::new(),
            bindings: Vec::new(),
            name_bytes: 0,
            budget: MAX_ROW,
            envelope_budget: None,
            embedded: false,
            scratch: Vec::new(),
            discover: false,
        }
    }

    // Bound the aggregate allocation for a schema, row (including nested tables)
    // or envelope, without putting a limit on the number of streamed rows.
    pub(super) fn charge(&mut self, bytes: usize) -> Result<()> {
        self.budget = self
            .budget
            .checked_sub(bytes)
            .ok_or_else(|| bad("oversize row or markup"))?;
        Ok(())
    }

    pub(super) fn end_row(&mut self) {
        if let Some(remaining) = self.envelope_budget.take() {
            self.budget = remaining;
        }
    }

    fn bytes<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut bytes = [0; N];
        self.input.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    fn byte(&mut self) -> Result<u8> {
        Ok(self.bytes::<1>()?[0])
    }

    // The supported length limit also bounds textdata64 and its prefix.
    fn index(&mut self) -> Result<usize> {
        let mut n = 0;
        for shift in (0..=28).step_by(7) {
            let byte = self.byte()?;
            if shift == 28 && byte > 7 {
                return Err(bad("oversize index"));
            }
            n |= usize::from(byte & 127) << shift;
            if byte < 128 {
                return Ok(n);
            }
        }
        Err(bad("invalid index"))
    }

    fn unicode(&mut self, limit: usize) -> Result<String> {
        let units = self.index()?;
        if units > limit {
            return Err(bad("oversize string"));
        }
        self.scratch.resize(units * 2, 0);
        self.input.read_exact(&mut self.scratch)?;
        let words = self
            .scratch
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes);
        let mut text = String::with_capacity(units);
        for ch in char::decode_utf16(words) {
            let ch = ch.map_err(|_| bad("invalid UTF-16"))?;
            if matches!(ch, '\0'..='\x08' | '\x0b' | '\x0c' | '\x0e'..='\x1f' | '\u{fffe}' | '\u{ffff}')
            {
                return Err(bad("invalid XML character"));
            }
            text.push(ch);
        }
        Ok(text)
    }

    fn define(&mut self, token: u8) -> Result<()> {
        if token == 0xf0 {
            let name = self.unicode(MAX_NAME)?;
            if name.len() > MAX_NAME || name.is_empty() {
                return Err(bad("invalid name length"));
            }
            self.name_bytes += name.len();
            self.names.push(name);
        } else {
            let [ns, p, l] = [self.index()?, self.index()?, self.index()?];
            let lookup = |i: usize| self.names.get(i).ok_or_else(|| bad("undefined name"));
            let uri = lookup(ns)?;
            let prefix = lookup(p)?;
            let local = lookup(l)?;
            let name = if l == 0 {
                // DISCOVER_XML_METADATA also marks declarations with the XMLNS URI.
                if (ns != 0 && uri != XMLNS)
                    || !(prefix == "xmlns" || prefix.strip_prefix("xmlns:").is_some_and(ncname))
                {
                    return Err(bad("invalid namespace declaration"));
                }
                prefix.clone()
            } else {
                check_binding(prefix, uri)?;
                if !ncname(local) || (p != 0 && !ncname(prefix)) || (p == 0 && local == "xmlns") {
                    return Err(bad("invalid qualified name"));
                }
                if p == 0 {
                    local.clone()
                } else {
                    format!("{prefix}:{local}")
                }
            };
            self.name_bytes += name.len();
            self.qnames.push(QName {
                name,
                uri: ns,
                prefix: p,
                local: l,
            });
        }
        if self.name_bytes > MAX_BYTES
            || self.names.len() > MAX_NAMES
            || self.qnames.len() > MAX_NAMES
        {
            return Err(bad("oversize name table"));
        }
        Ok(())
    }

    fn qname(&mut self) -> Result<usize> {
        let id = self.index()?;
        if id == 0 || id >= self.qnames.len() {
            return Err(bad("undefined qualified name"));
        }
        Ok(id)
    }

    fn peek(&mut self) -> Result<Option<u8>> {
        loop {
            let Some(&token) = self.input.fill_buf()?.first() else {
                return Ok(None);
            };
            if !matches!(token, 0xf0 | 0xef) {
                return Ok(Some(token));
            }
            self.input.consume(1);
            self.define(token)?;
        }
    }

    fn token(&mut self) -> Result<u8> {
        let token = self.peek()?.ok_or_else(|| bad("document ended early"))?;
        self.input.consume(1);
        Ok(token)
    }

    fn start(&mut self) -> Result<BytesStart<'static>> {
        let id = self.qname()?;
        if self.stack.len() >= 64 || self.qnames[id].local == 0 {
            return Err(bad("invalid element or excessive nesting"));
        }
        let name = &self.qnames[id];
        let uri = self.names[name.uri].as_str();
        let local = self.names[name.local].as_str();
        if !self.embedded && !self.valid_element(uri, local) {
            return Err(bad("invalid XMLA element namespace or position"));
        }
        if !self.embedded && uri == SOAP && local == "Body" {
            self.has_body = true;
        }
        if !self.embedded && self.envelope_budget.is_none() && local == "row" && uri == ROWSET {
            self.envelope_budget = Some(self.budget);
            self.budget = MAX_ROW;
        }
        if !self.embedded && uri == XMLA && matches!(local, "DiscoverResponse" | "ExecuteResponse")
        {
            self.discover = local == "DiscoverResponse";
        }
        let scope = self.bindings.len();
        self.stack.push((id, scope));
        let mut event = name.name.clone();
        let len = event.len();
        let used = self.attributes(id, &mut event)?;
        self.bind(id, scope, &used, &mut event)?;
        self.charge(event.len() + 128)?;
        Ok(BytesStart::from_content(event, len))
    }

    fn attributes(&mut self, id: usize, event: &mut String) -> Result<Vec<usize>> {
        let mut used = Vec::new();
        if self.peek()? == Some(ATTR) {
            loop {
                match self.token()? {
                    END_ATTR => break,
                    ATTR => (),
                    _ => return Err(bad("missing end of attributes")),
                }
                let attr = self.qname()?;
                let value = match self.peek()? {
                    Some(ATTR | END_ATTR) => String::new(),
                    Some(t) if self.qnames[attr].local == 0 && !matches!(t, 0x0e | 0x11 | 0x18) => {
                        return Err(bad("non-text namespace URI"));
                    }
                    _ => self.lexical()?,
                };
                let a = &self.qnames[attr];
                let key = &a.name;
                let local = &self.names[a.local];
                let uri = &self.names[a.uri];
                if used.len() >= 256
                    || used.iter().any(|&i: &usize| {
                        let b = &self.qnames[i];
                        b.name == *key
                            || (a.local != 0
                                && self.names[b.local] == *local
                                && self.names[b.uri] == *uri)
                    })
                    || event.len() + key.len() + value.len() > MAX_BYTES
                {
                    return Err(bad("duplicate or excessive attributes"));
                }
                if a.local == 0 {
                    let prefix = key.strip_prefix("xmlns:").unwrap_or("");
                    check_binding(prefix, &value)?;
                    self.bindings.push((prefix.to_owned(), value.clone()));
                } else {
                    if a.prefix == 0 && a.uri != 0 {
                        return Err(bad("namespaced attribute without prefix"));
                    }
                    if !self.embedded {
                        let schema = self.names[self.qnames[id].uri] == XSD;
                        let valid = match local.as_str() {
                            "type" if schema => uri.is_empty(),
                            "nil" | "type" => uri == XSI,
                            "field" => uri == "urn:schemas-microsoft-com:xml-sql",
                            "name" | "SessionId" | "maxOccurs" | "ErrorCode" | "WarningCode"
                            | "Description" => uri.is_empty(),
                            _ => true,
                        };
                        if !valid {
                            return Err(bad("invalid attribute namespace"));
                        }
                    }
                }
                used.push(attr);
                let escaped = quick_xml::escape::escape(&value)
                    .replace('\r', "&#13;")
                    .replace('\n', "&#10;")
                    .replace('\t', "&#9;");
                if event.len() + key.len() + escaped.len() + 4 > MAX_BYTES {
                    return Err(bad("oversize markup"));
                }
                event.push(' ');
                event.push_str(key);
                event.push_str("=\"");
                event.push_str(&escaped);
                event.push('"');
            }
        }
        Ok(used)
    }

    fn bind(&mut self, id: usize, scope: usize, used: &[usize], event: &mut String) -> Result<()> {
        // MS-BINXML 2.1.7 permits implicit declarations. Within one element,
        // explicit and implicit bindings must agree, regardless of attribute order.
        for (i, attr) in used.iter().map(|&i| (i, true)).chain([(id, false)]) {
            let n = &self.qnames[i];
            if n.local == 0 || (attr && n.prefix == 0) {
                continue;
            }
            let prefix = &self.names[n.prefix];
            let uri = &self.names[n.uri];
            if let Some((_, bound)) = self.bindings[scope..].iter().find(|(p, _)| p == prefix) {
                if uri != bound {
                    return Err(bad("conflicting namespace declaration"));
                }
                continue;
            }
            if !self.embedded && used.is_empty() && self.resolve(prefix) == Some(uri.as_str()) {
                continue;
            }
            self.bindings.push((prefix.clone(), uri.clone()));
            if self.embedded || (attr && self.envelope_budget.is_some()) {
                event.push_str(" xmlns");
                if !prefix.is_empty() {
                    event.push(':');
                    event.push_str(prefix);
                }
                event.push_str("=\"");
                event.push_str(&quick_xml::escape::escape(uri));
                event.push('"');
            }
        }
        Ok(())
    }

    fn valid_element(&self, uri: &str, local: &str) -> bool {
        if self.envelope_budget.is_some() {
            return uri == ROWSET;
        }
        let ancestor = |depth| {
            self.stack.iter().rev().nth(depth).map(|&(i, _)| {
                let n = &self.qnames[i];
                (self.names[n.uri].as_str(), self.names[n.local].as_str())
            })
        };
        let parent = ancestor(0);
        match parent {
            None => (uri, local) == (SOAP, "Envelope"),
            Some((SOAP, "Envelope")) => {
                !self.has_body && uri == SOAP && matches!(local, "Header" | "Body")
            }
            Some((ROWSET, "root")) => matches!(
                (uri, local),
                (XSD, "schema")
                    | (ROWSET, "row")
                    | (
                        EXCEPTION | ROWSET,
                        "Exception" | "Messages" | "Error" | "Warning"
                    )
            ),
            Some((ROWSET, _)) => uri == ROWSET,
            Some((XSD, _)) => uri == XSD,
            Some((SOAP, "Fault")) if matches!(local, "faultcode" | "faultstring") => {
                matches!(uri, "" | SOAP)
            }
            Some(("" | SOAP, "detail")) if uri.is_empty() && local == "Error" => {
                ancestor(1) == Some((SOAP, "Fault"))
            }
            _ => match local {
                "Envelope" | "Header" | "Body" | "schema" | "row" => false,
                "Fault" | "faultcode" | "faultstring" => uri == SOAP,
                "Session" | "ExecuteResponse" | "DiscoverResponse" | "return" => uri == XMLA,
                "root" => matches!(uri, ROWSET | "urn:schemas-microsoft-com:xml-analysis:empty"),
                "Error" | "Warning" | "Messages" | "Exception" => matches!(uri, EXCEPTION | SOAP),
                _ => uri != ROWSET && uri != XSD,
            },
        }
    }

    pub(super) fn inherit_namespaces(&mut self, root: &mut BytesStart<'_>) -> Result<()> {
        // QName-valued attributes may reference prefixes absent from element names.
        let mut seen = std::collections::HashSet::new();
        for attr in root.attributes().flatten() {
            let key = attr.key.as_ref();
            if key == "xmlns" {
                seen.insert(String::new());
            } else if let Some(prefix) = key.strip_prefix("xmlns:") {
                seen.insert(prefix.to_owned());
            }
        }
        let before = root.len();
        for (prefix, uri) in self.bindings.iter().rev() {
            if !seen.insert(prefix.clone()) {
                continue;
            }
            let key = if prefix.is_empty() {
                "xmlns".to_owned()
            } else {
                format!("xmlns:{prefix}")
            };
            root.push_attribute((key.as_str(), uri.as_str()));
            if root.len() > MAX_BYTES {
                return Err(bad("oversize XML cell"));
            }
        }
        self.charge(root.len() - before)
    }

    fn resolve(&self, prefix: &str) -> Option<&str> {
        self.bindings
            .iter()
            .rev()
            .find(|(p, _)| p == prefix)
            .map(|(_, u)| u.as_str())
    }

    pub(super) fn validate_type(&self, value: &str) -> Result<()> {
        if let Some((p, t)) = value.split_once(':') {
            let uri = self.resolve(p);
            if !ncname(p)
                || !ncname(t)
                || !matches!(
                    (uri, t),
                    (Some(ROWSET), "uuid" | "xmlDocument") | (Some(XSD), _)
                )
            {
                return Err(bad("invalid type namespace"));
            }
        }
        if matches!(ColumnType::from_schema(value), ColumnType::Other(_)) {
            return Err(bad("unknown column type"));
        }
        Ok(())
    }

    pub(super) fn next(&mut self) -> Result<Event<'_>> {
        if !self.started {
            if self.bytes::<5>()? != [0xdf, 0xff, 1, 0xb0, 4] {
                return Err(bad("unsupported header"));
            }
            self.started = true;
            if self.peek()? == Some(0xfe) {
                self.input.consume(1);
                if self.unicode(3)? != "1.0" {
                    return Err(bad("unsupported XML version"));
                }
                if self.peek()? == Some(0xfd) {
                    self.input.consume(1);
                    let enc = self.unicode(16)?;
                    if !["utf-8", "utf-16", "utf-16le"]
                        .iter()
                        .any(|s| enc.eq_ignore_ascii_case(s))
                    {
                        return Err(bad("unsupported XML declaration encoding"));
                    }
                }
                if self.byte()? > 2 {
                    return Err(bad("invalid standalone flag"));
                }
            }
        }
        if self.closed {
            if !self.has_body {
                return Err(bad("missing SOAP body"));
            }
            if !self.input.fill_buf()?.is_empty() {
                return Err(bad("trailing data"));
            }
            return Ok(Event::Eof);
        }
        match self.token()? {
            0xf8 => Ok(Event::Start(self.start()?)),
            END => {
                let (id, scope) = self.stack.pop().ok_or_else(|| bad("unexpected end tag"))?;
                self.bindings.truncate(scope);
                self.closed = self.stack.is_empty();
                Ok(Event::End(BytesEnd::new(&*self.qnames[id].name)))
            }
            t if !self.stack.is_empty() => {
                let text = self.markup(t)?;
                let escaped = quick_xml::escape::escape(&text).replace('\r', "&#13;");
                self.charge(escaped.len())?;
                Ok(Event::Text(quick_xml::events::BytesText::from_escaped(
                    escaped,
                )))
            }
            _ => Err(bad("expected document element")),
        }
    }

    fn lexical(&mut self) -> Result<String> {
        let token = self.token()?;
        self.markup(token)
    }

    fn markup(&mut self, token: u8) -> Result<String> {
        match self.atom(token)? {
            Value::Text(s) => Ok(s),
            Value::Integer(n) => Ok(n.to_string()),
            Value::Boolean(b) => Ok(b.to_string()),
            Value::Double(n) if self.embedded => Ok(match n {
                f64::INFINITY => "INF".into(),
                f64::NEG_INFINITY => "-INF".into(),
                _ => n.to_string(),
            }),
            Value::Decimal(n) if self.embedded => Ok(n.to_string()),
            Value::DateTime(t) if self.embedded => Ok(t.format("%Y-%m-%dT%H:%M:%S%.f").to_string()),
            _ => Err(bad(&format!("unsupported markup value {token:02x}"))),
        }
    }

    fn finish(&mut self) -> Result<()> {
        if self.token()? != END || self.stack.len() < 2 {
            return Err(bad("expected end of scalar"));
        }
        let (_, scope) = self.stack.pop().unwrap();
        self.bindings.truncate(scope);
        Ok(())
    }

    pub(super) fn text(&mut self) -> Result<String> {
        let text = if self.peek()? == Some(END) {
            String::new()
        } else {
            self.lexical()?
        };
        self.finish()?;
        self.charge(text.len())?;
        Ok(text)
    }

    fn date(&mut self) -> Result<Value> {
        let days = i32::from_le_bytes(self.bytes()?);
        let ticks = u32::from_le_bytes(self.bytes()?);
        if ticks >= 86400 * 300 {
            return Err(bad("invalid time of day"));
        }
        let date = NaiveDate::from_ymd_opt(1900, 1, 1)
            .unwrap()
            .checked_add_signed(TimeDelta::days(i64::from(days)))
            .filter(|d| (1..=9999).contains(&d.year()))
            .ok_or_else(|| bad("invalid date"))?;
        // Keep the plain XML representation of the 300 ticks/sec, not whole milliseconds.
        let micros = (i64::from(ticks) * 1_000_000 + 150) / 300;
        Ok(Value::DateTime(
            date.and_hms_opt(0, 0, 0).unwrap() + TimeDelta::microseconds(micros),
        ))
    }

    fn atom(&mut self, token: u8) -> Result<Value> {
        Ok(match token {
            0x01 => Value::Integer(i16::from_le_bytes(self.bytes()?).into()),
            0x02 => Value::Integer(i32::from_le_bytes(self.bytes()?).into()),
            0x03 => Value::Double(f32::from_le_bytes(self.bytes()?).into()),
            0x04 => Value::Double(f64::from_le_bytes(self.bytes()?)),
            0x05 => Value::Decimal(Decimal::new(i64::from_le_bytes(self.bytes()?), 4)),
            0x07 => Value::Integer(i8::from_le_bytes(self.bytes()?).into()),
            0x08 => Value::Integer(i64::from_le_bytes(self.bytes()?)),
            0x09 => {
                let a = u32::from_le_bytes(self.bytes()?);
                let b = u16::from_le_bytes(self.bytes()?);
                let c = u16::from_le_bytes(self.bytes()?);
                let d = u16::from_be_bytes(self.bytes()?);
                let e = u32::from_be_bytes(self.bytes()?);
                let f = u16::from_be_bytes(self.bytes()?);
                Value::Text(format!("{a:08X}-{b:04X}-{c:04X}-{d:04X}-{e:08X}{f:04X}"))
            }
            0x0c => {
                let size = self.index()?;
                if size > MAX_BYTES {
                    return Err(bad("oversize binary value"));
                }
                let mut data = vec![0; size];
                self.input.read_exact(&mut data)?;
                Value::Binary(data)
            }
            0x0e | 0x11 | 0x18 => Value::Text(self.unicode(MAX_BYTES / 2)?),
            0x12 => return self.date(),
            0x86 => Value::Boolean(match self.byte()? {
                0 => false,
                1 => true,
                _ => return Err(bad("invalid boolean")),
            }),
            0x88 => Value::Integer(self.byte()?.into()),
            0x89 => Value::Integer(u16::from_le_bytes(self.bytes()?).into()),
            0x8a => Value::Integer(u32::from_le_bytes(self.bytes()?).into()),
            0x8b => {
                let n = u64::from_le_bytes(self.bytes()?);
                match i64::try_from(n) {
                    Ok(n) => Value::Integer(n),
                    Err(_) if self.discover => Value::Decimal(n.into()),
                    Err(_) => return Err(bad("unsigned overflow outside Discover")),
                }
            }
            _ => return Err(bad(&format!("unsupported value token {token:02x}"))),
        })
    }

    pub(super) fn is_nil(&mut self, start: &BytesStart<'_>) -> Result<bool> {
        match attribute(start, "nil")?.as_deref() {
            Some("1" | "true") => {
                self.finish()?;
                Ok(true)
            }
            None | Some("0" | "false") => Ok(false),
            _ => Err(bad("invalid nil flag")),
        }
    }

    pub(super) fn cell_type(
        &self,
        start: &BytesStart<'_>,
        field: &Field,
    ) -> Result<Option<String>> {
        let own = attribute(start, "type")?;
        if let Some(t) = &own {
            self.validate_type(t)?;
        }
        let declared = field.declared.as_deref();
        if let (Some(d), Some(t)) = (declared, own.as_deref())
            && d.rsplit(':').next() != t.rsplit(':').next()
        {
            return Err(bad("conflicting cell type"));
        }
        Ok(own)
    }

    pub(super) fn cell(&mut self, own: Option<String>, field: &Field) -> Result<Value> {
        let override_type = own.as_deref().map(ColumnType::from_schema);
        let ty = override_type.as_ref().unwrap_or(&field.column.data_type);
        if matches!(ty, ColumnType::Text | ColumnType::Variant) && self.peek()? == Some(END) {
            self.finish()?;
            return Ok(Value::Text(String::new()));
        }
        let token = self.token()?;
        let value = self.atom(token)?;
        self.finish()?;
        // Desktop omits xsi:type for binary variants. The atom carries the cell type.
        let Some(schema) = field.declared.as_deref().or(own.as_deref()) else {
            return self.account(value);
        };
        let schema = schema.rsplit(':').next().unwrap();
        // DISCOVER_LITERALS writes even declared integers as NVARCHAR.
        let value = match (ty, value) {
            (ColumnType::Text, Value::Integer(n)) if self.discover && schema == "string" => {
                Value::Text(n.to_string())
            }
            (ColumnType::Text, Value::Boolean(b)) if self.discover && schema == "string" => {
                Value::Text(b.to_string())
            }
            (ColumnType::Integer, Value::Text(text)) if self.discover && token == 0x11 => {
                ty.parse(text).ok_or_else(|| bad("invalid integer text"))?
            }
            (_, value) => value,
        };
        match (ty, &value) {
            (ColumnType::Integer, Value::Integer(n)) if fits_integer(schema, *n) => (),
            (ColumnType::Integer, Value::Decimal(_))
                if self.discover && matches!(token, 0x8b | 0x11) && schema == "unsignedLong" => {}
            (ColumnType::Decimal, Value::Decimal(_)) if token == 0x05 => (),
            (ColumnType::Double, Value::Double(n))
                if schema == "double"
                    || token == 0x03
                    || f64::from(*n as f32).to_bits() == n.to_bits() => {}
            (ColumnType::Text, Value::Text(_)) if token == 0x09 && self.discover => (),
            (ColumnType::Text, Value::Text(_)) if token != 0x09 => (),
            (ColumnType::Boolean, Value::Boolean(_))
            | (ColumnType::DateTime, Value::DateTime(_))
            | (ColumnType::Binary, Value::Binary(_)) => (),
            _ => {
                return Err(bad(&format!(
                    "token {token:02x} incompatible with column type"
                )));
            }
        }
        self.account(value)
    }

    fn account(&mut self, value: Value) -> Result<Value> {
        match &value {
            Value::Text(s) => self.charge(s.len())?,
            Value::Binary(b) => self.charge(b.len())?,
            _ => (),
        }
        Ok(value)
    }
}
