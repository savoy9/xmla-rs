//! Runs a query or a Discover request and prints the rows as they arrive.
//!
//! ```text
//! xmla desktops
//! xmla desktop <port> query "EVALUATE ROW(\"x\", 1)"
//! xmla service <workspace address> <model> discover TMSCHEMA_TABLES Name=Sales
//! ```
//!
//! The service target gets its token from the Azure CLI, so run `az login` first. Set `XMLA_PLAIN`
//! to ask for uncompressed replies.

use std::{
    env,
    error::Error,
    io::{BufWriter, Write, stdout},
    process::Command,
};
use xmla_rs::{
    AccessToken, ConnectOptions, Connection, DiscoverRequest, Encoding, ResultEvent, ResultStream,
    Value,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const USAGE: &str = "usage: xmla desktops
       xmla desktop <port> <request>
       xmla service <workspace address> <model> <request>
request: query <dax>
         discover <rowset> [<restriction>=<value>]...";

fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut options = ConnectOptions::default()
        .application_name("xmla-rs example")
        .on_retry(|r| eprintln!("{}; trying again in {:?}", r.cause, r.delay));
    if env::var_os("XMLA_PLAIN").is_some() {
        options = options.encoding(Encoding::Plain);
    }
    match args.as_slice() {
        ["desktops"] => list_desktops(),
        ["desktop", port, request @ ..] => run(connect_desktop(port, &options)?, request),
        ["service", workspace, model, request @ ..] => run(
            Connection::service(workspace, model, az_token, &options)?,
            request,
        ),
        _ => Err(USAGE.into()),
    }
}

fn run(mut connection: Connection, request: &[&str]) -> Result<()> {
    match request {
        ["query", dax] => {
            print(connection.query_stream(dax)?)?;
        }
        ["discover", rowset, restrictions @ ..] => {
            let mut request = DiscoverRequest::new(*rowset);
            for restriction in restrictions {
                let (name, value) = restriction.split_once('=').ok_or(USAGE)?;
                request = request.restrict(name, value);
            }
            print(connection.discover_stream(&request)?)?;
        }
        _ => return Err(USAGE.into()),
    }
    Ok(connection.close()?)
}

fn print(results: ResultStream) -> Result<()> {
    write_results(results, BufWriter::new(stdout().lock()))
}

fn write_results(
    results: impl IntoIterator<Item = xmla_rs::Result<ResultEvent>>,
    mut out: impl Write,
) -> Result<()> {
    for event in results {
        match event? {
            ResultEvent::RowsetStart(columns) => {
                let names: Vec<_> = columns.iter().map(|c| c.name.as_str()).collect();
                writeln!(out, "{}", names.join("\t"))?;
            }
            ResultEvent::Row(row) => {
                let cells: Vec<_> = row.iter().map(show).collect();
                writeln!(out, "{}", cells.join("\t"))?;
                out.flush()?;
            }
            ResultEvent::RowsetEnd => writeln!(out)?,
            ResultEvent::Warning(warning) => eprintln!("{}", warning.text),
            _ => {}
        }
    }
    Ok(out.flush()?)
}

#[test]
fn short_rows_are_visible_before_reading_again() {
    use std::cell::RefCell;
    let bytes = RefCell::new(Vec::new());
    struct Sink<'a>(&'a RefCell<Vec<u8>>);
    impl Write for Sink<'_> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let row = Ok(ResultEvent::Row(vec![Value::Integer(42)]));
    let end = std::iter::once_with(|| {
        assert_eq!(bytes.borrow().as_slice(), b"42\n");
        Ok(ResultEvent::RowsetEnd)
    });
    write_results(
        std::iter::once(row).chain(end),
        BufWriter::new(Sink(&bytes)),
    )
    .unwrap();
}

fn show(value: &Value) -> String {
    match value {
        Value::Blank => String::new(),
        Value::Text(s) | Value::Xml(s) => s.escape_debug().to_string(),
        Value::Integer(n) => n.to_string(),
        Value::Double(n) => n.to_string(),
        Value::Decimal(n) => n.to_string(),
        Value::DateTime(d) => d.to_string(),
        Value::Boolean(b) => b.to_string(),
        Value::Binary(b) => format!("{} bytes", b.len()),
        Value::Table(t) => format!("{} rows", t.rows.len()),
        other => format!("{other:?}"),
    }
}

/// Reads a token from the Azure CLI, which keeps it out of the command line and off the disk.
fn az_token() -> std::result::Result<AccessToken, Box<dyn Error + Send + Sync>> {
    const ARGS: [&str; 8] = [
        "account",
        "get-access-token",
        "--resource",
        "https://analysis.windows.net/powerbi/api",
        "--query",
        "accessToken",
        "--output",
        "tsv",
    ];
    let program = if cfg!(windows) { "az.cmd" } else { "az" };
    let output = Command::new(program).args(ARGS).output()?;
    if !output.status.success() {
        return Err("the Azure CLI gave no token; run `az login`".into());
    }
    Ok(AccessToken::new(String::from_utf8(output.stdout)?.trim()))
}

#[cfg(windows)]
fn list_desktops() -> Result<()> {
    for desktop in xmla_rs::find_desktop_instances()? {
        println!("{}\t{}", desktop.port, desktop.workspace.display());
    }
    Ok(())
}

#[cfg(windows)]
fn connect_desktop(port: &str, options: &ConnectOptions) -> Result<Connection> {
    Ok(Connection::desktop(port.parse()?, options)?)
}

#[cfg(not(windows))]
fn list_desktops() -> Result<()> {
    Err("Power BI Desktop runs only on Windows".into())
}

#[cfg(not(windows))]
fn connect_desktop(_: &str, _: &ConnectOptions) -> Result<Connection> {
    Err("Power BI Desktop runs only on Windows".into())
}
