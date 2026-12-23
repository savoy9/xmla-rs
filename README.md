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
- Tables, columns, measures and other model metadata as Rust structs
- Plain and compressed replies
- Results of any size, read row by row as they arrive
- Connections that outlive their first access token
- Retries when the service is throttling or a connection drops

Traces come later.

The driver returns rows, rowsets and events. It does not interpret DAX or
models; that belongs to the caller.

## Use

```rust
use xmla_rs::{AccessToken, ConnectOptions, Connection, DiscoverRequest, Error};

let mut connection = Connection::service(
    "powerbi://api.powerbi.com/v1.0/myorg/My workspace",
    "My model",
    || get_token().map(AccessToken::new),
    &ConnectOptions::default(),
)?;

match connection.query("EVALUATE ROW(\"answer\", 42)") {
    Ok(result) => println!("{:?}", result.rowsets[0].rows),
    Err(Error::Server(e)) => println!("{e} at {:?}", e.primary().and_then(|m| m.location)),
    Err(e) => return Err(e),
}

let keywords = connection.discover(&DiscoverRequest::new("DISCOVER_KEYWORDS"))?;
connection.close()?;
```

You supply a function that returns an Entra token for the resource
`https://analysis.windows.net/powerbi/api`. The driver calls it again before the
last token expires. For Desktop,
`find_desktop_instances()` returns the ports of running copies and
`Connection::desktop(port, &options)` signs in as the current Windows user.

[`examples/xmla.rs`](examples/xmla.rs) does all of this from the command line:

```powershell
cargo run --example xmla -- desktops
cargo run --example xmla -- desktop 12345 query "EVALUATE {1}"
```

### View As

Use separate sessions for metadata and restricted queries. Cloning the options
does not change an open session.

```rust
let options = ConnectOptions::default();
let mut metadata = Connection::desktop(port, &options)?;
let mut restricted = Connection::desktop(
    port,
    &options.clone().roles(["Mine"]).effective_user("viewer@example.invalid"),
)?;
```

For roles alone, use e.g. `options.roles(["Odd", "Two"])`. Pass individual
names with the model's spelling and case. An empty list, an empty name or a
comma in a name is an error. Before returning the connection the driver checks
the requested user against `DISCOVER_PROPERTIES` and the requested roles against
`DBSCHEMA_CATALOGS`. An unknown role can be silently dropped by the engine when
another role is valid. The driver rejects the whole connection in that case.
There is no fallback to an unrestricted query.

**Desktop** accepts made-up users. Its undocumented `ActAs` command changes
`USERPRINCIPALNAME()` but does not apply the user's own memberships. Without
explicit roles it exposed every row in our test, so the driver requires at least
one role with a user. A read role was denied every `TMSCHEMA` rowset we tried.

**Service.** As a workspace admin we could restrict a session to one model
role or several, including a dynamic role. The read role could not list tables,
columns, measures or roles through `TMSCHEMA`. The service needs
`EffectiveUserName` on every request, not just at sign-in. Microsoft
[requires a workspace admin for this setting](https://learn.microsoft.com/en-us/analysis-services/instances/connection-string-properties-analysis-services).

With `effective_user` alone, the signed-in admin's own UPN retained full
access. The service rejected a made-up UPN (`0xC114004C`) and rejected the
admin's UPN combined with a role with no members (`0xC1180096`), just as it
rejected an unknown role alone. We have not tested a different real user,
a successful user-plus-role combination on the service, or a non-admin caller.

During impersonation, errors and warnings retain engine codes and locations
but omit engine text, which can include user names. Treat result rows (including
completed results on an error) as private. The driver does not redact data.

### Model metadata

`metadata` reads a `TMSCHEMA` rowset into structs. Kinds, states and references to
other objects stay as the engine's numbers.

```rust
use xmla_rs::tmschema::{Function, Table};

let tables = connection.metadata::<Table>()?;
let functions = match connection.metadata::<Function>() {
    // The model's compatibility level is too low to have functions.
    Err(Error::Server(e)) if e.is_unavailable() => Vec::new(),
    result => result?,
};
```

The [`tmschema`](src/tmschema.rs) module lists what it covers. Use `discover` for the
rest.

### Large results

`query` and `discover` return the whole result. `query_stream` and `discover_stream`
hand over each row as it arrives, and keep only that one in memory:

```rust
use xmla_rs::ResultEvent;

for event in connection.query_stream("EVALUATE Sales")? {
    if let ResultEvent::Row(row) = event? {
        println!("{row:?}");
    }
}
```

An error can still arrive after good rows, so treat a rowset as complete only once
its `RowsetEnd` arrives. You can stop reading at any time and use the connection
again.

### Retries

On the service, the driver sends a request again when the service is throttling,
can't be reached, or drops the connection. It waits up to a minute in total;
`retry_time` changes that, and `on_retry` tells you about each one.

A query whose connection dropped may already have run. So may one that the engine
stopped because the server was low on memory (`ServerError::is_throttled()`). The
driver can't tell a query from a command that changes something, so it returns the
error, unless you allow a second run with `repeat_queries(true)`. Discover requests
are always safe to repeat. Once a stream has started, a dropped connection or an
error from the engine always ends it, because you may already have some of its rows.

A session can still end early, for example when the engine moves the model. Then
`ServerError::is_session_lost()` is true and you need a new connection.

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

The ignored `view_as` tests read **only a dedicated synthetic Desktop model**.
Use two calculated tables with no relationships:

```dax
Orders = DATATABLE("Id", INTEGER, "Owner", STRING, {
    {1, "viewer@example.invalid"}, {2, "other@example.invalid"},
    {3, "viewer@example.invalid"}, {4, "other@example.invalid"}
})
Vault = DATATABLE("Key", INTEGER, {{42}})
```

Give three read roles filters on `Orders`: `Odd` uses `MOD([Id], 2) = 1`,
`Two` uses `[Id] = 2`, and `Mine` uses `[Owner] = USERPRINCIPALNAME()`.
A fourth read role, `Limited`, has `metadataPermission: none` on `Vault`.
No members are needed. Refresh the fixture, then run:

```powershell
$env:XMLA_RS_VIEW_AS_PORT = "12345"  # the fixture's port only
cargo test --test view_as -- --include-ignored --test-threads=1
```

Contributor rules are in [AGENTS.md](AGENTS.md), and the reasons behind the main
choices are in [docs/adr](docs/adr).

## License

[MIT](LICENSE). Adapted code is listed in
[THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).
