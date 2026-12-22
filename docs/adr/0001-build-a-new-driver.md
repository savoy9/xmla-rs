# Build a new driver

DAX tools for coding agents need queries, metadata and traces from the Power BI
service and local Desktop, from Rust. We are building our own driver instead of
joining an existing one, because the driver is part of the toolchain we want to
own. A prototype matched ADOMD.NET on about 247,000 values, apart from dates that
ADOMD.NET rounds to whole milliseconds.

## Considered options

- **Join an existing Rust project.** `streamline-studio` is days old and MS-PL.
  `xmla-ssas-rs` is MPL-2.0 and covers TCP with a user name and password only.
- **Wrap ADOMD.NET in a helper process.** Microsoft maintains the protocol, but
  every user then needs .NET and a second process. It remains the fallback if a
  service change breaks us.
- **The REST query API.** It has no traces and no local Desktop.

## Consequences

- Microsoft supports XMLA only through its own libraries, so we get no help when
  behaviour changes.
- We test against ADOMD.NET. It stays a test tool and never ships.
