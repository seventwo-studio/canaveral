# canaveral-capability

Versioned target contracts and validation for the nine capabilities.
This library has no I/O or runtime dependency. Implement `Target` and expose
the supported operations and limits through `Advertisement`. The async
`conformance::Harness` can drive an adapter through any client transport.

See the [capability contract](../../docs/core/capabilities.md) and the wire
examples under `tests/fixtures`.
