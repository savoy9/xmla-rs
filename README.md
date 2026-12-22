# xmla-rs

A Rust driver for Power BI semantic models. It speaks XMLA directly, with no
.NET or Microsoft client library, and returns typed rows.

**Status:** early development. Connect and query comes first, followed by typed
metadata readers, long-running sessions and traces.

| Target | Support |
|---|---|
| Power BI service, on Premium, Fabric or Embedded capacity | Planned first |
| Local Power BI Desktop, on Windows | Planned first |
| Remote Analysis Services, MDX, model changes | Out of scope |

The driver returns rows, rowsets and events. It does not interpret DAX or
models; that belongs to the caller.

## Risks to know about

- Microsoft supports XMLA only through its own client libraries.
- Finding a workspace's address on the service takes three calls that we could
  not find in Microsoft's protocol specification. They can change without
  notice. See [ADR 3](docs/adr/0003-isolate-undocumented-endpoint-resolution.md).

## Development

```powershell
cargo fmt --check
cargo clippy --all-targets
cargo test
```

Contributor rules are in [AGENTS.md](AGENTS.md), and the reasons behind the main
choices are in [docs/adr](docs/adr).

## License

[MIT](LICENSE)
