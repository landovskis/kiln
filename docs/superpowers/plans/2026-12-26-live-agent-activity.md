# Live Agent Activity Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The GUI shows everything Kiln is running now, and a live feed of each agent's actions.

**Architecture:** Kiln reads the agent's `stream-json` output line by line while `docker exec` runs, stores each tool
use as a masked row in its SQLite database, and the read-only GUI server serves those rows to the page.

**Tech Stack:** Rust workspace, rusqlite, Docker, Leptos (WebAssembly).

**Spec:** `docs/superpowers/specs/2026-12-26-live-agent-activity-design.md`

**Base:** `4d76c55`, in the worktree `/Users/alex/src/kiln/worktrees/live-agent-activity`, branch `live-agent-activity`.
All paths below are relative to it.

## Global Constraints

- GUI: loopback only, GET only, stored strings only through `shared::text::show`, database read-only.
- A feed or lease write never fails a run, changes its result, or waits more than 200 ms for the database lock.
- Action text is cut at 2000 characters; a run keeps at most 5000 actions; a page shows the newest 500; feeds are kept
  7 days.
- Feed writes happen at most once a second.
- A feed's actions are deleted only when the credential scan refuses with `Refusal::At`.
- New page text has English and French in one catalogue; only English is rendered; the no-French tests stay.
- A database without the new tables reads as no feeds.
- Test first. `just check` passes at the end.
- Do not push; commit on `live-agent-activity` only.

## Review Focus

1. Output arriving in pieces (half a line, a multi-byte character split across reads): only whole lines are parsed.
2. A credential in a quoted or multi-line command, or a database address with a password: masked.
3. A very large line (a `Write` of a big file): the run is unaffected and only the path is stored.
4. The same issue and station run twice within one second: the second feed replaces the first, with no key error.
5. A command run through `&dyn CommandRunner`: it must still stream, not fall back to feeding lines at the end.

---

### Task 0: Prove that `docker exec` streams (gate)

**Done 2026-12-26: passed.** The container was named `streamtest-live-activity`, outside Kiln's `kiln-` prefix.

No code, no model use. Needs Docker running and the owner's go-ahead to create a container.

- [x] **Step 1:** Use an image already on the machine (`docker image ls`), preferably the `[sandbox].image`:

```bash
docker run --detach --name kiln-streamtest --network none <image> sleep 120
```

- [x] **Step 2:**

```bash
docker exec kiln-streamtest sh -c 'echo a; sleep 10; echo b' | while read -r line; do echo "$(date +%T) $line"; done
```

Expected: `b` about 10 s after `a`. If both arrive together, **stop** and return the design to the owner.
- [x] **Step 3:** `docker rm --force kiln-streamtest`

---

### Task 1: Actions from stream lines, masked (`kiln-core`)

**Files:**
- Create: `crates/kiln-core/src/activity.rs` (tests inside)
- Modify: `crates/kiln-core/src/lib.rs` (`pub mod activity;`)

**Interfaces:**
- Consumes: `crate::claude::redact(text: &str, secrets: &[String]) -> String`
- Produces: `#[derive(Debug, Clone, PartialEq, Eq)] pub struct Action { pub tool: String, pub text: String }`;
  `pub fn actions_in(line: &str, secrets: &[String]) -> Vec<Action>` (masked and cut).

- [ ] **Step 1: Write the failing tests**

```rust
fn line(tool: &str, input: &str) -> String {
    format!(r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","name":"{tool}","input":{input}}}]}}}}"#)
}
fn one(tool: &str, input: &str) -> Action { actions_in(&line(tool, input), &[]).remove(0) }

#[test]
fn each_tool_records_its_main_argument() {
    assert_eq!(one("Bash", r#"{"command":"cargo test -p kiln-runtime store::"}"#).text, "cargo test -p kiln-runtime store::");
    for t in ["Read", "Edit", "Write"] {
        assert_eq!(one(t, r#"{"file_path":"crates/kiln-core/src/lib.rs","content":"x"}"#).text, "crates/kiln-core/src/lib.rs");
    }
    assert_eq!(one("NotebookEdit", r#"{"notebook_path":"a.ipynb"}"#).text, "a.ipynb");
    assert_eq!(one("Grep", r#"{"pattern":"begin_run","path":"crates"}"#).text, "begin_run crates");
    assert_eq!(one("WebFetch", r#"{"url":"https://example.com/a"}"#).text, "https://example.com/a");
    assert_eq!(one("WebSearch", r#"{"query":"sqlite"}"#).text, "sqlite");
    assert_eq!(one("StructuredOutput", r#"{"verdict":"x"}"#), Action { tool: "StructuredOutput".into(), text: String::new() });
}

#[test]
fn a_subagent_event_counts_and_other_lines_do_not() {
    let sub = line("Read", r#"{"file_path":"a"}"#).replacen('{', r#"{"parent_tool_use_id":"t1","#, 1);
    assert_eq!(actions_in(&sub, &[]).len(), 1);
    for other in ["", "not json", r#"{"type":"result"}"#, r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#] {
        assert!(actions_in(other, &[]).is_empty(), "{other}");
    }
}

#[test]
fn credentials_are_masked_and_long_commands_cut() {
    for cmd in [r#"export X_TOKEN=\"ab cd\""#, "curl -H 'x-api-key: hunter2abc'", "echo ghp_abc123", "echo lin_api_abc",
                "PASSWORD=hunter2 run", r#"cat <<E\nclient_secret=hunter2\nE"#, "psql postgres://kiln:hunter2@kiln-postgres/db"] {
        let text = one("Bash", &format!(r#"{{"command":"{cmd}"}}"#)).text;
        for leak in ["ab cd", "hunter2", "ghp_abc123", "lin_api_abc"] { assert!(!text.contains(leak), "{text}"); }
    }
    let known = actions_in(&line("Bash", r#"{"command":"echo s3cr3t-value"}"#), &["s3cr3t-value".into()]);
    assert!(!known[0].text.contains("s3cr3t-value"));
    let long = one("Bash", &format!(r#"{{"command":"{}"}}"#, "echo ".repeat(1000)));
    assert_eq!(long.text.chars().count(), 2000);
    assert!(long.text.ends_with('…'));
}
```

- [ ] **Step 2:** `cargo test -p kiln-core activity` — fails, no such module.
- [ ] **Step 3:** Implement: `redact`, then the spec's extra patterns (names in any case; a quoted value up to its
  closing quote; the replacement is `[redacted]`), then the cut.
- [ ] **Step 4:** `cargo test -p kiln-core activity` — passes.
- [ ] **Step 5:** Commit `feat(core): masked actions from stream-json lines`.

---

### Task 2: Watch a command while it runs

**Files:**
- Modify: `crates/kiln-core/src/sandbox.rs` (`Watch`, `Sandbox::exec_watched`)
- Modify: `crates/kiln-runtime/src/sandbox/mod.rs` (`CommandRunner`, its `&dyn` impl, `Process::run_polling`; tests)
- Modify: `crates/kiln-runtime/src/sandbox/docker.rs` (`exec_as`, `Sandbox for Docker`; tests)

**Interfaces — produces:**

```rust
pub trait Watch {
    fn line(&mut self, line: &str);   // one whole stdout line, without its newline
    fn tick(&mut self);               // at every poll, about every 10 ms, output or not
}
// Sandbox, default: `exec`, then `line` for each line of its stdout
fn exec_watched(&self, name: &str, user: ExecUser, env: &[(String, String)], workdir: Option<&str>,
                argv: &[String], timeout: Duration, watch: &mut dyn Watch) -> Result<ExecOutput, SandboxError>;
// CommandRunner, default: `run_interruptible`, then `line` for each line
fn run_watched(&self, program: &str, args: &[String], timeout: Duration, watch: &mut dyn Watch)
    -> Result<ExecOutput, SandboxError>;
```

- [ ] **Step 1: Write the failing tests** (a `Watch` recording `(Instant, String)`):
  - `lines_arrive_while_the_program_runs`: `sh -c 'echo a; sleep 2; echo b'`; `a` at least 1 s before `b`.
  - `a_line_split_across_writes_arrives_once_and_whole`: `printf 'h\303'; sleep 1; printf '\251llo\nlast'` gives
    `["héllo", "last"]`.
  - `the_full_output_is_still_returned`: `stdout == "a\nb\n"`.
  - `a_timeout_still_delivers_what_arrived`: `echo a; sleep 30`, 1 s timeout: `TimedOut` and `["a"]`.
  - `a_quiet_program_still_ticks`: `sleep 1` gives more than 10 ticks.
  - `a_dyn_runner_streams_too`: the first test through `&dyn CommandRunner`.
  - In `docker.rs`: `a_watched_exec_has_the_same_arguments_as_exec`, and a missing container is still `NotFound`.
- [ ] **Step 2:** `cargo test -p kiln-runtime sandbox` — fails to compile.
- [ ] **Step 3:** Implement. `run_polling` takes `Option<&mut dyn Watch>`, keeps an offset into the stdout buffer,
  delivers up to the last `\n` on the calling thread, and the unterminated rest when the program ends. `exec_as` builds
  its arguments once for both forms and keeps the env file until the command is done.
- [ ] **Step 4:** `cargo test -p kiln-runtime sandbox` — passes.
- [ ] **Step 5:** Commit `feat(sandbox): watch a command's output as it arrives`.

---

### Task 3: Feed tables and store methods

**Files:**
- Create: `crates/kiln-runtime/src/store/feed.rs` (tests inside)
- Modify: `crates/kiln-runtime/src/store/mod.rs` (`mod feed;`, tables in `Store::open`)
- Modify: `crates/kiln-gui-server/src/testdb.rs` (`OTHER_TABLES`, the same statements)

**Interfaces — produces:**

```sql
CREATE TABLE IF NOT EXISTS station_feeds (repo TEXT NOT NULL, issue TEXT NOT NULL, station TEXT NOT NULL,
    run_started_at INTEGER NOT NULL, withheld INTEGER NOT NULL, capped INTEGER NOT NULL, last_action_at INTEGER,
    PRIMARY KEY (repo, issue, station, run_started_at));
CREATE TABLE IF NOT EXISTS station_actions (repo TEXT NOT NULL, issue TEXT NOT NULL, station TEXT NOT NULL,
    run_started_at INTEGER NOT NULL, seq INTEGER NOT NULL, at INTEGER NOT NULL, tool TEXT NOT NULL,
    text TEXT NOT NULL, PRIMARY KEY (repo, issue, station, run_started_at, seq));
```

```rust
pub struct RunKey<'a> { pub repo: &'a str, pub issue: &'a str, pub station: &'a str, pub started_at: i64 }
impl Store {
    pub fn begin_feed(&self, key: &RunKey, now: i64) -> Result<(), StoreError>;
    pub fn add_actions(&self, key: &RunKey, actions: &[(i64, Action)], capped: bool) -> Result<(), StoreError>;
    pub fn withhold_feed(&self, key: &RunKey) -> Result<(), StoreError>; // deletes the actions, sets withheld
}
```

`actions` pairs are `(at, action)`; `seq` continues from the run's highest.

- [ ] **Step 1: Write the failing tests:**
  - `actions_are_numbered_across_batches`: two batches give `seq` 1, 2, 3 and the newest `last_action_at`.
  - `withholding_deletes_the_actions_and_says_so`.
  - `beginning_the_same_key_again_starts_the_feed_over`.
  - `beginning_a_feed_drops_what_is_older_than_seven_days` (`now - 604_801` goes, `now - 604_800` stays).
  - `a_locked_database_fails_within_a_second`: under another connection's `BEGIN IMMEDIATE`, `add_actions` errs in
    under 1 s, and the busy timeout is `BUSY_TIMEOUT` again afterwards.
- [ ] **Step 2:** `cargo test -p kiln-runtime store::feed` — fails.
- [ ] **Step 3:** Implement. Set `busy_timeout` to 200 ms around the three writes and restore it on every path.
- [ ] **Step 4:** `cargo test -p kiln-runtime store && cargo test -p kiln-gui-server` — passes.
- [ ] **Step 5:** Commit `feat(store): station action feeds`.

---

### Task 4: Record the feed from the runner

**Files:**
- Create: `crates/kiln-runtime/src/sandbox/recorder.rs`
- Modify: `crates/kiln-runtime/src/sandbox/runner.rs` (`run_with`, `execute`, `Body`; tests)

**Interfaces:**
- Consumes: Task 1 `actions_in`, Task 2 `Watch`/`exec_watched`, Task 3 methods.
- Produces: `Recorder::new(store: &Store, key: RunKey, secrets: &[String], lease_secs: i64, now: &dyn Fn() -> i64)`,
  `impl Watch for Recorder`, `Recorder::finish(self, withhold: bool)`.

`lease_secs` is the station timeout plus 300. `tick` flushes when the second changes, and renews the lease with
`begin_run(.., now + lease_secs)` when 60 s have passed. Store errors are printed once and the batch retried.

- [ ] **Step 1: Write the failing tests** (a `Sandbox` wrapping `runner_testkit::Fake` whose `exec_watched` for the
  agent command drives the watch itself and reads the store through a second connection):
  - `actions_are_stored_while_the_station_runs`: the row exists before `exec_watched` returns.
  - `a_quiet_long_run_renews_its_lease`: with 61 s between ticks, `expires_at` grows.
  - `a_store_that_cannot_write_leaves_the_run_unchanged`: still `Outcome::Succeeded`.
  - `a_refused_scan_withholds_the_feed`, and `a_timeout_a_scan_that_cannot_run_and_a_failed_answer_keep_it`
    (`Refusal::Key` and `Refusal::Fault` keep it).
  - `a_huge_write_line_stores_only_the_path`: 5 MB of `content`; the run succeeds.
  - `after_five_thousand_actions_the_feed_is_capped`: 5001 actions give 5000 rows and `capped = 1`.
- [ ] **Step 2:** `cargo test -p kiln-runtime sandbox::runner` — fails.
- [ ] **Step 3:** Implement. `execute` takes `&mut dyn Watch` and uses `exec_watched` for the agent command only. Add
  `withhold: bool` to `Body`, set where the scan returns `Err(Refusal::At(_))`.
- [ ] **Step 4:** `cargo test -p kiln-runtime sandbox` — passes.
- [ ] **Step 5:** Commit `feat(runner): record each agent's actions while it runs`.

---

### Task 5: List the merge loop's long commands

**Files:**
- Modify: `crates/kiln-runtime/src/merge/integrate.rs` (`Env`, `test_and_push`, the two test `Env`s; tests)
- Modify: `crates/kiln-runtime/src/merge/pass.rs` (`RealIntegrate::run`)

**Interfaces — produces:**

```rust
pub trait RunNotes {
    fn begin(&self, label: &str, command: &str, timeout: Duration);
    fn end(&self, label: &str, command: &str);
}
// Env gains: pub runs: &'a dyn RunNotes
```

The real one calls `begin_run(repo, label, command, now, now + timeout + 300)` / `end_run` on the `log` store and only
prints a failure. `label` is `batch <Batch::stamp>`.

- [ ] **Step 1: Write the failing test** `the_long_commands_are_noted_around_each_run`: begin and end, in order, for
  `just db`, `npm ci`, `just test`, `just format-check`; a failing `npm ci` still ends its note.
- [ ] **Step 2:** `cargo test -p kiln-runtime merge::integrate` — fails to compile.
- [ ] **Step 3:** Implement with one helper that begins, runs `env.shell.run`, and ends.
- [ ] **Step 4:** `cargo test -p kiln-runtime merge` — passes.
- [ ] **Step 5:** Commit `feat(merge): note long commands while they run`.

---

### Task 6: API types and server endpoints

**Files:**
- Create: `crates/kiln-api/src/activity.rs`, `crates/kiln-gui-server/src/views/{running.rs,activity.rs}`
- Modify: `crates/kiln-api/src/lib.rs`, `crates/kiln-gui-server/src/{reader.rs,router.rs,views/mod.rs}`

**Interfaces — produces** (serde, in `every_type_round_trips_through_json`):

```rust
pub enum RunningKind { Agent, Gate, Command }
pub struct RunningItem { pub issue: String, pub name: String, pub kind: RunningKind, pub started_at: i64,
    pub age_secs: i64, pub last_action_age_secs: Option<i64>, pub finished_waiting: bool }
pub struct Running { pub items: Vec<RunningItem> }
pub enum AgentState { Running, Ended(AttemptOutcome), Unknown }
pub struct ActionRow { pub seq: u32, pub at: i64, pub tool: String, pub text: String }
pub struct Activity { pub issue: String, pub station: String, pub state: AgentState, pub withheld: bool,
    pub capped: bool, pub earlier_not_shown: u32, pub last_action_age_secs: Option<i64>, pub actions: Vec<ActionRow> }
```

`GET /api/running` and `GET /api/agent/{issue}/{station}/{started_at}`. `Agent` is a `station_runs` row with a feed,
`Command` one without, `Gate` a `steps` row. `finished_waiting` is true when the step's `verdict_path` exists. Items
are oldest first. A run with no feed, note or attempt is 404.

- [ ] **Step 1: Write the failing tests:**
  - `running_lists_agents_commands_and_gates_with_ages` (an issue with no decision is listed; another repo's agent and
    an expired lease are not).
  - `a_gate_whose_exit_file_exists_is_finished_and_waiting`.
  - `activity_gives_the_newest_500_and_counts_the_rest`.
  - `a_withheld_feed_says_so_and_has_no_actions`.
  - `a_database_without_the_feed_tables_reads_as_empty`.
  - `hostile_agent_paths_are_404`: the router's hostile keys for both segments; `started_at` of `x` or `-1`.
- [ ] **Step 2:** `cargo test -p kiln-gui-server` — fails.
- [ ] **Step 3:** Implement. Validate `issue` and `station` with `route_key`; `started_at` is a non-negative `i64`.
- [ ] **Step 4:** `cargo test -p kiln-api -p kiln-gui-server` — passes.
- [ ] **Step 5:** Commit `feat(gui-server): running list and agent activity`.

---

### Task 7: Strings catalogue and "Running now"

**Files:**
- Create: `crates/kiln-gui/src/shared/strings.rs`, `crates/kiln-gui/src/overview/running.rs`
- Modify: `crates/kiln-gui/src/shared/{mod.rs,router.rs,app.rs,time.rs}`, `crates/kiln-gui/src/overview/{mod.rs,view.rs,sample.rs}`

**Interfaces — produces:**

```rust
pub struct Text { pub en: &'static str, pub fr: &'static str }
pub const CATALOGUE: &[(&str, Text)];          // ASCII keys, placeholders as {name}
pub fn duration(secs: i64) -> String;          // "6 s", "4 min 12 s", "1 h 03 min"
Route::Agent { issue: String, station: String, started_at: i64 }   // #/agent/<issue>/<station>/<n>
```

Keys: `running_now`, `nothing_running`, `running_for` ("running {time}" / "en cours depuis {time}"), `last_action`
("last action {time} ago" / "dernière action il y a {time}"), `finished_waiting` ("finished, waiting to be collected" /
"terminé, en attente de collecte").

- [ ] **Step 1: Write the failing tests:**
  - `every_text_has_both_languages_with_the_same_placeholders`.
  - `durations_read_as_words`: 6 → `6 s`, 252 → `4 min 12 s`, 3780 → `1 h 03 min`.
  - `an_agent_route_round_trips` (add it to the router's `all()`; `#/run/12` still parses as `Route::Run`).
  - `running_rows_link_agents_to_their_activity`; gate and command rows have no link.
  - `a_finished_gate_shows_no_running_time`, `an_empty_list_says_nothing_is_running`, `markup_in_a_name_is_text`.
- [ ] **Step 2:** `cargo test -p kiln-gui` — fails.
- [ ] **Step 3:** Implement with `Record`/`RecordList`. The section has its own `use_feed::<Running>("/api/running")`
  and notice, above the project cards. Until Task 8, `Route::Agent` shows the overview.
- [ ] **Step 4:** `cargo test -p kiln-gui && just build-wasm` — passes, including the no-French tests.
- [ ] **Step 5:** Commit `feat(gui): running now`.

---

### Task 8: The Activity page

**Files:**
- Create: `crates/kiln-gui/src/activity/{mod.rs,vm.rs,view.rs,sample.rs}`
- Modify: `crates/kiln-gui/src/{lib.rs,shared/app.rs,shared/time.rs,shared/shell.rs,shared/strings.rs,issue/vm.rs,issue/view.rs}`

**Interfaces:**
- Consumes: `Route::Agent`, `Activity`.
- Produces: `pub fn activity_path(issue: &str, station: &str, started_at: i64) -> String`, `pub fn hhmmss(secs: i64) -> String`.

New keys, each with French: `activity`, `withheld` (the credential scan refused this run), `capped`,
`earlier_not_shown` ("{count} earlier actions not shown"), `no_actions`, `no_such_run`, `actions_link`.

- [ ] **Step 1: Write the failing tests:**
  - `actions_show_oldest_first_with_utc_time_tool_and_text`.
  - `withheld_capped_and_earlier_notes_are_said`.
  - `a_quiet_running_agent_shows_the_age_of_its_last_action`.
  - `markup_in_a_command_is_text`; `a_missing_run_says_so`.
  - `each_attempt_links_to_its_activity` (in `issue/view.rs`).
  - Add the page to `every_screen_in_its_shell` (8 screens).
- [ ] **Step 2:** `cargo test -p kiln-gui` — fails.
- [ ] **Step 3:** Implement, following the `run/` slice. Commands wrap; they never widen the page.
- [ ] **Step 4:** `cargo test -p kiln-gui && just build-wasm` — passes.
- [ ] **Step 5:** Commit `feat(gui): live activity of an agent`.

---

### Task 9: Whole check and a watched run

- [ ] **Step 1:** `just check` — everything passes.
- [ ] **Step 2:** Add one running agent with a feed and one finished gate to the `make_fixture` example, and look at
  both pages in a wide and a narrow window (`docs/coordinator.md`, "The GUI").
- [ ] **Step 3:** Document the running list, the feed, what is masked and withheld, and that it is unproven until
  watched live, in `docs/coordinator.md`.
- [ ] **Step 4:** With the owner's go-ahead (it uses the model): run one read-only station and confirm actions appear
  while it runs.
- [ ] **Step 5:** Commit `docs: live agent activity`.
