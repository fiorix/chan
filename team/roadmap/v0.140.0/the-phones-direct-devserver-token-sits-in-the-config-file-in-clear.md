# The phone's direct devserver token sits in the config file in clear

Status: accepted for v0.138.0 by the owner on 2026-12-04 as a follow-up row from the phone lane ("Add the seven rows"); not started, and not built in this round's phone lane. Moved to v0.139.0 at the v0.138.0 GA on 2026-12-09, not started in v0.138.0. Moved to v0.140.0 by the owner on 2026-12-09, after the v0.138.0 GA, its state unchanged ("everything else moves to v0.140").

## What is asked

A direct devserver's bearer token is kept in the iOS Keychain or the Android Keystore, as the gateway PATs are, not in the app's config file.

## What exists today, by reading

- A devserver saved by address keeps its token in the phone app's config file (`mobile/common/src/config.rs`), in clear. Gateway PATs already live in the Keychain or Keystore.
- With direct connect (this round), that token is a live credential on the phone: it opens the devserver's workspaces and terminals.
- The devserver replaces its token at a cold start once it is 30 days old, and on `chan devserver rotate-token`, and the phone then holds a dead one. The phone lane's branch (`v0138/phone-landed`) names a rejected token at connect and with a launcher notice; the storage is this row.

## Acceptance

- Saving a direct row writes its token to the platform store and nothing secret to the config file; edit, clear and delete reach the store; an upgrade from a config-file token moves it once. Read on both platforms.

Next: design.
