# Contributing

Thank you for helping. Canaveral is MIT licensed. Start with the
[getting started guide](docs/getting-started.md#contribute) and the
[technical guide](docs/project-guidance.md), which links the contract for each
area.

## Checks

Install the Git hooks once per clone:

```sh
npm run hooks
```

They take under a second. `commit-msg` applies the same rules as the PR message
check, and `pre-commit` checks only the staged files for whitespace errors and
conflict markers, files over 5 MiB, Python sources, Rust formatting, workflow
lint and component boundaries. A missing `rustfmt` or `actionlint` is skipped
with a note. Builds, lints and tests stay in CI.

Before you push, run the checks for what you changed. CI runs everything on
every pull request, so a full local run is rarely worth its time.

| You changed | Run |
| --- | --- |
| A Rust crate | `cargo clippy -p <crate> --all-targets --locked -- -D warnings` and `cargo test -p <crate> --locked` |
| `coordination/` | `npm --prefix coordination run typecheck`, then the [focused tests](docs/getting-started.md#run-focused-coordination-tests) for that area |
| `dashboard/` | `npm --prefix dashboard run typecheck`, `npm --prefix dashboard test`, then `npm --prefix dashboard run build` and commit `canaveral/web` with the source |
| `script/` | `npm run test:tools` |
| `.github/workflows/` | `actionlint` |
| Documentation only | Nothing beyond the hooks |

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

## Commits and pull requests

- **One change per pull request.** Leave out unrelated fixes, refactors and
  reformatting of code you did not change; open another pull request for them.
  Before pushing, read `git diff origin/main...HEAD --stat` and remove anything
  you did not mean to include: build output, logs, local state, debug code.
- **Every commit message is a [Conventional Commit](https://www.conventionalcommits.org/)**,
  not only the title: `<type>: <summary>` or `<type>(<scope>): <summary>`,
  lowercase type, summary up to 72 characters, a blank line before any body.
  The PR message check reads every commit, and the hook applies the same rules.
- **Title.** Pull requests are squash-merged, so the title becomes the commit
  subject, and GitHub appends ` (#123)`. Keep the summary to about 64
  characters.
- **Never rewrite pushed history.** To update a branch, merge its base with a
  conventional message: `git merge origin/main -m "chore: merge main into <branch>"`.
  Git's default `Merge branch …` message fails the PR message check.
- **Push when the focused checks pass, not after every commit.** Each push
  restarts about 40 CI jobs on Linux, macOS and Windows. Work in a draft pull
  request, and read a failed job's log before pushing a fix or rerunning it;
  a flaky test is a bug to report, not a retry. Do not use `[skip ci]`:
  `ci-required` would never report and the pull request could not merge.
- **Description.** Follow the template: what changed, wire changes (routes,
  fields, headers, error codes) and package export changes or "None"
  ([compatibility and versioning](docs/component-boundaries.md#compatibility-and-versioning)),
  the checks you ran, and what is not verified.
- Update the contract document and the [error catalogue](docs/error-codes.md)
  with the code they describe; a repository test checks the catalogue against
  the source.
