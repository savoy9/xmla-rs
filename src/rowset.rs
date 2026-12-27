//! Results as callers see them.

use crate::{ColumnType, ServerMessage, Value};

/// A column of a [`Rowset`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Column {
    /// The engine's name for the column, such as `Sales[Amount]` or `[Total]`.
    pub name: String,
    /// The declared type.
    pub data_type: ColumnType,
}

/// A table of typed values. Every row has one value per column, in column order.
///
/// Use [`Self::column_index`] with the exact name in [`Column::name`]. A missing
/// value is [`Value::Blank`], not an empty string. `Debug` includes the data.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rowset {
    /// The columns, present even when there are no rows.
    pub columns: Vec<Column>,
    /// The rows.
    pub rows: Vec<Vec<Value>>,
}

impl Rowset {
    /// Finds a column by its exact name.
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }

    pub(crate) fn single_text(&self, column: &str) -> Option<&str> {
        let [row] = self.rows.as_slice() else {
            return None;
        };
        match row.get(self.column_index(column)?)? {
            Value::Text(s) => Some(s),
            _ => None,
        }
    }
}

/// The buffered result of [`Connection::query`](crate::Connection::query).
///
/// If a later statement fails, look for earlier rowsets in
/// [`ServerError::completed`](crate::ServerError::completed) instead.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct QueryResult {
    /// One rowset per `EVALUATE`, in order.
    pub rowsets: Vec<Rowset>,
    /// Warnings the engine sent with the results.
    pub warnings: Vec<ServerMessage>,
}
