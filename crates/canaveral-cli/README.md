# Canaveral CLI

`canaveral` manages a running installation through the [public API](../../api/openapi.yaml).

The CLI and MCP tools currently support Linux and macOS. Their private file handling requires Unix permissions.

## Run locally

Build the client with `cargo build -p canaveral-cli --locked`. For a local
installation, [start the daemon](../canaverald/README.md#run-locally) first.

```sh
canaveral setup --credential-file /path/printed/by/serve --display-name "Local operator"
canaveral login <account-id-from-setup>
canaveral --output json status
```

Setup and login prompt for passwords without echo. For automation, pass
`--password-file` pointing to a user-only file. Keep the newly issued setup
credentials and project keys printed by provisioning commands private. Those
commands return the credential once. `login` saves the bearer token in a
user-only file and prints the session metadata. Use `--session-file` for
separate sign-ins, such as an operator and a tenant owner. To join under an
existing account, sign in and use `setup --accept` with the invitation token.
Use `org create --self-owner` to take the initial ownership grant directly.
As an operator, use `org replace-setup <organisation-id>` while `ownerSetup`
is `pending`. The command invalidates the previous credential and prints
the new one once in `setupCredential`. As an organisation owner, pass the
pending member ID as the second argument to replace that member's setup.
A session file belongs to the exact API origin that issued it.

`org` manages organisations and pending first-owner setup. `member
--organisation UUID` manages organisation members and lists setup audit
records. Add `--project UUID` for project membership operations. `project`
and `key` manage resources in their respective parent scopes. A project
key starts with an empty allowlist unless `key create --project-read` is used.
`show` returns the version for edits and deletions. Pass it to
`update --version` or `delete --version`. Use `--limit` and `--cursor` on
list commands to page through results.

| Exit code | Meaning |
| --- | --- |
| 0 | Success |
| 2 | Invalid input, configuration or local file error |
| 3 | Authentication or access denied |
| 4 | Resource absent or cursor expired |
| 5 | Conflict or failed version precondition |
| 6 | Rate limited |
| 7 | Network or server failure |

## API connection

For HTTPS, supply a PEM trust anchor with `--ca-cert` or
`CANAVERAL_CORE_CA_CERT`. The CLI's `--api` or `CANAVERAL_CORE_API` takes the
origin without the `/api/v1` path. To reach a loopback listener remotely, use
an SSH port forward.
