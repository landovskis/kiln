# Per-repository source clone and Sonar project Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** In workspace mode, each repository's stations read that repository's code and its own Sonar project.

**Architecture:** Every loop already loads one `Config` per repository root (`config::load(root, kiln_toml)`), so both settings are resolved there: the loops, stations and gates keep reading `cfg.runner()` and `cfg.implement()` unchanged.

**Tech Stack:** Rust (edition 2024), `toml`, the existing test fixtures in `crates/kiln-runtime/src/config/mod.rs`. No new dependency.

**Spec:** `docs/superpowers/specs/2026-12-29-workbench-product-onboarding-design.md`, section "Per-repository source and Sonar" (stage 1 of 5).

## Global Constraints

- With a `[workspace]`, a repository's source clone is `<dir>/<owner>/<name>/source`, fetched from `https://github.com/<owner>/<name>.git`.
- With a `[workspace]`, `runner.source_repo` and `runner.source_remote` are ignored (a warning if set) and not required. Without one nothing changes.
- `[[products.repos]]` takes `sonar_project_key` and `sonar_pull_requests`; both override `[implement.sonar]` for that repository. `base_url` and `token_file` stay global. A repository without them uses the global ones.
- Test-driven: write the failing test first. `just test` and `just lint` pass at the end of every task.

## Review Focus

- A repository written `O/App` in `kiln.toml`: the clone and the remote use that spelling, as `ensure_clone` does (Task 1).
- A workspace file whose `[runner]` still has a bad or credential-carrying `source_remote`: it loads, as the key is ignored (Task 1).
- A secondary repository's first pass, with no source clone yet: `source_repo::refresh` makes it. Every station path calls `station_host::prepare_host` first (checked: intake, plan, ideate, implement); no code change, the existing refresh tests cover the clone.
- A Sonar key with characters that would change the query URL (`a&b`, spaces): refused at load (Task 2).
- `sonar_project_key` on a repository while there is no `[implement.sonar]` table: refused by name, never silently dropped (Task 2).

---

### Task 1: Each repository's own source clone

**Files:**
- Modify: `crates/kiln-runtime/src/git/repos.rs` (beside `repo_dirs`)
- Modify: `crates/kiln-runtime/src/config/mod.rs` (`parse_runner`, `load`; new `ignored_runner_keys`)
- Modify: `crates/kiln-runtime/src/daemon/cmd.rs` (`load_all`)
- Test: the `tests` module of `config/mod.rs`

**Interfaces:**
- Consumes: `repo_dirs(dir, repo)`, `repo_of_root(dir, root) -> Option<String>`.
- Produces:
  - `pub fn source_of(dir: &Path, repo: &str) -> (PathBuf, String)` in `git/repos.rs`: (`<dir>/<repo>/source`, `https://github.com/<repo>.git`).
  - `fn parse_runner(section: Option<&toml::Value>, paired: Option<(PathBuf, String)>) -> Result<RunnerConfig, Vec<String>>`
  - `pub fn ignored_runner_keys(kiln_toml: &Path) -> Vec<String>`: one line per ignored key; empty without `[workspace]` or if the file cannot be read or parsed.

- [ ] **Step 1: Write the failing tests** in `config/mod.rs`

```rust
/// A workspace with repositories `O/App` and `o/site`, their clones' folders, and `runner` as the `[runner]` body.
fn paired_toml(dir: &Path, token: &Path, runner: &str, app_extra: &str, tail: &str) -> (PathBuf, PathBuf) {
    let ws = dir.join("ws");
    for repo in ["O/App", "o/site"] {
        fs::create_dir_all(ws.join(repo).join("main")).unwrap();
    }
    let factory = factory_of(dir).display().to_string();
    let path = dir.join("kiln.toml");
    fs::write(
        &path,
        format!(
            "allowed_authors = [\"alex\"]\ndb_path = \"/var/kiln.db\"\ntracker_token_file = \"{}\"\n[workspace]\ndir = \"{}\"\n\
             [[products]]\nname = \"C\"\nteam = \"C\"\n[[products.repos]]\nrepo = \"O/App\"\nfactory_dir = \"{factory}\"\n{app_extra}\
             [[products.repos]]\nrepo = \"o/site\"\nfactory_dir = \"{factory}\"\n[runner]\n{runner}{tail}",
            token.display(),
            ws.display(),
        ),
    )
    .unwrap();
    (ws, path)
}

const PAIRED_RUNNER: &str = "model = \"m\"\ncpus = 2\nmemory = \"4g\"\ntimeout_seconds = 900\nrestricted_uid = 2001\n";

#[test]
fn each_repository_of_a_workspace_has_its_own_source_clone() {
    let (dir, token) = setup();
    let (ws, path) = paired_toml(dir.path(), &token, PAIRED_RUNNER, "", "");
    for repo in ["O/App", "o/site"] {
        let cfg = load(&ws.join(repo).join("main"), &path).expect("loads");
        let runner = cfg.runner().expect("needs no source keys");
        assert_eq!(runner.source_repo, ws.join(repo).join("source"));
        assert_eq!(runner.source_remote, format!("https://github.com/{repo}.git"));
    }
}

#[test]
fn a_workspace_ignores_the_source_keys_and_says_so() {
    let (dir, token) = setup();
    let set = format!("{PAIRED_RUNNER}source_repo = \"not/absolute\"\nsource_remote = \"https://u:p@example.com/x.git\"\n");
    let (ws, path) = paired_toml(dir.path(), &token, &set, "", "");
    let cfg = load(&ws.join("o/site/main"), &path).expect("loads");
    assert_eq!(cfg.runner().expect("ignored, not checked").source_repo, ws.join("o/site/source"));
    let warnings = ignored_runner_keys(&path);
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings[0].contains("runner.source_repo") && warnings[1].contains("runner.source_remote"), "{warnings:?}");
    assert!(warnings.iter().all(|w| !w.contains("u:p")), "no value is repeated");
}

#[test]
fn without_a_workspace_no_source_key_is_ignored() {
    let (dir, token) = setup();
    assert!(ignored_runner_keys(&toml_for(dir.path(), &runner_toml(&token, GOOD_RUNNER))).is_empty());
}
```

- [ ] **Step 2: Run them and see them fail**

Run: `cargo test -p kiln-runtime config::tests`
Expected: FAIL to compile, `ignored_runner_keys` not found.

- [ ] **Step 3: Implement**

In `load`, `paired` is `Some(source_of(dir, &repo))` when `raw.workspace` is set and `repo_of_root(dir, root)` answers; `repo` there is the folder's spelling, which `ensure_clone` made from the configured one. With `paired` set, `parse_runner` neither requires nor checks the two keys. A workspace whose root is no clone already fails in `factory_dir`, so `None` is fine. In `daemon/cmd.rs::load_all`, write each line of `ignored_runner_keys(config)` to `err` as `kiln-runtime daemon: <line>`.

- [ ] **Step 4: Run the tests**

Run: `cargo test -p kiln-runtime && just lint`
Expected: PASS, including `a_missing_runner_section_is_one_config_problem_per_key` (still 7 problems without a workspace).

- [ ] **Step 5: Commit**

```bash
git add crates/kiln-runtime/src
git commit -m "feat: each repository of a workspace has its own source clone"
```

### Task 2: Each repository's own Sonar project

**Files:**
- Modify: `crates/kiln-runtime/src/config/mod.rs` (`ProductRepo`, `RawProductRepo`, `parse_workspace_and_products`, `load`)
- Modify: every `ProductRepo { .. }` literal (`cargo build --tests` lists them: `intake/pass.rs`, `shadow/mod.rs`, `linear/plan_routing.rs`, `linear/team_projects.rs`, `shared/testutil.rs`, `loops/{work,ideate,mod}.rs`)
- Test: the `tests` module of `config/mod.rs`

**Interfaces:**
- Consumes: `paired_toml` and the `paired` repository name from Task 1.
- Produces: `ProductRepo` gains `pub sonar_project_key: Option<String>` and `pub sonar_pull_requests: Option<bool>`. `Config::implement()?.sonar` and `Config::pr_analysis()` answer for the root's repository.

- [ ] **Step 1: Write the failing tests**

```rust
const SONAR: &str = "[implement.sonar]\nproject_key = \"global\"\n";

#[test]
fn a_repository_overrides_the_sonar_project() {
    let (dir, token) = setup();
    let (ws, path) =
        paired_toml(dir.path(), &token, PAIRED_RUNNER, "sonar_project_key = \"o_app\"\nsonar_pull_requests = false\n", SONAR);
    let app = load(&ws.join("O/App/main"), &path).expect("loads");
    let sonar = app.implement().unwrap().sonar.clone().unwrap();
    assert_eq!((sonar.project_key.as_str(), sonar.pull_requests, sonar.base_url.as_str()), ("o_app", false, "https://sonarcloud.io"));
    assert!(!app.pr_analysis());
    let site = load(&ws.join("o/site/main"), &path).expect("loads");
    let sonar = site.implement().unwrap().sonar.clone().unwrap();
    assert_eq!((sonar.project_key.as_str(), sonar.pull_requests), ("global", true));
}

#[test]
fn a_sonar_key_without_the_sonar_table_is_refused() {
    let (dir, token) = setup();
    let (ws, path) = paired_toml(dir.path(), &token, PAIRED_RUNNER, "sonar_project_key = \"o_app\"\n", "");
    let problems = load(&ws.join("O/App/main"), &path).unwrap_err().join("\n");
    assert!(problems.contains("sonar_project_key") && problems.contains("[implement.sonar]"), "{problems}");
}

#[test]
fn a_sonar_key_that_is_blank_or_not_a_key_is_refused() {
    let (dir, token) = setup();
    for bad in ["", "a b", "a&component=x"] {
        let (ws, path) = paired_toml(dir.path(), &token, PAIRED_RUNNER, &format!("sonar_project_key = \"{bad}\"\n"), SONAR);
        let problems = load(&ws.join("O/App/main"), &path).unwrap_err().join("\n");
        assert!(problems.contains("products[1].repos[1].sonar_project_key"), "{bad:?}: {problems}");
    }
}

#[test]
fn a_sonar_key_needs_a_workspace() {
    let problems = load_problems("[[products]]\nname = \"A\"\nteam = \"T\"\n[[products.repos]]\nrepo = \"o/a\"\nsonar_project_key = \"k\"\n");
    assert!(problems.contains("products[1].repos[1].sonar_project_key needs [workspace]"), "{problems}");
}
```

- [ ] **Step 2: Run them and see them fail**

Run: `cargo test -p kiln-runtime config::tests::a_repository_overrides config::tests::a_sonar_key`
(if your cargo takes one filter only, run `cargo test -p kiln-runtime sonar`)
Expected: FAIL; the override test finds `global` where it wants `o_app`.

- [ ] **Step 3: Implement**

`parse_workspace_and_products` validates, as it does `site`: a key is one or more of ASCII letters, digits, `-`, `_`, `.`, `:`; either field without a workspace is `"{at}.<field> needs [workspace]"`. It applies to `pairings` too, which shares the function. In `load`, after `implement_section`, find the root's `ProductRepo` (case ignored) and apply its two fields to `section.sonar`. If a field is set and the raw `[implement]` has no `sonar` table, push `"<at>.sonar_project_key needs [implement.sonar]"` (or the other field's name) to `problems`.

- [ ] **Step 4: Run the tests**

Run: `just test && just lint`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/kiln-runtime/src
git commit -m "feat: each repository of a workspace may name its Sonar project"
```

### Task 3: Documentation

**Files:**
- Modify: `deploy/kiln.example.toml` (the `[workspace]` comment near line 28, `[[products.repos]]`, `[runner]` `source_repo`/`source_remote`, `[implement.sonar]`)
- Modify: `docs/guide/products.md`, `docs/reference/configuration.md` (`[runner]`, `[implement.sonar]`, the repos keys), `docs/guide/upgrading.md`

- [ ] **Step 1: Write the docs**

Remove "Per-repository `[runner]`, sandbox and Sonar settings do not exist yet" in both places and say what is now per repository (source clone, Sonar keys) and what is still global (the rest of `[runner]`, the sandbox, Sonar's `base_url` and `token_file`). The upgrade note: with a `[workspace]`, the first pass clones `<dir>/<owner>/<name>/source` for each repository using the host's git credentials, not the old `source_remote`; the old `source_repo` folder is left on disk and may be deleted; the two keys may be removed.

- [ ] **Step 2: Check**

Run: `grep -rn "do not exist yet" deploy docs/guide ; just build-docs`
Expected: no line about per-repository settings; the site builds with no broken link.

- [ ] **Step 3: Commit**

```bash
git add deploy docs
git commit -m "docs: per-repository source clone and Sonar project"
```
