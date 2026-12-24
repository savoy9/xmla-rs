use crate::{Column, Error, Result, Value};
use chrono::NaiveDateTime;
use std::{collections::BTreeMap, fmt};

/// Engine event classes. The numbers are the engine's `EventID` values.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[non_exhaustive]
#[repr(u32)]
pub enum EventClass {
    /// Query Begin.
    QueryBegin = 9,
    /// Query End.
    QueryEnd = 10,
    /// VertiPaq SE Query Begin.
    VertiPaqSeQueryBegin = 82,
    /// VertiPaq SE Query End.
    VertiPaqSeQueryEnd = 83,
    /// VertiPaq SE Query Cache Match.
    VertiPaqSeQueryCacheMatch = 85,
    /// VertiPaq SE Query Cache Miss.
    VertiPaqSeQueryCacheMiss = 86,
    /// DirectQuery Begin.
    DirectQueryBegin = 98,
    /// DirectQuery End.
    DirectQueryEnd = 99,
    /// DAX Query Plan.
    DaxQueryPlan = 112,
    /// Aggregate Table Rewrite Query.
    AggregateTableRewriteQuery = 131,
    /// Execution Metrics.
    ExecutionMetrics = 136,
}

/// A row from Subscribe. Keep the contents private: even fields other than TextData
/// can contain model data or identify a user.
pub struct TraceEvent {
    /// The subscribed class.
    pub class: EventClass,
    fields: BTreeMap<String, Value>,
}

impl fmt::Debug for TraceEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TraceEvent")
            .field("class", &self.class)
            .finish_non_exhaustive()
    }
}

impl TraceEvent {
    pub(super) fn decode(
        columns: &[Column],
        row: Vec<Value>,
        classes: &[EventClass],
    ) -> Result<Self> {
        let fields: BTreeMap<_, _> = columns.iter().map(|c| c.name.clone()).zip(row).collect();
        let Some(Value::Integer(id)) = fields.get("EventClass") else {
            return Err(Error::Protocol("trace row without an event class".into()));
        };
        let class = classes
            .iter()
            .copied()
            .find(|c| i64::from(*c as u32) == *id)
            .ok_or(Error::IncompleteTrace("unexpected event class"))?;
        Ok(Self { class, fields })
    }

    /// All Subscribe columns, including blanks, with their original names and types.
    pub fn fields(&self) -> &BTreeMap<String, Value> {
        &self.fields
    }

    fn number(&self, name: &str) -> Option<i64> {
        match self.fields.get(name)? {
            Value::Integer(n) => Some(*n),
            _ => None,
        }
    }

    fn text(&self, name: &str) -> Option<&str> {
        match self.fields.get(name)? {
            Value::Text(s) => Some(s),
            _ => None,
        }
    }

    fn time(&self, name: &str) -> Option<NaiveDateTime> {
        match self.fields.get(name)? {
            Value::DateTime(t) => Some(*t),
            _ => None,
        }
    }

    /// EventSubclass, without interpreting the class-specific code.
    pub fn subclass(&self) -> Option<i64> {
        self.number("EventSubclass")
    }

    /// RequestID assigned by the engine. Shared by the query and its storage requests.
    pub fn request_id(&self) -> Option<&str> {
        self.text("RequestID")
    }

    /// ActivityID. Storage requests can have their own, distinct from the query's.
    pub fn activity_id(&self) -> Option<&str> {
        self.text("ActivityID")
    }

    /// SessionID. Not supplied on ExecutionMetrics.
    pub fn session_id(&self) -> Option<&str> {
        self.text("SessionID")
    }

    /// StartTime from the engine.
    pub fn start_time(&self) -> Option<NaiveDateTime> {
        self.time("StartTime")
    }

    /// EndTime from the engine.
    pub fn end_time(&self) -> Option<NaiveDateTime> {
        self.time("EndTime")
    }

    /// Duration in engine units. Missing is not zero.
    pub fn duration(&self) -> Option<i64> {
        self.number("Duration")
    }

    /// CPUTime in engine units. Missing is not zero.
    pub fn cpu_time(&self) -> Option<i64> {
        self.number("CPUTime")
    }

    /// TextData, which can contain queries, plans or business data. Do not log it.
    pub fn text_data(&self) -> Option<&str> {
        self.text("TextData")
    }
}
