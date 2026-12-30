# Command line

## `kiln-runtime`

```text
kiln-runtime [--dry-run] --config <kiln.toml> [--root <repository>]
kiln-runtime notify once [--dry-run] --config <kiln.toml> [--root <repository>]
kiln-runtime metrics --config <kiln.toml> [--root <repository>]
```

| Argument | Meaning |
| --- | --- |
| `--config` | Kiln's [configuration](configuration.md). |
| `--root` | The served repository's checkout; default `.`. A live merge or implement pass needs the main checkout, not a linked worktree. With a `[workspace]` the loops ignore it. |
| `--dry-run` | Write nothing to the tracker or GitHub (`git fetch` may still run). |

Reports go to stdout; progress and reasons go to stderr.

### The daemon

Runs the loops `kiln.toml` enables until it is stopped. See [Running the daemon](../guide/daemon.md).

| Exit | Meaning |
| --- | --- |
| 0 | Stopped by SIGTERM or Ctrl-C. |
| 1 | Another daemon already holds the database. |
| 2 | Refused to start: usage or configuration. |
| 70 | A pass ran past its deadline. |

### `notify once`

Sends the reminders for work items that have waited, as the plan loop's sweep and, for its own two
statuses, the feature loop's pass do. See
[Telling the person](../guide/delivery-line.md#telling-the-person-notify).

| Exit | Meaning |
| --- | --- |
| 0 | Finished. |
| 1 | A reminder failed. |
| 2 | Refused. |

### `metrics`

Computes the monthly figures and stores them for the workbench. See [Measuring the line](../guide/metrics.md).

| Exit | Meaning |
| --- | --- |
| 0 | Finished. |
| 1 | A read or the store failed. |
| 2 | Refused (configuration, token) or misused. |

## `kiln-workbench`

```text
kiln-workbench --config <kiln.toml>
```

Serves [the workbench](../guide/workbench.md) on 127.0.0.1. Exit 1 when it cannot start, 2 on wrong arguments.

## Sandbox image scripts

```sh
crates/kiln-runtime/sandbox/build-image.sh <main-checkout> <tag>
crates/kiln-runtime/sandbox/build-proxy-image.sh [--allow-dirty]
```

The first builds the toolchain image from the versions the served repository's checkout names. The second builds the
credential proxy's image from the checked-out commit of Kiln. See
[Setting up the sandboxes](../getting-started/installation.md#setting-up-the-sandboxes).

`kiln-runtime` also has internal commands that the daemon starts itself (the proxy in its container, and gate jobs); they
are not for running by hand.
