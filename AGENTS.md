# Working on xmla-rs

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
- A blank is a missing element. An empty string is an empty element.
- When a later `EVALUATE` fails, the results before it are still in the reply.
