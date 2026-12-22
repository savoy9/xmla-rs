# Working on xmla-rs

## Landing work

While the project is alpha, pull requests merge without human review:

1. Check every commit on the branch for tenant data (see [Data](#data)). A squash
   merge does not remove it from the pushed branch.
2. Push the branch and open a ready pull request.
3. Wait for CI and read the result. GitHub does not enforce it on this repo, so
   nothing else stops a broken merge.
4. Squash-merge once CI passes.

## Boundary

The driver returns rows, rowsets and events. Code that needs to know what a DAX
expression, measure or model means belongs in the caller (`daxwright`).

## Data

This repo may become public, history included.

- **Fixtures are synthetic.** Write protocol samples by hand. Anything recorded
  from a real tenant stays out: rows, tokens, tenant or workspace IDs, server
  names, model names.
- **Tokens live in memory.** Keep them out of errors, `Debug` output, command
  lines and files. The same goes for response bodies, which hold business data.

## Reused code

Before copying or adapting any code, read
[ADR 2](docs/adr/0002-reuse-only-permissive-code.md). It lists the projects that
are off limits.

## Undocumented calls

Everything we learned about service endpoint resolution without a Microsoft
specification lives in one module.
[ADR 3](docs/adr/0003-isolate-undocumented-endpoint-resolution.md) explains why.

## Unsafe code

`unsafe` is allowed only in the Windows sign-in module, behind a safe interface.
Each block states why it is sound.

## Protocol traps

- An XMLA error arrives with HTTP 200. Read the body to know whether a request
  worked.
- Throttling can arrive as an engine error with HTTP 200, not only as HTTP 429. We saw
  `0xC1010029` once, on a trivial query while the server was low on memory. Nothing says
  whether such a request can have run, so the driver assumes it can.
- The service can end a session in use when it moves the model: `0xC11C001F` first, and
  `0xC10C000A` for every request after it.
- A capacity token that is refused gives HTTP 401, so the request did not run. A bad
  Entra token gives HTTP 403 on the workspace list.
- A capacity token expires with the Entra token it came from. A new one works in the
  same session.
- A dropped connection doesn't end the session, and says nothing about whether the
  request ran. Only requests that change nothing are repeated.
- A blank is a missing element. An empty string is an empty element.
- When a later `EVALUATE` fails, the results before it are still in the reply.
- A local connection whose reply wasn't read to the end can't be reused, because the
  rest of that reply is still on its way. The driver opens another one in the same
  session.
- On Desktop the engine's timeout keeps running while a slow caller reads a stream.
- `TMSCHEMA` readers find columns by name, and a missing one reads as `None`. So a
  misspelled name fails silently offline. Run the live `metadata` tests after changing
  one.
- The readers for functions and calendars have never read a real row, because no test
  model had the compatibility level they need. The function columns come from
  Microsoft's specification. The calendar columns are a guess from the restrictions the
  engine lists.
- `MDSCHEMA_MEMBERS` without a restriction returns every distinct value of every
  column. That is customer data, and gigabytes of it on a large model.

## Live tests

`tests/live.rs` compares the driver with ADOMD.NET, cancels a query, streams a
large result, checks the metadata readers, and reads every rowset the engine offers.
Run it after changing a transport, the reply parser, a metadata reader or endpoint
resolution. It needs the .NET 9 SDK, and `az login` for the
service. The tests only read, no query touches the model's data, and every Discover
stops at a row limit. Keep it that way: the target can be a shared capacity.

```powershell
$env:XMLA_RS_TEST_DESKTOP_PORT = "12345"   # cargo run --example xmla -- desktops
cargo test --test live -- --ignored desktop --test-threads=1 --nocapture

$env:XMLA_RS_TEST_WORKSPACE = "powerbi://api.powerbi.com/v1.0/myorg/My workspace"
$env:XMLA_RS_TEST_MODEL = "My model"
cargo test --test live -- --ignored service --test-threads=1 --nocapture

# Runs until after the current `az` token expires, which can take 90 minutes.
cargo test --test live -- --ignored outlives --nocapture
```

The Desktop comparison needs a report with at least one table. The output can name
objects in the target, so keep it out of issues and pull requests.
