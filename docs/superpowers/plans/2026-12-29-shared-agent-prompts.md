# Shared Station Prompts Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** One shared folder of station prompts, any of which a repository's factory folder can replace.

**Architecture:** A new optional top-level `agents_dir` in `kiln.toml`, checked like `factory_dir` and held in `Config`.
One function reads a prompt by name, from `<factory_dir>/agents/` first and `agents_dir` second; the four places that
read prompts use it. The 12 prompts then move out of CityLoom's folder.

**Tech Stack:** Rust (the `kiln-runtime` crate), pytest for the factory scripts, `just`.

**Spec:** `docs/superpowers/specs/2026-12-29-shared-agent-prompts-design.md`

## Global Constraints

- Paths below are from the repository root; `src/` means `crates/kiln-runtime/src/`.
- Shared prompts: `crates/kiln-runtime/factory/agents/`. CityLoom's folder: `crates/kiln-runtime/factory/cityloom/`.
- `agents_dir`: optional, top-level, one for all repositories; absolute, an existing folder, outside every checkout, no
  symbolic links.
- Lookup: `<factory_dir>/agents/<name>.md`, then `<agents_dir>/<name>.md`. A whole file replaces; nothing is merged.
- Prompt text is not edited.
- Test-first: write the failing test, see it fail, then implement.
- Do not edit `~/.config/kiln/`.
- Commit messages end with `Co-Authored-By: Claude Sonnet 5.6 <noreply@anthropic.com>`.

## Review Focus

- An override that exists but cannot be read (not UTF-8, or a folder): an error, never the shared prompt (Task 2).
- `agents_dir` inside a checkout or the worktrees folder: refused, since a branch could rewrite a prompt (Task 1).
- A symbolic link below `agents_dir`: refused at load, naming `agents_dir` (Task 1).
- Neither folder has the prompt: the error names both paths, so the operator knows where to put it (Task 2).
- With a `[workspace]`, the one `agents_dir` applies to every repository (Task 1).

---

### Task 0: Commit the folder move

The move to `crates/kiln-runtime/factory/cityloom/` is already made and uncommitted.

- [ ] **Step 1:** Run `just format-check && just lint && just test && just build-docs`. Expected: exit 0.
- [ ] **Step 2:** Commit the renames and path edits as `refactor: move CityLoom's factory folder into kiln-runtime`.
- [ ] **Step 3:** Commit the spec and this plan as `docs: design and plan for shared station prompts`.

---

### Task 1: The `agents_dir` setting

**Files:**
- Modify: `src/config/mod.rs` (`Config`, `RawToml`, `factory_dir`, `refuse_links`, the inside-a-checkout check, tests)
- Modify: `src/shared/testutil.rs` and `src/linear/projects.rs` (add `agents_dir: None` to the `Config` literals)

**Interfaces:**
- Produces: `Config::agents_dir: Option<PathBuf>` (canonical).

- [ ] **Step 1: Write the failing tests** in `src/config/mod.rs`

```rust
/// The shared prompts folder beside the checkout at `root`, made.
fn shared_agents(root: &Path) -> PathBuf {
    let folder = root.with_file_name("shared-agents");
    fs::create_dir_all(&folder).unwrap();
    folder
}

fn toml_with_agents(dir: &Path, token: &Path, agents: &str) -> PathBuf {
    toml_for(dir, &format!("agents_dir = \"{agents}\"\n{}", good_toml(token)))
}

#[test]
fn agents_dir_is_optional_and_canonical() {
    let (dir, token) = setup();
    assert_eq!(load(dir.path(), &toml_for(dir.path(), &good_toml(&token))).expect("loads").agents_dir, None);
    let shared = shared_agents(dir.path());
    let cfg = load(dir.path(), &toml_with_agents(dir.path(), &token, shared.to_str().unwrap())).expect("loads");
    assert_eq!(cfg.agents_dir, Some(shared.canonicalize().unwrap()));
}

#[test]
fn a_bad_agents_dir_is_refused_by_name() {
    let (dir, token) = setup();
    let inside = dir.path().join("agents");
    fs::create_dir_all(&inside).unwrap();
    for (value, why) in [
        ("agents", "agents_dir must be an absolute path"),
        ("/no/such/folder", "agents_dir /no/such/folder is not a folder"),
        (inside.to_str().unwrap(), "is inside a checkout"),
    ] {
        let problems = refusal(dir.path(), &toml_with_agents(dir.path(), &token, value));
        assert!(problems.contains("agents_dir") && problems.contains(why), "{value}: {problems}");
    }
}

#[test]
fn a_link_inside_agents_dir_is_refused() {
    let (dir, token) = setup();
    let shared = shared_agents(dir.path());
    std::os::unix::fs::symlink(dir.path().join("config.json"), shared.join("triage.md")).unwrap();
    let problems = refusal(dir.path(), &toml_with_agents(dir.path(), &token, shared.to_str().unwrap()));
    assert!(problems.contains("triage.md is a link: agents_dir holds files and folders only"), "{problems}");
}
```

Also extend `a_workspace_takes_factory_dir_from_the_repository_of_the_root`: give its TOML a top-level `agents_dir` and
assert both repositories' loaded configs hold it. Add the worktrees-folder case to
`a_factory_dir_under_a_workspace_or_the_worktrees_folder_is_refused` for `agents_dir`.

- [ ] **Step 2:** Run `cargo test -p kiln-runtime agents_dir`. Expected: does not compile, no field `agents_dir`.
- [ ] **Step 3: Implement.** Add `agents_dir: Option<String>` to `RawToml`. Split the value checks of `factory_dir` into
  `fn checked_folder(key: &str, value: &str, problems: &mut Vec<String>) -> Option<PathBuf>` and use it for both.
  `refuse_links` takes the key for its message. The inside-a-checkout check covers both folders and names the key.
- [ ] **Step 4:** Run `cargo test -p kiln-runtime config::`. Expected: PASS.
- [ ] **Step 5:** Commit as `feat: an agents_dir setting for the shared station prompts`.

---

### Task 2: One lookup for every prompt

**Files:**
- Create: `src/config/prompts.rs` (declare it in `src/config/mod.rs`)
- Modify: `src/implement/real.rs` (`agent_file`), `src/intake/station_host.rs` (`read_texts`),
  `src/intake/pass.rs` (`triage`, `plan`), `src/loops/ideate.rs` (`read_agent_file` and its caller)

**Interfaces:**
- Consumes: `Config::agents_dir`.
- Produces:
  - `pub(crate) fn read_prompt(factory_dir: &Path, agents_dir: Option<&Path>, name: &str) -> Result<String, String>`
    (`name` without `.md`)
  - `read_texts(cfg: &Config, root: &Path)` and `read_agent_file(factory_dir: &Path, agents_dir: Option<&Path>)`

- [ ] **Step 1: Write the failing tests** in `src/config/prompts.rs`

```rust
fn folders() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let (factory, shared) = (tmp.path().join("factory"), tmp.path().join("shared"));
    fs::create_dir_all(factory.join("agents")).unwrap();
    fs::create_dir_all(&shared).unwrap();
    (tmp, factory, shared)
}

#[test]
fn the_shared_prompt_is_read_until_the_factory_folder_has_its_own() {
    let (_tmp, factory, shared) = folders();
    fs::write(shared.join("triage.md"), "shared").unwrap();
    assert_eq!(read_prompt(&factory, Some(&shared), "triage").unwrap(), "shared");
    fs::write(factory.join("agents/triage.md"), "own").unwrap();
    assert_eq!(read_prompt(&factory, Some(&shared), "triage").unwrap(), "own");
}

#[test]
fn an_override_that_cannot_be_read_is_an_error_not_the_shared_prompt() {
    let (_tmp, factory, shared) = folders();
    fs::write(shared.join("triage.md"), "shared").unwrap();
    fs::write(factory.join("agents/triage.md"), [0xff, 0xfe]).unwrap();
    let e = read_prompt(&factory, Some(&shared), "triage").unwrap_err();
    assert!(e.contains(&factory.join("agents/triage.md").display().to_string()), "{e}");
    fs::remove_file(factory.join("agents/triage.md")).unwrap();
    fs::create_dir(factory.join("agents/triage.md")).unwrap();
    assert!(read_prompt(&factory, Some(&shared), "triage").is_err());
}

#[test]
fn a_prompt_in_neither_folder_names_both_paths() {
    let (_tmp, factory, shared) = folders();
    let e = read_prompt(&factory, Some(&shared), "triage").unwrap_err();
    assert!(e.contains(&factory.join("agents/triage.md").display().to_string()), "{e}");
    assert!(e.contains(&shared.join("triage.md").display().to_string()), "{e}");
}

#[test]
fn without_agents_dir_only_the_factory_folder_is_read() {
    let (_tmp, factory, _shared) = folders();
    let e = read_prompt(&factory, None, "triage").unwrap_err();
    assert!(e.contains(&factory.join("agents/triage.md").display().to_string()), "{e}");
}
```

- [ ] **Step 2:** Run `cargo test -p kiln-runtime prompts::`. Expected: does not compile, no `read_prompt`.
- [ ] **Step 3: Implement** `read_prompt`. Fall back only on `ErrorKind::NotFound` from the override; every message
  keeps the `<path> cannot be read: <error>` form.
- [ ] **Step 4: Use it** at the read sites. `PLANNER_FILE`, `AGENT_FILE` and `IDEATE_AGENT_FILE` become prompt names or
  go away. `read_agent_file` keeps its `deploy/ideate.agent.example.md` hint. Update the two `read_texts` test calls and
  `a_missing_agent_file_refuses` to the new signatures.
- [ ] **Step 5:** Run `cargo test -p kiln-runtime`. Expected: PASS.
- [ ] **Step 6:** Commit as `feat: stations read the shared prompts unless the factory folder replaces them`.

---

### Task 3: Move the prompts and document the setting

**Files:**
- Move: `crates/kiln-runtime/factory/cityloom/agents/*.md` (12) to `crates/kiln-runtime/factory/agents/`
- Modify: `src/shared/testutil.rs`, `src/implement/real.rs`, `src/intake/station_host.rs`, `src/config/mod.rs` (the
  shipped-example test)
- Modify: `crates/kiln-runtime/factory/cityloom/scripts/test_prompts.py`
- Modify: `deploy/kiln.example.toml`, `CLAUDE.md`, `docs/design.md`, `docs/reference/configuration.md`,
  `docs/reference/factory-config.md`, `docs/getting-started/{concepts,installation}.md`,
  `docs/guide/{products,delivery-line}.md`, `docs/guide/loops/ideate.md`

**Interfaces:**
- Produces: `pub fn committed_agents() -> PathBuf` in `src/shared/testutil.rs`.

- [ ] **Step 1: Point the tests at the new folder.** Add `committed_agents()` (canonical `factory/agents`); use it in
  `every_station_has_a_committed_prompt` and `the_committed_triage_prompt_names_nothing_that_was_removed`. In
  `test_prompts.py` set `PROMPTS = FACTORY.parent / "agents"` and read every prompt from it.
- [ ] **Step 2:** Run `just test`. Expected: FAIL, `factory/agents` does not exist.
- [ ] **Step 3:** `git mv crates/kiln-runtime/factory/cityloom/agents crates/kiln-runtime/factory/agents`
- [ ] **Step 4: Document.** In `deploy/kiln.example.toml` add, beside the top-level `factory_dir`:

```toml
# The station prompts every repository shares. A file of the same name in a factory folder's agents/ replaces one.
# Absolute, and outside every checkout.
# agents_dir = "/srv/kiln/factory/agents"
```

  Make `the_shipped_example_loads_with_its_commented_settings_switched_on` replace that path with an existing folder.
  In the documents: add the `agents_dir` row to the configuration reference, give the lookup order in the factory
  folder reference, and correct every sentence that says the prompts are in `factory_dir` or are one repository's own.
- [ ] **Step 5:** Run `just check`. Expected: exit 0.
- [ ] **Step 6:** Commit as `refactor: the station prompts are shared by all products`.

---

## After merging (the operator's step)

In `~/.config/kiln/kiln.live.toml`, set `factory_dir` to `.../crates/kiln-runtime/factory/cityloom` and add
`agents_dir = ".../crates/kiln-runtime/factory/agents"`.
