# Configuration: `kiln.toml`

Kiln's own settings. A complete, commented example is `deploy/kiln.example.toml`. Keep your copy outside the repository.
The factory's settings are in [`config.json`](factory-config.md).

A problem in a loop's section stops that loop, not the rest of the file. These sections refuse a key they do not know:
`[daemon]`, `[hooks]`, `[ideate]`, `[feature]`, `[explore]`, `[sandbox]`, `[runner.stations.*]`, `[plan]`, `[merge]`, `[deploy]`, `[notify]`,
`[budget]` and `[workbench]`. An unknown top-level key, or an unknown key in another section, is ignored.

## Top level

| Key | Required | Meaning |
| --- | --- | --- |
| `allowed_authors` | yes | Linear user ids whose comments count as a person's. Include your own and the Linear key's user. |
| `db_path` | yes | Kiln's SQLite database; its folder is created. |
| `tracker_token_file` | yes | The Linear API key, in a file with mode 0600. Old name: `linear_token_file`. |
| `factory_dir` | without `[workspace]` | The [factory folder](factory-config.md): absolute, outside every checkout, with no symbolic links. |
| `agents_dir` | no | The [station prompts](factory-config.md#station-prompts) every repository shares: absolute, outside every checkout, with no symbolic links. |

At least one `[[projects]]` or `[[products]]` entry is also required.

## `[[projects]]`

One Linear project listed by hand. Not allowed with `[workspace]`.

| Key | Required | Meaning |
| --- | --- | --- |
| `name` | yes | |
| `tracker_project_id` | yes | The Linear project id. Old name: `linear_project_id`. |
| `team` | yes | The name of its Linear team. |
| `paused` | no (`false`) | The starting value only; the database decides afterwards. |

## `[workspace]`, `[[products]]` and `[[products.repos]]`

See [Products and repositories](../guide/products.md).

| Key | Required | Meaning |
| --- | --- | --- |
| `workspace.dir` | with `[workspace]` | Absolute folder holding Kiln's clones. |
| `products.name`, `products.team` | yes | A product and its Linear team. |
| `products.paused_projects` | no | Project names that start paused. |
| `products.repos.repo` | yes | `owner/name`. |
| `products.repos.factory_dir` | with `[workspace]` | That repository's factory folder. |
| `products.repos.site` | for deploys, with `[workspace]` | The `https://` address the deploy loop probes. |
| `products.repos.sonar_project_key` | no, with `[workspace]` | That repository's Sonar project, in place of `[implement.sonar] project_key`. |
| `products.repos.sonar_pull_requests` | no, with `[workspace]` | In place of `[implement.sonar] pull_requests`. |

## Loop switches

Every loop is off until its section says `enabled = true`: `[intake]`, `[plan]`, `[implement]`, `[merge]`, `[deploy]`,
`[ideate]`, `[feature]` and `[explore]`.

| Key | Default | Meaning |
| --- | --- | --- |
| `plan.require_approval_from` | unset | An RFC 3339 UTC time. A plan posted from then on waits in `Plan Review`. |
| `merge.integration_dir` | `<main>/../worktrees/integration` | The integration worktree (absolute). |
| `merge.test_timeout_minutes` | 180 | The batch's test run. |
| `merge.bisect_max_runs` | 3 | CI runs a search for the culprit of a red batch may spend; 0 turns it off. |
| `deploy.timeout_minutes` | 120 | How long after a merge the deploy may take. |
| `deploy.file_fix` | `true` | File an Urgent fix work item for a failed deploy, which alone may merge over the red `main` it left. |
| `ideate.max_open` | 5 | The most proposals open at once. |
| `ideate.interval_hours` | 24 | The least time between passes. |
| `feature.question_rounds` | 3 | Rounds of questions before a request is handed back. |
| `feature.review_rounds` | 3 | Reviews of a PRD, a specification or a breakdown before it is handed back. |
| `feature.max_per_pass` | 3 | Requests one pass takes a step on. |
| `feature.max_tasks` | 10 | The most tasks of one specification. |
| `feature.max_record_chars` | 30000 | The longest record posted. |
| `explore.interval_hours` | 24 | A run is due when none was made in this many hours. |
| `explore.max_turns`, `explore.max_minutes` | 60, 30 | The most browser actions and minutes of wall clock the exploring station may take. |
| `explore.crawl_minutes` | 10 | The most minutes the crawl may take. |
| `explore.max_candidates`, `explore.max_bugs` | 10, 5 | The most candidates a run takes from the station, and the most bugs it files. |
| `explore.max_failed_runs` | 3 | Failed runs in a row before the loop pauses itself until a person comments `resume`. |
| `explore.known_items_max` | 300 | The most known bug items a run reads; with more, no run starts. |

`[ideate]` also needs `linear.proposed` in `config.json`. `[feature]` needs the five feature statuses and
`linear.states.handedBack` there, and a `[notify]` section (see [Running the feature loop](../guide/loops/feature.md)). `[explore]` needs
`linear.states.bugReview` and the labels `linear.labels.exploratoryRun` and `bug` there, and a `[notify]` section (see
[Running the exploratory loop](../guide/loops/explore.md)).

## `[implement]`

| Key | Default | Meaning |
| --- | --- | --- |
| `scratch_dir` | `<main>/../worktrees/implement-scratch` | Where imports and captures are staged. |
| `logs_dir` | `<main>/../worktrees/implement-logs` | Gate and capture logs. |
| `heavy_limit` | 5 | Heavy steps running at once. |
| `gate_docs_timeout_min` | 30 | |
| `gate_tests_timeout_min` | 120 | |
| `pre_implement_timeout_min` | 30 | Each pre-implement hook. |
| `max_import_bytes` | 5242880 | The most a station's commits may add. |

### `[implement.sonar]`

Required for a live pass.

| Key | Default | Meaning |
| --- | --- | --- |
| `base_url` | `https://sonarcloud.io` | |
| `project_key` | none (required) | |
| `token_file` | unset | An absolute path. |
| `pull_requests` | `true` | `false` when Sonar does not analyse pull requests. |

### `[implement.gate_sandbox]`

Required for a live pass, and every key is required.

| Key | Meaning |
| --- | --- |
| `cpus`, `memory` | The sandbox's size (`memory` like `8g` or `512m`). |
| `red_timeout_min`, `green_timeout_min`, `app_timeout_min` | The red gate, green gate and app runs. |
| `provision_script` | The trusted script that provisions the sandbox (absolute). |
| `tiles_dir` | The network tiles the app's tests read (absolute). |
| `registries` | Host names Kiln proves reachable. The allow list itself is the policy's `data.json`. |

## `[runner]`

How a station's Claude run is built and bounded. A loop that runs a station refuses until it is valid.

| Key | Required | Meaning |
| --- | --- | --- |
| `model` | yes | Passed as `--model`. |
| `cpus`, `memory` | yes | The station sandbox's size. |
| `timeout_seconds` | yes | |
| `source_repo` | without `[workspace]` | The absolute path of the repository a sandbox clones. |
| `source_remote` | without `[workspace]` | Its remote, with no credentials in it. |
| `restricted_uid` | yes | The uid Claude runs as in the sandbox. |
| `claude_allowed_tools` | no | Tools of read-only stations. Bare `Bash`, `Write`, `Edit` and `NotebookEdit` are refused. |

`[runner.stations.<station>]` overrides `model`, `memory` and `timeout_seconds` for one
[station](../getting-started/concepts.md#stations-gates-and-guards).

## `[sandbox]`

Required while `[implement]`, `[intake]`, `[ideate]` or `[feature]` is enabled. Paths are absolute or start with `~/`. The secret files
must be non-empty, mode 0600 or 0400, and outside every folder a sandbox mounts.

| Key | Default | Meaning |
| --- | --- | --- |
| `image` | `kiln-toolchain:3` | The toolchain image. |
| `api_key_file` | required | The provider's API key. |
| `admin_token_file` | required | The proxy's admin token. |
| `db_secret_file` | required | Protects the sandboxes' Postgres. |
| `policy_dir` | required | Holds `kiln.rego` and `data.json`. |
| `state_dir` | `~/.local/share/kiln/proxy` | The proxy's usage file. |
| `admin_port` | 47830 | |
| `db_connection_limit` | 20 | Per sandbox database role. |
| `db_statement_timeout_secs` | 600 | |

## `[budget]`

| Key | Default | Meaning |
| --- | --- | --- |
| `max_tokens_per_work_item` | unset (no cap) | See [Capping what a work item spends](../guide/budget.md). |

## `[notify]`

See [Telling the person](../guide/delivery-line.md#telling-the-person-notify).

| Key | Default | Meaning |
| --- | --- | --- |
| `owner` | unset | Email of the person for every gate without its own. |
| `plan`, `pull`, `handback` | unset | A person for one gate. |
| `escalate_after_hours` | 4 | |
| `escalate_max_reminders` | 3 | |

## `[daemon]`

All in seconds, each above 0 and at most 86400 (`lock_retry_max` is a count, at most 1000).

| Key | Default |
| --- | --- |
| `sweep_secs` | 600 |
| `merge_window_secs` | 3 |
| `merge_window_cap_secs` | 30 (not below `merge_window_secs`) |
| `grace_secs` | 60 |
| `lock_retry_secs` | 30 |
| `lock_retry_max` | 20 |
| `deadline_deploy_secs` | 1800 |
| `deadline_merge_secs`, `deadline_intake_secs`, `deadline_plan_secs`, `deadline_ideate_secs`, `deadline_feature_secs`, `deadline_explore_secs` | 3600 |
| `deadline_implement_secs` | 7200 |

## `[hooks]`

Leave the section out to run on the sweep alone. The receiver listens on 127.0.0.1 only.

| Key | Default | Meaning |
| --- | --- | --- |
| `listen_port` | 8731 | |
| `public_host` | required | The tunnel's host name. |
| `code_host_secret_file` | required | GitHub's webhook secret. Old name: `github_secret_file`. |
| `tracker_secret_file` | required | Linear's webhook secret. Old name: `linear_secret_file`. |
| `tracker_org` | required | The Linear organisation id. Old name: `linear_org`. |
| `default_branch` | `main` | |
| `silent_secs` | 1800 | Silence before a warning. |
| `capture` | `false` | Keep the latest verified payloads, to check the fixtures. |

## `[workbench]`

Read only by `kiln-workbench`, which also reads `db_path`.

| Key | Default | Meaning |
| --- | --- | --- |
| `port` | required | |
| `static_dir` | required | The built `crates/kiln-workbench/dist`. |
| `hidden_token_file` | unset | Token unlocking hidden-test details (mode 0600). |
| `stale_after_secs` | 1800 | When the page calls a repository stale. |
