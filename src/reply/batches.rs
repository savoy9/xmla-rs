//! Write each decoded cell straight into its column. Only a closed row counts
//! toward the batch, even if the reply ends halfway through the next row.

use super::{Field, Output, Xml, attribute, fits_integer, protocol, read_cell, read_cells};
use crate::{ColumnType, Result, Value};
use arrow_array::{
    ArrayRef, RecordBatch, RecordBatchOptions, UnionArray,
    builder::{
        ArrayBuilder, BooleanBuilder, Decimal128Builder, Float64Builder, Int64Builder, NullBuilder,
        StringBuilder, TimestampMillisecondBuilder,
    },
};
use arrow_schema::{
    DataType, Field as ArrowField, Schema, SchemaRef, TimeUnit, UnionFields, UnionMode,
};
use chrono::Datelike;
use quick_xml::events::BytesStart;
use rust_decimal::Decimal;
use std::{collections::HashSet, io::Read, mem, sync::Arc};

const MAX_ROWS: usize = 4096;
const MAX_BYTES: usize = 16 << 20;
const MONEY: DataType = DataType::Decimal128(19, 4);
const TIME: DataType = DataType::Timestamp(TimeUnit::Millisecond, None);

fn data_type(ty: &ColumnType) -> Result<DataType> {
    Ok(match ty {
        ColumnType::Integer => DataType::Int64,
        ColumnType::Double => DataType::Float64,
        ColumnType::Decimal => MONEY,
        ColumnType::DateTime => TIME,
        ColumnType::Boolean => DataType::Boolean,
        ColumnType::Text => DataType::Utf8,
        ColumnType::Variant => DataType::Union(
            UnionFields::from_fields([
                ArrowField::new("blank", DataType::Null, true),
                ArrowField::new("integer", DataType::Int64, true),
                ArrowField::new("double", DataType::Float64, true),
                ArrowField::new("currency", MONEY, true),
                ArrowField::new("datetime", TIME, true),
                ArrowField::new("boolean", DataType::Boolean, true),
                ArrowField::new("text", DataType::Utf8, true),
            ]),
            UnionMode::Dense,
        ),
        ColumnType::Table => return Err(protocol("Arrow cannot represent a nested table")),
        _ => return Err(protocol("unsupported XMLA type for Arrow")),
    })
}

pub(crate) struct Batches {
    schema: SchemaRef,
    columns: Vec<Buffer>,
    rows: usize,
    row_bytes: usize,
    text_bytes: usize,
}

impl Output for Batches {
    type Schema = SchemaRef;
    type Row = ();

    fn start(&mut self, fields: &[Field]) -> Result<SchemaRef> {
        let mut elements = HashSet::new();
        let columns = fields
            .iter()
            .map(|f| {
                if !elements.insert(&f.element) {
                    return Err(protocol("duplicate XMLA column element"));
                }
                let ty = data_type(&f.column.data_type)?;
                Ok(ArrowField::new(&f.column.name, ty, true))
            })
            .collect::<Result<Vec<_>>>()?;
        // Allow for validity and offsets, including a dense union's tag,
        // offset and largest possible child. String data is counted separately.
        self.row_bytes = columns
            .iter()
            .map(|f| match f.data_type() {
                DataType::Boolean => 2,
                DataType::Utf8 => 5,
                DataType::Decimal128(..) => 17,
                DataType::Union(..) => 5 + 17,
                _ => 9,
            })
            .sum();
        self.columns = columns.iter().map(|f| Buffer::new(f.data_type())).collect();
        self.schema = Arc::new(Schema::new(columns));
        Ok(self.schema.clone())
    }

    fn row<R: Read>(&mut self, xml: &mut Xml<R>, fields: &[Field]) -> Result<()> {
        read_cells(xml, fields, |xml, i, field, start| {
            let column = &mut self.columns[i];
            if column.len() != self.rows {
                return Err(protocol("a scalar column repeats"));
            }
            let value = match xml {
                Xml::Binary(_) => read_cell(xml, start, field)?,
                Xml::Text { .. } => text_cell(xml, start, field)?,
            };
            if let Value::Text(s) = &value {
                self.text_bytes = self.text_bytes.saturating_add(s.len());
            }
            column.append(value)
        })?;
        for column in &mut self.columns {
            if column.len() == self.rows {
                column.append(Value::Blank)?;
            }
        }
        self.rows += 1;
        Ok(())
    }
}

impl Batches {
    pub(crate) fn new() -> Self {
        Self {
            schema: Arc::new(Schema::empty()),
            columns: Vec::new(),
            rows: 0,
            row_bytes: 0,
            text_bytes: 0,
        }
    }

    pub(crate) fn full(&self) -> bool {
        self.rows >= MAX_ROWS
            || self
                .rows
                .saturating_mul(self.row_bytes)
                .saturating_add(self.text_bytes)
                >= MAX_BYTES
    }

    pub(crate) fn flush(&mut self) -> Result<Option<RecordBatch>> {
        if self.rows == 0 {
            return Ok(None);
        }
        let rows = mem::take(&mut self.rows);
        self.text_bytes = 0;
        let mut arrays = Vec::with_capacity(self.columns.len());
        for column in &mut self.columns {
            let array = column.finish()?;
            arrays.push(if array.len() > rows {
                // A later cell of the last row failed.
                array.slice(0, rows)
            } else {
                array
            });
        }
        let options = RecordBatchOptions::new().with_row_count(Some(rows));
        RecordBatch::try_new_with_options(self.schema.clone(), arrays, &options)
            .map(Some)
            .map_err(|_| protocol("Arrow batch does not match its schema"))
    }
}

// Rows can fall back to text for unknown types or to decimal for unsigned
// integers. Neither fallback is valid for an Arrow column or a variant tag.
fn text_cell<R: Read>(xml: &mut Xml<R>, start: &BytesStart<'_>, field: &Field) -> Result<Value> {
    match attribute(start, "nil")?.as_deref() {
        Some("true" | "1") => {
            if !xml.text()?.is_empty() {
                return Err(protocol("a nil cell contains a value"));
            }
            return Ok(Value::Blank);
        }
        Some("false" | "0") | None => (),
        _ => return Err(protocol("invalid nil flag")),
    }
    let own = attribute(start, "type")?;
    let Some(schema) = own.as_deref().or(field.declared.as_deref()) else {
        // Text XML omits xsi:type for strings in variant columns, even numeric-looking ones.
        return xml.text().map(Value::Text);
    };
    let schema = schema.rsplit(':').next().unwrap();
    if let Some(declared) = &field.declared
        && declared.rsplit(':').next() != Some(schema)
    {
        return Err(protocol("conflicting Arrow cell type"));
    }
    let ty = ColumnType::from_schema(schema);
    let text = xml.text()?;
    match ty {
        ColumnType::Integer => {
            let n = text
                .trim()
                .parse::<i64>()
                .map_err(|_| protocol("integer does not fit Arrow Int64"))?;
            if !fits_integer(schema, n) {
                return Err(protocol("integer outside its declared range"));
            }
            Ok(Value::Integer(n))
        }
        ColumnType::Decimal => {
            let text = text.trim();
            if text.contains('_') {
                return Err(protocol("invalid exact decimal"));
            }
            // from_scientific alone can round its significand.
            let n = match text.split_once(['e', 'E']) {
                Some((base, _)) => {
                    Decimal::from_str_exact(base).and_then(|_| Decimal::from_scientific(text))
                }
                None => Decimal::from_str_exact(text),
            };
            n.map(Value::Decimal)
                .map_err(|_| protocol("invalid exact decimal"))
        }
        ColumnType::Double => {
            let text = text.trim();
            let n = crate::value::parse_double(schema, text)
                .map_err(|_| protocol("invalid floating-point number"))?;
            if n.is_infinite() && !matches!(text, "INF" | "-INF" | "+INF") {
                return Err(protocol("floating-point overflow"));
            }
            let significand = text.split(['e', 'E']).next().unwrap();
            if schema != "float"
                && n == 0.0
                && significand.bytes().any(|b| matches!(b, b'1'..=b'9'))
            {
                return Err(protocol("floating-point underflow"));
            }
            Ok(Value::Double(n))
        }
        ColumnType::Text | ColumnType::Boolean | ColumnType::DateTime => ty
            .parse(text)
            .ok_or_else(|| protocol("invalid Arrow scalar")),
        _ => Err(protocol("unsupported Arrow cell type")),
    }
}

enum Buffer {
    Blank(NullBuilder),
    Integer(Int64Builder),
    Double(Float64Builder),
    Money(Decimal128Builder),
    Time(TimestampMillisecondBuilder),
    Boolean(BooleanBuilder),
    Text(StringBuilder),
    Variant {
        fields: UnionFields,
        children: Vec<Buffer>,
        ids: Vec<i8>,
        offsets: Vec<i32>,
    },
}

impl Buffer {
    fn new(ty: &DataType) -> Self {
        match ty {
            DataType::Null => Self::Blank(NullBuilder::new()),
            DataType::Int64 => Self::Integer(Int64Builder::with_capacity(0)),
            DataType::Float64 => Self::Double(Float64Builder::with_capacity(0)),
            DataType::Decimal128(..) => {
                Self::Money(Decimal128Builder::with_capacity(0).with_data_type(MONEY))
            }
            DataType::Timestamp(..) => Self::Time(TimestampMillisecondBuilder::with_capacity(0)),
            DataType::Boolean => Self::Boolean(BooleanBuilder::with_capacity(0)),
            DataType::Utf8 => Self::Text(StringBuilder::with_capacity(0, 0)),
            DataType::Union(fields, _) => Self::Variant {
                fields: fields.clone(),
                children: fields
                    .iter()
                    .map(|(_, f)| Self::new(f.data_type()))
                    .collect(),
                ids: Vec::new(),
                offsets: Vec::new(),
            },
            _ => unreachable!("only types produced by data_type"),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Blank(b) => b.len(),
            Self::Integer(b) => b.len(),
            Self::Double(b) => b.len(),
            Self::Money(b) => b.len(),
            Self::Time(b) => b.len(),
            Self::Boolean(b) => b.len(),
            Self::Text(b) => b.len(),
            Self::Variant { ids, .. } => ids.len(),
        }
    }

    fn append(&mut self, value: Value) -> Result<()> {
        match (self, value) {
            (Self::Integer(b), Value::Integer(n)) => b.append_value(n),
            (Self::Double(b), Value::Double(n)) => b.append_value(n),
            (Self::Money(b), Value::Decimal(n)) => {
                let scaled = crate::value::currency(n).ok_or_else(|| {
                    protocol("decimal is not exact in the currency range at scale 4")
                })?;
                b.append_value(scaled.mantissa());
            }
            (Self::Time(b), Value::DateTime(t)) => {
                let time = t.and_utc();
                let nanos = time.timestamp_subsec_nanos();
                if !(1..=9999).contains(&t.year()) || nanos >= 1_000_000_000 {
                    return Err(protocol("date or time outside the supported range"));
                }
                b.append_value(time.timestamp_millis() + i64::from(nanos % 1_000_000 >= 500_000));
            }
            (Self::Boolean(b), Value::Boolean(v)) => b.append_value(v),
            (Self::Text(b), Value::Text(s)) => {
                if s.len() > i32::MAX as usize - b.values_slice().len() {
                    return Err(protocol("text exceeds Arrow Utf8 offset range"));
                }
                b.append_value(s);
            }
            (Self::Blank(b), Value::Blank) => b.append_null(),
            (Self::Integer(b), Value::Blank) => b.append_null(),
            (Self::Double(b), Value::Blank) => b.append_null(),
            (Self::Money(b), Value::Blank) => b.append_null(),
            (Self::Time(b), Value::Blank) => b.append_null(),
            (Self::Boolean(b), Value::Blank) => b.append_null(),
            (Self::Text(b), Value::Blank) => b.append_null(),
            (
                Self::Variant {
                    children,
                    ids,
                    offsets,
                    ..
                },
                v,
            ) => {
                let id = match v {
                    Value::Blank => 0,
                    Value::Integer(_) => 1,
                    Value::Double(_) => 2,
                    Value::Decimal(_) => 3,
                    Value::DateTime(_) => 4,
                    Value::Boolean(_) => 5,
                    Value::Text(_) => 6,
                    _ => return Err(protocol("unsupported Arrow variant type")),
                };
                let child = &mut children[id];
                let offset = child.len();
                child.append(v)?;
                ids.push(id as i8);
                offsets.push(offset as i32);
            }
            _ => return Err(protocol("cell does not match the Arrow schema")),
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<ArrayRef> {
        Ok(match self {
            Self::Blank(b) => Arc::new(b.finish()),
            Self::Integer(b) => Arc::new(b.finish()),
            Self::Double(b) => Arc::new(b.finish()),
            Self::Money(b) => Arc::new(b.finish()),
            Self::Time(b) => Arc::new(b.finish()),
            Self::Boolean(b) => Arc::new(b.finish()),
            Self::Text(b) => Arc::new(b.finish()),
            Self::Variant {
                fields,
                children,
                ids,
                offsets,
            } => {
                let arrays = children
                    .iter_mut()
                    .map(Self::finish)
                    .collect::<Result<_>>()?;
                let union = UnionArray::try_new(
                    fields.clone(),
                    mem::take(ids).into(),
                    Some(mem::take(offsets).into()),
                    arrays,
                )
                .map_err(|_| protocol("invalid Arrow variant array"))?;
                Arc::new(union)
            }
        })
    }
}
