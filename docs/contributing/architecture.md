# Architecture

[The software design](../design.md) explains why Kiln is built this way. This page says where things are.

## Crates

| Crate | Role |
| --- | --- |
| `kiln-core` | What any loop is built from: tasks, gates and guards, the `Tracker`, `CodeHost`, `Sandbox` and `Provider` interfaces, placement (`place`), records and trust. No I/O. |
| `kiln-runtime` | The daemon: configuration, tracker, git, sandboxes, gates, the loops and their rules, the store. |
| `kiln-api` | The types the workbench's server and page share. |
| `kiln-workbench` | The `kiln-workbench` command: the HTTP API over Kiln's database, and the Leptos page it serves. |

```mermaid
flowchart TD
    runtime[kiln-runtime] --> core[kiln-core]
    runtime --> api[kiln-api]
    workbench[kiln-workbench] --> api
    runtime -- writes --> db[(SQLite)]
    workbench -- reads; writes pauses --> db
```

## `kiln-runtime/src`

One folder per feature. New code goes in the folder of the feature that owns it.

| Folder | Holds |
| --- | --- |
| `intake/` | The intake and plan loops and their rules. |
| `implement/` | The implement loop, the import of station commits, evidence. |
| `ideate/` | The ideate loop. |
| `feature/` | The feature loop: a request to a specification and its tasks. |
| `explore/` | The exploratory loop: a daily run, its crawl, exploring session, replay, duplicate check and filing. |
| `merge/` | The merge loop: preparing, batching, merging, SonarCloud. |
| `deploy/` | The deploy loop. |
| `notify/` | Telling and reminding the person. |
| `metrics/` | `kiln-runtime metrics`. |
| `daemon/` | The queue, scheduler, webhooks, shutdown. |
| `loops/` | The loops as plain functions the daemon calls. |
| `shadow/` | The pass that records where every work item is. |
| `gates/` | The factory's gates, and the sandbox branch code runs in. |
| `sandbox/` | The model stations' sandbox. |
| `proxy/` | The credential proxy. |
| `git/`, `linear/`, `store/`, `config/` | The adapters and settings. |
| `shared/` | What several features use. |

Each loop's **rules** are pure decisions with no I/O, in the loop's folder. The crate does not enforce it; keep to it.
A few tests start the test binary again and name a test by module path, so moving such a module means changing that
string.

Beside the source, `crates/kiln-runtime/sandbox/` holds the Dockerfiles, `provision.sh` and the OPA policy.

## `kiln-workbench/src`

| Folder | Holds |
| --- | --- |
| `command/` | The program's configuration and request handler. |
| `server/` | The API and its views. |
| `ui/` | The Leptos page, one folder per screen, compiled to WebAssembly. |

The page uses the [Forge design system](https://github.com/landovskis/design-system) (`kiln_ui`).
