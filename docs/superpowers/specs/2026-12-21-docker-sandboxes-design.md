# Docker sandboxes, a credential proxy with OPA, and a shared Postgres

Date: 2026-12-21. Status: draft, reviewed by a builder check; for the owner's approval.

## Intent

Kiln runs every station and every gate in an `sbx` sandbox: a microVM with its own kernel and a fixed memory ceiling. A
sandbox must be sized for the worst build it may run (8 GB today), and its memory is not shared with any other sandbox.
On the coordinator's machine this caps how many gates and stations run at once, and even 8 GB is not enough for the served
repository's heaviest build (the test build of its largest crate peaked at 6 to 8.5 GB, and at 4 parallel jobs it was
killed for memory at 8 GB and at 12 GB).

The owner wants more work in parallel on the same machine. Containers share one memory pool, so a build takes memory only
while it needs it, and peaks that do not coincide fit side by side. The move also replaces the per-sandbox Postgres with one
shared development Postgres, and takes the model credential out of every sandbox: a credential proxy holds it, and OPA
policies decide every request a sandbox makes to the outside.

## Goals

- Gates, evidence captures and every model station (read-only and provisioned) run in Docker containers instead of `sbx`
  sandboxes, behind kiln-core's existing `Sandbox` trait.
- More of them run at once within the same memory: one pool (Docker Desktop's VM), with a memory limit per container as a
  backstop rather than a reservation.
- No container holds the model credential. A credential proxy holds an Anthropic **API key** and adds it to requests to the
  provider.
- Every request from a container to the outside goes through that proxy, and a real OPA server decides it. A policy can
  judge **who is asking** (work item, role, station or gate, container) and **what is asked** (network, host, method, path)
  and the caller's **usage** so far (requests and tokens), so quotas are plain policy.
- One shared Postgres server. Each work item gets its own database role on it, and each sandbox a fresh database owned by
  that role.
- The boundaries Kiln keeps today still hold: branch code runs only in a sandbox, as a restricted user; a gate's network is
  closed before branch code runs; no code-host or tracker credential enters a sandbox; what leaves a sandbox is checked.

## Non-goals

- Changing what a gate or a station does, or the order of its steps. Only where they run and how they reach the outside
  change.
- Remote or cloud execution. Containers run on the coordinator's Docker.
- Keeping `sbx` as a second, selectable backend. It is replaced (see "Cut-over").
- Using the Claude subscription sign-in through the proxy. The proxy holds an API key; `kiln login claude` and the copy of
  the sign-in into sandboxes go away.

## Anti-goals (a failure even if it works)

- A container that can reach any host the policy did not allow, by any route (DNS, IPv6, the host's gateway, another
  work item's container).
- A container that can read the API key, or a request that reaches the provider with a key the container chose.
- A gate whose branch code runs while it can still reach a registry or the provider.
- One work item reading or changing another's data in Postgres.
- A policy decision that cannot be traced afterwards: every decision is in OPA's decision log.

## Constraints

- **Docker Desktop's VM is the pool.** It has 8 GB and 8 CPUs today. The owner raises it once (about 20 to 24 GB of the
  machine's 36 GB was discussed); that setting is the owner's, not Kiln's. `heavy_limit` still bounds how many heavy steps
  run at once.
- **Containers share the Docker VM's kernel.** The VM still separates them from the host machine, but not from each other
  as `sbx`'s microVMs did. The hardening below, the closed networks and the proxy are what keep one work item from another.
- **Kiln has no async runtime.** Its HTTP libraries are `ureq` (client) and `tiny_http` (server). The proxy is built with
  threads.
- **The served repository's server tests use `#[sqlx::test]`**, which creates a database per test (named
  `_sqlx_test_...`, not by work item), so a work item's role must be allowed to create databases.
- **Postgres 18** (the served repository's `just db` uses `postgres:18`). Since Postgres 15, only a database's owner can
  create objects in its `public` schema, and objects are not readable by other roles unless granted.
- **Public repository.** Policies, tests and examples use made-up work items and hosts.

## Approaches considered

**Where the work runs**

1. **Gates and stations both in containers, with a credential proxy (picked).** Frees the most memory, since the
   provisioned stations run the same heavy builds as the gates. The isolation lost by sharing a kernel is answered by
   taking the credential out of the containers altogether.
2. Only gates in containers, stations in `sbx`. Keeps the strongest boundary around the credential, but stations would still
   hold 8 GB each. Not picked once the credential proxy removed the reason for it.

**The proxy**

1. **Kiln's own proxy in Rust, asking a real OPA server (picked).** The proxy does the networking and adds the key; an
   official OPA container decides. Full Rego, `opa test` for the policies, OPA's decision logs as the audit trail. One more
   small container and a local call per request.
2. Kiln's own proxy evaluating Rego in-process (the `regorus` crate). One container, but not OPA: no decision logs or
   bundles, and some builtins missing.
3. Envoy with OPA's Envoy plugin. No proxy code, but caller identity and usage counting live in Envoy configuration that
   Kiln's tests cannot easily prove.
4. Squid and nginx: dropped, neither consults OPA without extra work. A proxy per sandbox: dropped, it spends the memory
   this change is meant to save.

**The credential**

1. **An Anthropic API key (picked).** Does not expire; the proxy replaces one header. Claude Code supports a gateway through
   `ANTHROPIC_BASE_URL`.
2. The subscription sign-in. An OAuth token that expires and must be refreshed and presented as Claude Code presents it;
   not known to be supported through a proxy.

**Postgres**

1. **One shared server, one role per work item, a fresh database per sandbox (picked).** Least memory; ownership keeps the
   data apart, and every sandbox starts clean.
2. A small Postgres container per work item on its own network. Cleanest separation, more containers to start and remove.

## Design

### Containers

The Docker backend is a new implementation of kiln-core's `Sandbox` trait (`create`, `set_network`, `exec`,
`exec_shielded`, `remove`, `list_named`, `put_file`, `get_file`), beside `Sbx` in `crates/kiln-runtime/src/sandbox/`, and
replaces it wherever `Sbx::new` is called today (`main.rs`, `gates/sandbox.rs`, `implement/cmd.rs`, `loops/work.rs`,
`loops/ideate.rs`, the self-check).

- **Image.** The toolchain image (`crates/kiln-runtime/sandbox/Dockerfile`) is built from a plain base instead of
  `sbx/claude`, with Claude Code installed in it, so stations and gates share one image. It keeps the toolchain, the pinned
  tools and Chromium. It drops the `postgresql` server (the client stays). `rustdoc` must be on the restricted user's
  `PATH`: today the image links `rustc`, `cargo` and the other tools into `/usr/local/bin` but not `rustdoc`, so `cargo test`
  fails at the doc tests.
- **Create.** `docker create` with the image, a name with Kiln's prefix (the stale sweep and `list_named` keep working by
  name), labels for the work item and the role, `--memory` from the configuration as a ceiling, `--cpus`, and these
  hardening flags: `--cap-drop ALL`, `--security-opt no-new-privileges`, `--pids-limit`, no `--privileged`, no host
  namespaces, no Docker socket. The clone is made inside the container as today; a worktree's sandbox gets the worktree and
  the repository's git directory as read-only bind mounts, as `sbx` mounts them now, and the existing read-only mounts (the
  main checkout, the tiles) become read-only bind mounts.
- **Exec.** `docker exec --user <uid>` with the allow-listed environment Kiln builds today, so `ExecUser::Root` and
  `ExecUser::Uid` keep their meaning. Interruption and timeouts behave as they do with `sbx exec`.
- **Files.** `put_file` and `get_file` use `docker cp` (or an exec that streams the bytes), with the size limit `get_file`
  has today.
- **Root's setup.** Root still runs the setup steps (the user, the clone's owner, the gitconfig) and the provisioning
  script. Capabilities that setup needs and the restricted user must not have are the builder's to work out; the restricted
  user's commands run with none.

### Networks

*(Decided by the owner in review: one network per work item.)* Each work item gets its own internal Docker network
(`docker network create --internal`, a name built from the work item), with no route out. Only that work item's containers
are on it, plus `kiln-proxy` and `kiln-postgres`, which join every work item's network. A container with no work item (a
read-only station such as ideate) gets a network of its own. Branch code in one work item's container therefore cannot reach
another work item's containers at all. Kiln has at most about ten work items and PRs open at once, well within Docker's
network limits. The network is created with the work item's first container and removed when its last container goes.

What a container may reach is no longer set by which network it is on but by its **network state**, which Kiln keeps in the
container's registration with the proxy, and which the policy reads as `request.state`:

| State (`Network`) | What the proxy lets the container do |
| --- | --- |
| `Registries` | tunnel to the package registries, as policy allows |
| `Provider` | send requests to the provider's API, with the key added, as policy allows |
| `None` | nothing: every request to the proxy is refused without asking OPA |

`set_network` becomes updating that state with the proxy. A sandbox that needs no Postgres is also disconnected from its
network for `None`, so it reaches nothing. A gate is moved to `None` before any branch code runs and never has `Provider`.
Postgres stays reachable on the work item's network in every state, behind its own password check.

As today, each change is proved afterwards: the sandbox is asked to reach a registry, the provider and an unlisted host, and
every one that must be refused is refused, or the step is refused. Containers get no DNS for outside names (the proxy
resolves names), and IPv6 is off on these networks.

**What this leaves:** containers of the *same* work item can reach each other (a gate could connect to a port its own
work item's station is listening on), and a gate in state `None` relies on the proxy, not the network, to refuse it the
outside. The live tests prove both refusals.

### The credential proxy

A `kiln-runtime proxy` command, run in its own long-lived container (`kiln-proxy`) on every work item's network and on one
network with a route out. It holds the API key, read from a 0600 secret file as Kiln reads its other secrets, and passes it to
nothing.

- **A `CONNECT` tunnel, for a container in state `Registries`.** The client asks to tunnel to `host:443`; the proxy asks OPA; on allow it
  opens the connection and relays bytes without terminating TLS (it sees the host, not the path). Tools inside use it
  through `HTTPS_PROXY` (cargo, npm and git honour it).
- **A forwarding endpoint, for a container in state `Provider`.** Claude Code in the container is pointed at it with `ANTHROPIC_BASE_URL` and
  a placeholder key. The proxy receives plain HTTP inside the internal network, asks OPA with the method and path, removes
  the caller's auth headers, adds `x-api-key: <key>`, sends the request over TLS to the provider, and streams the response
  back unchanged (server-sent events included). It counts the tokens the response reports, per caller.
- **Who is asking.** *(Builder's call, settled in review.)* `SandboxSpec` gains a `caller` field (work item if any, role,
  station or gate), so the Docker backend can label the container and register it; every caller of `SandboxSpec` and the
  fakes change with it. A read-only station with no work item (ideate, triage from the backlog) registers with no work item,
  and policy treats that as its own case. When Kiln creates a container it registers it with the proxy (container, address on each network,
  work item, role, station or gate) over a channel only Kiln can reach, and removes it when the container goes. The proxy
  names the caller by the source address of the connection on that network. Nothing a container sends names the caller.
  A request from an unregistered address is refused without asking OPA.
- **Usage.** *(Builder's call, settled in review.)* The proxy keeps counts (requests, and tokens for the provider, per hour
  and per day) both per container and per work item summed across its containers, and passes both in. OPA keeps no state.
  The counts are written to the proxy's own volume so a restart or upgrade does not reset them. Registrations are not kept:
  after the proxy restarts, the daemon registers every running Kiln container again before it starts new work, and a
  container it cannot account for is removed by the stale sweep.
- **When OPA is down or slow,** the proxy refuses (fail closed) and says so in its log.

### OPA

An official OPA container (`kiln-opa`), reachable only by the proxy, with the policies mounted read-only from a directory in
Kiln's configuration. The proxy queries one decision (for example `data.kiln.allow`, returning `allow` and a `reason`) with
an input like:

```json
{
  "caller":  { "work_item": "WI-12", "role": "station", "station": "implement", "container": "kiln-..." },
  "request": { "state": "Provider", "host": "api.anthropic.com", "port": 443, "method": "POST", "path": "/v1/messages" },
  "usage":   { "requests_this_hour": 212, "tokens_today": 1830000 }
}
```

For a `CONNECT` tunnel, `method` is `CONNECT` and there is no path. OPA's decision log records every decision. Kiln ships a
default policy that reproduces today's rules (registries during the fetch, the provider for model stations, nothing else),
with `opa test` tests for it; the owner edits or extends it.

### Postgres

One long-lived `postgres:18` container (`kiln-postgres`) on every work item's network, with its data on a named volume. Kiln holds its
administrator password in a 0600 secret file and never passes it into a sandbox.

- **Per work item,** before the first sandbox that needs it: a role (`LOGIN`, `CREATEDB`, not superuser, no `CREATEROLE`,
  a connection limit, a statement timeout, a password Kiln generates). The role is kept until the work item is done.
- **Per sandbox, a fresh database.** *(Decided by the owner in review.)* Each sandbox that needs Postgres gets a new, empty
  database owned by its work item's role, created when the sandbox is made and dropped when it is removed, so every gate
  and station starts clean, as today. The sandbox gets a `DATABASE_URL` for the role and that database, as provisioning
  prints one today. A station and a gate of the same work item that run at the same time each have their own database.
- **Kept apart by ownership.** Any role may connect to any database by default, and databases made later by
  `#[sqlx::test]` cannot be excluded in advance. Other roles can see a database exists and connect to it, but cannot read or
  change its objects. One work item can still use up connections, disk or CPU; the connection limit bounds
  that. The statement timeout does not: it is only a default, which a role can lift.
- **When the work item is done** *(builder's call, settled in review)*: when its PR is merged, or its issue is closed or
  cancelled, or Kiln removes its worktree, Kiln drops every database the role still owns (a sandbox's database that was not
  dropped, leftover `_sqlx_test_...` databases), then the role. A work item that is handed back keeps its role, since it may
  come back. The stale
  sweep drops a role whose work item has no worktree and no open PR.
- `provision.sh` stops starting a Postgres inside the sandbox.

### What goes away

- `sbx` create, exec, cp, policy and listing (`crates/kiln-runtime/src/sandbox/mod.rs`, `net.rs`), and the `sbx`
  self-check of the policy.
- The copy of the Claude sign-in into a sandbox (`.credentials.json`, `.claude.json`) and `kiln login claude`. The
  credential scan of a station's answer and bundle stays, scanning for the API key's values, as a second check.
- The per-sandbox Postgres in `provision.sh`.
- The design's "known residual risk": branch code can no longer read the provider credential. What remains is that branch
  code inside a model station can send requests through the proxy while it runs, within what policy and the quotas allow.

### The long-lived containers

*(Builder's call, settled in review.)* The daemon owns `kiln-proxy`, `kiln-opa` and `kiln-postgres`: at startup, and before
each pass, it makes sure each exists, runs, and is the version it expects (by image tag and a label), and recreates one that
is not, before any sandbox is made. The proxy's image holds a Linux build of `kiln-runtime`, built by a script beside
`build-image.sh` from the same commit as the daemon, and its tag carries that commit, so the proxy and the coordinator agree
on the registration protocol and the policy input. Postgres keeps its data volume across recreation; the proxy keeps its
usage volume. A rollback to the `sbx` binary leaves these three containers running unused; removing them is a manual step
the rollback notes name.

### Configuration

New settings, all in `kiln.toml` (names are the builder's call): the image tag; the API key file; the OPA policy directory;
the Postgres administrator password file and the per-role connection limit and statement timeout; per-container `memory`
and `cpus` (existing settings keep their meaning, as ceilings). `registries` moves from `[implement.gate_sandbox]` into the
default policy's data.

### Cut-over

`sbx` is replaced, not kept beside Docker. The change is built behind the `Sandbox` trait, proved with the real Docker in
ignored live tests (as `sandbox/mod.rs` proves `sbx` today), and switched in one release. Rolling back is redeploying the
previous Kiln binary, which still uses `sbx`.

### Proving it

- Unit tests with the fake sandboxes that exist today, for the new argument vectors, the network transitions and the proxy's
  decisions (with a fake OPA).
- `opa test` for the default policy.
- Ignored live tests against real Docker: a container in state `Registries` reaches an allowed registry and is refused an
  unlisted host; in state `None` it reaches nothing through the proxy, nor the Docker host's gateway; in state `Provider` it
  reaches the provider only through the proxy and never sees the key; a container of one work item cannot open any
  connection to another work item's container; two work items' roles cannot read each other's tables.
- One real gate and one real station run end to end before the cut-over.

## Decided by the owner

- Gates and stations both move to Docker containers.
- A credential proxy holds the model credential; it is an Anthropic API key.
- The proxy is Kiln's own, in Rust, and asks a real OPA server.
- Policies judge both who is asking and what is asked, with usage passed in for quotas.
- One shared Postgres server, one role per work item.
- One Docker network per work item, so work items cannot reach each other's containers.
- A fresh database per sandbox, owned by its work item's role and dropped with the sandbox.

## Left to the builder

- The proxy's internals (threads, connection limits, timeouts), the registration channel between Kiln and the proxy, and
  how the proxy reaches the outside.
- The exact names of networks, containers, labels, configuration keys and the policy's decision path.
- How root's setup steps run under the hardening flags.
- Whether builds in a container set `CARGO_BUILD_JOBS` or a lighter debug profile; the measurements above say the served
  repository's largest crate needs 6 to 8.5 GB for its test build alone.
- The order of the work, within the cut-over rule above.
