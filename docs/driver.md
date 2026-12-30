# Using xmla-rs

Start with a [Desktop or service connection](../README.md#install).
The snippets below assume an open `connection` and a function returning
`xmla_rs::Result<()>` unless they create their own connection.
Calls block. Use one connection per concurrent request. To cancel from
another thread, get `connection.canceller()` before the request and call
`cancel()` on that handle. Call `connection.close()?` when you're done;
dropping the connection leaves the session for the engine to expire.

## Results and errors

`query` and `discover` buffer the whole reply. Read columns in order or
look up a column by its exact engine name with `rowset.column_index(name)`.
For several `EVALUATE` statements, a later failure can leave earlier rowsets
in `ServerError::completed`. Treat those rows and engine messages as private.

```rust
use xmla_rs::{DiscoverRequest, Error};

match connection.query("EVALUATE ROW(\"answer\", 42)") {
    Ok(result) => assert_eq!(result.rowsets[0].rows.len(), 1),
    Err(Error::Server(e)) => {
        let location = e.primary().and_then(|m| m.location);
        eprintln!("Query failed at {location:?}");
        return Err(Error::Server(e));
    }
    Err(e) => return Err(e),
}

let keywords = connection.discover(&DiscoverRequest::new("DISCOVER_KEYWORDS"))?;
```

## Reusing service connections

If more than one workspace has the same name, append ` - <workspace object ID>`
to the workspace address. The driver rejects ambiguous names instead of
choosing the first match.

For many small service queries, keep the connection open. The driver sends the
service's routing hint back on the next request on that transport. If you need
a new session, reuse the same `ConnectOptions` or a clone. Each open asks your
token source again. For up to one minute, an exact match on token, workspace,
model and timeout can skip the lookups and reuse the HTTPS pool and capacity
token, never the session. View As always starts from a fresh lookup.

The options keep one resolution, including both tokens, in memory until it is
replaced or the last holder is dropped. A missing expiry or less than two minutes
remaining prevents reuse. Use fresh options to force discovery after a move.

## View As

Use separate sessions for metadata and restricted queries. Cloning the options
does not change an open session.

```rust
use xmla_rs::{ConnectOptions, Connection};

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

## Model metadata

`metadata` reads a `TMSCHEMA` rowset into structs. Kinds, states and references to
other objects stay as the engine's numbers. Starting in 0.8, object IDs and
references are `u64` rather than `i64` to cover the full XMLA `unsignedLong`
range. Update explicitly typed keys and joins when upgrading. Raw Discover
rows still represent values above `i64::MAX` as `Value::Decimal`.

```rust
use xmla_rs::{Error, tmschema::{Function, Table}};

let tables = connection.metadata::<Table>()?;
let functions = match connection.metadata::<Function>() {
    // The model's compatibility level is too low to have functions.
    Err(Error::Server(e)) if e.is_unavailable() => Vec::new(),
    result => result?,
};
```

The [`tmschema`](../src/tmschema.rs) module lists what it covers. The function
and calendar readers haven't been tested on populated rowsets. Function columns
come from the specification; calendar columns are inferred from engine restrictions.
Use `discover` for other rowsets. Restrict `MDSCHEMA_MEMBERS`: without a filter
it can return every distinct value in every column, potentially gigabytes of
private data.

## Clearing the cache

`connection.clear_cache()?` sends [ClearCache](https://learn.microsoft.com/en-us/analysis-services/xmla/xml-elements-commands/clearcache-element-xmla)
for the connected database only. It affects **everyone using that model**,
requires more permission than querying, and doesn't unload columns already
in memory. The driver refuses to clear if it can't identify the database.
Under View As, an engine refusal keeps its error code but not potentially
identifying message text. The driver never retries as a different user.

## Engine traces

Use one query session per trace. In this service example, `workspace` and
`model` are `&str` and `token` is the [quickstart function](../README.md#power-bi-service).
For `ExecutionMetrics`, give the connection a unique
application name: the service supplies no session ID on those events. The
trace accepts the session **or** that name. Reusing the name can capture
someone else's queries. Tracing isn't available under View As.

```rust
use std::time::Duration;
use xmla_rs::{ConnectOptions, Connection, trace::{ActivityId, EventClass::*}};

let options = ConnectOptions::default().application_name(ActivityId::new_v4().to_string());
let mut connection = Connection::service(workspace, model, token, &options)?;
let mut trace = connection.start_trace(&[
    QueryBegin, QueryEnd, VertiPaqSeQueryBegin, VertiPaqSeQueryEnd,
    VertiPaqSeQueryCacheMatch, DirectQueryBegin, DirectQueryEnd,
    AggregateTableRewriteQuery, ExecutionMetrics, DaxQueryPlan,
])?;
let activity = ActivityId::new_v4();
let (rows, events) = std::thread::scope(|scope| {
    let collector = scope.spawn(|| trace.query_events(activity, Duration::from_secs(300)));
    let rows = connection.query_with_activity("EVALUATE {1}", activity);
    (rows, collector.join().unwrap())
});
trace.stop()?;
let (rows, events) = (rows?, events?);
```

The subscription reads on another connection. Collect events concurrently:
waiting for the query to finish first can fill the 4,096-entry buffer.
The collection timeout includes the query and the wait for the last events,
which can arrive seconds after the result. Use a new activity ID
for each query. `query_events` matches that ID on QueryBegin and uses the
engine's RequestID for storage events, which have their own ActivityIDs.
It waits for QueryEnd and, if selected, ExecutionMetrics. It skips unrelated
Discover metrics, even when they arrive after QueryBegin. For other selections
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

`stop` interrupts the subscription, waits for its worker to exit and reports
errors deleting the trace. It does not stop the query;
use the connection's `canceller` for that. Dropping the trace attempts the
same cleanup, including on an early return. A killed process or failed delete
can leave a trace behind. The five-minute stop time isn't deletion. Subscribe
uses its own five-minute engine timeout and six-minute network timeout;
the query's timeout still applies to Create and Delete. Discovery, Create and
Subscribe share one retry wait budget. Subscribe uses the credential that just
worked for Create. Neither Subscribe nor automatic cleanup calls the token
provider, so a blocked renewal cannot prevent joining the subscriber. Explicit
`stop` and `delete_trace` can renew credentials.

To recover even from a crash during startup, use
`connection.start_trace_with_id(&classes, |id| save_id(id))`. The callback
gets the same ID as `trace.id()` and must save it before returning `Ok(())`.
An error stops startup before Create. On reconnect, `connection.traces()`
lists visible objects. If Create never ran, discard the saved ID; there's
nothing to delete. Only call `connection.delete_trace(id)` for a known
abandoned trace. It checks that the ID and name both match `xmla-rs-<uuid>`;
another process may still be using a trace with that prefix.

### Profiling with a deadline

Pass the **same `std::time::Instant`** to `start_trace_until`, `query_events_until`
and `stop_until` to spend one budget, not a new timeout at each step. Startup
includes queued cancels, event discovery, Create, retries and the wait for
the Subscribe schema. It replaces the usual 30-second readiness wait, not the
engine's limits or the lifetime of a ready trace. `delete_trace_until(id, deadline)`
includes the ownership-name check. The caller sets the budget and decides
whether to reserve time for cleanup.

```rust
use std::time::{Duration, Instant};
use xmla_rs::{ResultEvent, trace::{ActivityId, EventClass::*}};

let deadline = Instant::now() + Duration::from_secs(60);
let mut trace = connection.start_trace_until(&[QueryBegin, QueryEnd], deadline)?;
let activity = ActivityId::new_v4();
let cancel = connection.canceller();
let (read, events) = std::thread::scope(|scope| {
    let collector = scope.spawn(|| trace.query_events_until(activity, deadline, || false));
    let read = (|| -> xmla_rs::Result<()> {
        let mut stream = connection.query_stream_with_activity(
            "EVALUATE GENERATESERIES(1, 10000)", activity,
        )?;
        let mut rows = 0;
        for event in &mut stream {
            if let ResultEvent::Row(_) = event? {
                rows += 1;
                if rows == 100 {
                    cancel.cancel_activity(activity)?;
                    break;
                }
            }
        }
        Ok(())
    })();
    (read, collector.join().unwrap())
});
trace.stop_until(deadline)?;
read?;
let events = events?; // None means the wait stopped, not that the query did no work.
```

`query_stream_with_activity` takes a string or a bound `Query`. With `arrow`,
`query_arrow_stream_with_activity` yields batches instead. Neither repeats a
query that may have run, even with `repeat_queries`. A row limit bounds what
you read, not how much work Power BI has already done. A cancelled query can
lack its final events; don't treat a truncated run as a complete measurement.
Trace deadlines don't cancel a query. To make a query cancellable even before
dispatch, reserve a **fresh ID per query** before giving it to a timer or
checking your own cancellation flag:

```rust
let id = ActivityId::new_v4();
let pending = connection.prepare_activity(id)?;
let cancel = connection.canceller();
// The timer can now call cancel.cancel_activity(id) from another thread.
let rows = connection.query_stream_with_activity("EVALUATE {1}", id)?;
drop(pending); // The stream is now registered.
```

Keep the guard through the call to `query_with_activity`,
`query_stream_with_activity` or `query_arrow_stream_with_activity`. If the
cancel wins registration, the query returns `Error::Io` with kind `Interrupted`
without sending either Execute or Cancel. If registration wins, the same
`cancel_activity(id)` targets the running request. One connection holds one
reservation. Other IDs do not consume it. Dropping an unused guard releases
the slot and forgets its cancellation. Without a guard an early cancel is
still a no-op.

Power BI's Cancel targets the session. The driver skips a stale ID, and
the next request waits for queued cancels. Until the stream opens,
Cancel may arrive before the query. The driver reports `ConnectionAborted`
even if that Cancel was acknowledged. After this race or a lost Cancel reply,
drop the stream, call `close()` and reconnect: only `close()` remains
usable. Use a fresh connection for `delete_trace_until` too. Otherwise
drop the stream and reuse the session unless
`is_session_lost()` reports otherwise. With plain `cancel()`, disarm and
join the timer before reuse: it targets whatever is running when called.

To pause just the collector, replace `|| false` with a nonblocking check such
as `|| flag.load(Ordering::Relaxed)` on a shared `AtomicBool`. `Ok(None)`
means cancelled or out of time. **Before stopping the trace**, call
`trace.query_events_until(activity, new_deadline, || false)` to resume. It
returns one complete vector, including any events already consumed. Don't
switch activities or use raw reads mid-query. A completed query can win a
race with cancellation. The subscriber continues to fill the buffer while
paused; overflow and broken subscriptions are errors, not pauses.

For crash recovery use `start_trace_with_id_until(&classes, deadline, save_id)`.
The callback must be `Send + 'static`: it runs on a worker and may finish
after the caller returns. A late callback cannot start Create. The deadline
bounds the caller's wait, not in-flight server work, token renewal or cleanup.
`stop_until` consumes the handle even on failure. Match `Error::TraceDeadline`:

- `trace_id: None`: no Create could run, or deletion was confirmed.
- `trace_id: Some(id)`: keep the ownership record. Check `traces()` on the
  same target and use `delete_trace_until(&id, fresh_deadline)` for a matching
  abandoned trace. A late Create can race an early check, so recheck after
  outstanding work settles. A late Delete may have already removed it.

To interrupt startup without waiting for the deadline, clone a
`xmla_rs::trace::TraceCancellation` for the cancelling thread. Call
`signal.cancel()` there. The signal stays set; use a fresh one for each run.

```rust
let cancel = xmla_rs::trace::TraceCancellation::default();
let signal = cancel.clone(); // Give this to the cancelling thread.
let trace = connection.start_trace_with_id_cancellable_until(
    &classes, deadline, &cancel, save_id,
)?;
```

Without an ID callback use `start_trace_cancellable_until(&classes, deadline,
&cancel)`. Both check the signal during discovery, before Create and while
waiting for the Subscribe schema. The caller polls at most 10 ms apart while
waiting. A completed start can win the race: stop any returned trace. Calling
`cancel()` after startup does not stop the trace or cancel a query.

- `Error::TraceCancelled { trace_id: None }`: no Create can follow, even
  if a blocked `save_id` finishes later.
- `Error::TraceCancelled { trace_id: Some(id) }`: Create may have been sent.
  Cleanup runs on a worker. Reconcile the ID as for a deadline above.
- `Error::TraceCreateRefused(engine)`: Create was refused and there is no
  trace from this attempt. Discard its ownership record. Inspect
  `engine.primary()` or `engine.messages` for the original codes. This
  applies to all start methods, not just the cancellable ones.

The driver recognizes an explicit XMLA access denial (`0x80070005`) on
Create, not message text. It does not infer refusal from arbitrary engine
errors, throttling, a lost or incomplete reply, or a Subscribe error. Create
is never retried after an attempt that may have run. On other errors keep the
saved ID until you have confirmed cleanup.

Both Desktop and the service returned query boundaries, DAX plans and
metrics. On a Direct Lake model the service also returned VertiPaq begin,
end and cache match events. It offered no separate Direct Lake class.
DirectQuery and aggregate rewrite subscriptions were accepted but we didn't
exercise those paths. The minimum service permission is unknown.

## Large results

`query` and `discover` return the whole result. `query_stream` and `discover_stream`
hand over each row as it arrives, and keep only that one in memory:

```rust
use xmla_rs::ResultEvent;

let mut rows = 0;
for event in connection.query_stream("EVALUATE GENERATESERIES(1, 10000)")? {
    match event? {
        ResultEvent::Row(_) => rows += 1,
        ResultEvent::RowsetEnd => assert_eq!(rows, 10000),
        _ => {}
    }
}
```

An error can still arrive after good rows, so treat a rowset as complete only once
its `RowsetEnd` arrives. You can stop reading at any time and use the connection
again. Dropping the stream doesn't cancel the query. On Desktop, time
spent processing rows can count against the engine timeout.

## Arrow batches

Enable the [optional `arrow` feature](../README.md#apache-arrow-batches).
`query_arrow` buffers the whole reply. Each `ArrowRowset` has its own
`schema` even when `batches` is empty. If the engine fails, only fully
completed sets are in `ServerError::completed_arrow`.

```rust
let result = connection.query_arrow("EVALUATE {1} EVALUATE {2, 3}")?;
assert_eq!(result.rowsets.len(), 2);
assert_eq!(result.rowsets[1].batches[0].num_rows(), 2);
```

For large queries, read one `arrow_array::RecordBatch` at a time. The
parser fills columns directly and ends a batch after 4,096 rows, after a
row brings estimated column storage to 16 MiB (including fixed-width
values, dense unions, offsets and text), or before a warning or result
boundary. A batch size isn't a completion signal.

```rust
use xmla_rs::ArrowEvent;

let mut rows = 0;
for event in connection.query_arrow_stream("EVALUATE GENERATESERIES(1, 10000)")? {
    match event? {
        ArrowEvent::RowsetStart(_) => rows = 0,
        ArrowEvent::Batch(batch) => rows += batch.num_rows(),
        ArrowEvent::RowsetEnd => assert_eq!(rows, 10000),
        _ => {}
    }
}
```

Wait for `RowsetEnd` before committing a set, and read to the end to
detect later errors. A failed set can yield batches but no `RowsetEnd`.
Stream errors don't repeat results already handed to you. The same retry,
drop and cancellation rules apply as for row queries.

The engine's schema determines the [Arrow types](../README.md#apache-arrow-batches),
not the first batch. For instance an all-blank whole number column is
nullable `Int64`. Variants use the same dense union in every batch:

| Type ID | Child | Arrow type |
|---|---|---|
| 0 | `blank` | `Null` |
| 1 | `integer` | `Int64` |
| 2 | `double` | `Float64` |
| 3 | `currency` | `Decimal128(19, 4)` |
| 4 | `datetime` | `Timestamp(Millisecond, None)` |
| 5 | `boolean` | `Boolean` |
| 6 | `text` | `Utf8` |

Unions have no validity bitmap of their own. Check the selected child or
use `Array::logical_nulls()` for blanks. Columns aren't dictionary encoded.
The timestamp uses the calendar date and time XMLA sends, including dates
before 1899-12-30. Unlike `Date64`, it keeps the time visible to readers.
Rounding to milliseconds (ties toward the later instant) preserves the
engine's observed 1/300-second steps through year 9999, not arbitrary
submillisecond fractions. Use rows to keep the original fractions.

Unsupported types and values return `Error::Protocol`, including nested
tables, XML, integers outside `Int64` and decimals that don't fit the
currency range exactly at four places. Discover stays row-based.

## Binary XML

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

The [binary reader](../src/reply/sx.rs) accepts the XMLA subset of MS-BINXML v1.
It limits nesting to 64 elements, attributes to 256 per element, and columns
to 16,384 per table. String and binary payloads, embedded XML and the name
tables each have a 16 MiB limit. A 64 MiB decoding budget applies separately
to each row (including nested tables) and to envelope and schema markup.
There is no row count limit. See [ADR 4](adr/0004-decode-binary-xml-in-the-driver.md).

## Retries

On the service, the driver sends a request again when the service is throttling,
can't be reached, or drops the connection. It waits up to a minute in total;
`retry_time` changes that, and `on_retry` tells you about each one.

A query whose connection dropped may already have run. So may one that the engine
stopped because the server was low on memory (`ServerError::is_throttled()`). The
driver can't tell a query from a command that changes something, so it returns the
error, unless you allow a second run with `repeat_queries(true)`. Discover requests
are safe to repeat. `query_with_activity` never repeats a query that may have
run, even with `repeat_queries(true)`. Once a stream has started, a dropped
connection or an error from the engine always ends it, because you may
already have some of its rows.

A session can still end early, for example when the engine moves the model. Then
`ServerError::is_session_lost()` is true and you need a new connection.
