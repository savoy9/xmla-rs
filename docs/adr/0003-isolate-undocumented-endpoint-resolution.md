# Isolate undocumented endpoint resolution

A workspace name does not lead straight to an XMLA address. Three calls are
needed first: list workspaces, swap the Entra token for a capacity token, and
resolve the capacity's cluster. We did not find them in the MS-SSAS specification;
they come from open-source clients and our own testing. Microsoft can change them
without notice, so they live in one module that takes a workspace, a model and a
token, and returns an address and a capacity token. Nothing outside that module
knows how the address was found.

## Consequences

- A Microsoft change should be a fix to one file.
- Offline tests can't detect such a change. An opt-in live test covers it and
  should run on a schedule once the repo has a test identity.
- The module sends tokens to hosts named in replies, so it checks each host
  against Microsoft's domains first.
- If the calls stop working for good, callers fall back to a .NET helper.
