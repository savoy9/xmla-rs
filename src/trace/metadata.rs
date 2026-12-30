use super::{EventClass, LIFETIME, PREFIX};
use crate::{
    Error, Result, Rowset, Value,
    soap::{ENGINE, escape},
};
use chrono::{DateTime, Utc};
use quick_xml::{Reader, events::Event};
use std::{collections::BTreeMap, fmt::Write, time::SystemTime};
use uuid::Uuid;

/// A server trace. Names can identify users or models.
pub struct TraceInfo {
    /// Engine identifier used by [`Connection::delete_trace`](crate::Connection::delete_trace).
    pub id: String,
    /// Display name.
    pub name: String,
}

impl TraceInfo {
    /// Whether the name and ID match the driver's convention. Not proof of abandonment.
    pub fn is_driver_trace(&self) -> bool {
        self.id == self.name
            && self.id.strip_prefix(PREFIX).is_some_and(|s| {
                Uuid::parse_str(s).is_ok_and(|id| id.get_version_num() == 4 && id.to_string() == s)
            })
    }
}

fn invalid() -> Error {
    Error::Protocol("invalid trace metadata".into())
}

/// Walk just the requested paths: EventSubclass also contains ID elements,
/// and server metadata includes objects other than traces.
fn visit(xml: &str, mut field: impl FnMut(&[String], &str) -> Result<()>) -> Result<()> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().expand_empty_elements = true;
    let mut path = Vec::new();
    let mut text = String::new();
    loop {
        match reader.read_event().map_err(|_| invalid())? {
            Event::Start(e) => {
                path.push(e.local_name().as_ref().to_owned());
                text.clear();
            }
            Event::Text(t) => text.push_str(&t.xml10_content()),
            Event::CData(t) => text.push_str(&t.xml10_content()),
            Event::GeneralRef(r) => {
                let entity = format!("&{};", &*r);
                text.push_str(&quick_xml::escape::unescape(&entity).map_err(|_| invalid())?);
            }
            Event::End(_) => {
                field(&path, &text)?;
                path.pop();
                text.clear();
            }
            Event::Eof if path.is_empty() => return Ok(()),
            Event::Eof => return Err(invalid()),
            _ => {}
        }
    }
}

pub(crate) fn list(metadata: Rowset) -> Result<Vec<TraceInfo>> {
    let [row] = metadata.rows.as_slice() else {
        return Err(invalid());
    };
    let [Value::Xml(xml)] = row.as_slice() else {
        return Err(invalid());
    };
    let mut traces = Vec::new();
    let (mut id, mut name) = (None, None);
    let mut found = false;
    visit(xml, |path, text| {
        match path {
            [.., s, t] if s == "Server" && t == "Traces" => found = true,
            [.., s, t, o, key] if s == "Server" && t == "Traces" && o == "Trace" => {
                match key.as_str() {
                    "ID" => id = Some(text.to_owned()),
                    "Name" => name = Some(text.to_owned()),
                    _ => {}
                }
            }
            [.., s, t, o] if s == "Server" && t == "Traces" && o == "Trace" => {
                traces.push(TraceInfo {
                    id: id.take().ok_or_else(invalid)?,
                    name: name.take().ok_or_else(invalid)?,
                });
            }
            _ => {}
        }
        Ok(())
    })?;
    if !found {
        return Err(invalid());
    }
    Ok(traces)
}

fn columns(catalog: Rowset) -> Result<BTreeMap<u32, Vec<u32>>> {
    let mut events = BTreeMap::new();
    for row in catalog.rows {
        let [Value::Text(xml)] = row.as_slice() else {
            return Err(invalid());
        };
        let mut id = None;
        let mut columns = Vec::new();
        visit(xml, |path, text| {
            let number = || text.trim().parse::<u32>().map_err(|_| invalid());
            match path {
                [.., p, k] if p == "EVENT" && k == "ID" => id = Some(number()?),
                [.., p, k] if p == "EVENTCOLUMN" && k == "ID" => columns.push(number()?),
                [.., k] if k == "EVENT" => {
                    events.insert(id.take().ok_or_else(invalid)?, std::mem::take(&mut columns));
                }
                _ => {}
            }
            Ok(())
        })?;
    }
    Ok(events)
}

pub(super) fn create(
    id: &str,
    session: &str,
    app: Option<&str>,
    classes: &[EventClass],
    catalog: Rowset,
    before_create: impl FnOnce(&str) -> Result<()>,
) -> Result<String> {
    if classes.is_empty() {
        return Err(Error::InvalidInput(
            "select at least one trace event".into(),
        ));
    }
    let mut offered = columns(catalog)?;
    let mut events = String::new();
    for &class in classes {
        let number = class as u32;
        let cols = offered.remove(&number).ok_or_else(|| {
            Error::InvalidInput(format!("unsupported or repeated trace class {class:?}"))
        })?;
        let filter_column = if class == EventClass::ExecutionMetrics {
            37
        } else {
            39
        };
        if ![0, 46, 47, filter_column].iter().all(|c| cols.contains(c)) {
            return Err(Error::Protocol(format!(
                "missing trace correlation columns for {class:?}"
            )));
        }
        let _ = write!(events, "<Event><EventID>{number}</EventID><Columns>");
        for col in cols {
            let _ = write!(events, "<ColumnID>{col}</ColumnID>");
        }
        events.push_str("</Columns></Event>");
    }
    let equal = |column, value| {
        format!(
            "<Equal><ColumnID>{column}</ColumnID><Value>{}</Value></Equal>",
            escape(value)
        )
    };
    let mut filter = equal(39, session);
    if classes.contains(&EventClass::ExecutionMetrics) {
        let app = app.filter(|s| !s.trim().is_empty()).ok_or_else(|| {
            Error::InvalidInput("ExecutionMetrics needs a unique application name".into())
        })?;
        let metrics = equal(37, app);
        filter = if classes.len() == 1 {
            metrics
        } else {
            format!("<Or>{filter}{metrics}</Or>")
        };
    }
    before_create(id)?;
    // MS-SSAS Trace: Audit disallows dropping events under load.
    let stop = DateTime::<Utc>::from(SystemTime::now() + LIFETIME);
    Ok(format!(
        "<Create xmlns=\"{ENGINE}\"><ObjectDefinition><Trace><ID>{id}</ID><Name>{id}</Name>\
         <Audit>true</Audit><StopTime>{}</StopTime><Filter>{filter}</Filter>\
         <Events>{events}</Events></Trace></ObjectDefinition></Create>",
        stop.format("%Y-%m-%dT%H:%M:%SZ")
    ))
}
