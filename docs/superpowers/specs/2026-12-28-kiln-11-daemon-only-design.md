# KILN-11: `kiln-runtime` runs the daemon only

## Intent

`kiln-runtime` starts the daemon and has no commands. The daemon is the one way the loops run.

## The command line

```
kiln-runtime [--dry-run] --config <kiln.toml> [--root <repository>]
```

The word `daemon` goes too: `kiln-runtime daemon ...` is refused as an unexpected argument. Exit codes stay as the
daemon's are today (0, 1, 2).

Two entry points stay, because Kiln runs them itself and no person does. Neither is listed in the usage text:

- `gate-sandbox run`: the code flow starts the running binary again for each gate.
- `proxy`: the command of the proxy container the daemon creates.

## Approaches

- **Hidden internal entry points (picked).** One binary and one proxy image, as now.
- **Separate binaries for the gate and the proxy.** `kiln-runtime` would be only the daemon, but the daemon would have to
  find the gate binary, and two builds would have to be kept at the same version.

## Removed

- `daemon status`, `daemon check`
- `intake once`, `plan once`, `ideate once`, `implement once`, `merge once`, `deploy once`
- `shadow once`, `shadow compare`, `station run triage`, `triage compare`
- `merge clear`, with no replacement

Code and tests that only these use are deleted. What the daemon calls stays, including the loops' dry-run modes and the
shadow pass that records where every issue is. Coverage of behaviour the daemon keeps must not be lost: a test that
reaches such behaviour through a removed command is rewritten against the function the daemon calls.

## Clearing a stopped merge batch

The person edits Kiln's database (`db_path`):

```sh
sqlite3 <db_path> "UPDATE merge_stops SET cleared_at = unixepoch() WHERE cleared_at IS NULL AND repo = '<owner/name>';"
```

The merge loop's two "blocked by an open stop" messages, the workbench's overview link and `docs/coordinator.md` say so
in place of `kiln-runtime merge clear`. A test runs that statement against a store with an open stop, so that a schema
change cannot silently break the instruction.

## Documentation and examples

- `docs/coordinator.md`: remove the commands and their procedures (including the crontab lines) and describe the daemon.
- `deploy/`: delete the deploy, implement, intake and merge launchd examples; drop `daemon` from the daemon's; correct
  the comments in `kiln.example.toml`.
- `crates/kiln-runtime/CLAUDE.md` and module comments that name removed commands.

## What is lost

- Running ideation, or one issue or project, on demand.
- A dry run of a single loop (`--dry-run` runs every loop).
- `daemon check`'s report of what is still to set up, and `daemon status`'s text view.
- Comparing Kiln's view with the factory's status table.

## Upgrading

An installed daemon launchd file passes `daemon` and must be edited before the new binary runs. Installed launchd or
cron entries for the `once` commands must be removed.

## Done when

The usage text is the one line above, every removed command is refused, `just check` passes, and nothing outside
`docs/superpowers/` names a removed command.
