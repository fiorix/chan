# chan-gateway-admin

Operator CLI for the chan gateway. Manages users, personal access tokens, OAuth and tenant sessions, durable devserver policy, feature flags, audit logs, live tunnels and the connected proxy fleet through the scoped HTTP admin contracts.

## Role in the system

Out-of-band admin surface. profile-service owns durable user data and aggregate auth history, identity-service owns OAuth sessions and the composite policy and access mutations, and devserver-control owns tenant-session and tunnel authority. The CLI has no database access and never sends one service's bearer to another destination. Rationale and contracts are in [`design.md`](design.md).

## Build

```bash
cargo build -p admin
```

## Install

From the workspace:

```bash
cargo install --path crates/admin
```

From a Debian package (built by `packaging/gateway/scripts/build-debs.sh`):

```bash
sudo apt install ./chan-gateway-admin_*.deb
```

## Env vars

| Name                        | Default                 | Notes                            |
|-----------------------------|-------------------------|----------------------------------|
| `CHAN_ADMIN_PROFILE_TOKEN`  | none                    | profile-service admin bearer     |
| `CHAN_ADMIN_IDENTITY_TOKEN` | none                    | identity-service admin bearer    |
| `CHAN_ADMIN_OPERATOR_TOKEN` | none                    | devserver-control operator bearer|
| `CHAN_ADMIN_PROFILE_URL`    | `http://127.0.0.1:7001` | profile-service                  |
| `CHAN_ADMIN_IDENTITY_URL`   | `http://127.0.0.1:7004` | identity internal admin listener |
| `CHAN_ADMIN_WORKSPACE_URL`  | `http://127.0.0.1:7003` | devserver-control                |

The URL defaults match the packaged listeners. `CHAN_ADMIN_IDENTITY_URL` names identity's internal listener (`7004`), where the admin tree lives; other layouts must override it with their internal address. Each bearer is scoped to one service and has a matching `--profile-token`, `--identity-token` or `--operator-token` flag; `--token` is an alias for `--operator-token` only. Every command requires the bearer of each service it touches; a missing or empty token fails closed before any request leaves the CLI.

## Commands

```text
chan-gateway-admin user list   [--blocked|--active] [--email PAT] [--username U] [--limit <n>] [--offset <n>]
chan-gateway-admin user get    <ident>
chan-gateway-admin user create --email <e> [--name <n>]
chan-gateway-admin user update <ident> [--name <n>]
chan-gateway-admin user change-email <ident> --email <e> [--yes]
chan-gateway-admin user rename <ident> <username>
chan-gateway-admin user delete <ident> [--yes]
chan-gateway-admin user block  <ident> [--reason <text>]
chan-gateway-admin user unblock <ident>
chan-gateway-admin user revoke-access <ident>
chan-gateway-admin user audit  <ident> [--limit <n>]
chan-gateway-admin user tokens <ident>

chan-gateway-admin token create <email> [--scope <s>]... [--label <l>] [--expires-days <n>]
chan-gateway-admin token list   <ident>
chan-gateway-admin token revoke <token-uuid>
chan-gateway-admin token audit  <token-uuid> [--limit <n>]

chan-gateway-admin tunnel ps    [--user <username>]
chan-gateway-admin tunnel kill  <user> <devserver-id>
chan-gateway-admin tunnel watch [--user <username>]

chan-gateway-admin proxy ps
chan-gateway-admin proxy watch

chan-gateway-admin flag list
chan-gateway-admin flag create    <key> [--default-on|--default-off] [--description <text>]
chan-gateway-admin flag delete    <key> [--yes]
chan-gateway-admin flag grant     <key> <ident> [--enabled|--disabled]
chan-gateway-admin flag revoke    <key> <ident>
chan-gateway-admin flag overrides <key>

chan-gateway-admin policy get <ident>
chan-gateway-admin policy set <ident> --enabled --max-connected-devservers <n>
chan-gateway-admin policy suspend <ident>
chan-gateway-admin policy resume <ident>

chan-gateway-admin session oauth ps [--user <ident>]
chan-gateway-admin session oauth revoke <session-uuid>
chan-gateway-admin session oauth revoke-user <ident>

chan-gateway-admin session tenant ps [--subject <ident>] [--owner <ident>] [--proxy <id>]
chan-gateway-admin session tenant watch [--subject <ident>] [--owner <ident>] [--proxy <id>]
chan-gateway-admin session tenant revoke <session-uuid>
chan-gateway-admin session tenant revoke-subject <ident>
chan-gateway-admin session tenant revoke-owner <ident>

chan-gateway-admin audit ps [--user <ident>] [--action <action>] [--since <rfc3339>] [--until <rfc3339>] [--limit <n>] [--offset <n>]

chan-gateway-admin fleet pause --drain
chan-gateway-admin fleet resume
chan-gateway-admin fleet status

chan-gateway-admin overview [--since <duration>]
```

`<ident>` resolves in this order: a uuid (exact); `oidc:<sub>`, the user linked to that subject at the gateway's OpenID Connect issuer; an email (exact, case-insensitive); a username (exact). A username is lowercase letters, digits and hyphens only, so it never holds the `:` of the prefix. Identity resolves `oidc:<sub>` (`GET /admin/v1/users/by-oidc-subject`), composing the stored subject from its configured issuer, so any command given one needs `CHAN_ADMIN_IDENTITY_TOKEN` too. A gateway without an issuer refuses it with exit code 2, and no linked user exits 3.

`user revoke-access` ends a user's live access and leaves them unblocked: identity's access-revoke composite (`POST /admin/v1/users/{id}/access/revoke`) revokes their tokens through profile, then their OAuth and tenant sessions, and evicts their tunnels. It needs both `CHAN_ADMIN_PROFILE_TOKEN` and `CHAN_ADMIN_IDENTITY_TOKEN`, like `user block`, and prints the same report; a partial drain exits 1 after printing what was cut. The user can sign in again, so to remove a member who signs in through an OpenID Connect issuer, remove them at the issuer, then run `user revoke-access oidc:<sub>`; `user block` is for keeping an account out.

`token create` is the only token command that talks to identity-service (`POST /admin/v1/tokens`); every other token command goes through profile-service. `--scope` defaults to `tunnel`; repeat it for several scopes. The minted secret prints exactly once and is never retrievable again.

`flag create` defaults the flag to off when neither `--default-on` nor `--default-off` is given. `tunnel kill` takes the full devserver id and forces one registration offline; the devserver peer is free to reconnect. `overview --since` takes an `s`, `m`, `h` or `d` duration and defaults to `24h`.

`policy suspend` preserves the stored limit. `policy resume` requires an existing policy. `fleet pause` requires `--drain` and always invokes the fleet-wide tenant-session and tunnel cuts.

`--json` is available on every command; the default is a plain ASCII table sized for an 80-column terminal. Data and durable partial reports go to stdout. Warnings and errors go to stderr.

## Exit codes

| Code | Meaning                                           |
|------|---------------------------------------------------|
| 0    | success                                           |
| 1    | upstream / network / config / partial-drain error |
| 2    | user input error (bad uuid, missing argument)     |
| 3    | not found (user / token id absent)                |

Shell wrappers can rely on these exact codes.

## Design rationale

See [`design.md`](design.md).
