# Your first run

A dry run reads the tracker and GitHub and prints what each loop would do. It writes nothing to Linear or GitHub, takes no
lock and runs no station (it may still run `git fetch`), so it is the safe way to check a new setup. A read-only Linear key is enough.

You need a finished [set-up](installation.md): `kiln.toml`, the token file and the factory folder.

## 1. Run dry

```sh
kiln-runtime --dry-run --config ~/.config/kiln/kiln.toml --root /path/to/served-repository
```

A dry run runs every configured loop, enabled or not, and keeps running until you stop it with Ctrl-C. A configuration
problem ends it at once with exit code 2 and every problem found.

A dry run does not check the loops' switches or `[sandbox]`. A live daemon does, and says at start-up which loops it does
not run and why.

## 2. Switch on one loop

In `kiln.toml`:

```toml
[intake]
enabled = true
```

Make sure the older Claude Code skill for that loop is not running as well, or both will act. Then start the daemon
without `--dry-run`, and watch the first pass:

```sh
kiln-runtime --config ~/.config/kiln/kiln.toml --root /path/to/served-repository
```

To switch a loop off again, set `enabled = false` and restart the daemon, between passes.

## 3. Watch it

```sh
kiln-workbench --config ~/.config/kiln/kiln.toml
```

Open `http://127.0.0.1:<port>/`, with the `port` of `[workbench]`. See [The workbench](../guide/workbench.md).

## Next

- Switch on the other loops one at a time: see [Running the daemon](../guide/daemon.md#set-up-in-order), which also sets
  up the webhooks.
- Read [the delivery line](../guide/delivery-line.md) to learn what you are asked to approve.
