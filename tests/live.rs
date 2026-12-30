//! Tests against real engines. They are ignored by default; see "Live tests" in `CONTRIBUTING.md`.
//!
//! Only the separately opted-in trace tests create temporary server objects. No query needs the
//! model's data. Failure messages can contain metadata from the target, so keep them private.

use base64::{Engine as _, prelude::BASE64_URL_SAFE_NO_PAD};
use serde_json::{Value as Json, json};
use std::{
    env,
    io::Write,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};
use xmla_rs::{
    AccessToken, ColumnType, ConnectOptions, Connection, DiscoverRequest, Encoding, Error, Query,
    ResultEvent, Rowset, Value,
    tmschema::{self, MetadataRow},
};

const QUERIES: [&str; 10] = [
    // Every DAX type, with blanks, extremes and awkward text.
    r#"EVALUATE UNION(
        ROW("int", 1, "big", 9007199254740993, "double", 0.1 + 0.2, "currency", CURRENCY(1234.5678),
            "date", DATE(2024, 2, 29) + TIME(13, 14, 15), "bool", TRUE(),
            "text", "a<b> & ""q"" é 😀" & UNICHAR(10) & "line2", "spaces", "  x  ", "mixed", 1),
        ROW("int", BLANK(), "big", BLANK(), "double", BLANK(), "currency", BLANK(), "date", BLANK(),
            "bool", BLANK(), "text", BLANK(), "spaces", "", "mixed", "two"),
        ROW("int", -5, "big", -9007199254740993, "double", 1 / 0, "currency", CURRENCY(-0.0001),
            "date", DATE(1899, 12, 30), "bool", FALSE(), "text", "", "spaces", " ", "mixed", TRUE()),
        ROW("int", 0, "big", 0, "double", 0 / 0, "currency", CURRENCY(922337203685477),
            "date", DATE(1900, 1, 1) + TIME(0, 0, 1), "bool", FALSE(), "text", "z", "spaces", "y",
            "mixed", DATE(2024, 1, 1)))"#,
    r#"EVALUATE ROW("c", CURRENCY(900719925474099) + CURRENCY(0.1234),
        "neg", CURRENCY(-12345678901234.5678), "i", 9223372036854775807)"#,
    r#"EVALUATE ROW("ms", DATE(2024, 2, 29) + 0.123 / 86400, "max", DATE(9999, 12, 31),
        "end", DATE(2024, 12, 31) + 0.9999999, "blank", IF(FALSE(), TODAY()))
      EVALUATE SELECTCOLUMNS({1, 2}, "d", IF([Value] = 1, DATE(2024, 1, 1)),
        "b", IF([Value] = 1, TRUE()))"#,
    r#"EVALUATE ROW("tiny", 5E-324, "small", 1.7976931348623157E-308, "large", 1E308,
        "third", 1 / 3, "minus", -1 / 0, "negative zero", -1 * 0.0)"#,
    r#"EVALUATE ROW("controls", "a" & UNICHAR(13) & UNICHAR(10) & UNICHAR(9) & "b" & UNICHAR(13),
        "space", UNICHAR(160) & "x" & UNICHAR(8232), "looks encoded", "_x0041_ &amp; &#65; ]]>",
        "a <b> ""c"" é_x0020_", 1)"#,
    r#"EVALUATE ROW("first", 1)
      EVALUATE ROW("a", "x", "b", BLANK())
      EVALUATE FILTER({1, 2, 3}, [Value] > 5)"#,
    r#"EVALUATE SELECTCOLUMNS(GENERATESERIES(1, 40000), "i", [Value],
        "d", DATE(2020, 1, 1) + [Value] / 7, "x", SQRT([Value]), "c", CURRENCY([Value] / 3),
        "s", "row " & MOD([Value], 97), "n", IF(MOD([Value], 3) > 0, [Value])) ORDER BY [i]"#,
    "EVALUATE {1}\nEVALUATE\n  ROW(\"x\", missing)",
    r#"EVALUATE ROW("ok", 1) EVALUATE ROW("bad", ERROR("boom <1> & 2"))"#,
    "EVALUATE {1",
];

/// More rows than the network can hold on their way to a caller that stops reading.
const LARGE: &str = r#"EVALUATE SELECTCOLUMNS(GENERATESERIES(1, 1000000), "i", [Value],
    "x", SQRT([Value]), "s", "row " & MOD([Value], 97))"#;

#[cfg(any(windows, feature = "arrow"))]
const VARIANTS: &str = r#"EVALUATE ADDCOLUMNS(GENERATESERIES(1,7),"v",SWITCH([Value],1,TRUE(),2,"s",
    3,IF([Value]=3,42,"i"),4,IF([Value]=4,CURRENCY(4.0001),"c"),
    5,IF([Value]=5,1/3,"r"),6,IF([Value]=6,DATE(2000,1,1),"d"),BLANK())) ORDER BY [Value]"#;

/// The most rows to read from one rowset, so that a test can't pull a large one from a shared
/// capacity by accident.
const ROW_LIMIT: usize = 10_000;

/// About 20 seconds of work.
const SLOW: &str = r#"EVALUATE ROW("n", SUMX(GENERATESERIES(1, 40000), VAR a = [Value]
    RETURN SUMX(GENERATESERIES(1, 40000), MOD(a * [Value], 7))))"#;

const DISCOVERS: [&str; 6] = [
    "TMSCHEMA_MODEL",
    "TMSCHEMA_TABLES",
    "TMSCHEMA_COLUMNS",
    "TMSCHEMA_MEASURES",
    "DISCOVER_KEYWORDS",
    "DISCOVER_LITERALS",
];

enum Target {
    Service { workspace: String, model: String },
    Desktop { port: u16 },
}

impl Target {
    fn service() -> Self {
        Self::Service {
            workspace: variable("XMLA_RS_TEST_WORKSPACE"),
            model: variable("XMLA_RS_TEST_MODEL"),
        }
    }

    fn desktop() -> Self {
        Self::Desktop {
            port: variable("XMLA_RS_TEST_DESKTOP_PORT")
                .parse()
                .expect("a port"),
        }
    }

    fn connect(&self, encoding: Encoding) -> Connection {
        let options = options().encoding(encoding);
        match self {
            Self::Service { workspace, model } => {
                Connection::service(workspace, model, az_token, &options)
            }
            Self::Desktop { port } => connect_desktop(*port, &options),
        }
        .expect("connecting")
    }

    /// Runs the same requests through ADOMD.NET.
    fn adomd(&self, requests: &[Json]) -> Vec<Json> {
        let input = match self {
            Self::Service { workspace, model } => json!({
                "connection": format!("Data Source={workspace};Initial Catalog={model};Timeout=30"),
                "token": token(),
                "requests": requests,
            }),
            Self::Desktop { port } => json!({
                "connection": format!("Data Source=localhost:{port};Timeout=30"),
                "requests": requests,
            }),
        };
        let mut child = Command::new("dotnet")
            .args(["run", "-c", "Release", "--project", "tools/adomd-dump"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("starting the .NET SDK");
        // Dropping the handle afterwards closes the pipe, which ends the tool's input.
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "adomd-dump failed");
        serde_json::from_slice(&output.stdout).expect("JSON from adomd-dump")
    }
}

fn options() -> ConnectOptions {
    ConnectOptions::default()
        .timeout(Duration::from_secs(30))
        .application_name("xmla-rs live tests")
        .on_retry(|r| println!("retry in {:?}: {}", r.delay, r.cause))
}

fn az_token() -> Result<AccessToken, String> {
    Ok(AccessToken::new(token()))
}

fn trace_round_trip(target: Target) -> xmla_rs::Result<()> {
    use xmla_rs::trace::{ActivityId, EventClass::*};
    let options = ConnectOptions::default()
        .application_name(ActivityId::new_v4().to_string())
        .timeout(Duration::from_secs(60));
    let mut c = match target {
        Target::Desktop { port } => connect_desktop(port, &options)?,
        Target::Service { workspace, model } => {
            Connection::service(&workspace, &model, az_token, &options)?
        }
    };
    let classes = [
        QueryBegin,
        QueryEnd,
        VertiPaqSeQueryBegin,
        VertiPaqSeQueryEnd,
        VertiPaqSeQueryCacheMatch,
        VertiPaqSeQueryCacheMiss,
        DirectQueryBegin,
        DirectQueryEnd,
        AggregateTableRewriteQuery,
        ExecutionMetrics,
        DaxQueryPlan,
    ];
    let mut id = String::new();
    let mut trace = c.start_trace_with_id(&classes, |generated| {
        id = generated.to_owned();
        Ok(())
    })?;
    assert_eq!(id, trace.id());
    assert!(
        c.traces()?
            .iter()
            .any(|t| t.id == id && t.is_driver_trace())
    );
    for query in ["EVALUATE {1}", "EVALUATE {2}"] {
        let activity = ActivityId::new_v4();
        c.query_with_activity(query, activity)?;
        let events = trace.query_events(activity, Duration::from_secs(30))?;
        assert!(
            events
                .iter()
                .any(|e| e.class == DaxQueryPlan && e.text_data().is_some())
        );
        assert!(
            events
                .iter()
                .any(|e| e.class == ExecutionMetrics && e.text_data().is_some())
        );
        let end = events.iter().find(|e| e.class == QueryEnd).unwrap();
        assert!(end.start_time().is_some() && end.end_time().is_some());
        assert!(end.duration().is_some() && end.cpu_time().is_some());
        assert!(end.session_id().is_some() && end.subclass().is_some());
    }
    trace.stop()?;
    let dropped = c.start_trace(&[QueryBegin, QueryEnd])?;
    let dropped_id = dropped.id().to_owned();
    drop(dropped);
    let cancelled = c.start_trace(&[QueryBegin])?;
    let cancelled_id = cancelled.id().to_owned();
    c.delete_trace(&cancelled_id)?;
    drop(cancelled);
    assert!(
        !c.traces()?
            .iter()
            .any(|t| t.id == id || t.id == dropped_id || t.id == cancelled_id)
    );
    c.close()
}

#[test]
#[ignore = "creates temporary traces on the configured service model"]
fn trace_remote() -> xmla_rs::Result<()> {
    trace_round_trip(Target::service())
}

#[test]
#[ignore = "creates temporary traces on the configured service model"]
fn trace_deadlines_remote() -> xmla_rs::Result<()> {
    use xmla_rs::trace::{ActivityId, EventClass::*, TraceCancellation};
    let options = ConnectOptions::default()
        .application_name(ActivityId::new_v4().to_string())
        .timeout(Duration::from_secs(60));
    let Target::Service { workspace, model } = Target::service() else {
        unreachable!()
    };
    let connect = || Connection::service(&workspace, &model, az_token, &options);
    let mut c = connect()?;
    let deadline = || Instant::now() + Duration::from_secs(60);
    let (tx, rx) = std::sync::mpsc::channel();
    let run = (|| -> xmla_rs::Result<()> {
        let cancelled = TraceCancellation::default();
        let signal = cancelled.clone();
        let saved = tx.clone();
        let result = c.start_trace_with_id_cancellable_until(
            &[QueryBegin],
            deadline(),
            &cancelled,
            move |id| {
                saved.send(id.to_owned()).unwrap();
                signal.cancel();
                Ok(())
            },
        );
        assert!(matches!(
            result,
            Err(Error::TraceCancelled { trace_id: None })
        ));
        let mut trace = c.start_trace_with_id_cancellable_until(
            &[QueryBegin, QueryEnd],
            deadline(),
            &TraceCancellation::default(),
            move |id| {
                tx.send(id.to_owned()).unwrap();
                Ok(())
            },
        )?;
        let cancel = c.canceller();
        let skipped = ActivityId::new_v4();
        let _guard = c.prepare_activity(skipped)?;
        cancel.cancel_activity(skipped)?;
        assert!(
            matches!(c.query_stream_with_activity("EVALUATE {0}", skipped),
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::Interrupted)
        );
        let id = ActivityId::new_v4();
        let _guard = c.prepare_activity(id)?;
        let query = Query::new("EVALUATE {@n}").bind("n", Value::Integer(42));
        let rows = c
            .query_stream_with_activity(query, id)?
            .collect::<xmla_rs::Result<Vec<_>>>()?;
        assert!(matches!(&rows[1], ResultEvent::Row(row) if row == &[Value::Integer(42)]));
        assert!(trace.query_events_until(id, deadline(), || true)?.is_none());
        let events = trace
            .query_events_until(id, deadline(), || false)?
            .expect("events by deadline");
        assert_eq!(
            events.iter().map(|e| e.class).collect::<Vec<_>>(),
            [QueryBegin, QueryEnd]
        );
        let large = ActivityId::new_v4();
        let _guard = c.prepare_activity(large)?;
        let mut stream = c.query_stream_with_activity(LARGE, large)?;
        assert!(matches!(
            stream.nth(1).transpose()?,
            Some(ResultEvent::Row(_))
        ));
        cancel.cancel_activity(large)?;
        drop(stream);
        assert_eq!(
            c.query("EVALUATE {1}")?.rowsets[0].rows,
            [[Value::Integer(1)]]
        );
        trace.stop_until(deadline())
    })();
    // Use a fresh session even if the profiled one failed.
    let mut cleanup = connect()?;
    for id in rx {
        if cleanup.traces()?.iter().any(|t| t.id == id) {
            cleanup.delete_trace(&id)?;
            assert!(run.is_err(), "stop left the server trace behind");
        }
    }
    run?;
    let trace =
        c.start_trace_cancellable_until(&[QueryBegin], deadline(), &TraceCancellation::default())?;
    let id = trace.id().to_owned();
    let result = trace.stop_until(Instant::now());
    if let Err(error) = cleanup.delete_trace_until(&id, deadline()) {
        if cleanup.traces()?.iter().any(|t| t.id == id) {
            cleanup.delete_trace(&id)?;
        }
        return Err(error);
    }
    assert!(matches!(result, Err(Error::TraceDeadline { trace_id: Some(saved) }) if saved == id));
    assert!(!cleanup.traces()?.iter().any(|t| t.id == id));
    cleanup.close()?;
    c.close()
}

#[test]
#[ignore = "creates temporary traces on the configured Desktop model"]
fn trace_local() -> xmla_rs::Result<()> {
    trace_round_trip(Target::desktop())
}

#[cfg(windows)]
fn connect_desktop(port: u16, options: &ConnectOptions) -> xmla_rs::Result<Connection> {
    Connection::desktop(port, options)
}

#[cfg(not(windows))]
fn connect_desktop(_: u16, _: &ConnectOptions) -> xmla_rs::Result<Connection> {
    panic!("Power BI Desktop runs only on Windows")
}

fn variable(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| panic!("set {name} to run this test"))
}

fn token() -> String {
    let az = if cfg!(windows) { "az.cmd" } else { "az" };
    let output = Command::new(az)
        .args([
            "account",
            "get-access-token",
            "--query",
            "accessToken",
            "--output",
            "tsv",
        ])
        .args(["--resource", "https://analysis.windows.net/powerbi/api"])
        .output()
        .expect("starting the Azure CLI");
    assert!(output.status.success(), "run `az login` first");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// Compares a value with the tool's `letter:text` form of it. On the service ADOMD.NET rounds dates to
/// whole milliseconds, and keeps the sign of a zero, which the replies we ask for don't carry.
fn same(ours: &Value, theirs: &Json, on_service: bool) -> bool {
    let Some(theirs) = theirs.as_str() else {
        return *ours == Value::Blank;
    };
    let (kind, text) = theirs.split_once(':').unwrap();
    match (ours, kind) {
        (Value::Text(s) | Value::Xml(s), "s") => s == text,
        (Value::Boolean(b), "b") => b.to_string() == text,
        (Value::Integer(n), "i") => n.to_string() == text,
        (Value::Decimal(n), "i" | "m") => n.normalize() == text.parse().unwrap(),
        (Value::Double(n), "r") => {
            let theirs = f64::from_bits(text.parse().unwrap());
            n.to_bits() == theirs.to_bits()
                || (n.is_nan() && theirs.is_nan())
                || (on_service && *n == 0.0 && theirs == 0.0)
        }
        (Value::Double(n), "f") => *n as f32 == f32::from_bits(text.parse().unwrap()),
        // .NET counts in units of 100 ns from the year 1.
        (Value::DateTime(d), "t") => {
            let epoch = 621_355_968_000_000_000;
            let ours = d.and_utc();
            let mut ours = i128::from(ours.timestamp()) * 10_000_000
                + i128::from(ours.timestamp_subsec_nanos() / 100)
                + epoch;
            if on_service {
                ours = (ours + 5_000) / 10_000 * 10_000;
            }
            ours == text.parse().unwrap()
        }
        _ => false,
    }
}

/// Lists differences, at most a few per column.
fn differences(ours: &Rowset, theirs: &Json, on_service: bool) -> Vec<String> {
    let mut found = Vec::new();
    let rows = theirs["rows"].as_array().unwrap();
    if ours.rows.len() != rows.len() {
        found.push(format!(
            "{} rows, ADOMD.NET has {}",
            ours.rows.len(),
            rows.len()
        ));
    }
    let names = theirs["columns"].as_array().unwrap();
    // ADOMD.NET moves nested tables out of the row.
    let flat = ours
        .columns
        .iter()
        .filter(|c| c.data_type != ColumnType::Table);
    if !flat
        .map(|c| c.name.as_str())
        .eq(names.iter().map(|n| n.as_str().unwrap()))
    {
        found.push(format!(
            "columns {:?}, ADOMD.NET has {names:?}",
            ours.columns
        ));
        return found;
    }
    for (at, name) in names.iter().enumerate() {
        let i = ours.column_index(name.as_str().unwrap()).unwrap();
        let pairs = ours.rows.iter().zip(rows).map(|(a, b)| (&a[i], &b[at]));
        let bad = pairs.filter(|(a, b)| !same(a, b, on_service)).take(3);
        found.extend(bad.map(|(a, b)| format!("{name}: {a:?}, ADOMD.NET has {b}")));
    }
    found
}

/// Reads a rowset up to the limit, and whether that was all of it.
fn discover(
    connection: &mut Connection,
    request: &DiscoverRequest,
) -> xmla_rs::Result<(Rowset, bool)> {
    let canceller = connection.canceller();
    let (mut columns, mut rows) = (Vec::new(), Vec::new());
    for event in connection.discover_stream(request)? {
        match event? {
            ResultEvent::RowsetStart(found) => columns = found,
            ResultEvent::Row(_) if rows.len() == ROW_LIMIT => {
                canceller.cancel()?;
                return Ok((Rowset { columns, rows }, false));
            }
            ResultEvent::Row(row) => rows.push(row),
            _ => {}
        }
    }
    Ok((Rowset { columns, rows }, true))
}

fn compare_with_adomd(target: &Target) {
    // ADOMD.NET has no limit, so it only gets rowsets that are known to be small.
    let mut connection = target.connect(Encoding::Xpress);
    for name in DISCOVERS {
        let (_, all) = discover(&mut connection, &DiscoverRequest::new(name)).unwrap();
        assert!(all, "{name} is too large to compare");
    }
    connection.close().unwrap();

    let queries = QUERIES.iter().map(|q| json!({ "query": q }));
    let discovers = DISCOVERS.iter().map(|d| json!({ "discover": d }));
    let theirs = target.adomd(&queries.chain(discovers).collect::<Vec<_>>());
    let on_service = matches!(target, Target::Service { .. });
    let mut found = Vec::new();
    for encoding in [Encoding::Plain, Encoding::Xpress] {
        let mut connection = target.connect(encoding);
        for (query, theirs) in QUERIES.iter().zip(&theirs) {
            let (rowsets, error) = match connection.query(query) {
                Ok(result) => (result.rowsets, None),
                Err(Error::Server(e)) => (e.completed.clone(), Some(e)),
                Err(e) => panic!("{query}: {e}"),
            };
            let expected = theirs["rowsets"].as_array().unwrap();
            let label = &query[..query.len().min(40)];
            if rowsets.len() != expected.len() {
                found.push(format!(
                    "{label}: {} and {} rowsets",
                    rowsets.len(),
                    expected.len()
                ));
            }
            for (ours, theirs) in rowsets.iter().zip(expected) {
                found.extend(
                    differences(ours, theirs, on_service)
                        .iter()
                        .map(|d| format!("{label}: {d}")),
                );
            }
            let ours = error.as_ref().and_then(|e| e.primary());
            let ours = ours.map_or(Json::Null, |m| json!({ "code": m.code, "text": m.text }));
            let mut expected = theirs["error"].clone();
            if let Some(text) = expected["text"].as_str() {
                // On the service ADOMD.NET leaves the privacy tags in and adds a trailer.
                let text = text.split("\r\n\r\nTechnical Details:").next().unwrap();
                expected["text"] = text.replace("<ccon>", "").replace("</ccon>", "").into();
            }
            if ours != expected {
                found.push(format!("{label}: {ours}, ADOMD.NET has {expected}"));
            }
        }
        for (name, theirs) in DISCOVERS.iter().zip(&theirs[QUERIES.len()..]) {
            let (ours, _) = discover(&mut connection, &DiscoverRequest::new(*name)).unwrap();
            let theirs = &theirs["rowsets"][0];
            found.extend(
                differences(&ours, theirs, on_service)
                    .iter()
                    .map(|d| format!("{name}: {d}")),
            );
        }
        connection.close().unwrap();
    }
    assert!(found.is_empty(), "{}", found.join("\n"));
}

fn cancel(target: &Target, encoding: Encoding) {
    let mut connection = target.connect(encoding);
    let canceller = connection.canceller();
    canceller.cancel().expect("cancelling when nothing runs");
    assert_eq!(
        connection.query("EVALUATE {1}").unwrap().rowsets[0].rows,
        [[Value::Integer(1)]]
    );

    let delay = Duration::from_secs(2);
    let start = Instant::now();
    let cancelling = thread::spawn(move || {
        thread::sleep(delay);
        canceller.cancel()
    });
    let result = connection.query(SLOW);
    let elapsed = start.elapsed();
    cancelling.join().unwrap().expect("cancelling");
    let Err(Error::Server(e)) = result else {
        panic!("not cancelled: {result:?}")
    };
    println!(
        "stopped {:?} after the cancel: {e}",
        elapsed.saturating_sub(delay)
    );
    assert!(e.is_cancelled(), "{e:?}");
    assert!(elapsed > delay, "the query failed before it was cancelled");

    assert_eq!(
        connection.query("EVALUATE {2}").unwrap().rowsets[0].rows,
        [[Value::Integer(2)]]
    );
    connection.close().unwrap();
}

fn stream(target: &Target) {
    let mut connection = target.connect(Encoding::Xpress);
    let start = Instant::now();
    let mut first = None;
    let mut rows = 0;
    for event in connection.query_stream(LARGE).unwrap() {
        if let ResultEvent::Row(_) = event.unwrap() {
            first.get_or_insert_with(|| start.elapsed());
            rows += 1;
        }
    }
    let (first, all) = (first.unwrap(), start.elapsed());
    println!("first row after {first:?}, all {rows} after {all:?}");
    assert_eq!(rows, 1_000_000);
    assert!(first < all / 2, "the rows arrived all at once");

    // The session goes on after a stream is dropped early, with and without a cancel.
    let canceller = connection.canceller();
    for cancel in [false, true] {
        let mut stream = connection.query_stream(LARGE).unwrap();
        assert!(stream.next().unwrap().is_ok());
        if cancel {
            canceller.cancel().unwrap();
        }
        drop(stream);
        let result = connection.query("EVALUATE {1}").unwrap();
        assert_eq!(result.rowsets[0].rows, [[Value::Integer(1)]]);
    }
    connection.close().unwrap();
}

/// Reads the `exp` claim of a token.
fn expiry(token: &str) -> SystemTime {
    let claims = token.split('.').nth(1).expect("a JWT");
    let claims = BASE64_URL_SAFE_NO_PAD.decode(claims).unwrap();
    let claims: Json = serde_json::from_slice(&claims).unwrap();
    SystemTime::UNIX_EPOCH + Duration::from_secs(claims["exp"].as_u64().unwrap())
}

/// Keeps one session in use, and another idle, until the token they started with is refused.
#[test]
#[ignore = "needs a service target, and takes up to 90 minutes"]
fn outlives_its_first_token() {
    let workspace = variable("XMLA_RS_TEST_WORKSPACE");
    let model = variable("XMLA_RS_TEST_MODEL");
    let first = token();
    let expires = expiry(&first);
    let asked = Arc::new(AtomicU32::new(0));
    let connect = || {
        let (first, asked) = (first.clone(), asked.clone());
        let tokens = move || match asked.fetch_add(1, Ordering::Relaxed) {
            0 | 1 => Ok(AccessToken::new(&*first)),
            _ => az_token(),
        };
        let options = options().repeat_queries(true);
        Connection::service(&workspace, &model, tokens, &options).unwrap()
    };
    let mut busy = connect();
    let mut idle = connect();
    let one = [[Value::Integer(1)]];
    // Services usually accept a token for up to five minutes too long.
    let end = expires + Duration::from_secs(360);
    loop {
        match busy.query("EVALUATE {1}") {
            Ok(result) => assert_eq!(result.rowsets[0].rows, one),
            // A busy capacity says nothing about tokens.
            Err(Error::Server(e)) if e.is_throttled() => println!("throttled"),
            Err(e) => panic!("{e}"),
        }
        let left = expires.duration_since(SystemTime::now());
        let asked = asked.load(Ordering::Relaxed);
        println!("first token: {left:?} left; tokens asked for: {asked}");
        if SystemTime::now() > end {
            break;
        }
        thread::sleep(Duration::from_secs(60));
    }
    assert!(asked.load(Ordering::Relaxed) > 2, "no renewal");
    let stale = Connection::service(&workspace, &model, AccessToken::new(first), &options());
    match stale {
        Err(Error::Http {
            step: "listing workspaces",
            status: 403,
            ..
        }) => (),
        Err(e) => panic!("expected a workspace-listing 403, got {e}"),
        Ok(_) => panic!("the first token still works"),
    }
    let result = busy.query("EVALUATE {1}").unwrap();
    assert_eq!(result.rowsets[0].rows, one);
    println!("idle session: {:?}", idle.query("EVALUATE {1}").map(|_| ()));
}

/// Reads one rowset as typed rows, and compares the columns we name with the ones the engine has. A
/// name we got wrong would otherwise look like a column without values.
fn check_metadata<T: MetadataRow>(connection: &mut Connection, wrong: &mut Vec<String>) {
    let name = T::ROWSET;
    let rowset = match discover(connection, &DiscoverRequest::new(name)) {
        Ok((rowset, _)) => rowset,
        Err(Error::Server(e)) if e.is_unavailable() => {
            return println!("{name} is not available on this model, so it was NOT CHECKED");
        }
        Err(e) => return wrong.push(format!("{name}: {e}")),
    };
    let theirs: Vec<_> = rowset.columns.iter().map(|c| c.name.clone()).collect();
    for column in T::COLUMNS {
        if !theirs.iter().any(|c| c == column) {
            wrong.push(format!("{name} has no {column}"));
        }
    }
    for column in &theirs {
        if !T::COLUMNS.contains(&column.as_str()) {
            println!("{name} also has {column}");
        }
    }
    let count = rowset.rows.len();
    match T::from_rowset(rowset) {
        Ok(rows) => {
            assert_eq!(rows.len(), count);
            println!("{name}: {count} rows");
        }
        Err(e) => wrong.push(e.to_string()),
    }
}

fn metadata(target: &Target) {
    let mut connection = target.connect(Encoding::Xpress);
    let mut wrong = Vec::new();
    macro_rules! check {
        ($($row:ident)*) => {
            $(check_metadata::<tmschema::$row>(&mut connection, &mut wrong);)*
        };
    }
    check! {
        Model Table Column Measure Relationship Partition Hierarchy Level CalculationGroup
        CalculationItem CalculationExpression FormatStringDefinition DetailRowsDefinition Function
        Calendar CalendarColumnGroup CalendarColumnReference Role TablePermission ColumnPermission
        NamedExpression Kpi Variation AlternateOf RelatedColumnDetails GroupByColumn Annotation
        ExtendedProperty
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    connection.close().unwrap();
}

/// Reads every rowset the engine lists, up to the row limit. The engine may refuse one, but the driver must be able to
/// read whatever it returns.
fn discover_everything(target: &Target, encoding: Encoding) {
    let mut connection = target.connect(encoding);
    let request = DiscoverRequest::new("DISCOVER_SCHEMA_ROWSETS");
    let (list, _) = discover(&mut connection, &request).unwrap();
    let name = list.column_index("SchemaName").unwrap();
    let (mut read, mut refused, mut bad) = (0, 0, Vec::new());
    for row in &list.rows {
        let Value::Text(name) = &row[name] else {
            panic!("a rowset without a name")
        };
        let start = Instant::now();
        println!("{name}");
        let mut request = DiscoverRequest::new(name);
        if name == "MDSCHEMA_MEMBERS" {
            // Without this it returns every distinct value of every column in the model.
            request = request.restrict("DIMENSION_UNIQUE_NAME", "[Measures]");
        }
        let result = discover(&mut connection, &request);
        if start.elapsed() > Duration::from_secs(5) {
            println!("{name} took {:?}", start.elapsed());
        }
        match result {
            Ok((_, all)) => {
                read += 1;
                if !all {
                    println!("{name} has more than {ROW_LIMIT} rows");
                }
            }
            Err(Error::Server(_)) => refused += 1,
            Err(e) => {
                bad.push(format!("{name}: {e}"));
                connection = target.connect(encoding);
            }
        }
    }
    println!("{read} rowsets read, {refused} refused by the engine");
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    connection.close().unwrap();
}

#[test]
#[ignore = "needs a Power BI workspace"]
fn service_matches_adomd() {
    compare_with_adomd(&Target::service());
}

#[test]
#[ignore = "needs a Power BI workspace"]
fn service_query_parameters() -> xmla_rs::Result<()> {
    query_parameters(Target::service())
}

#[cfg(windows)]
#[test]
#[ignore = "needs a running Power BI Desktop"]
fn desktop_query_parameters() -> xmla_rs::Result<()> {
    query_parameters(Target::desktop())
}

fn query_parameters(target: Target) -> xmla_rs::Result<()> {
    let values = [
        ("s", Value::Text("  <&\"é😀\r\n_x0041_  ".into())),
        ("i", Value::Integer(9007199254740993)),
        (
            "c",
            Value::Decimal("-922337203685477.5808".parse().unwrap()),
        ),
        ("r", Value::Double(1.0000000000000002)),
        ("b", Value::Boolean(false)),
        (
            "d",
            Value::DateTime("2024-02-29T13:14:15.120".parse().unwrap()),
        ),
        ("n", Value::Blank),
        ("e", Value::Text(String::new())),
        ("largest", Value::Double(f64::MAX)),
        ("tiny", Value::Double(f64::from_bits(1))),
    ];
    let mut query = Query::new(
        r#"EVALUATE ROW("s",@S,"i",@i,"c",@c,"r",@r,"b",@b,"d",@d,
            "n",@n,"e",@e,"largest",@largest,"tiny",@tiny,
            "blank",ISBLANK(@n),"empty",ISBLANK(@e))"#,
    );
    let mut expected = Vec::new();
    for (name, value) in values {
        query = query.bind(name, value.clone());
        expected.push(value);
    }
    expected.extend([Value::Boolean(true), Value::Boolean(false)]);
    for encoding in [Encoding::Plain, Encoding::SxXpress] {
        let mut connection = target.connect(encoding);
        let result = connection.query(query.clone())?;
        assert_eq!(result.rowsets[0].rows, [expected.clone()]);
        let mut stream = connection.query_stream(query.clone())?;
        assert!(matches!(
            stream.next().transpose()?,
            Some(ResultEvent::RowsetStart(_))
        ));
        assert_eq!(
            stream.next().transpose()?,
            Some(ResultEvent::Row(expected.clone()))
        );
        assert_eq!(stream.next().transpose()?, Some(ResultEvent::RowsetEnd));
        assert!(stream.next().is_none());
        drop(stream);
        #[cfg(feature = "arrow")]
        {
            use arrow_array::{cast::AsArray, types::Int64Type};
            use xmla_rs::ArrowEvent;
            let result = connection.query_arrow(query.clone())?;
            let batch = &result.rowsets[0].batches[0];
            assert_eq!(
                batch.column(1).as_primitive::<Int64Type>().value(0),
                9007199254740993
            );
            assert!(batch.column(6).is_null(0) && batch.column(7).is_valid(0));
            let mut batches = connection.query_arrow_stream(query.clone())?;
            assert!(
                matches!(batches.nth(1).transpose()?, Some(ArrowEvent::Batch(b)) if &b == batch)
            );
            assert!(matches!(
                batches.next().transpose()?,
                Some(ArrowEvent::RowsetEnd)
            ));
            assert!(batches.next().is_none());
        }
        for (dax, code) in [
            ("EVALUATE {@p + @missing}", 0xc10e_0004),
            ("EVALUATE {1}", 0xc13a_004b),
        ] {
            let error = connection
                .query(Query::new(dax).bind("p", Value::Integer(1)))
                .unwrap_err();
            assert!(
                matches!(error, Error::Server(e) if e.messages.iter().any(|m| m.code == Some(code)))
            );
        }
        let query = Query::new(r#"EVALUATE ROW("x",ERROR(@p))"#)
            .bind("p", Value::Text("private marker".into()));
        let error = connection.query(query).unwrap_err();
        assert!(matches!(error, Error::Server(_)));
        assert!(!format!("{error:?} {error}").contains("private marker"));
        connection.close()?;
    }
    Ok(())
}

#[test]
#[ignore = "needs a Power BI workspace"]
fn service_binary_constants() -> xmla_rs::Result<()> {
    let options = ConnectOptions::default()
        .encoding(Encoding::SxXpress)
        .retry_time(Duration::ZERO);
    let mut connection = Connection::service(
        &variable("XMLA_RS_TEST_WORKSPACE"),
        &variable("XMLA_RS_TEST_MODEL"),
        az_token,
        &options,
    )?;
    let result = connection.query(
        r#"EVALUATE ROW("a",9007199254740993,
        "b",CURRENCY(900719925474099)+CURRENCY(0.1234),
        "c",CONVERT(-7.75,DATETIME),"d",BLANK(),"e","","f",TRUE())"#,
    )?;
    assert!(
        result.rowsets[0].rows
            == [[
                Value::Integer(9007199254740993),
                Value::Decimal("900719925474099.1234".parse().unwrap()),
                Value::DateTime("1899-12-23T18:00:00".parse().unwrap()),
                Value::Blank,
                Value::Text(String::new()),
                Value::Boolean(true),
            ]]
    );
    match connection.query(QUERIES[8]) {
        Err(Error::Server(e)) if !e.is_throttled() => {
            assert!(e.completed.len() == 1 && e.completed[0].rows == [[Value::Integer(1)]]);
            assert!(e.primary().and_then(|m| m.code).is_some());
        }
        Err(e) => return Err(e),
        Ok(_) => panic!("expected a late engine error"),
    }
    connection.close()
}

#[cfg(feature = "arrow")]
fn arrow_constants(target: Target) -> xmla_rs::Result<()> {
    use arrow_array::{
        cast::AsArray,
        types::{Decimal128Type, Int64Type, TimestampMillisecondType},
    };
    use xmla_rs::ArrowEvent;

    for encoding in [Encoding::Plain, Encoding::SxXpress] {
        let mut connection = target.connect(encoding);
        let query = format!(
            r#"EVALUATE ROW("hi",CURRENCY(922337203685477)+CURRENCY(0.5807),
                "lo",-CURRENCY(922337203685477)-CURRENCY(0.5808),
                "early",CONVERT(-7.75,DATETIME),"late",DATE(9999,12,31)+25919999/25920000,
                "whole",9007199254740993,"empty","","blank",BLANK())
            {VARIANTS}
            EVALUATE FILTER({{1}}, [Value] > 1)"#
        );
        let result = connection.query_arrow(&query)?;
        let [first, mixed, empty] = result.rowsets.as_slice() else {
            panic!("expected three sets")
        };
        let batch = &first.batches[0];
        for (index, value) in [i64::MAX, i64::MIN].into_iter().enumerate() {
            assert_eq!(
                batch
                    .column(index)
                    .as_primitive::<Decimal128Type>()
                    .value(0),
                i128::from(value)
            );
        }
        let time = |i| {
            batch
                .column(i)
                .as_primitive::<TimestampMillisecondType>()
                .value_as_datetime(0)
                .unwrap()
        };
        assert_eq!(time(2), "1899-12-23T18:00:00".parse().unwrap());
        assert_eq!(time(3), "9999-12-31T23:59:59.997".parse().unwrap());
        assert_eq!(
            batch.column(4).as_primitive::<Int64Type>().value(0),
            9007199254740993
        );
        assert!(
            batch.column(5).is_valid(0) && batch.column(5).as_string::<i32>().value(0).is_empty()
        );
        assert!(batch.column(6).is_null(0));
        assert_eq!(
            mixed.batches[0].column(1).as_union().type_ids().as_ref(),
            &[5, 6, 1, 3, 2, 4, 0]
        );
        assert!(empty.batches.is_empty());

        let mut sizes = Vec::new();
        let mut ends = 0;
        for event in connection.query_arrow_stream("EVALUATE GENERATESERIES(1, 4097)")? {
            match event? {
                ArrowEvent::Batch(batch) => sizes.push(batch.num_rows()),
                ArrowEvent::RowsetEnd => ends += 1,
                _ => (),
            }
        }
        assert_eq!(sizes, [4096, 1]);
        assert_eq!(ends, 1);
        match connection.query_arrow(QUERIES[8]) {
            Err(Error::Server(e)) if !e.is_throttled() => {
                assert_eq!(e.completed_arrow.len(), 1);
                assert!(e.primary().and_then(|m| m.code).is_some());
            }
            Err(e) => return Err(e),
            Ok(_) => panic!("expected a late engine error"),
        }
        connection.close()?;
    }
    Ok(())
}

#[cfg(feature = "arrow")]
#[test]
#[ignore = "needs a Power BI workspace"]
fn service_arrow_constants() -> xmla_rs::Result<()> {
    arrow_constants(Target::service())
}

#[cfg(all(feature = "arrow", windows))]
#[test]
#[ignore = "needs a running Power BI Desktop"]
fn desktop_arrow_constants() -> xmla_rs::Result<()> {
    arrow_constants(Target::desktop())
}

#[test]
#[ignore = "needs a Power BI workspace"]
fn service_cancel() {
    cancel(&Target::service(), Encoding::Xpress);
}

#[test]
#[ignore = "needs a Power BI workspace"]
fn service_stream() {
    stream(&Target::service());
}

#[test]
#[ignore = "needs a Power BI workspace"]
fn service_metadata() {
    metadata(&Target::service());
}

#[test]
#[ignore = "needs a Power BI workspace"]
fn service_discover_everything() {
    discover_everything(&Target::service(), Encoding::Xpress);
}

#[test]
#[ignore = "needs a running Power BI Desktop"]
fn desktop_matches_adomd() {
    compare_with_adomd(&Target::desktop());
}

#[test]
#[ignore = "needs a running Power BI Desktop"]
fn desktop_cancel() {
    for encoding in [Encoding::Xpress, Encoding::SxXpress] {
        cancel(&Target::desktop(), encoding);
    }
}

#[test]
#[ignore = "needs a running Power BI Desktop"]
fn desktop_stream() {
    stream(&Target::desktop());
}

#[test]
#[ignore = "needs a running Power BI Desktop"]
fn desktop_metadata() {
    metadata(&Target::desktop());
}

#[test]
#[ignore = "needs a running Power BI Desktop"]
fn desktop_discover_everything() {
    for encoding in [Encoding::Xpress, Encoding::SxXpress] {
        discover_everything(&Target::desktop(), encoding);
    }
}

#[cfg(windows)]
#[test]
#[ignore = "needs a running Power BI Desktop"]
fn desktop_binary_parity() -> xmla_rs::Result<()> {
    fn compare(a: &Rowset, b: &Rowset) -> usize {
        assert!(a.columns == b.columns, "schema mismatch");
        assert_eq!(a.rows.len(), b.rows.len());
        let mut count = 0;
        for (i, (x, y)) in a.rows.iter().zip(&b.rows).enumerate() {
            assert_eq!(x.len(), y.len());
            for (j, (x, y)) in x.iter().zip(y).enumerate() {
                match (x, y) {
                    (Value::Double(x), Value::Double(y))
                        if *x == 0. && *y == 0. && x.to_bits() != y.to_bits() =>
                    {
                        assert!(x.is_sign_positive() && y.is_sign_negative());
                    }
                    (Value::Table(x), Value::Table(y)) => {
                        count += compare(x, y);
                        continue;
                    }
                    (Value::Double(x), Value::Double(y)) => assert!(
                        x.to_bits() == y.to_bits() || (x.is_nan() && y.is_nan()),
                        "binary64 mismatch at {i}/{j}"
                    ),
                    _ => assert!(x == y, "value mismatch at {i}/{j}"),
                }
                count += 1;
            }
        }
        count
    }
    let target = Target::desktop();
    let mut plain = target.connect(Encoding::Plain);
    let extra = [
        r#"EVALUATE ROW("hi",CURRENCY(922337203685477)+CURRENCY(0.5807),
            "lo",-CURRENCY(922337203685477)-CURRENCY(0.5808),
            "max",9223372036854775807,"min",-9223372036854775807-1,
            "blank",BLANK(),"empty","", "exact",CURRENCY(900719925474099)+CURRENCY(0.1234))"#,
        r#"EVALUATE ROW("a",CONVERT(-7.75,DATETIME),"b",CONVERT(-0.25,DATETIME),
            "c",DATE(9999,12,31)+25919999/25920000,"d",DATE(1900,3,1))"#,
        VARIANTS,
        r#"EVALUATE SELECTCOLUMNS(GENERATESERIES(0,299),"t",DATE(2024,2,29)+[Value]/25920000) ORDER BY [t]"#,
        r#"EVALUATE ROW("large",REPT("abc<>&",5000), "empty","", "blank",BLANK())"#,
    ];
    for encoding in [Encoding::Sx, Encoding::SxXpress] {
        let mut binary = target.connect(encoding);
        let mut count = 0;
        for (i, q) in extra.iter().chain(&QUERIES).enumerate() {
            println!("{encoding:?} query {i}");
            match (plain.query(q), binary.query(q)) {
                (Ok(a), Ok(b)) => {
                    assert!(a.warnings == b.warnings);
                    assert_eq!(a.rowsets.len(), b.rowsets.len());
                    for (a, b) in a.rowsets.iter().zip(&b.rowsets) {
                        count += compare(a, b);
                    }
                    let rs = &b.rowsets[0];
                    match i {
                        0 => assert!(
                            rs.rows[0]
                                == [
                                    Value::Decimal("922337203685477.5807".parse().unwrap()),
                                    Value::Decimal("-922337203685477.5808".parse().unwrap()),
                                    Value::Integer(i64::MAX),
                                    Value::Integer(i64::MIN),
                                    Value::Blank,
                                    Value::Text(String::new()),
                                    Value::Decimal("900719925474099.1234".parse().unwrap())
                                ]
                        ),
                        1 => {
                            for (cell, expected) in rs.rows[0].iter().zip([
                                "1899-12-23T18:00:00",
                                "1899-12-30T06:00:00",
                                "9999-12-31T23:59:59.996667",
                                "1900-03-01T00:00:00",
                            ]) {
                                assert!(*cell == Value::DateTime(expected.parse().unwrap()));
                            }
                        }
                        2 => {
                            assert_eq!(rs.columns[1].data_type, ColumnType::Variant);
                            let variants = rs.rows.iter().map(|r| &r[1]).collect::<Vec<_>>();
                            assert!(matches!(
                                variants.as_slice(),
                                [
                                    Value::Boolean(_),
                                    Value::Text(_),
                                    Value::Integer(_),
                                    Value::Decimal(_),
                                    Value::Double(_),
                                    Value::DateTime(_),
                                    Value::Blank
                                ]
                            ));
                        }
                        3 => assert_eq!(rs.rows.len(), 300),
                        _ => (),
                    }
                }
                (Err(Error::Server(a)), Err(Error::Server(b))) if i >= extra.len() + 7 => {
                    assert!(a.messages == b.messages);
                    assert_eq!(a.completed.len(), b.completed.len());
                    for (a, b) in a.completed.iter().zip(&b.completed) {
                        count += compare(a, b);
                    }
                }
                (_, Err(e)) => return Err(e),
                (Err(e), _) => return Err(e),
            }
        }
        for name in [
            "DISCOVER_SCHEMA_ROWSETS",
            "DISCOVER_PROPERTIES",
            "DISCOVER_LITERALS",
            "DISCOVER_KEYWORDS",
            "TMSCHEMA_COLUMNS",
        ] {
            println!("{encoding:?} {name}");
            let req = DiscoverRequest::new(name);
            let (a, whole) = discover(&mut plain, &req)?;
            assert!(whole);
            let (b, whole) = discover(&mut binary, &req)?;
            assert!(whole);
            if name == "DISCOVER_SCHEMA_ROWSETS" {
                assert!(
                    b.rows
                        .iter()
                        .flatten()
                        .any(|v| matches!(v, Value::Table(_)))
                );
            }
            count += compare(&a, &b);
        }
        let mut stream = binary.query_stream(QUERIES[8])?;
        assert!(matches!(
            stream.next(),
            Some(Ok(ResultEvent::RowsetStart(_)))
        ));
        assert!(matches!(stream.next(), Some(Ok(ResultEvent::Row(_)))));
        assert!(matches!(stream.next(), Some(Ok(ResultEvent::RowsetEnd))));
        assert!(matches!(stream.last(), Some(Err(Error::Server(_)))));
        let mut stream = binary.query_stream(LARGE)?;
        assert!(matches!(stream.nth(1), Some(Ok(ResultEvent::Row(_)))));
        drop(stream);
        assert!(binary.query("EVALUATE {42}")?.rowsets[0].rows[0] == [Value::Integer(42)]);
        binary.close()?;
        println!("{encoding:?}: {count} scalar comparisons");
    }
    plain.close()
}
