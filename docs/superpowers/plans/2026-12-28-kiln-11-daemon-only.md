# Daemon-only `kiln-runtime` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `kiln-runtime` starts the daemon and has no commands.

**Architecture:** `main.rs` hands every argument list to `daemon::cmd::run`, except the two internal entry points. The code only the commands used is then deleted, found by the compiler's dead-code warnings.

**Tech Stack:** Rust 2024, existing crates only.

**Spec:** `docs/superpowers/specs/2026-12-28-kiln-11-daemon-only-design.md`

All paths below are relative to `crates/kiln-runtime/` unless they start at the repository root.

## Global Constraints

- Usage: `kiln-runtime [--dry-run] --config <kiln.toml> [--root <repository>]`; exit codes 0, 1, 2 as the daemon's today.
- `gate-sandbox run` and `proxy` stay, unlisted in the usage text.
- `merge clear` has no replacement.
- No behaviour the daemon keeps may lose test coverage: rewrite such a test against the function the daemon calls.
- Module paths named as strings by self-spawning tests must stay right (see `CLAUDE.md`).

## Review Focus

- An old installed invocation (`daemon --config ...`, `merge once ...`): exit 2, `unexpected argument <word>`, nothing started. (Task 1)
- No arguments, or `--help`: exit 2 with the usage; nothing started. (Task 1)
- A start-up signal during the new entry: the daemon's handlers are still installed before parsing. (Task 1)
- The SQL for one repository leaves another repository's stop open. (Task 3)

---

### Task 1: The command line

**Files:** Modify `src/main.rs`, `src/daemon/cmd.rs`, `src/loops/mod.rs`, `src/implement/cmd.rs`.

**Interfaces:**
- Produces: `daemon::cmd::Cmd { config: PathBuf, root: PathBuf, dry_run: bool }` (a struct), `daemon::cmd::parse(&[String]) -> Result<Cmd, String>`, `daemon::cmd::run(&[String]) -> Result<bool, String>`.
- `main::run` is: `proxy` → `proxy::server::run`; `gate-sandbox` → `gates::sandbox::run_cli`; anything else → `daemon::cmd::run`.

- [ ] **Step 1: Failing tests** in `src/daemon/cmd.rs` (replacing the parse test around line 1135):

```rust
#[test]
fn the_command_line_takes_no_command() {
    assert_eq!(parse(&v(&["--config", "t.toml"])).unwrap(), Cmd { config: "t.toml".into(), root: ".".into(), dry_run: false });
    assert_eq!(parse(&v(&["--dry-run", "--config", "t.toml", "--root", "/r"])).unwrap(), Cmd { config: "t.toml".into(), root: "/r".into(), dry_run: true });
    for word in ["daemon", "status", "check", "shadow", "deploy", "station", "triage", "intake", "plan", "ideate", "merge", "implement"] {
        let e = parse(&v(&[word, "--config", "t.toml"])).unwrap_err();
        assert!(e.contains(&format!("unexpected argument {word}")) && e.contains(USAGE), "{e}");
    }
    for args in [&[][..], &["--dry-run"], &["--help"], &["--config"], &["--config", "t", "--bogus"]] {
        assert!(parse(&v(args)).is_err(), "{args:?}");
    }
}
```

and in `src/main.rs`:

```rust
#[test]
fn the_usage_is_the_daemon_alone() {
    assert_eq!(USAGE, "usage: kiln-runtime [--dry-run] --config <kiln.toml> [--root <repository>]");
}
```

- [ ] **Step 2:** `cargo test -p kiln-runtime the_command_line_takes_no_command the_usage_is` (run each filter). Expected: FAIL to compile (`Cmd` is an enum).
- [ ] **Step 3: Implement.** `daemon::cmd::run` calls `install_process_handlers()` first, unconditionally. Delete `Args`, `MergeCmd`, every `parse_*`, `parse`, `run_*`, and `implement::cmd::parse`/`Parsed`. Replace `loops::run_merge_with` with nothing: its tests' helper `run_merge_in(w, dry_run: bool, script)` calls `merge_once_with` and maps `MergeEnd` to `bool`. Delete `Cmd::Status`/`Cmd::Check` and their arms.
- [ ] **Step 4: Tests in `main.rs` and `daemon/cmd.rs`.** Delete those of parsing, of usage text and of `merge clear`. Keep those of refusals, dry runs, locks, pass rows and exit codes; drop only their parsing lines (`deploy_once_is_a_dry_run_unless_apply_is_given` keeps its `deploy_dry_run` assertions with a literal `false`/`true`). `proxy_is_its_own_command` stays without the `USAGE` assertion.
- [ ] **Step 5:** `cargo test -p kiln-runtime`. Expected: PASS (dead-code warnings allowed here).
- [ ] **Step 6: Commit** `feat!: kiln-runtime runs the daemon only`

### Task 2: Delete what nothing calls

**Files:** as the compiler reports; expected `src/loops/mod.rs` (`merge_clear`, `run_merge_clear`), `src/shadow/status.rs` (`render_status`, `compare`, `render_comparison`), `src/intake/triage_cmd.rs` (`station_run`, `compare`, `Env`, `TriageCmd`; `read_texts`, `run_result`, `prepare_host` and the block builders stay), `src/daemon/cmd.rs` (`check_report`, `status_text`, `per_repo`, `render_repos`, `load_report`), `src/daemon/status.rs`, `src/main.rs`.

- [ ] **Step 1:** `cargo clippy -p kiln-runtime --all-targets -- -D warnings`. Expected: FAIL listing dead code.
- [ ] **Step 2:** Delete each reported item and the tests of only that item, repeating until clean. An item used only by tests is deleted with them, unless those tests assert daemon behaviour: then rewrite them against what the daemon calls. No `#[allow(dead_code)]`. Also check what `kiln-api`/`kiln-core` `pub` items lost their last caller (`grep`); delete those.
- [ ] **Step 3:** Rename `daemon_and_a_running_once_command_never_run_a_loop_twice` to `a_held_loop_lock_keeps_the_daemon_from_running_the_loop_twice`; fix module and item comments that name removed commands (`grep -rnE "(shadow|once|merge clear|daemon (status|check)|station run|triage compare)" src`).
- [ ] **Step 4:** `just lint && cargo test -p kiln-runtime`. Expected: PASS.
- [ ] **Step 5: Commit** `refactor: delete the code only the removed commands used`

### Task 3: Clearing a stop by hand

**Files:** Modify `src/store/mod.rs` (test only), `src/merge/pass.rs:614-615`, repository-root `crates/kiln-workbench/src/server/views/overview.rs:94,232`.

**Interfaces:** Produces the fixed SQL, also used by Task 4's docs:
`UPDATE merge_stops SET cleared_at = unixepoch() WHERE cleared_at IS NULL AND repo = '<owner/name>';`

- [ ] **Step 1: Test** in `src/store/mod.rs`, `the_documented_statement_closes_one_repositorys_stop`: record a stop for `o/a` and `o/b` (existing `scoped_store` and `stop` helpers); run the statement with `'o/a'` on a separate `rusqlite::Connection`; assert `a.open_stop().unwrap().is_none()` and `b.open_stop().unwrap().is_some()`. It characterises the schema, so it passes at once; prove it can fail by breaking the column name once.
- [ ] **Step 2: Failing tests.** The overview test expects the label `Put it right, then close the stop in Kiln's database (docs/coordinator.md, "Clearing a stop")`; the merge pass's stop test expects both messages to contain `docs/coordinator.md, "Clearing a stop"`. Run `cargo test -p kiln-runtime stop` and `cargo test -p kiln-workbench --features test-support overview`. Expected: FAIL.
- [ ] **Step 3:** Change the three strings: the pass messages end `...: see docs/coordinator.md, "Clearing a stop"`.
- [ ] **Step 4:** Rerun. Expected: PASS.
- [ ] **Step 5: Commit** `fix: a stopped batch names how to clear it by hand`

### Task 4: Documentation and examples (paths from the repository root)

**Files:** `docs/coordinator.md`, `docs/design.md`, `deploy/`, `crates/kiln-runtime/CLAUDE.md`, `crates/kiln-runtime/sandbox/proxy.Dockerfile` (comment only if it names a removed command).

- [ ] **Step 1:** `git rm deploy/kiln.{deploy,implement,intake,merge}.plist.example`; remove `<string>daemon</string>` from `deploy/kiln.daemon.plist.example`; correct the comments in `deploy/kiln.example.toml`.
- [ ] **Step 2:** `docs/coordinator.md`: describe the command line, remove command procedures and crontab lines, add a section `Clearing a stop` with `sqlite3 <db_path> "<the statement>"`. `docs/design.md`: update lines 106 and 263 and any other mention.
- [ ] **Step 3:** `grep -rnE "kiln-runtime (daemon|shadow|deploy|station|triage|intake|plan|ideate|merge|implement)|(shadow|intake|plan|ideate|merge|implement|deploy) once|merge clear|daemon (status|check)" --exclude-dir=target --exclude-dir=superpowers --exclude-dir=.git .` Expected: no output.
- [ ] **Step 4:** `just check`. Expected: PASS.
- [ ] **Step 5: Commit** `docs: kiln-runtime is the daemon only`
