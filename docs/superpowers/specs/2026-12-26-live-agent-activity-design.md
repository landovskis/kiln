# Live agent activity in the GUI: design

Date: 2026-12-26. Status: revised against `4d76c55`, approved by the owner.

Follows `2026-12-18-gui-around-the-model-design.md` and `2026-12-21-docker-sandboxes-design.md`.

## Intent

The owner wants to understand what Kiln is doing at every moment, from the GUI: which agents are running, and what
each one is doing right now.

## Goals

- A list of everything running now: agent runs, the implement loop's gate and build steps, and the merge loop's long
  commands, with how long each has been running. Other short work (pushes, API calls, deploy probes) is not listed.
- For each agent run, a feed of its actions (tool, file path, full command) that appears while it runs.
- A finished run's feed stays readable for 7 days.

## Non-goals

- No control from the GUI. It stays read-only and GET-only.
- No command output, agent messages, prompts or file contents returned by tools.
- No timeline of Kiln's own actions. Loop runs, as the Run page shows them, are unchanged.
- No feed for gate, build or merge commands; they appear in the running list only.

## Anti-goals (failures even if it "works")

- Recording the feed makes a run fail, slow down, or change its result.
- A credential that could be recognised ends up on the page.
- The page looks live when it is showing old data.

## What exists today

- `station_runs` notes a running agent; `run_with` in `crates/kiln-runtime/src/sandbox/runner.rs` writes and removes
  it. `steps` notes running gates and builds (no repo column).
- The overview's per-project "Now" list shows "<station> running" or "<step> gate running" for in-flight issues only,
  with no duration.
- The Run page (`#/run/<id>`) shows a loop run from `loop_runs` and its tables. It says nothing about what an agent is
  doing.
- The agent runs as `claude -p ... --output-format stream-json --verbose` through `docker exec`. Kiln reads stdout only
  after the command ends (`Process::run_polling`).
- No sandbox holds the provider's API key, or any code-host or tracker credential. A sandbox with a database holds
  that database's password in its environment.
- The page refreshes every 5 seconds.

## Approaches

| | What you see | Trade-off |
| --- | --- | --- |
| A. Running now | Agents and steps with elapsed time | Small; nothing about what an agent is doing |
| **B. A + live agent activity** (chosen) | Also each agent's actions as they happen | Changes how Kiln collects output |
| C. A + Kiln timeline | Also Kiln's own actions | Recording added in many places; agents stay opaque |

The owner chose B, with "actions and commands" as the level of detail. The proxy also sees every provider response and
could be a second source for the feed; it was not picked, since the agent's own output already names each action.

## Step 0: prove that output streams through `docker exec`

**Passed on 2026-12-26** (Docker 29.10.2, `kiln-toolchain:2`): `b` arrived 10 s after `a`, both plain and with `--user`,
`--env`, `--workdir` and `timeout`. This used `sh`, not Claude Code; that is checked on the first watched run.

In a throwaway container with no network, run `sh -c 'echo a; sleep 10; echo b'` through `docker exec` into a pipe and
timestamp each line's arrival. If `a` does not arrive well before `b`, stop and bring the design back to the owner.
(A test on 2026-12-26 showed `sbx exec` streams; `sbx` is no longer used.)

## Design

### Collecting

- `Sandbox` (`kiln-core`) gains `exec_watched`: `exec` that hands each whole stdout line to a watcher, and calls it on
  every poll, on the calling thread. The full stdout is still returned. Its default runs `exec` and then feeds the lines.
- A parser turns one line into actions: each `tool_use` block of an `assistant` event, including subagents'. Anything
  else is ignored.

  | Tool | Text |
  | --- | --- |
  | Bash | the full command |
  | Read, Edit, Write, NotebookEdit | the file path |
  | Grep, Glob | the pattern and path |
  | WebFetch, WebSearch | the URL or query |
  | any other | the tool name only |

- Text is cut at 2000 characters. A run keeps at most 5000 actions.

### Masking

Before an action is stored: `redact` (`kiln-core/src/claude.rs`) on the whole text with the job's known secrets; then
known token prefixes (`ghp_`, `ghs_`, `gho_`, `ghu_`, `github_pat_`, `lin_api_`), `NAME=value` where the name contains
token, secret, key, password, credential or auth, and the password in a `scheme://user:password@host` address; then the
cut.

Safety over readability: any run of 32 or more letters and digits without `/` or space is hidden, which includes full
commit ids and long dated file names.

### Which feeds are kept

Decided by the owner: every feed is kept for 7 days, including failed, timed-out and interrupted runs. The one
exception: when a provisioned station's credential scan refuses the answer or the bundle (`Refusal::At`), the feed's
actions are deleted and the page says why. The scan does not check the commands themselves.

### Storing

- New tables `station_feeds` (one per run: fate, capped, last action time) and `station_actions`. A run is
  (repo, issue, station, run_started_at), which `station_runs` and `station_attempts` already carry.
- Actions are written in batches, at most once a second, and when the run ends.
- A write that fails is reported once on stderr, retried with the next batch, and never fails the run. It waits at most
  200 ms for the database lock.
- Starting a run deletes feeds older than 7 days.

### Keeping the running list honest

- An agent run's lease is the station timeout plus 5 minutes from its start, but creating its sandbox and provisioning
  it come out of that. The watcher renews the lease about once a minute while the command runs.
- A background gate keeps its `steps` row until a later pass collects it. When its exit file (`verdict_path`) exists,
  the list says "finished, waiting to be collected".
- The merge loop's `just db`, `npm ci`, `just test` and `just format-check` (`merge/integrate.rs`) are noted in
  `station_runs` (issue: `batch <stamp>`; station: the command) with a lease of their timeout plus 5 minutes. Not in
  `steps`: the implement loop stops the process of every expired row there. If Kiln dies during one, its row stays until
  the lease expires.

### Serving

- `GET /api/running`: unexpired `station_runs` of the configured repository and unexpired `steps`, with ages.
- `GET /api/agent/{issue}/{station}/{started_at}`: the run's state and its newest 500 actions, saying how many earlier
  ones are not shown.

### Page

- The overview gets a "Running now" section at the top. The project cards are unchanged.
- A new route, `#/agent/<issue>/<station>/<started_at>`, titled Activity, shows the feed, oldest first. `#/run/<id>`
  keeps meaning a loop run.
- The issue page links each attempt to its activity.
- Both show the age of the last action, and use the existing widgets, theme and stale-data notice.

```text
Running now
  CLM-12         implement    running 4 min 12 s   last action 6 s ago
  CLM-14         green gate   running 1 min 03 s
  batch 1227-09  just test    running 8 min 40 s

CLM-12 · implement · running
  14:02:11  Read   crates/kiln-runtime/src/store/mod.rs
  14:02:19  Bash   cargo test -p kiln-runtime store::
```

## Language (English and French)

The GUI is English only today, and tests in `kiln-gui/src/shared/shell.rs` require that no French or language switch is
rendered. Every new string gets English and French text in one catalogue, with a test that both have the same
placeholders. The page renders English until the whole GUI gets a language switch, which is separate work.

## Constraints

- Loopback only, GET only, stored strings rendered as text nodes only, database opened read-only.
- The store uses the rollback journal, so long or frequent writes hold up readers.
- A database without the new tables reads as no feeds.
- Test first; `just check` passes.

## Left to the builder

Module layout, column types and indexes, and the French wording.
