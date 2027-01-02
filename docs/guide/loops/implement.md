# Running the implement loop

The implement loop covers **all three flows** (docs, tests, which is [off](intake.md#the-tests-flow-is-off), and code; the `factory-implement`
skill's job, with its stations' runbooks as code): it places every planned issue, and moves each on by as many stations as
it can, side by side, from the worktree through the writer or test-writer, the gate, review, evidence and the PR to
`linear.states.review`, posting the skill's records in the skill's shapes.
The model stations (`planner`, `test_writer`, `writer`, `reviewer`, `evidence_check`
and the `merge` station) run as `claude -p` in 2b's sandbox; their commits come back as a git bundle through the import
checks. The docs gate (`gate.py docs`, `just db`, Docusaurus, Playwright), pushes and PRs run on the host; branch code (the
code flow's red and green gates, evidence capture and product owner) runs only in
sandboxes (below). With `"implement": "kiln"` the skill skips all three flows.

## The code flow

For an issue whose triage record says `Flow: code`, one pass takes the issue as far as it can, in this order, and a later
pass goes on from the records, the branch and the PR it finds: the `test-writer` writes the failing tests as a **red
commit** (kept local to the worktree); the **red gate** (`gate.py red`, in a gate sandbox) must pass; the `implement`
station writes the code; the **green gate** (`gate.py green`, in a gate sandbox) must pass, and only then the branch is
pushed as the GitHub App; the `reviewer` reads it; the evidence of the running app is captured in an app sandbox
(`<factory_dir>/scripts/capture-app.sh`); the PR is opened or edited; the `merge` station brings it up to date and green (its
sandbox is not provisioned yet: see [the merge loop](merge.md)); the
product owner (`factory-accept`'s steps) judges the feature by using the running app and posts `accepted`, `rejected <k>`
or `deferred`; the issue moves to `linear.states.review`. A rejection runs a **rejection round** in the same pass (a
test-writer first when a finding needs a new test, then the implementer, green gate, review and evidence again) up to
`rounds.accept`; a third rejection is a deferral to a person. The records are in the skill's shapes, so the merge and
deploy loops read them unchanged.

- **Sandboxes.** Each gate job and each evidence capture gets its own container, `kiln-gate-<epoch>-<id>`, with a new
  database of its own on the shared Postgres (owned by its work item's role, not a superuser; dropped with the sandbox), provisioned by `crates/kiln-runtime/sandbox/provision.sh` (a fixed script a
  station cannot change) while the network allows only the hosts of the policy's `data.json` (`registries` there; `[implement.gate_sandbox] registries` only
  names what Kiln proves to be reachable, by its first host); the branch's dependencies
  are fetched (below), then the network is closed for good before anything of the branch runs, as a restricted uid. The sandbox
  holds no GitHub, Linear or provider credential; the branch is cloned in, and only the main checkout and the tiles are mounted, read-only. The host never runs branch
  code or the app for the code flow, and a test proves the host gate path is closed to it. The sandboxes are counted
  against `heavy_limit` (gates and the app capture; a station's model run is not a heavy step and runs alone under the pass
  lock). The product owner's app run is not one of these: it happens in the model station's sandbox (below).
  When a sandbox is removed, its database goes, and so do the test databases (`_sqlx_test_*`) its role owns that nothing is
  connected to: `#[sqlx::test]` names them after the test alone, so one left behind would fail that test for every other issue.
  Gates of two issues that run at the same time can still meet: while one holds such a database, the same test fails in the other.
- **The checked fetch.** Bazel runs programs while it fetches (patch scripts, repository rules), so while the network is
  open it never works in the branch's tree. The sandbox starts from the warm image of the commit of `origin/<base>` that the
  branch forked from. `check_fetch.py` (from `factory_dir`) writes `/work/fetch`: that commit, with the branch's crate
  specs and lock files checked and written anew. Kiln runs `bazel mod deps` there, verifies the tree, fetches, verifies it
  again and shuts Bazel down. Bazel resolves the JavaScript dependencies from `pnpm-lock.yaml`. The fetch has 30
  minutes. A branch the checker refuses fails the gate with its `FAIL fetch:` line (a forgotten repin is one), and a station
  does not start on it: the implement loop hands such an issue to a person, with the line. Afterwards the network is closed,
  Bazel is told to download nothing (`common --nofetch`), and the gate and the product owner get the fetch's
  `MODULE.bazel.lock`. The test-writer and the implementer keep the branch's own lock, since their commits come back from
  their clone.
- **Provisioned stations.** The code flow's stations (`test_writer` red, `implement`, `product_owner`) run in the model
  sandbox with the gate or app role provisioned (offline inputs, a database). They reach the
  provider through the proxy with a placeholder key, so the key itself is not in the sandbox.
  **Crates:** a change to a third-party crate goes to a person: no station makes one, and how to automate it is not
  decided. The implementer alone still reaches `crate_hosts` in the policy's `data.json` (`index.crates.io` and
  `static.crates.io`, which only serve downloads), and Bazel alone is pointed at the proxy (by the station user's bazelrc),
  for downloading crates. **`just repin` cannot be run there:** the workspace has a git dependency, a repin runs `git fetch`
  on it, and GitHub is not one of those two hosts. The proxy checks only the host a connection asks for, not what is sent
  inside it, so this is one more
  way out of a sandbox that runs the model. The policy is read from `[sandbox] policy_dir`: it must be as new as the daemon,
  or the implementer's sandbox is refused.
  **Scan:** as a second barrier, before anything leaves the sandbox Kiln looks on the host for the API key's value in
  the exported commits, the answer and the product owner's files, and the run fails if it is there. It finds the value as it
  is, reversed, in hex (upper or lower case) and in base64 at any alignment. It cannot see a value that is split up,
  encrypted, encoded another way, or inside compressed data such as a picture or an archive. The run also fails if the
  key's file cannot be read. Branch code can still spend the provider's quota
  through the proxy, up to the policy's limits.
- **Start-up sweep.** A live pass first removes the stale `kiln-gate-*` sandboxes a crashed pass left (older than the longest
  job can run, or of an unreadable name; a younger one may be another pass's gate, still running). Only names with that
  prefix are touched; a failed listing or removal is logged and never aborts the pass. The model stations' sweep leaves
  these alone.
- **Switches.** All of these must hold for a live pass, else it refuses: `[implement] enabled = true`, `[implement.sonar]` and `[implement.gate_sandbox]` (every key required;
  `deploy/kiln.example.toml`), and `[runner]`. A dry run needs none. The product owner's step
  reads `linear.intake`, `rounds.accept` and `allowed_authors` (a comment from anyone else is a machine's) from the
  configuration, and it sees comments only from `allowed_authors`.
- **`accepted` is advice.** Kiln's merge pass merges only on a person's approval at the head; an
  `accepted` record never merges anything. The `factory-merge` skill's merge loop does merge on it, in a person's place,
  and Kiln does not check that the skill is off: stop that loop before enabling this one. If acceptance-based merging is ever added, a `deferred` record must win over an `accepted` one there.

- The daemon runs it only when the configuration has `[implement] enabled = true`, and `[implement.sonar]` and `[runner]`
  are set; a bad key refuses too, naming it. The refusals are checked first, before the Linear token is used, the lock or
  the database. It stays off until the person turns it on for the first watched pass.
- A dry run does not need `enabled`, may run from a linked worktree, takes no lock, opens no database, and runs no station,
  gate, build, push or write: it prints placement and the intended action per issue. It still reads Linear and GitHub.
- A live pass must be run with `--root` set to the **main checkout** (the worktrees are found from it, and the gates read
  CI's rules there; the gates and the factory scripts themselves are in `factory_dir`); a linked worktree is refused. Before
  work it checks the host, in this order: the GitHub App's key yields a token, `gh auth status` succeeds as the person
  (without `GH_TOKEN`), `just`, `npm`, `npx` and `python3` answer `--version`, `docker info` succeeds (a running daemon),
  and `lsof` is on `PATH`; the first failure refuses the pass. The `tests` flow is [off](intake.md#the-tests-flow-is-off).
- `allowed_authors` must include **your own Linear user id** (and the Linear key's own user). The loop hands an issue back to
  a person by a comment and a label, and only a comment from a listed author counts: without your id, your `continue`
  after a hand-back is ignored and the issue stays handed back.
- `[implement]` (see `deploy/kiln.example.toml`): `enabled` (default off), `scratch_dir` (default
  `<main checkout>/../worktrees/implement-scratch`), `logs_dir` (default `<main checkout>/../worktrees/implement-logs`),
  `heavy_limit` (default 5), `gate_docs_timeout_min` (30), `gate_tests_timeout_min` (120), `pre_implement_timeout_min` (30) and `max_import_bytes` (5 MiB).
  **Pre-implement hooks.** The executables of `.kiln/hooks/pre-implement.d/` in the main checkout run, in the order of their
  names, in an issue's workspace before that issue's first step of a pass (once per issue per pass, not per step), so they
  can prepare what the gates need and the branch does not hold, such as the map tiles of `[implement.gate_sandbox] tiles_dir`
  (`just prepare montreal`). They are read from the main checkout, never from the workspace: the branch is written by
  stations and a hook runs on the host outside the sandbox, so only merged code may be one. A hook gets the host's
  allow-listed environment (`PATH`, `HOME`, `LANG`, `TMPDIR`, `CARGO_*`, `RUSTUP_*`, `NODE_*`; no token of any service) plus
  `KILN_ISSUE` and `KILN_MAIN_CHECKOUT`, and each may run `pre_implement_timeout_min` minutes. A file that is not
  executable, and a name that starts with a dot, is skipped. The first hook that exits non-zero, times out or cannot start
  stops the run: the issue is not worked this pass, and the pass reports the hook, its exit status and the end of its
  output as an error. Nothing is written to the issue, and the next pass runs the hooks again, so a hook must be
  quick when there is nothing to do. A dry run runs none.
  **A hook must report its percent done.** Each line it prints (stdout or stderr) is written to Kiln's log as it comes,
  as `kiln: <issue>: <hook>: <line>`, so a hook that may take more than a moment prints how far it is, at least every 30
  seconds. Kiln does not check this. A program that buffers its output when it is not writing to a terminal must flush it.
  **`[implement.sonar]` is required while the loop is enabled** (`base_url`, `project_key`, optional `token_file`): the
  merge station reads SonarCloud for the PR's head, and without it a PR could be ready on CI alone, so the pass refuses.
  For a project whose Sonar no longer analyses pull requests, set `pull_requests = false` in that section (default true):
  the merge station and the merge loop then neither require the `SonarCloud analysis` check nor read findings for a PR's
  head. A Sonar check that is still listed and fails stops them as any failing check does.
  The loop also reads `rounds.*`, `github.base`, `github.evidenceBranch`, `linear.team` and `linear.states.*` from
  the factory's `config.json`.
- **Per-station runner overrides**: `[runner.stations.<station>]` with `model`, `memory` and `timeout_seconds`, for
  `triage`, `planner`, `test_writer`, `implement`, `writer`, `reviewer`, `capture`, `evidence_check`, `merge`,
  `product_owner` and `walkthrough`. A station without one gets the shared `[runner]` values; the merge station is meant for Opus.
- **`[notify]`**: who is told when a work item waits in `Plan Review`, `In Review` or `Handed Back` (see `deploy/kiln.example.toml`
  and [The delivery line](../delivery-line.md)).
- **`Waiting`**: an issue that needs nothing from a person but is not ready (a gate or build still running, CI pending, the
  PR not yet `CLEAN`, the heavy-step limit reached, the pass interrupted) is reported `waiting: <why>` and left for the next
  pass, which reads Linear, GitHub and the store again; nothing is written for it. A gate runs as a detached host
  process that a later pass polls and collects.
- One pass at a time for each product: `implement-<product>.lock` beside the database
  ([how the name is made](../products.md#lock-files)); a pass that finds it held prints `another pass is running`.
  Each live pass records a row in the database and prints an `Implement:` line (`N advanced, N handed back, N
  waiting`).
- A station run that fails is an error of the pass, and the next pass runs it again. A run in which Claude worked and nothing usable
  came out (a timeout, commits that were refused or could not be read) is counted: the third in a row hands the issue back; an answer
  ends the row, and so does a person's "continue". A sandbox that cannot be made or lacks a tool, an API key file
  that cannot be read and Claude's own errors are not counted, as every issue meets them. The planner's revision of the faults is bounded by `rounds.green` instead, and the product owner and the merge
  station hand back on their first failed run.
- When the import refuses a station's commits for what they change, their bundle is kept, owner-only, in
  `<[implement] scratch_dir>/import/refused/`, named for the issue when the station gives its key (the test-writer does),
  and the pass prints the path. The newest 20 stay. Read one with `git fetch <file> HEAD:refs/refused` in the issue's
  worktree, then `git diff HEAD...refs/refused`, and delete the ref afterwards. Do not run anything from it.
- A pass killed at any step is resumable: every end state is a record, a PR, a branch or a store row the next pass
  recognises, and a repeat pushes, opens, comments and labels nothing twice. The pushes, `gh pr create|edit` and the
  evidence-branch push are the only effects that cannot be undone, each preceded by a fresh read.
- The gate's child environment is an allow-list (`PATH`, `HOME`, `LANG`, `E2E_PORT`, `DATABASE_URL`, `NODE_*`, `CARGO_*`,
  `RUSTUP_*`, `TMPDIR`): no Linear key, no App token, no `GH_TOKEN`. The docs gate is the one gate left on the host (it runs no
  branch code); the tests gate, with its `build.rs`, proc macros and tests, runs in a gate sandbox.

First live pass: run the daemon with `--dry-run` against the real issues, then (with the merge loop already Kiln's) set
`[implement] enabled = true` and watch the first pass. A failure there is a bug to fix, not a reason to build by hand around
it. Roll back by setting `[implement] enabled = false`, between passes, before `[merge]` (the merge loop stays Kiln's while
any Kiln-judged PR is open). The daemon's launchd job needs `just`, `npm`, `npx`, `docker`, `python3` and `lsof` on its
`PATH`, and `gh` logged in as the person.

**Unproven until the first live pass.** The real adapters were only tested through fakes. In particular: the bundle
import from a real sandbox; a writing station under the guard
inside the sandbox; `gate.py docs` run from a launchd or cron environment (database, Node, Chromium); Docusaurus serve and
Playwright screenshots under Kiln; the App-token push from a credential helper;
PR-body parity with the skill's; five issues at once with the heavy-step limit; killing a pass mid-gate; and `gh`
reaching its credential (keychain) under launchd.

**Unproven until the first live code-flow pass.** Everything above, plus, from the design: Postgres, Bazel, Playwright and
Chromium inside a sandbox with no network after the fetch step; the non-superuser database role; `gate.py
red|green` from inside a sandbox (paths); the product owner driving the app in its sandbox;
screenshots coming out as data; two or more gate sandboxes in parallel under the heavy-step limit; killing a pass mid-gate
leaving no sandbox or database behind. And these known gaps:

- `<factory_dir>/scripts/capture-app.sh` has never run.
- The capture is a cold initial load. A page that needs a project (map, street, intersection) may be the redirect page
  `index.html?missing=1`; the named spec or a seeded project is not exercised.
- Sandbox commands only exercised by scripted fakes: `mkdir -m 0700` and `chown`, the output format of `find`, `/usr/bin/node` and the Playwright browsers for the restricted uid, the app and
  Postgres on the port, and `provision.sh` itself.
- The product owner sees comments only from `allowed_authors`.
- After a rebase the START hand-back of a rejection round may mis-place the newest green commit; a `git cherry` fallback is
  a follow-up before the first live batch. Carried `Fixes rejection:` lines dropped after a rebase are cosmetic.
- The PR's checks are not re-read after the product owner has judged (skill step 9): only the step-0 checks cover them.
- The red-commit finding detection over-refuses (it matches the words "red commit" in any spelling, and so
  "required commit" and the like: a hand-back to a person); homoglyphs are an uncovered residual.
- `just setup` runs once at worktree creation, on the host, from `origin/<base>`'s justfile.
- The conflict-resolution review for rewritten red commits (`resolve`) is not covered by the code-flow reviewer block: a
  conflict beyond the version line stays a hand-back.
- The keyword heuristic that decides a rejection "needs a new test" can misjudge a finding.
- `.claude/agents/product-owner.md`, "The environment", still describes the host (`just db`/Docker, `just serve`, `lsof`); in the
  sandbox `DATABASE_URL` is given and there is no Docker, so the product owner may return `cannot-judge` until that section
  is adapted (a follow-up: the file is shared with the skill flow and was not changed here). The first live pass may hand
  back or defer every code issue until the provisioning (`provision.sh`: `just`, `git`, `python3` 3.11 or newer, `lsof`,
  Chromium and the Bazel targets) is verified live.
- The app capture uses the Bazel server and Playwright binaries and still needs a live sandbox check.
- Heavy steps: the model stations (test-writer, implementer, reviewer, product owner) and their builds are not counted
  against `heavy_limit`; only the gate sandboxes and the app capture are, so a station can run beside five heavy steps.

## Product verification

Each repository supplies `verification.toml` in its trusted `factory_dir`. Kiln reads the profile outside the
worktree. Use the Cityloom profile in `crates/kiln-runtime/factory/cityloom` as an example.

- `image` selects an installed toolchain image. The default is `[sandbox].image`. A factory-relative
  `provision_script` overrides the operator's gate provisioning script. Kiln runs that script as root inside the
  job sandbox with the argument `gate` or `app`. Keep it independent of branch code.
- `cache_inputs` lists required files or directories at the branch's mainline base. Kiln keys the warm image by
  repository, registry list, Git objects, toolchain image ID, restricted user and build commands.
- `fetch` and `build` are arrays of argument arrays. Use empty arrays for preinstalled dependencies.
  Kiln runs them as the restricted user in a temporary checkout of the base. Fetch runs under the proxy's
  registry policy, with `registries` naming the product hosts. An empty list disables network access.
  The build runs offline. Only caches and tools outside the temporary checkout survive in the image.
- `test` and `verify` are command prefixes expressed as argument arrays. Kiln appends the gate step
  (`red` or `tests` for `test`, `green` for `verify`), `--main`, `--repo`, `--base` and the step's other
  arguments. The program runs offline in `/work/repo` with the factory mounted read-only at `/opt/kiln/factory`.
  Return a first-line verdict of `PASS` (exit 0), `FAIL` (1) or `REFUSED` (2).
- Cityloom's optional `[checked_bazel]` section enables the checked dependency tree, crate hub analyses and
  `--lockfile`. Its hubs are ordered host, web, server. Other products can omit this section to skip all
  Bazel setup. Only checked Bazel jobs repeat the fetch against a tree prepared by the trusted checker.

The profile governs sandbox verification. Host integration and documentation jobs have separate commands.
