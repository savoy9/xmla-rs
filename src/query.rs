//! Statement text and XMLA Execute parameters.

use crate::{Error, Result, Value, soap::escape};
use chrono::{Datelike, Timelike};
use std::fmt::{self, Write as _};

/// A borrowed statement and the values to send alongside it.
///
/// Pass this instead of `&str` to any of the [`Connection`](crate::Connection)
/// query methods. The driver neither interprets the statement nor substitutes text.
///
/// ```no_run
/// # fn run(connection: &mut xmla_rs::Connection) -> xmla_rs::Result<()> {
/// use xmla_rs::{Query, Value};
///
/// let query = Query::new(r#"EVALUATE ROW("x", @amount, "label", @label)"#)
///     .bind("amount", Value::Integer(42))
///     .bind("label", Value::Text("a & b".into()));
/// let result = connection.query(query)?;
/// # Ok(())
/// # }
/// ```
///
/// `Debug` omits the statement and bindings. For a bound query, the driver
/// withholds engine message text, which may quote values. Results and traces
/// can still contain those values.
#[derive(Clone)]
pub struct Query<'a> {
    pub(crate) text: &'a str,
    parameters: Vec<(String, Value)>,
}

impl fmt::Debug for Query<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Query")
            .field("parameter_count", &self.parameters.len())
            .finish_non_exhaustive()
    }
}

impl<'a, T: AsRef<str> + ?Sized> From<&'a T> for Query<'a> {
    fn from(text: &'a T) -> Self {
        Self::new(text.as_ref())
    }
}

impl<'a, T: AsRef<str> + ?Sized> From<&'a mut T> for Query<'a> {
    fn from(text: &'a mut T) -> Self {
        Self::from(&*text)
    }
}

impl<'a> Query<'a> {
    /// The same request as passing the statement alone until you bind a value.
    pub fn new(text: &'a str) -> Self {
        Self {
            text,
            parameters: Vec::new(),
        }
    }

    /// Adds one XMLA parameter. Use `name` for `@name`. The engine resolves names.
    ///
    /// Execution returns [`Error::InvalidInput`] before sending an unsupported
    /// value. Use text, integers, booleans, blank, exact four-place currency,
    /// finite doubles other than negative zero, or dates from 0100-01-02 through
    /// 9999-12-31 in exact 10 ms steps. Names and text must be valid XML 1.0.
    #[must_use]
    pub fn bind(mut self, name: impl Into<String>, value: Value) -> Self {
        self.parameters.push((name.into(), value));
        self
    }

    pub(crate) fn parameters_xml(&self) -> Result<String> {
        if self.parameters.is_empty() {
            return Ok(String::new());
        }
        let mut xml = String::from(
            r#"<Parameters xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:xsd="http://www.w3.org/2001/XMLSchema">"#,
        );
        for (name, value) in &self.parameters {
            let _ = write!(xml, "<Parameter><Name>{}</Name>", xml_text(name)?);
            write_value(&mut xml, value)?;
            xml.push_str("</Parameter>");
        }
        xml.push_str("</Parameters>");
        Ok(xml)
    }
}

fn xml_text(s: &str) -> Result<String> {
    if s.chars().any(|c| matches!(c, '\0'..='\u{8}' | '\u{b}'..='\u{c}' | '\u{e}'..='\u{1f}' | '\u{fffe}'..='\u{ffff}')) {
        return Err(Error::InvalidInput("invalid XML character in parameter".into()));
    }
    Ok(escape(s))
}

fn write_value(xml: &mut String, value: &Value) -> Result<()> {
    let (kind, text) = match value {
        Value::Blank => {
            // A type annotation here can turn a blank into an empty string.
            xml.push_str(r#"<Value xsi:nil="true"/>"#);
            return Ok(());
        }
        Value::Text(s) => ("string", xml_text(s)?),
        Value::Integer(n) => ("long", n.to_string()),
        Value::Boolean(b) => ("boolean", b.to_string()),
        Value::Double(n) => {
            if !n.is_finite() || n.to_bits() == (-0.0_f64).to_bits() {
                return Err(Error::InvalidInput(
                    "expected a finite double parameter other than negative zero".into(),
                ));
            }
            ("double", format!("{n:e}"))
        }
        Value::Decimal(n) => {
            let scaled = crate::value::currency(*n).ok_or_else(|| {
                Error::InvalidInput("parameter is not exact four-place currency".into())
            })?;
            ("decimal", scaled.to_string())
        }
        Value::DateTime(d) => {
            // The engine rounds to 1/300 s. Only every third tick is an exact
            // number of nanoseconds. Chrono can also represent leap seconds.
            if !(100..=9999).contains(&d.year())
                || (d.year() == 100 && d.ordinal() == 1)
                || d.nanosecond() >= 1_000_000_000
                || !d.nanosecond().is_multiple_of(10_000_000)
            {
                return Err(Error::InvalidInput(
                    "expected a date parameter from 0100-01-02 through 9999-12-31 in 10 ms steps"
                        .into(),
                ));
            }
            ("dateTime", d.format("%Y-%m-%dT%H:%M:%S%.3f").to_string())
        }
        Value::Binary(_) | Value::Xml(_) | Value::Table(_) => {
            return Err(Error::InvalidInput(
                "unsupported XMLA query parameter type".into(),
            ));
        }
    };
    let _ = write!(xml, r#"<Value xsi:type="xsd:{kind}">{text}</Value>"#);
    Ok(())
}
