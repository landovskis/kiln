# Running Kiln

## Run

```
kiln-runtime [--dry-run] --config <kiln.toml> [--root <repository>]
```

`kiln-runtime` is the daemon: it runs the loops that `kiln.toml` enables until it is stopped (see
[Running the daemon and the webhooks](daemon.md)). `--root` is the served repository's checkout
(default `.`, the current folder). `--dry-run` runs every configured loop in its own dry run, enabled or not. Exit codes:
0 stopped by SIGTERM or Ctrl-C, 1 another daemon already holds the database, 2 refused to start (usage, configuration),
70 a pass ran past its deadline.

Its only commands are run by hand beside the daemon: `kiln-runtime notify once` (see [The delivery line](delivery-line.md))
and `kiln-runtime metrics` (see [Measuring the line](metrics.md)).

## The loop switches

Each loop (intake, plan, implement, merge, deploy, ideate, feature and explore) is switched on by `enabled = true` in its own section
of `kiln.toml`. **Kiln does not read
`owners.json`**: setting an owner to `"skill"` there does not stop Kiln. To hand a loop back, set its
`enabled` to false and restart the daemon, between passes. The served repository's skills may still read the file, so
before enabling a loop here, make sure its skill stands down, or both will act. When upgrading, add `[deploy]
enabled = true` to keep deploying: without it the daemon skips the deploy loop.
Likewise add `[plan] enabled = true` beside `[intake] enabled = true` to keep planning: the intake pass no longer plans,
and without the plan loop a feasible work item waits in the working state unplanned.

## What it writes

Its own SQLite file, at `db_path` (its folder is created if missing), and what the enabled loops write to Linear, GitHub
and git. After a live run of a loop it also records where every issue is (the shadow pass), for the workbench. Nothing
reads that back to place an issue, so deleting the file changes no placement. The same pass gives each project Kiln has
not seen its row in `project_pauses`, which is read back (the [workbench](workbench.md#pausing-a-project) changes it): deleting the
file loses every change made there, and each project takes its value from `kiln.toml` again. With a
`[workspace]` (see [Products and repositories](products.md)) it first clones each paired repository that is
missing and fast-forwards the managed clones.

Kiln's own HTTPS clients (Linear, the deploy loop's site probe, SonarCloud) trust the built-in Mozilla list of roots.
Behind a proxy that re-signs HTTPS, set `SSL_CERT_FILE` to a PEM bundle that holds the proxy's root (and the public roots
you still need): its certificates then replace the built-in list, as OpenSSL reads that variable. A variable that names
no readable file, or a file with no certificate, leaves the built-in list. `git` and `gh` read their own settings.
The sandboxes' proxy, which calls the model provider, runs in a container that Kiln gives no such variable: it trusts the
built-in list.
