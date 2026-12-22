//! Tests against real engines. They are ignored by default; see "Live tests" in `AGENTS.md`.
//!
//! They only read, and no query needs the model's data. Failure messages can contain metadata from
//! the target, so don't paste them into a public place.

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
    AccessToken, ColumnType, ConnectOptions, Connection, DiscoverRequest, Encoding, Error,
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

fn cancel(target: &Target) {
    let mut connection = target.connect(Encoding::Xpress);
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
    let Err(e @ Error::Http { .. }) = stale else {
        panic!("the first token still works")
    };
    println!("the first token now gives: {e}");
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
fn discover_everything(target: &Target) {
    let mut connection = target.connect(Encoding::Xpress);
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
                connection = target.connect(Encoding::Xpress);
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
fn service_cancel() {
    cancel(&Target::service());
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
    discover_everything(&Target::service());
}

#[test]
#[ignore = "needs a running Power BI Desktop"]
fn desktop_matches_adomd() {
    compare_with_adomd(&Target::desktop());
}

#[test]
#[ignore = "needs a running Power BI Desktop"]
fn desktop_cancel() {
    cancel(&Target::desktop());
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
    discover_everything(&Target::desktop());
}
