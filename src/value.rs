//! Typed values and the text forms the engine sends them in.

use crate::Rowset;
use base64::{Engine as _, prelude::BASE64_STANDARD};
use chrono::NaiveDateTime;
use rust_decimal::Decimal;
use std::str::FromStr;

pub(crate) fn parse_double(schema: &str, text: &str) -> Result<f64, std::num::ParseFloatError> {
    if schema.rsplit(':').next() == Some("float") {
        text.parse::<f32>().map(f64::from)
    } else {
        text.parse()
    }
}

/// Power BI currency is a signed 64-bit count of ten-thousandths.
pub(crate) fn currency(n: Decimal) -> Option<Decimal> {
    let mut scaled = n;
    scaled.rescale(4);
    (scaled.scale() == 4 && scaled == n && i64::try_from(scaled.mantissa()).is_ok())
        .then_some(scaled)
}

/// One cell.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Value {
    /// No value. DAX calls this `BLANK()`; an empty string is [`Value::Text`].
    Blank,
    /// Text, and any type the driver has no closer match for, such as a GUID.
    Text(String),
    /// A whole number.
    Integer(i64),
    /// A floating-point number, which can be infinite or not a number.
    Double(f64),
    /// An exact decimal: DAX currency, or an unsigned integer too large for [`Value::Integer`].
    Decimal(Decimal),
    /// A date and time with no time zone.
    DateTime(NaiveDateTime),
    /// True or false.
    Boolean(bool),
    /// Bytes.
    Binary(Vec<u8>),
    /// XML, as some Discover requests return. It starts with an element named after the column, which
    /// declares the namespaces used inside.
    Xml(String),
    /// A nested table, as some Discover requests return. A column that can hold several plain values
    /// is a table with one column.
    Table(Rowset),
}

/// The type the engine declared for a column.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ColumnType {
    /// Each cell carries its own type.
    Variant,
    /// Cells are [`Value::Text`].
    Text,
    /// Cells are [`Value::Integer`], or [`Value::Decimal`] above `i64::MAX`.
    Integer,
    /// Cells are [`Value::Double`].
    Double,
    /// Cells are [`Value::Decimal`].
    Decimal,
    /// Cells are [`Value::DateTime`].
    DateTime,
    /// Cells are [`Value::Boolean`].
    Boolean,
    /// Cells are [`Value::Binary`].
    Binary,
    /// Cells are [`Value::Xml`].
    Xml,
    /// Cells are [`Value::Table`].
    Table,
    /// A type the driver does not know, by its schema name. Cells are [`Value::Text`].
    Other(String),
}

impl ColumnType {
    /// Reads a schema type name such as `xsd:long`.
    pub(crate) fn from_schema(name: &str) -> Self {
        match name.rsplit(':').next().unwrap_or(name) {
            "string" | "uuid" => Self::Text,
            "long" | "int" | "short" | "byte" | "integer" | "unsignedLong" | "unsignedInt"
            | "unsignedShort" | "unsignedByte" => Self::Integer,
            "double" | "float" => Self::Double,
            "decimal" => Self::Decimal,
            "dateTime" => Self::DateTime,
            "boolean" => Self::Boolean,
            "base64Binary" => Self::Binary,
            "xmlDocument" => Self::Xml,
            other => Self::Other(other.to_owned()),
        }
    }

    /// Converts a cell's text. `None` means the text does not fit the type.
    pub(crate) fn parse(&self, text: String) -> Option<Value> {
        let trimmed = text.trim();
        Some(match self {
            Self::Integer => match trimmed.parse() {
                Ok(n) => Value::Integer(n),
                Err(_) => Value::Decimal(trimmed.parse::<u64>().ok()?.into()),
            },
            Self::Double => Value::Double(trimmed.parse().ok()?),
            Self::Decimal => Value::Decimal(
                Decimal::from_str_exact(trimmed)
                    .or_else(|_| Decimal::from_scientific(trimmed))
                    .ok()?,
            ),
            Self::DateTime => Value::DateTime(NaiveDateTime::from_str(trimmed).ok()?),
            Self::Boolean => match trimmed {
                "true" | "1" => Value::Boolean(true),
                "false" | "0" => Value::Boolean(false),
                _ => return None,
            },
            Self::Binary => {
                let packed: String = text.split_ascii_whitespace().collect();
                Value::Binary(BASE64_STANDARD.decode(packed).ok()?)
            }
            _ => Value::Text(text),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(schema: &str, text: &str) -> Option<Value> {
        ColumnType::from_schema(schema).parse(text.to_owned())
    }

    #[test]
    fn numbers_keep_full_precision() {
        assert_eq!(
            parse("xsd:long", "9223372036854775807"),
            Some(Value::Integer(i64::MAX))
        );
        assert_eq!(
            parse("xsd:unsignedLong", "18446744073709551615"),
            Some(Value::Decimal(u64::MAX.into()))
        );
        assert_eq!(
            parse("xsd:decimal", "-922337203685477.5807"),
            Some(Value::Decimal(Decimal::new(-9_223_372_036_854_775_807, 4)))
        );
        assert_eq!(parse("xsd:double", "1.E308"), Some(Value::Double(1e308)));
        assert_eq!(
            parse("xsd:double", "-INF"),
            Some(Value::Double(f64::NEG_INFINITY))
        );
        assert!(matches!(parse("xsd:double", "NaN"), Some(Value::Double(n)) if n.is_nan()));
    }

    #[test]
    fn dates_keep_their_fraction() {
        let Some(Value::DateTime(d)) = parse("xsd:dateTime", "2024-02-29T00:00:00.1230004") else {
            panic!("not a date");
        };
        assert_eq!(d.and_utc().timestamp_subsec_nanos(), 123_000_400);
    }

    #[test]
    fn text_that_does_not_fit_the_type_is_refused() {
        assert_eq!(parse("xsd:long", "1.5"), None);
        assert_eq!(parse("xsd:boolean", "yes"), None);
        assert_eq!(parse("xsd:dateTime", ""), None);
    }
}
