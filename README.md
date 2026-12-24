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
- Text and binary XML replies, with or without compression
- Results of any size, read row by row as they arrive
- Connections that outlive their first access token
- Retries when the service is throttling or a connection drops
- Live engine traces filtered to your queries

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

For many small service queries, keep the connection open. The driver sends the
service's routing hint back on the next request on that transport. If you need
a new session, reuse the same `ConnectOptions` or a clone. Each open asks your
token source again. For up to one minute, an exact match on token, workspace,
model and timeout can skip the lookups and reuse the HTTPS pool and capacity
token, never the session. View As always starts from a fresh lookup.

The options keep one resolution, including both tokens, in memory until it is
replaced or the last holder is dropped. A missing expiry or less than two minutes
remaining prevents reuse. Use fresh options to force discovery after a move.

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

### Clearing the cache

`connection.clear_cache()?` sends [ClearCache](https://learn.microsoft.com/en-us/analysis-services/xmla/xml-elements-commands/clearcache-element-xmla)
for the connected database only. It affects **everyone using that model**,
requires more permission than querying, and doesn't unload columns already
in memory. The driver refuses to clear if it can't identify the database.
Under View As, an engine refusal keeps its error code but not potentially
identifying message text. The driver never retries as a different user.

### Engine traces

Use one query session per trace. For `ExecutionMetrics`, give it a unique
application name: the service supplies no session ID on those events. The
trace accepts the session **or** that name. Reusing the name can capture
someone else's queries. Tracing isn't available under View As.

```rust
use std::time::Duration;
use xmla_rs::trace::{ActivityId, EventClass::*};

let options = ConnectOptions::default().application_name(ActivityId::new_v4().to_string());
let mut connection = Connection::service(workspace, model, tokens, &options)?;
let mut trace = connection.start_trace(&[
    QueryBegin, QueryEnd, VertiPaqSeQueryBegin, VertiPaqSeQueryEnd,
    VertiPaqSeQueryCacheMatch, DirectQueryBegin, DirectQueryEnd,
    AggregateTableRewriteQuery, ExecutionMetrics, DaxQueryPlan,
])?;
let activity = ActivityId::new_v4();
let rows = connection.query_with_activity("EVALUATE {1}", activity)?;
let events = trace.query_events(activity, Duration::from_secs(30))?;
trace.stop()?;
```

The subscription reads on another connection while the query runs. The
result can arrive seconds before the last events. Use a new activity ID
for each query. `query_events` matches that ID on QueryBegin and uses the
engine's RequestID for storage events, which have their own ActivityIDs.
It waits for QueryEnd and, if selected, ExecutionMetrics. For other selections
or to process events as they arrive, use `trace.recv_timeout` instead and
check the boundaries yourself. `TraceEvent::fields` returns every raw column.
**Never log the fields.** They can include DAX, model data and identities.

Discard a measurement on any error. The driver requests a
[non-dropping trace](https://learn.microsoft.com/en-us/openspecs/sql_server_protocols/ms-ssas/20515850-a7c8-4fea-9649-b9a787243741)
(`Audit`), which can slow the engine. Keep traces short. A full client buffer,
warning, unexpected class or early end fails the subscription. `query_events`
also rejects mixed requests and unmatched storage begin/end events if both
classes were selected. There's no sequence number to prove an optional event
or a whole pair was emitted. Check any required fields and compare the events
with the reported work before computing timings. A missing value isn't zero.

`stop` deletes the trace and reports errors. It does not stop the query;
use the connection's `canceller` for that. Dropping the trace attempts the
same cleanup, including on an early return. A killed process or failed delete
can leave a trace behind. The five-minute stop time isn't deletion.

To recover even from a crash during startup, use
`connection.start_trace_with_id(&classes, |id| save_id(id))`. The callback
gets the same ID as `trace.id()` and must save it before returning `Ok(())`.
An error stops startup before Create. On reconnect, `connection.traces()`
lists visible objects. If Create never ran, discard the saved ID; there's
nothing to delete. Only call `connection.delete_trace(id)` for a known
abandoned trace. It checks that the ID and name both match `xmla-rs-<uuid>`;
another process may still be using a trace with that prefix.

Both Desktop and the service returned query boundaries, DAX plans and
metrics. On a Direct Lake model the service also returned VertiPaq begin,
end and cache match events. It offered no separate Direct Lake class.
DirectQuery and aggregate rewrite subscriptions were accepted but we didn't
exercise those paths. The minimum service permission is unknown.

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

### Binary XML

For large reads, request compressed binary XML when opening a connection:

```rust
use xmla_rs::{ConnectOptions, Encoding};

let options = ConnectOptions::default().encoding(Encoding::SxXpress);
```

The default is still compressed text XML (`Encoding::Xpress`). On Desktop,
compressed binary cut total time by 27–39% in paired reads of 100,000 rows
with three columns. It didn't consistently improve time to the first row.
Uncompressed binary (`Encoding::Sx`) was slower than compressed text for text
columns. We verified compressed binary on small service queries, not service
throughput.

The driver reads the format the engine actually sends. A supported downgrade
doesn't replay the request. Unknown formats, unsupported binary tokens and
incompatible values are errors, not a reason to retry as text.

The schema determines cell types. In a variant column, each cell has its own
type. Currency stays exact, dates use the same microsecond representation as
text XML, and a blank is not an empty string. Doubles keep the sign sent by
the engine: binary XML can carry `-0.0` where text XML sends `0`. Embedded
Discover XML can differ in namespace declarations and scalar formatting.

The [binary reader](src/reply/sx.rs) accepts the XMLA subset of MS-BINXML v1.
It limits nesting to 64 elements, attributes to 256 per element, and columns
to 16,384 per table. String and binary payloads, embedded XML and the name
tables each have a 16 MiB limit. A 64 MiB decoding budget applies separately
to each row (including nested tables) and to envelope and schema markup.
There is no row count limit. See [ADR 4](docs/adr/0004-decode-binary-xml-in-the-driver.md).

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
cargo test --release --lib sx_mutations -- --ignored
```

The ignored `desktop_binary_parity` test compares both binary modes with
plain XML. `service_binary_constants` checks compressed binary values and
a late error in two small queries with retries disabled. Use the environment
variables in [AGENTS.md](AGENTS.md) and select that single test for a service
smoke check.

The ignored trace tests **create and delete temporary server traces**.
With the same target variables set, run only on an approved model:

```powershell
cargo test --test live -- --ignored trace_local
cargo test --test live -- --ignored trace_remote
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
