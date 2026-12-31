# Contributing to xmla-rs

The driver returns rows, rowsets and events. Interpreting a DAX expression
or a model belongs in the caller. For background, see the
[design decisions](docs/adr). Before adapting code, check the
[license rules](docs/adr/0002-reuse-only-permissive-code.md).

## Build and test

Fork the repository, clone your fork and work on a branch. From the repository
root, use stable Rust with `rustfmt` and `clippy`:

```sh
cargo build --locked
cargo fmt --check
cargo clippy --locked --all-targets
cargo test --locked
cargo doc --locked --no-deps
cargo clippy --locked --all-targets --features arrow
cargo test --locked --features arrow
cargo doc --locked --no-deps --features arrow
```

These commands need no Power BI account, running model or .NET installation.
CI treats warnings as errors and tests on Windows and Linux. It also builds
the packaged crate on the minimum Rust version without uploading it. See
[the release guide](docs/releases.md) for the archive checks and owner steps.
For changes to the binary reader, also run the longer offline mutation test:

```sh
cargo test --release --lib sx_mutations -- --ignored
```

Optional: to share builds across worktrees with
[mbx](https://mr-boxington.jdx.dev/) on your `PATH`, run
`git config --local alias.mbx '!mbx'` once per clone. Check the cache with
`git mbx doctor`. Replace `cargo` with `git mbx` for `build`, `check`,
`clippy` and `test`, keeping the same flags. Plain Cargo still works.
On Windows, mbx can miss edits that preserve file size and modification
time. If that happens, run `cargo test --locked --target-dir <new-directory>`
with an empty directory to force a fresh build.

## Propose a change

Open a pull request against `main`. Describe the problem, the change and how
you checked it. Add a focused test for a behavior change. If a live test needs
a target you don't have, say which check is missing.

**The repository and its history are public.** Check every commit before
pushing, not just the final diff. Use hand-written synthetic fixtures and
reproductions. Keep tokens, response bodies, rows, trace fields, tenant IDs,
workspace and model names, paths and raw logs out of commits, issues and
pull requests. Report an error code and a synthetic example instead.

## Live tests

Live tests are ignored by default. Run the relevant ones after changing a
transport, reply parser, metadata reader or endpoint resolution. Use only
approved test targets. **Select tests by name**: running all ignored tests
can create server traces. Keep output private, including failure messages.

### Small read-only checks

On Windows, open a test report with a local model. Find its current port
with the [example CLI](examples/xmla.rs) and substitute it below:

```powershell
cargo run --example xmla -- desktops
$env:XMLA_RS_TEST_DESKTOP_PORT = "12345"
cargo run --example xmla -- desktop $env:XMLA_RS_TEST_DESKTOP_PORT query "EVALUATE {1}"
```

For the service, use the [same prerequisites as the quickstart](README.md#power-bi-service).
The test suite uses different variable names. `service_binary_constants`
runs two small queries with retries disabled. It checks compressed binary
values and a failure after a successful result.

```powershell
az login
$env:XMLA_RS_TEST_WORKSPACE = "powerbi://api.powerbi.com/v1.0/myorg/Example workspace"
$env:XMLA_RS_TEST_MODEL = "Example model"
cargo test --test live -- --ignored --exact service_binary_constants
```

For query parameters, use the corresponding target below. These check typed
bindings, name matching and error handling with plain and compressed binary
replies. Omit `--features arrow` to check only rows.

```powershell
cargo test --features arrow --test live -- --ignored --exact desktop_query_parameters
cargo test --features arrow --test live -- --ignored --exact service_query_parameters
```

To check Arrow batches, select the appropriate target below. Both tests
request plain text and compressed binary XML using only generated values.

```powershell
cargo test --features arrow --test live -- --ignored --exact desktop_arrow_constants
cargo test --features arrow --test live -- --ignored --exact service_arrow_constants
```

### Broader read-only checks

The following groups in [tests/live.rs](tests/live.rs) compare with ADOMD.NET
(requires the .NET 9 SDK), cancel a running query, stream a million generated
rows, read metadata and try each advertised Discover rowset. Desktop also
compares binary replies with plain XML. Use a report with at least one table.
Queries use generated values, but Discover can expose private metadata and
these tests can put load on the capacity. Run one target at a time:

```powershell
cargo test --test live -- --ignored desktop_ --test-threads=1
cargo test --test live -- --ignored service_ --test-threads=1
```

For a changed `TMSCHEMA` reader, select `desktop_metadata` or `service_metadata`
with `--exact` and `--nocapture`. Look for `NOT CHECKED` or zero rows: a
passing test alone doesn't mean the model exercised that reader.
Keep the Discover sweep bounded (10,000 rows per rowset) and restrict
`MDSCHEMA_MEMBERS` to `[Measures]`. Without that restriction it can return
every distinct value of every column.

The separate service token renewal test runs until the current token expires,
which can take 90 minutes:

```powershell
cargo test --test live -- --ignored --exact outlives_its_first_token
```

### Trace tests: temporary server objects

These **create and delete server traces**. Run only with explicit permission
to trace the target. Traces can slow the engine and survive a crash. Read the
[cleanup instructions](docs/driver.md#engine-traces) first. Use the target
variables above and select just one:

```powershell
cargo test --test live -- --ignored --exact trace_local
cargo test --test live -- --ignored --exact trace_remote
cargo test --test live -- --ignored --exact trace_deadlines_remote
```

### View As: dedicated synthetic Desktop fixture only

Never run [tests/view_as.rs](tests/view_as.rs) on a shared model. Create two
calculated tables with no relationships:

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
No members are needed. Refresh the fixture and use its port only:

```powershell
$env:XMLA_RS_VIEW_AS_PORT = "12345"
cargo test --test view_as -- --include-ignored --test-threads=1
```
