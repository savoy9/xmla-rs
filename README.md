# xmla-rs

Run DAX queries, read model metadata and trace queries from Rust. This
blocking driver speaks XMLA directly to the Power BI service or to a local
Power BI Desktop on Windows. It returns typed rows and can stream large
results. You don't need .NET or a Microsoft client library.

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
cargo add xmla-rs --git https://github.com/savoy9/xmla-rs.git --tag v0.5.1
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

You need a workspace on Premium, Fabric or Embedded capacity with
[XMLA read access](https://learn.microsoft.com/en-us/fabric/enterprise/powerbi/service-premium-connect-tools)
and permission to query the semantic model. Install the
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

- [Stream results, read metadata and handle retries](docs/driver.md).
- [View As](docs/driver.md#view-as): Desktop simulates a user name, not role membership.
- [Trace a query](docs/driver.md#engine-traces): a crash can leave a server trace behind.
- [Clear the cache](docs/driver.md#clearing-the-cache): this affects **everyone using the model**.

For the API reference, run `cargo doc --open` in the example project and
select `xmla_rs`. The repository also has a [command-line example](examples/xmla.rs)
and a [guide to building, testing and contributing](CONTRIBUTING.md).

## License

[MIT](LICENSE). See [third-party notices](THIRD-PARTY-NOTICES.md) for adapted code.
