# Contributing

Thank you for helping. Canaveral is MIT licensed. Start with the
[getting started guide](docs/getting-started.md#contribute) and the
[technical guide](docs/project-guidance.md), which links the contract for each
area.

## Checks

Run the portable checks before opening a pull request:

```sh
npm --prefix coordination ci --ignore-scripts
npm --prefix coordination run typecheck
npm --prefix coordination run build
npm --prefix coordination test
cargo test --workspace --locked -j2
npm run check:no-python
npm run check:boundaries
```

`npm run check` runs the repository checks together. These checks do not prove
that a guest boots, native input works or owned resources are reclaimed.
Native experiments, signing, installation and deployment need explicit operator
authorization, and a passing fixture does not establish native acceptance; keep
acceptance gaps explicit in the contract you change.

## Component boundaries

`npm run check:boundaries` fails when the host, its modules, the controller or
the SDK import across a boundary. Shared code goes in
`coordination/src/protocol/`. The allowlist in `script/boundary-allowlist.json`
only shrinks. See [where new code goes](docs/component-boundaries.md#where-new-code-goes)
and [reading `check:boundaries` failures](docs/component-boundaries.md#reading-checkboundaries-failures).

## Pull requests

- Title the pull request as a [Conventional Commit](https://www.conventionalcommits.org/):
  `<type>: <summary>`, lowercase type (`feat`, `fix`, `docs`, `refactor`,
  `test`, `chore`, …), summary up to 72 characters. Pull requests are
  squash-merged, so the title becomes the commit subject.
- List wire changes (routes, fields, headers, error codes) and package export
  changes in the description, or say there are none
  ([compatibility and versioning](docs/component-boundaries.md#compatibility-and-versioning)).
- Update the contract document and the [error catalogue](docs/error-codes.md)
  with the code they describe; a repository test checks the catalogue against
  the source.
