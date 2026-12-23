# Decode binary XML in the driver

We implement the [MS-SSAS binary reply format](https://learn.microsoft.com/en-us/openspecs/sql_server_protocols/ms-ssas/2b2a5c94-769e-4039-bef8-4fdbeaa14ecc)
from [MS-BINXML](https://learn.microsoft.com/en-us/openspecs/sql_server_protocols/ms-binxml/da2aa6cf-ed06-430c-b0a1-cc7b7ca5712b).
The MIT crate `ms-binxml` 0.1.0 built a tree, lost currency precision through a
double and returned dates as hex in our prototype. We need exact, typed cells
as rows arrive, without constructing a second XML document or requiring .NET.

Both formats share the SOAP, schema, rowset and error reader. Binary tokens
describe storage, not a replacement for the column type. We accept a subset
of version 1 and fail on unsupported tokens instead of guessing or sending
the request again. Compressed text stays the default while binary coverage
across engines is limited.
