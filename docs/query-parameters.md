# DAX query parameters

Use `@name` in the statement and `name` in `bind`. You can read the statement
from a file and reuse it with different values:

```rust
use xmla_rs::{Connection, Query, Value};

fn run(connection: &mut Connection, dax: &str) -> xmla_rs::Result<()> {
    // dax: EVALUATE ROW("Amount", @amount, "Label", @label)
    let query = Query::new(dax)
        .bind("amount", Value::Integer(42))
        .bind("label", Value::Text("A & B".into()));
    let result = connection.query(query)?;
    assert_eq!(result.rowsets[0].rows.len(), 1);
    Ok(())
}
```

`query_stream`, `query_with_activity`, `query_stream_with_activity`, `query_arrow`,
`query_arrow_stream` and `query_arrow_stream_with_activity`
take the same `Query`. Bindings belong to one call, not to the session.
Retries resend the same request. A string or a `Query` with no bindings
sends no `Parameters` element.

The driver escapes XML but never rewrites the statement, looks for `@` tokens,
or checks whether a name is used. Only pass trusted statements. `Query`'s
`Debug` output omits both text and bindings. For bound queries the driver
withholds engine message text, including warnings, but retains error codes
and source locations. **Values, results (including earlier results on error)
and trace fields are still private data.**

## What Power BI received

On both Desktop and the service, we ran `EVALUATE ROW("x", @p)` with
different XMLA values and checked the type and value of the returned cell.
We also checked `ISBLANK(@p)` to distinguish a blank from empty text.

| Rust `Value` | XMLA `Value` type | Power BI result |
|---|---|---|
| `Text` | `xsd:string` | Text, including `""` |
| `Integer` | `xsd:long` | Whole number, including integers beyond the exact range of a double |
| `Decimal` | `xsd:decimal` | Fixed decimal (currency) |
| `Double` | `xsd:double` | Decimal number (floating point) |
| `Boolean` | `xsd:boolean` | True/false |
| `DateTime` | `xsd:dateTime` | Date/time without a time zone |
| `Blank` | `xsi:nil="true"` with **no** `xsi:type` | Blank |

An untyped empty `Value` gave empty text, not blank. Adding `xsd:string`
to the nil value also gave empty text.

The driver returns `Error::InvalidInput` before sending:

- Names or text containing characters XML 1.0 cannot represent.
- Currency that cannot be stored exactly as a signed 64-bit count of
  ten-thousandths. Extra trailing zeroes are fine.
- Nonfinite doubles and negative zero. The engine lost the sign of zero.
- Dates outside 0100-01-02 through 9999-12-31, leap seconds and times that
  aren't multiples of 10 ms. Desktop clamped early dates and rounded `.001`
  to zero. A Power BI tick is 1/300 second; 10 ms is the smallest interval
  that is both a whole number of ticks and a whole number of nanoseconds.
- Binary, XML or table values. Neither engine accepted a list of child
  elements or a two-row XMLA rowset as a DAX parameter (`0xC10F0007`).
  A text value containing a list is still text.

Both engines matched `@P` to `p`. A missing binding produced `0xC10E0004`;
an unused binding produced `0xC13A004B`, even when another binding was used.
Supplying both `p` and `P` for one `@p` also produced `0xC13A004B`.
These are observations, not checks the driver promises to perform.

## What XMLA specifies

The [Execute schema](https://learn.microsoft.com/en-us/openspecs/sql_server_protocols/ms-ssas/d4fc7522-6b6a-4716-b90b-61d39843911d)
puts the optional [Parameters collection](https://learn.microsoft.com/en-us/analysis-services/xmla/xml-elements-properties/parameters-element-xmla)
after `Command` and `Properties`. Each [ExecuteParameter](https://learn.microsoft.com/en-us/openspecs/sql_server_protocols/ms-ssas/18464f0e-5daa-46f8-bd17-b38ecb8a33bb)
has a `Name` and a `Value`. The [Value element](https://learn.microsoft.com/en-us/analysis-services/xmla/xml-elements-properties/value-element-parameter-xmla)
can carry a simple XML type or a rowset. This covers commands other than DAX,
including `Process`.

[AdomdCommand.Parameters](https://learn.microsoft.com/en-us/dotnet/api/microsoft.analysisservices.adomdclient.adomdcommand.parameters)
is the corresponding collection in Microsoft's .NET client. Neither its
[object-valued parameter](https://learn.microsoft.com/en-us/dotnet/api/microsoft.analysisservices.adomdclient.adomdparameter.value)
nor the XMLA schema tells you which types a DAX expression will see.
The [DAX query guide](https://learn.microsoft.com/en-us/dax/dax-queries#parameters-in-dax-queries)
says all parameters are text and both missing and unused parameters are errors.
The name errors agreed with our tests, but the text-only statement did not:
explicit `xsi:type` annotations preserved the scalar types above.
