# xmla-rs

A Rust driver for Power BI semantic models. It speaks XMLA directly, with no
.NET or Microsoft client library, and returns typed rows.

**Status:** alpha. The interface can change in any release.

| Target | Support |
|---|---|
| Power BI service, on Premium, Fabric or Embedded capacity | Yes |
| Local Power BI Desktop, on Windows | Yes |
| Remote Analysis Services, MDX, model changes | Out of scope |

What works on both targets:

- DAX queries with typed values and several results per request
- Errors with a code, a line and a column
- Cancelling a running query from another thread
- Any Discover request, returned as typed rows
- Plain and compressed replies

Typed metadata readers, traces, token renewal, retries and streamed results come
later. Today a result is held in memory.

The driver returns rows, rowsets and events. It does not interpret DAX or
models; that belongs to the caller.

## Use

```rust
use xmla_rs::{AccessToken, ConnectOptions, Connection, DiscoverRequest, Error};

let mut connection = Connection::service(
    "powerbi://api.powerbi.com/v1.0/myorg/My workspace",
    "My model",
    AccessToken::new(token),
    &ConnectOptions::default(),
)?;

match connection.query("EVALUATE ROW(\"answer\", 42)") {
    Ok(result) => println!("{:?}", result.rowsets[0].rows),
    Err(Error::Server(e)) => println!("{e} at {:?}", e.primary().and_then(|m| m.location)),
    Err(e) => return Err(e),
}

let tables = connection.discover(&DiscoverRequest::new("TMSCHEMA_TABLES"))?;
connection.close()?;
```

You supply the Entra token, for the resource
`https://analysis.windows.net/powerbi/api`. For Desktop,
`find_desktop_instances()` returns the ports of running copies and
`Connection::desktop(port, &options)` signs in as the current Windows user.

[`examples/xmla.rs`](examples/xmla.rs) does all of this from the command line:

```powershell
cargo run --example xmla -- desktops
cargo run --example xmla -- desktop 12345 query "EVALUATE {1}"
```

## Risks to know about

- Microsoft supports XMLA only through its own client libraries.
- Finding a workspace's address on the service takes three calls that we could
  not find in Microsoft's protocol specification. They can change without
  notice. See [ADR 3](docs/adr/0003-isolate-undocumented-endpoint-resolution.md).
- We have only tested the service as a workspace admin.

## Development

```powershell
cargo fmt --check
cargo clippy --all-targets
cargo test
```

Contributor rules are in [AGENTS.md](AGENTS.md), and the reasons behind the main
choices are in [docs/adr](docs/adr).

## License

[MIT](LICENSE). Adapted code is listed in
[THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).
