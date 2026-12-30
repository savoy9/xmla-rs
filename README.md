# xmla-rs

xmla-rs is a Rust driver for Power BI semantic models. You can run the same
DAX queries against a local model in Power BI Desktop on Windows and a
published model in the Power BI service, without installing .NET or a
Microsoft client library.

Stream each result table as typed rows or [Apache Arrow batches](#apache-arrow-batches)
without buffering the whole reply. You can also list tables and measures
and trace how the engine runs a query.

- If you only need one small table from the service, the
  [Execute Queries REST API](https://learn.microsoft.com/en-us/rest/api/power-bi/datasets/execute-queries)
  returns DAX results as JSON.
- For .NET apps, use Microsoft's [ADOMD.NET](https://learn.microsoft.com/en-us/analysis-services/adomd/developing-with-adomd-net).
  For Python in a Fabric notebook, use [SemPy](https://learn.microsoft.com/en-us/fabric/data-science/read-write-power-bi-python).
- To check, test or profile DAX from the command line, try
  [Daxwright](https://github.com/savoy9/daxwright).

**Alpha.** The API can change in any release. Microsoft doesn't support this
driver. Service connections rely on [undocumented discovery calls](docs/adr/0003-isolate-undocumented-endpoint-resolution.md)
that can change without notice. We've tested the service only as a workspace
admin. Remote Analysis Services, MDX and model editing are out of scope.

## Install

Use current stable Rust and Cargo. The crate isn't on crates.io. Start a
binary project and pin the Git tag:

```sh
cargo new xmla-quickstart
cd xmla-quickstart
cargo add xmla-rs --git https://github.com/savoy9/xmla-rs.git --tag v0.10.0
```

Choose **one** example and replace `src/main.rs` with it. Both ask the
engine for a constant, without reading any model data. `cargo run` should
print `[Integer(42)]`.

## Power BI Desktop (Windows)

Open a report with **at least one local table** and leave it open. A blank
report can have a listening engine but no database to query. The port changes
each time you open a report. This example connects to the **most recently
started local engine** as the current Windows user, so open your report last.

```rust
use xmla_rs::{ConnectOptions, Connection, find_desktop_instances};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let instances = find_desktop_instances()?;
    let desktop = instances.first().ok_or("Open a local model in Power BI Desktop")?;
    let mut connection = Connection::desktop(desktop.port, &ConnectOptions::default())?;
    let result = connection.query("EVALUATE {42}")?;
    for row in &result.rowsets[0].rows {
        println!("{row:?}");
    }
    connection.close()?;
    Ok(())
}
```

Run `cargo run` from `xmla-quickstart`. A live connection to a remote
model may have no local engine. In that case, use the service example.
Before querying real data, select the intended `DesktopInstance` by port
instead of relying on start order.

## Power BI service

Your workspace must allow reads through its
[XMLA endpoint](https://learn.microsoft.com/en-us/fabric/enterprise/powerbi/service-premium-connect-tools),
the address apps use to connect to the Power BI engine. You also need
permission to query the semantic model. Install the
[Azure CLI](https://learn.microsoft.com/en-us/cli/azure/install-azure-cli)
and sign in to the workspace's tenant. In PowerShell, replace the two
example values with the workspace connection from workspace settings
(not a browser URL) and the semantic model's name (not the report name):

```powershell
az login
$env:XMLA_WORKSPACE = "powerbi://api.powerbi.com/v1.0/myorg/Example workspace"
$env:XMLA_MODEL = "Example model"
```

The driver calls `token` at connection time and again when it needs a fresh
Entra token. The function reads the CLI's output directly into memory.

```rust
use std::{env, error::Error, process::Command};
use xmla_rs::{AccessToken, ConnectOptions, Connection};

fn token() -> Result<AccessToken, Box<dyn Error + Send + Sync>> {
    let az = if cfg!(windows) { "az.cmd" } else { "az" };
    let output = Command::new(az)
        .args(["account", "get-access-token"])
        .args(["--resource", "https://analysis.windows.net/powerbi/api"])
        .args(["--query", "accessToken", "--output", "tsv"])
        .output()?;
    if !output.status.success() {
        return Err("Could not get a Power BI token; check az login".into());
    }
    Ok(AccessToken::new(std::str::from_utf8(&output.stdout)?.trim()))
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut connection = Connection::service(
        &env::var("XMLA_WORKSPACE")?,
        &env::var("XMLA_MODEL")?,
        token,
        &ConnectOptions::default(),
    )?;
    let result = connection.query("EVALUATE {42}")?;
    for row in &result.rowsets[0].rows {
        println!("{row:?}");
    }
    connection.close()?;
    Ok(())
}
```

Run `cargo run` in the same shell. If the workspace isn't found, check
the active tenant and the `powerbi://api.powerbi.com/v1.0/myorg/` prefix.
The Azure CLI is just an example: any `TokenSource` for the same resource works.

## Beyond the first row

`query` returns one rowset per `EVALUATE`, in order. Each row contains one
`Value` per column. **Only send trusted statements**: the engine runs them
with your permissions. Keep real rows, engine messages and trace fields private,
even on errors.

Calls are synchronous: the calling thread waits for the reply. Use one
connection per query if you run queries in parallel. In async code, run
driver calls on a separate thread.

- [Stream results, read metadata and handle retries](docs/driver.md).
- [View As](docs/driver.md#view-as): Desktop simulates a user name, not role membership.
- [Trace a query](docs/driver.md#engine-traces): a crash can leave a server trace behind.
- [Clear the cache](docs/driver.md#clearing-the-cache): this affects **everyone using the model**.

For the API reference, run `cargo doc --open` in the example project and
select `xmla_rs`. The repository also has a [command-line example](examples/xmla.rs)
and a [guide to building, testing and contributing](CONTRIBUTING.md).

## Query parameters

Pass a `Query` instead of a string to bind values without editing the DAX.
Leave the `@` in the statement and out of the binding name:

```rust
use xmla_rs::{Query, Value};

let query = Query::new(r#"EVALUATE ROW("x", @amount)"#)
    .bind("amount", Value::Integer(42));
let result = connection.query(query)?;
```

The same bindings work with streaming, Arrow and activity-tagged queries.
See [parameter types and limits](docs/query-parameters.md) for currency,
date/time, blanks and how Power BI matches names.

## Apache Arrow batches

To read query results as Apache Arrow batches, enable the `arrow` feature:

```sh
cargo add xmla-rs --git https://github.com/savoy9/xmla-rs.git --tag v0.10.0 --features arrow
```

`connection.query_arrow(dax)?` returns one `ArrowRowset` per `EVALUATE`,
each with a `schema` and a vector of `arrow_array::RecordBatch` values in
`batches`. For large results, [stream batches](docs/driver.md#arrow-batches)
with `connection.query_arrow_stream(dax)?`. Wait for `ArrowEvent::RowsetEnd`
before treating a set as complete: an error can follow good batches.

| Power BI | Arrow |
|---|---|
| Whole number | `Int64` |
| Decimal number | `Float64` |
| Fixed decimal (currency) | Exact `Decimal128(19, 4)` |
| Date/time | `Timestamp(Millisecond, None)`, rounded to the nearest millisecond |
| True/false | `Boolean` |
| Text | `Utf8`, including empty strings |
| Variant | Dense union, with a type per cell |
| Blank | Null in the declared type, not an empty string |

The driver builds batches from text or binary XML. This changes the output,
not the wire format. Rows remain the default, Discover always returns rows,
and builds without `arrow` don't depend on Arrow crates.

## License

[MIT](LICENSE). See [third-party notices](THIRD-PARTY-NOTICES.md) for adapted code.
