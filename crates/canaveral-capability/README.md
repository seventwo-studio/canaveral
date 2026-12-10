# canaveral-capability

Versioned target contracts and validation for the nine capabilities and
their 38 operations.
This library has no I/O or runtime dependency. Implement `Target` and expose
the supported operations and limits through `Advertisement`. The async
`conformance::Harness` can drive an adapter through any client transport;
`conformance::Workspace` lets the suite change the workspace behind the
adapter's back to check the file boundary.

See the [capability contract](../../docs/core/capabilities.md) and the wire
examples under `tests/fixtures`.
