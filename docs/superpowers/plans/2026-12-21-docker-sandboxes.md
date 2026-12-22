# Docker sandboxes, credential proxy with OPA, shared Postgres: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Run every Kiln gate and station in a hardened Docker container on its work item's own network, with a Rust
credential proxy that asks a real OPA server about every outbound request and holds the only copy of the Anthropic API key,
and one shared Postgres with a role per work item and a fresh database per sandbox, replacing `sbx`.

**Architecture:** A new `Docker` implementation of kiln-core's `Sandbox` trait replaces `Sbx` at its six call sites. A
`kiln-runtime proxy` command (new module `proxy/`) runs in a long-lived `kiln-proxy` container beside `kiln-opa` and
`kiln-postgres`; the daemon keeps the three running (`sandbox/infra.rs`). A container's network state (`Registries`,
`Provider`, `None`) lives in its registration with the proxy, set through a loopback admin API with a bearer token.

**Tech Stack:** Rust 2024 (sync, threads, `std::net`), `ureq` 3.5.2, `httparse` 1.10.1 (new), `hmac` 0.13.0 and `sha2`
0.11.3 (moved from dev-dependencies), Docker CLI, `openpolicyagent/opa:1.23.3`, `postgres:18.7`, `debian:trixie-slim`,
Claude Code (npm `@anthropic-ai/claude-code`, latest at build time).

**Spec:** `docs/superpowers/specs/2026-12-21-docker-sandboxes-design.md`

## Global Constraints

- The repository is public: tests, fixtures, policies and commit text use made-up work items (`WI-12`) and hosts, never the
  served product's names, and no personal details.
- Checks before every commit: `just format-check`, `just lint` (warnings are errors), `just test`. New Rego: `just policy-test`.
- Every secret file (API key, proxy admin token, database secret) must be mode 0600 and is refused otherwise, read with the
  helper Kiln already uses for its token files. No secret ever appears in an argument vector, a log line, an error text or a
  `docker exec --env` pair; environment that carries one goes through `--env-file` written 0600 to a private temp dir.
- Fail closed everywhere: a proxy that cannot ask OPA refuses; a `set_network` whose proof fails returns `Err`; a sandbox
  whose infrastructure is missing is not created.
- Container hardening on every sandbox: `--cap-drop ALL`, `--security-opt no-new-privileges`, `--pids-limit 4096`,
  `--memory <ceiling>`, `--cpus <n>`, `--dns 127.0.0.1` (kills outside name resolution; Docker's embedded DNS still answers
  container names), no `--privileged`, no host namespaces, no Docker socket mount. Root's setup execs add back only the
  capabilities named in Task 9.
- Names: sandbox containers keep today's `kiln-` names (`named(...)`); infrastructure containers `kiln-proxy`, `kiln-opa`,
  `kiln-postgres`; work-item networks `kiln-net-<slug>` (lowercase work item, `[a-z0-9-]` only), a network of its own for a
  container without a work item: `kiln-net-<container name>`. Labels: `kiln.role`, `kiln.work_item`, `kiln.caller`.
- Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Review Focus

- **A container spoofing another's identity at the proxy** (sending from another address, or naming a caller in a header):
  the proxy must name the caller only by the connection's source address on a registered network. Test in Task 4.
- **Outbound traffic that skips the proxy** (DNS lookups of outside names, IPv6, the network gateway, a direct IP): every one
  must fail from a sandbox. Live test in Task 16.
- **The proxy restarting under running sandboxes**: usage counts survive; registrations are re-made by Kiln before new work;
  until then every request from those containers is refused. Tests in Tasks 4 and 13.
- **Leftover databases and roles** after a crash mid-sandbox (`_sqlx_test_...`, a sandbox database never dropped): the sweep
  must drop them once the work item has no worktree and no open PR. Test in Task 11.
- **A streamed provider response cut off mid-way** (client gone, upstream reset): the proxy must close both sides, count what
  it saw, and not wedge a thread. Test in Task 6.

---

## Phase A: groundwork

### Task 1: Who is asking travels with the sandbox

**Files:**
- Modify: `crates/kiln-core/src/sandbox.rs` (`SandboxSpec`, new `Caller`, `CallerRole`)
- Modify: every `SandboxSpec { .. }` construction: `kiln-runtime/src/gates/sandbox.rs:413`, `sandbox/runner.rs:578`,
  `sandbox/runner_provision.rs:94`, and the test constructions in `sandbox/net.rs`, `sandbox/mod.rs`, `kiln-core/src/sandbox.rs`

**Interfaces:**
- Produces:
  ```rust
  pub enum CallerRole { Gate, Station }
  pub struct Caller { pub work_item: Option<String>, pub role: CallerRole, pub name: String }
  // SandboxSpec gains: pub caller: Caller, pub database: bool (gates and provisioned stations: true),
  // and `template` is renamed `image: Option<String>`
  impl Caller { pub fn gate(work_item: &str, step: &str) -> Caller; pub fn station(work_item: Option<&str>, station: &str) -> Caller }
  ```
  `name` is the gate step (`red`, `green`, `app`) or the station key (`station_key(...)` as config uses it). A gate's work
  item is `GateSandboxJob.issue`; a station's is `StationJob.issue`.

- [ ] **Step 1: Write the failing tests** in `gates/sandbox.rs` (`the_gate_sandbox_names_its_work_item_and_step`:
  `spec.caller == Caller::gate("WI-12", "red")`) and `sandbox/runner_provision.rs`
  (`a_provisioned_station_names_its_work_item_and_station`: `Caller::station(Some("WI-12"), "implement")`), using the
  existing fakes' recorded `Call::Create(spec)`.
- [ ] **Step 2: Run** `cargo test -p kiln-runtime --bin kiln-runtime -- names_its_work_item`; expected: compile failure
  (no `caller`).
- [ ] **Step 3: Add the types and fill `caller` at every construction**; a read-only station with no work item (ideate) uses
  `Caller::station(None, ...)`. Rename `template` to `image` (sbx still reads it as its template until Task 15).
- [ ] **Step 4: Run** `just test`; expected: all pass.
- [ ] **Step 5: Commit** "A sandbox says which work item and step it runs for".

### Task 2: One toolchain image for stations and gates

**Files:**
- Modify: `crates/kiln-runtime/sandbox/Dockerfile`, `crates/kiln-runtime/sandbox/build-image.sh`
- Create: `crates/kiln-runtime/tests/live_image.rs` (ignored test)

**Interfaces:**
- Produces: image tag `kiln-toolchain:2` (the default of `[sandbox] image`, Task 12).

- [ ] **Step 1: Write the ignored live test** `the_toolchain_image_has_the_tools_and_no_database_server`: runs
  `docker run --rm --user 2001 kiln-toolchain:2 sh -c '...'` and asserts `command -v` finds `rustc cargo rustdoc rustfmt
  cargo-clippy just wasm-bindgen cargo-mutants psql claude node npm npx git python3 curl`, that `command -v postgres pg_ctl
  initdb` finds none, and that `cargo test --doc` can start (`rustdoc --version` exits 0).
- [ ] **Step 2: Run** `cargo test -p kiln-runtime --test live_image -- --ignored` against the current `kiln-toolchain:1`;
  expected: FAIL on `rustdoc` and `claude`.
- [ ] **Step 3: Change the Dockerfile**: `FROM debian:trixie-slim`; keep the Rust, tools and Chromium layers; link `rustdoc`
  (and every binary in `/opt/kiln/rustup-cargo/bin`) into `/usr/local/bin`; install `postgresql-client` only;
  `npm install -g @anthropic-ai/claude-code`; create no user (Kiln makes uid 2001 at run time); end with `USER root`
  removed in favour of Kiln choosing the user per exec. `build-image.sh` tags `kiln-toolchain:2`.
- [ ] **Step 4: Build and run**: `crates/kiln-runtime/sandbox/build-image.sh <main checkout> kiln-toolchain:2`, then the
  live test; expected: PASS.
- [ ] **Step 5: Commit** "The toolchain image needs no sbx base, has rustdoc and Claude Code, and no database server".

## Phase B: the proxy and its policy

### Task 3: The default policy

**Files:**
- Create: `crates/kiln-runtime/sandbox/policy/kiln.rego`, `kiln_test.rego`, `data.json`
- Modify: `justfile` (recipe `policy-test`), `.github/workflows/ci.yml` (a step `just policy-test`)

**Interfaces:**
- Produces: the decision `data.kiln.decision` → `{"allow": bool, "reason": string}` over the input
  `{caller: {work_item, role, name, container}, request: {state, host, port, method, path}, usage: {container:
  {requests_hour, tokens_day}, work_item: {requests_hour, tokens_day}}}`; `data.json` holds `registries` (today's list from
  `kiln.example.toml`), `provider_host` (`api.anthropic.com`), `provider_paths`
  (`["POST /v1/messages", "POST /v1/messages/count_tokens", "HEAD /api/hello"]`; the proxy passes the path without its
  query string, so `/v1/messages?beta=true` matches), and quota numbers
  (`tokens_day_per_work_item`, default large enough not to bite: `50000000`).

- [ ] **Step 1: Write `kiln_test.rego`** with: `test_registry_allowed_while_fetching` (state `Registries`, `CONNECT
  index.crates.io:443` → allow), `test_unlisted_host_refused_while_fetching`, `test_registry_refused_in_provider_state`,
  `test_provider_allowed_for_a_station` (state `Provider`, role `station`, `POST /v1/messages` → allow),
  `test_provider_refused_for_a_gate`, `test_unknown_provider_path_refused`, `test_work_item_over_its_daily_tokens_refused`,
  `test_every_refusal_has_a_reason`.
- [ ] **Step 2: Run** `just policy-test` (`docker run --rm -v "$PWD/crates/kiln-runtime/sandbox/policy:/p:ro"
  openpolicyagent/opa:1.23.3 test /p -v`); expected: FAIL (no policy).
- [ ] **Step 3: Write `kiln.rego`** (`package kiln`, default deny with reason `"not allowed"`).
- [ ] **Step 4: Run** `just policy-test`; expected: PASS.
- [ ] **Step 5: Commit** "The default sandbox policy, with its tests".

### Task 4: The proxy's caller registry, usage counts and OPA client

**Files:**
- Create: `crates/kiln-runtime/src/proxy/mod.rs`, `proxy/registry.rs`, `proxy/usage.rs`, `proxy/decide.rs`
- Modify: `crates/kiln-runtime/src/main.rs` (`mod proxy;`), `Cargo.toml`

**Interfaces:**
- Produces:
  ```rust
  pub(crate) enum State { Registries, Provider, None }          // serde, as "Registries" | "Provider" | "None"
  pub(crate) struct Registration { pub container: String, pub addresses: Vec<std::net::IpAddr>, pub caller: kiln_core::sandbox::Caller, pub state: State }
  pub(crate) struct Registry { .. }   // thread-safe (Mutex inside)
  impl Registry { pub fn put(&self, r: Registration); pub fn set_state(&self, container: &str, s: State) -> bool;
                  pub fn remove(&self, container: &str); pub fn by_address(&self, ip: IpAddr) -> Option<Registration>; pub fn all(&self) -> Vec<Registration> }
  pub(crate) struct Usage { .. }      // persisted as JSON at a path, written atomically (temp + rename) after each change
  impl Usage { pub fn open(path: &Path, now: i64) -> Result<Usage, String>; pub fn add(&self, caller: &Caller, container: &str, requests: u64, tokens: u64, now: i64);
               pub fn snapshot(&self, caller: &Caller, container: &str, now: i64) -> UsageInput }
  pub(crate) struct Request { pub state: State, pub host: String, pub port: u16, pub method: String, pub path: Option<String> }
  pub(crate) struct Decision { pub allow: bool, pub reason: String }
  pub(crate) trait Decider: Send + Sync { fn decide(&self, reg: &Registration, req: &Request, usage: &UsageInput) -> Decision; }
  pub(crate) struct Opa { url: String }   // POST {url}/v1/data/kiln/decision with {"input": ...}, 2 s timeout
  ```
  `Opa::decide` returns `allow: false` with reason `"policy unavailable: ..."` on any error or a malformed answer.
  Hourly counts reset on the hour, daily at 00:00 UTC.

- [ ] **Step 1: Write the failing tests**: `registry::a_request_is_named_by_its_source_address_only`,
  `registry::an_unregistered_address_is_nobody`, `registry::a_removed_container_is_nobody`,
  `usage::counts_survive_reopening_the_file`, `usage::hourly_counts_reset_on_the_hour_and_daily_at_midnight_utc`,
  `usage::a_work_item_sums_its_containers`, `decide::the_input_has_the_shape_the_policy_reads` (exact JSON),
  `decide::an_unreachable_policy_refuses` (Opa at `http://127.0.0.1:9` → `allow == false`, reason starts
  `"policy unavailable"`), `decide::a_malformed_answer_refuses` (a `tiny_http` stub answering `{}`).
- [ ] **Step 2: Run** `cargo test -p kiln-runtime --bin kiln-runtime -- proxy::`; expected: compile failure.
- [ ] **Step 3: Implement** the three files (`decide.rs` uses `ureq`).
- [ ] **Step 4: Run** the same command; expected: PASS.
- [ ] **Step 5: Commit** "The proxy names callers by address, counts usage and asks OPA".

### Task 5: The registry tunnel

**Files:**
- Create: `crates/kiln-runtime/src/proxy/tunnel.rs`
- Modify: `Cargo.toml` (`httparse = "1.10.1"`)

**Interfaces:**
- Consumes: `Registry`, `Usage`, `Decider` (Task 4).
- Produces: `pub(crate) fn serve_connect(stream: TcpStream, registry: &Registry, usage: &Usage, decider: &dyn Decider, now: &dyn Fn() -> i64)`.
  Reads one `CONNECT host:port HTTP/1.1` request (headers ≤ 16 KiB, read timeout 10 s). Answers `403` with the reason as a
  one-line text body when the caller is unregistered, its state is not `Registries`, the target is not `host:443`, the
  host is an IP literal, or OPA refuses. On allow: resolves the host on the proxy, connects (10 s), answers `200 Connection
  established`, relays both ways on two threads until either side closes, counts one request.

- [ ] **Step 1: Write the failing tests** with real sockets on loopback and a fake `Decider`:
  `an_allowed_registry_is_tunnelled_byte_for_byte` (target: a local echo listener; the test overrides the port rule through
  a `Target` resolver parameter so loopback can stand in), `an_unregistered_caller_gets_403_without_asking_the_policy`
  (fake decider records no call), `a_caller_in_state_provider_gets_403`, `a_refusal_carries_the_policy_reason`,
  `an_ip_literal_target_is_refused`, `a_request_that_is_not_connect_is_refused_with_405`.
- [ ] **Step 2: Run** `cargo test -p kiln-runtime --bin kiln-runtime -- proxy::tunnel`; expected: FAIL.
- [ ] **Step 3: Implement `serve_connect`.**
- [ ] **Step 4: Run** the same; expected: PASS.
- [ ] **Step 5: Commit** "The proxy tunnels to the registries the policy allows".

### Task 6: The provider forwarder

**Files:**
- Create: `crates/kiln-runtime/src/proxy/forward.rs`

**Interfaces:**
- Consumes: Task 4.
- Produces: `pub(crate) fn serve_provider(stream: TcpStream, key: &Secret, upstream: &Upstream, registry: &Registry, usage: &Usage, decider: &dyn Decider, now: &dyn Fn() -> i64)`
  where `Upstream { base: String }` is `https://api.anthropic.com` in production and a local stub in tests, and `Secret`
  wraps the key and never prints it (`Debug` shows `***`). Reads an HTTP/1.1 request with `Content-Length` (chunked request
  bodies refused with 411; body ≤ 32 MiB); asks the policy with method and path; drops the caller's `x-api-key`,
  `authorization` and hop-by-hop headers; adds `x-api-key`; sends upstream with `ureq` (read timeout 15 min); streams the
  status, headers and body back as it arrives (no buffering of `text/event-stream`). Counts tokens from the response's
  `usage` (`input_tokens + output_tokens`, from the JSON body or from `message_start` / `message_delta` events).

- [ ] **Step 1: Write the failing tests** against a `tiny_http` upstream stub on loopback:
  `the_key_is_added_and_the_callers_key_is_dropped` (stub records `x-api-key == real`, no `authorization`),
  `a_streamed_answer_arrives_event_by_event` (stub sends two SSE events 200 ms apart; the client reads the first before
  the second is sent), `tokens_are_counted_from_a_streamed_answer` and `..._from_a_json_answer`,
  `a_gate_is_refused_with_403_and_upstream_never_called`, `a_client_that_hangs_up_mid_stream_frees_the_thread`
  (client closes after the first event; the handler returns within 2 s and usage holds the tokens seen),
  `the_key_never_appears_in_an_error_or_log` (force an upstream failure; the error text and captured log lack the key).
- [ ] **Step 2: Run** `cargo test -p kiln-runtime --bin kiln-runtime -- proxy::forward`; expected: FAIL.
- [ ] **Step 3: Implement `serve_provider`.** The policy sees the path without its query string.
- [ ] **Step 4: Run** the same and `just policy-test`; expected: PASS.
- [ ] **Step 5: Commit** "The proxy forwards to the provider with the key and counts tokens".

### Task 7: The proxy command, its admin API and its image

**Files:**
- Create: `crates/kiln-runtime/src/proxy/admin.rs`, `proxy/server.rs`, `crates/kiln-runtime/sandbox/proxy.Dockerfile`,
  `crates/kiln-runtime/sandbox/build-proxy-image.sh`
- Modify: `crates/kiln-runtime/src/main.rs` (subcommand `proxy`)

**Interfaces:**
- Consumes: Tasks 4–6.
- Produces:
  - `kiln-runtime proxy --key-file <f> --admin-token-file <f> --opa <url> --usage-file <f> --tunnel-port 3128
    --provider-port 3129 --admin-port 3130 --admin-from <cidr>`.
  - Admin API (JSON, `Authorization: Bearer <token>`, only from `--admin-from`, else 403):
    `PUT /containers/{name}` body `Registration`; `PUT /containers/{name}/state` body `{"state": ...}`;
    `DELETE /containers/{name}`; `GET /containers` → `[Registration]`; `GET /health` → `{"version": "<commit>"}` (no auth).
  - `pub(crate) struct ProxyClient { base: String, token: Secret }` with `register`, `set_state`, `unregister`, `list`,
    `health`, each `-> Result<_, String>`, used by Tasks 10 and 13.
  - Image `kiln-proxy:<git short commit>` built from the repository at that commit (multi-stage: `rust` builder, then
    `debian:trixie-slim` with `ca-certificates`); the script prints the tag.
  - `pub(crate) const PROXY_VERSION: &str` = the commit, set by `build.rs` from `git rev-parse --short HEAD` (falls back
    to `CARGO_PKG_VERSION`).

- [ ] **Step 1: Write the failing tests**: `admin::registration_needs_the_token`, `admin::registration_from_outside_the_admin_network_is_refused`,
  `admin::state_changes_take_effect_on_the_next_request`, `admin::health_reports_the_version`,
  `server::one_listener_per_port_and_each_serves_only_its_kind` (a `CONNECT` to the provider port gets 405; a `POST` to
  the tunnel port gets 405), `client::round_trip_against_a_running_server`.
- [ ] **Step 2: Run** `cargo test -p kiln-runtime --bin kiln-runtime -- proxy::`; expected: FAIL.
- [ ] **Step 3: Implement** the server (a thread per connection, at most 256 at once, the rest answered 503), the admin
  API, the client, `build.rs`, the Dockerfile and the script.
- [ ] **Step 4: Run** the tests; then `crates/kiln-runtime/sandbox/build-proxy-image.sh` and
  `docker run --rm kiln-proxy:<tag> proxy --help`; expected: PASS, usage printed.
- [ ] **Step 5: Commit** "kiln-runtime proxy: the server, its admin API and its image".

## Phase C: the Docker backend

### Task 8: Configuration

**Files:**
- Modify: `crates/kiln-runtime/src/config/mod.rs`, `deploy/kiln.example.toml`

**Interfaces:**
- Produces: `pub struct SandboxConfig` from a new `[sandbox]` table:
  `image: String` (default `kiln-toolchain:2`), `api_key_file: PathBuf`, `admin_token_file: PathBuf`,
  `db_secret_file: PathBuf`, `policy_dir: PathBuf`, `state_dir: PathBuf` (proxy usage file, default
  `~/.local/share/kiln/proxy`), `admin_port: u16` (default `47830`), `db_connection_limit: u32` (default `20`),
  `db_statement_timeout_secs: u32` (default `600`). `Config` gains `sandbox: Option<SandboxConfig>`, required while
  `[implement]` or `[intake]` is enabled. `GateSandboxConfig.template` and `.registries` are removed (registries now live in
  the policy's `data.json`); a configuration that still sets them is refused with a message pointing at `[sandbox]`.

- [ ] **Step 1: Write the failing tests** in `config/mod.rs`: `the_sandbox_table_reads_with_its_defaults`,
  `a_secret_file_path_is_required`, `the_old_template_and_registries_keys_are_refused_with_where_they_went`.
- [ ] **Step 2: Run** `cargo test -p kiln-runtime --bin kiln-runtime -- config::`; expected: FAIL.
- [ ] **Step 3: Implement**, and update `kiln.example.toml`.
- [ ] **Step 4: Run** `just test`; expected: PASS.
- [ ] **Step 5: Commit** "The [sandbox] configuration".

### Task 9: `Docker`: containers, exec and files

**Files:**
- Create: `crates/kiln-runtime/src/sandbox/docker.rs`
- Modify: `crates/kiln-runtime/src/sandbox/mod.rs` (`pub mod docker;`)

**Interfaces:**
- Consumes: `CommandRunner`, `Process`, `failure` (existing in `sandbox/mod.rs`); `SandboxSpec.caller`, `.image` (Task 1).
- Produces: `pub struct Docker<R: CommandRunner> { runner: R, net: Box<dyn NetworkControl> }` and
  `impl<R: CommandRunner> Sandbox for Docker<R>` for `create`, `exec`, `exec_shielded`, `remove`, `list_named`,
  `put_file`, `get_file` (`set_network` delegates to `net`, Task 10).
  - `create`: `docker create --name <n> --label kiln.role=<gate|station> --label kiln.work_item=<wi|none>
    --label kiln.caller=<name> --network none <hardening flags> [-v <host>:<target>:ro]... <image> sleep infinity`, then
    `docker start <n>`. A worktree source gets the worktree at `SOURCE_MOUNT` and the git common dir read-only, as
    `net.rs` builds them today (move `worktree_common_dir` and `valid_mount_path` into `docker.rs`); a plain repository is
    copied in with `docker cp` to its own path.
  - `exec`: `docker exec --user <root|uid> --env-file <0600 temp> [--workdir d] <n> <argv>`; status 125/126 with "No such
    container" → `NotFound`; interrupt and timeout as `Sbx::exec` handles them.
  - Capabilities: `create` passes `--cap-drop ALL --cap-add CHOWN --cap-add DAC_OVERRIDE --cap-add FOWNER --cap-add SETUID
    --cap-add SETGID`, which root's setup (`useradd`, `chown`, the clone) needs. The restricted user's execs run as
    `--user <uid>`: a non-root process starts with no effective capabilities, and `no-new-privileges` stops it gaining any
    through a setuid binary. The live test in Task 16 checks `CapEff` is 0 for the restricted user.
  - `put_file`/`get_file`: `docker cp` through a private temp dir, with the same checks as `Sbx` (`check_transfer`,
    `read_regular`, the `max` limit).
  - `list_named`: `docker ps -a --filter name=^<prefix> --format {{.Names}}`.
  - `remove`: `docker rm --force`, then `net.forget(name)`; gone already is `Ok`.

- [ ] **Step 1: Write the failing tests** with the recording fake runner style of `sandbox/mod.rs`:
  `create_runs_hardened_with_no_network_and_its_labels` (exact argv), `a_worktree_is_mounted_read_only_with_its_git_dir`,
  `exec_passes_the_environment_in_a_private_file_not_the_argv` (argv has `--env-file`, no value; the file is 0600 and gone
  after), `exec_of_a_missing_container_is_not_found`, `remove_of_a_missing_container_is_ok`,
  `get_file_refuses_more_than_max`, `list_named_filters_by_prefix`.
- [ ] **Step 2: Run** `cargo test -p kiln-runtime --bin kiln-runtime -- sandbox::docker`; expected: FAIL.
- [ ] **Step 3: Implement `docker.rs`.**
- [ ] **Step 4: Run** the same; expected: PASS.
- [ ] **Step 5: Commit** "A Docker sandbox: hardened containers, exec and files".

### Task 10: Networks and network state

**Files:**
- Create: `crates/kiln-runtime/src/sandbox/docker_net.rs`

**Interfaces:**
- Consumes: `ProxyClient` (Task 7), `Registration`, `State` (Task 4).
- Produces:
  ```rust
  pub(crate) trait NetworkControl { fn attach(&self, name: &str, caller: &Caller, needs_db: bool) -> Result<(), SandboxError>;
                                    fn set(&self, name: &str, network: &Network) -> Result<(), SandboxError>;
                                    fn forget(&self, name: &str); }
  pub(crate) struct DockerNetworks<R: CommandRunner> { runner: R, proxy: ProxyClient }
  pub(crate) fn network_name(caller: &Caller, container: &str) -> String   // kiln-net-<slug>
  ```
  - `attach` (called by `Docker::create` after `docker create`, before `start`): creates the work item's network if missing
    (`docker network create --internal --ipv6=false --label kiln.work_item=<wi> <net>`), connects the container, and
    connects `kiln-proxy` and (if `needs_db`) `kiln-postgres` if they are not on it yet; reads the container's address
    (`docker inspect`); registers it with the proxy in state `None`.
  - `set`: `Registries` → proxy state `Registries`; `Provider` → `Provider`; `None` → `None`, and for a container without a
    database also `docker network disconnect`. Then proves it from inside the container with `curl` through the proxy
    (`HTTPS_PROXY=http://kiln-proxy:3128`): in `Registries` an allowed registry answers and `kiln-canary.invalid` is
    refused 403; in `Provider` the provider port answers `GET /health` of the proxy and the tunnel refuses a registry; in
    `None` the tunnel refuses a registry and the provider port refuses; and in every state a direct connection to
    `1.1.1.1:443` fails. A failed proof is `Err` (fail closed).
  - `forget`: unregisters from the proxy; removes the work item's network when no container is left on it besides
    `kiln-proxy` and `kiln-postgres` (disconnecting those first).
  - `needs_db` is `SandboxSpec.database` (Task 1).

- [ ] **Step 1: Write the failing tests** with a fake runner and a fake proxy client: `attach_creates_the_items_network_once_and_registers_in_state_none`,
  `two_work_items_get_two_networks`, `a_container_without_a_work_item_gets_its_own_network`,
  `set_none_disconnects_a_container_without_a_database`, `a_failed_proof_is_an_error`,
  `forget_removes_the_network_with_its_last_container`, `network_names_keep_only_safe_characters` (`"WI-12/../x"` →
  `kiln-net-wi-12-x`).
- [ ] **Step 2: Run** `cargo test -p kiln-runtime --bin kiln-runtime -- sandbox::docker_net`; expected: FAIL.
- [ ] **Step 3: Implement**, and wire `Docker::create`/`set_network`/`remove` to it.
- [ ] **Step 4: Run** the same and `sandbox::docker`; expected: PASS.
- [ ] **Step 5: Commit** "Each work item gets its own network; the proxy holds each container's network state".

### Task 11: Postgres: roles per work item, a database per sandbox

**Files:**
- Create: `crates/kiln-runtime/src/sandbox/db.rs`
- Modify: `Cargo.toml` (move `hmac`, `sha2` to `[dependencies]`), `crates/kiln-runtime/src/deploy/cleanup.rs` (hook)

**Interfaces:**
- Produces:
  ```rust
  pub(crate) struct Db<R: CommandRunner> { runner: R, secret: Secret, limits: DbLimits }
  impl Db { pub fn ensure_role(&self, work_item: &str) -> Result<(), String>;
            pub fn create_database(&self, work_item: &str, sandbox: &str) -> Result<DatabaseUrl, String>;
            pub fn drop_database(&self, sandbox: &str) -> Result<(), String>;
            pub fn drop_work_item(&self, work_item: &str) -> Result<(), String>;        // every database it owns, then the role
            pub fn sweep(&self, live_work_items: &[String]) -> Result<Vec<String>, String>; }
  pub(crate) struct DatabaseUrl(String);   // Debug hides the password
  pub(crate) fn role_name(work_item: &str) -> String;     // kiln_wi_<slug>
  pub(crate) fn role_password(secret: &Secret, work_item: &str) -> String;  // hex HMAC-SHA256(secret, work_item)
  ```
  Admin SQL runs as `docker exec -u postgres kiln-postgres psql -v ON_ERROR_STOP=1 -d postgres` with the SQL on stdin
  (never in argv), names quoted with `quote_ident`-equivalent escaping and checked against `^[a-z0-9_]+$` first. Role:
  `LOGIN CREATEDB NOSUPERUSER NOCREATEROLE NOREPLICATION CONNECTION LIMIT <n>`, `ALTER ROLE .. SET statement_timeout`.
  Database name: `kiln_db_<sandbox slug>`, owner the role. URL:
  `postgres://<role>:<password>@kiln-postgres:5432/<db>`.
  `deploy::cleanup::remove_worktree` calls `drop_work_item` after it removes the worktree (an error is logged, not fatal).

- [ ] **Step 1: Write the failing tests** with a fake runner recording stdin: `a_role_is_made_once_with_its_limits`,
  `the_password_is_derived_and_never_in_argv`, `a_sandbox_database_is_owned_by_its_work_items_role`,
  `dropping_a_work_item_drops_every_database_it_owns_then_the_role` (the fake answers a listing with a sandbox database and
  two `_sqlx_test_` ones), `the_sweep_drops_roles_of_work_items_kiln_no_longer_has`, `an_unsafe_name_is_refused_before_any_sql`,
  `the_url_debug_hides_the_password`, `removing_a_worktree_drops_its_work_items_databases`.
- [ ] **Step 2: Run** `cargo test -p kiln-runtime --bin kiln-runtime -- sandbox::db deploy::cleanup`; expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the same; expected: PASS.
- [ ] **Step 5: Commit** "A Postgres role per work item and a database per sandbox".

### Task 12: The long-lived containers

**Files:**
- Create: `crates/kiln-runtime/src/sandbox/infra.rs`

**Interfaces:**
- Consumes: `SandboxConfig` (Task 8), `ProxyClient`, `PROXY_VERSION` (Task 7), `shared::lock`.
- Produces: `pub(crate) fn ensure(runner: &dyn CommandRunner, cfg: &SandboxConfig) -> Result<Infra, String>` and
  `pub(crate) struct Infra { pub proxy: ProxyClient, pub db: Db<Process> }`. Under a host lock file
  (`<state_dir>/infra.lock`), it makes sure that:
  - the egress network `kiln-egress` (not internal) exists;
  - `kiln-opa` runs `openpolicyagent/opa:1.23.3 run --server --addr :8181 --log-level info --set decision_logs.console=true
    /policy` with `policy_dir` mounted read-only, on `kiln-egress` only, no published port;
  - `kiln-postgres` runs `postgres:18.7` with volume `kiln-postgres-data`, `POSTGRES_PASSWORD_FILE` from a 0600 copy of
    a password derived from `db_secret_file`, no published port, and answers `pg_isready`;
  - `kiln-proxy` runs `kiln-proxy:<PROXY_VERSION>` on `kiln-egress`, with the key file, the admin token file and the
    usage file mounted read-only / read-write as needed, `-p 127.0.0.1:<admin_port>:3130`, `--admin-from` the egress
    network's subnet, and `GET /health` reports `PROXY_VERSION`;
  - a container whose image tag or `kiln.version` label differs is removed and recreated (volumes kept). A missing
    `kiln-proxy:<PROXY_VERSION>` image is an error naming `build-proxy-image.sh`.

- [ ] **Step 1: Write the failing tests** with a fake runner: `a_missing_container_is_created`, `a_running_current_container_is_left_alone`,
  `a_container_of_another_version_is_recreated_and_its_volume_kept`, `opa_and_postgres_publish_no_port`,
  `the_proxy_admin_port_is_published_on_loopback_only`, `a_missing_proxy_image_names_the_build_script`.
- [ ] **Step 2: Run** `cargo test -p kiln-runtime --bin kiln-runtime -- sandbox::infra`; expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the same; expected: PASS.
- [ ] **Step 5: Commit** "The daemon keeps the proxy, OPA and Postgres running at the right version".

## Phase D: switching over

### Task 13: Entry points, sweep and re-registration

**Files:**
- Modify: `main.rs:345`, `gates/sandbox.rs:659`, `implement/cmd.rs:478`, `loops/ideate.rs:246`, `loops/work.rs:141,224`;
  `sandbox/mod.rs` (new `pub fn backend(cfg: &SandboxConfig) -> Result<Docker<Process>, String>`), `daemon/` start-up and
  pass start, `gates/sandbox.rs` `sweep_stale`, `intake/triage_cmd.rs` (the shared sweep)

**Interfaces:**
- Consumes: Tasks 9–12.
- Produces: `backend(cfg)` = `infra::ensure` + `Docker::new(Process, DockerNetworks::new(..))`; every former `Sbx::new`
  site calls it and reports its error as today's sandbox errors are reported. `pub(crate) fn reregister(infra: &Infra,
  runner: &dyn CommandRunner) -> Result<usize, String>`: for each running container labelled `kiln.role`, if the proxy does
  not list it, registers it again in state `None` (its step then fails its next proof and is refused, never silently
  widened). The daemon calls `ensure` and `reregister` at start-up and at the start of each pass, before any sandbox is
  made. The stale sweeps also drop the work-item networks with no sandbox container and run `Db::sweep`.

- [ ] **Step 1: Write the failing tests**: `reregister_restores_missing_registrations_in_state_none`,
  `reregister_leaves_registered_containers_alone`, `the_daemon_ensures_infrastructure_before_a_pass` (with the daemon's
  existing fakes), `the_sweep_removes_networks_without_sandboxes`.
- [ ] **Step 2: Run** the targeted tests; expected: FAIL.
- [ ] **Step 3: Implement**, replacing each `Sbx::new` call.
- [ ] **Step 4: Run** `just test`; expected: PASS (fakes untouched, since they implement `Sandbox`).
- [ ] **Step 5: Commit** "Kiln's commands and the daemon use Docker sandboxes".

### Task 14: Gates and provisioned stations use the shared Postgres and the proxy

**Files:**
- Modify: `gates/sandbox.rs` (`run_job`, `base_env`, `fetch_env`), `sandbox/runner_provision.rs`,
  `crates/kiln-runtime/sandbox/provision.sh`

**Interfaces:**
- Consumes: `Db` (Task 11), `backend` (Task 13).
- Produces: `run_job` and `provision_model_sandbox` get the `DATABASE_URL` from `Db::create_database(work_item, name)`
  (after `ensure_role`) instead of `provision.sh`'s last line, and call `Db::drop_database(name)` in `Destroy`/`Guard`
  drop. `provision.sh` keeps the toolchain links and the fetch, and starts no Postgres and prints no URL; `database_url()`
  and its tests go. `fetch_env()` and the provisioned station's fetch environment add
  `HTTPS_PROXY=http://kiln-proxy:3128` and `NO_PROXY=kiln-postgres`; `CARGO_NET_GIT_FETCH_WITH_CLI` stays.

- [ ] **Step 1: Write the failing tests** (update the gate fakes): `the_gate_gets_a_fresh_database_of_its_work_items_role`,
  `the_gates_database_is_dropped_with_its_sandbox_even_when_the_gate_fails`, `the_fetch_goes_through_the_proxy`,
  `two_gates_of_one_work_item_get_two_databases`.
- [ ] **Step 2: Run** `cargo test -p kiln-runtime --bin kiln-runtime -- gates::sandbox sandbox::runner_provision`;
  expected: FAIL.
- [ ] **Step 3: Implement**, and trim `provision.sh` (remove the `PG_*` block and the `DATABASE_URL` line).
- [ ] **Step 4: Run** `just test`; expected: PASS.
- [ ] **Step 5: Commit** "Gates and stations get a fresh database on the shared Postgres and fetch through the proxy".

### Task 15: Stations reach the provider through the proxy; sbx goes

**Files:**
- Modify: `sandbox/runner.rs` (`setup_commands`, the station env), `sandbox/claude_cmd.rs` (`UNSET_ENV`),
  `sandbox/runner_scan.rs` (`build_list`, `CREDENTIAL_FILES`), `sandbox/selfcheck.rs`, `scripts/selfcheck.sh`
- Delete: `sandbox/net.rs`, the `Sbx` type and its tests in `sandbox/mod.rs`, `crates/kiln/src/login.rs` and the
  `kiln login claude` command (`crates/kiln/src/main.rs`)
- Modify: `docs/design.md` (sandbox, trust boundary, known residual risk, Postgres), `docs/coordinator.md` (sign-in
  section → API key and `[sandbox]`)

**Interfaces:**
- Produces: a station's Claude runs with `ANTHROPIC_BASE_URL=http://kiln-proxy:3129`, `ANTHROPIC_API_KEY=kiln-proxy`
  (a placeholder; Claude Code sends it as `X-Api-Key`, which the proxy replaces), `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`,
  `DISABLE_TELEMETRY=1`, `DISABLE_ERROR_REPORTING=1`, and `skipWebFetchPreflight: true` in the station's
  `~/.claude/settings.json` (the WebFetch check and the fast-mode check call `api.anthropic.com` directly, not the base URL,
  and must not be needed: a station has no route there); `UNSET_ENV` no longer unsets `ANTHROPIC_API_KEY` (it
  still unsets the code-host tokens); `setup_commands` no longer copies `.credentials.json` / `.claude.json` and makes
  `~/.claude` empty and owned by the user. The credential scan builds its list from the API key file's value (and its
  reversed, hex and base64 forms, as today) instead of the sign-in files. The self-check runs in a Docker sandbox and its
  script checks `no-docker-socket`, `no-token-env`, `no-sudo`, `main-checkout`, `host-credential-folders` and, new,
  `no-outside-dns` and `no-direct-route`.

- [ ] **Step 0: Prove a plain `http://` base URL works** (the docs show only `https://` examples): in a container on a test
  network with the proxy from Task 7 and a real key, run `claude -p "say ok" --debug` with the environment above; expected:
  an answer, and the proxy's log shows `POST /v1/messages`. If Claude Code refuses `http://`, the forwarder serves TLS on
  3129 with a certificate from a Kiln-made CA that the image trusts (`NODE_EXTRA_CA_CERTS`); record the outcome in the
  run-book before going on.
- [ ] **Step 1: Write the failing tests**: `a_station_reaches_the_provider_through_the_proxy_with_a_placeholder_key`
  (env exact), `no_sign_in_file_is_copied_into_a_station`, `the_scan_looks_for_the_api_keys_values`,
  `the_selfcheck_expects_no_outside_dns_and_no_direct_route`.
- [ ] **Step 2: Run** the targeted tests; expected: FAIL.
- [ ] **Step 3: Implement; delete `Sbx`, `net.rs` and `kiln login`**, and update the two docs.
- [ ] **Step 4: Run** `just format-check && just lint && just test`; expected: PASS, and `grep -rn '"sbx"' crates` finds
  nothing.
- [ ] **Step 5: Commit** "Stations reach the provider through the proxy; sbx and kiln login go".

### Task 16: Live proof against real Docker

**Files:**
- Create: `crates/kiln-runtime/tests/live_docker.rs` (all `#[ignore]`), `docs/superpowers/plans/2026-12-21-docker-sandboxes-cutover.md`
  (the run-book below, filled in with what happened)

**Interfaces:**
- Consumes: everything above, with a test `[sandbox]` config in a temp dir (a fake API key; the provider upstream pointed
  at a local stub through a proxy flag the test passes).

- [ ] **Step 1: Write the live tests**: `registries_state_reaches_an_allowed_registry_and_not_an_unlisted_host`,
  `none_state_reaches_nothing_through_the_proxy_nor_the_gateway`, `no_container_resolves_an_outside_name`,
  `no_container_has_an_ipv6_route`, `provider_state_reaches_the_stub_only_through_the_proxy_and_never_sees_the_key`
  (`env`, `/proc/*/environ` and the filesystem searched for the key inside the container), `one_work_item_cannot_connect_to_anothers_container`,
  `two_work_items_roles_cannot_read_each_others_tables`, `the_proxy_restart_keeps_usage_and_refuses_until_reregistered`.
- [ ] **Step 2: Run** `cargo test -p kiln-runtime --test live_docker -- --ignored --test-threads 1`; expected: PASS. Fix
  and re-run until it does; a failure here is a defect in the task that owns the behaviour.
- [ ] **Step 3: Run the cut-over run-book**: raise Docker Desktop's memory (the owner's step), build `kiln-toolchain:2`
  and `kiln-proxy:<commit>`, write the `[sandbox]` table and the three secret files, start the daemon on the new build,
  and run one real gate (`kiln-runtime gate-sandbox run` on a real red-gate job) and one real provisioned station end to
  end. Record each result, peak memory (`docker stats`) and the OPA decision log lines in the run-book file. If the gate's
  test build is killed for memory, set the gate container's ceiling and, if needed, `CARGO_BUILD_JOBS` or a lighter debug
  profile (the spec leaves this to the builder; one job at a time peaked at 6.0–8.5 GB) and record the setting chosen.
- [ ] **Step 4: Run** `just format-check && just lint && just test`; expected: PASS.
- [ ] **Step 5: Commit** "Live proof of the Docker sandboxes, and the cut-over run-book".
