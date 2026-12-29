# Onboard a product from the workbench

## Intent

Adding a product (a Linear team and the GitHub repositories it ships from) is done by hand today: Linear states and
labels, a GitHub App, `.github/issue-flow.json`, a factory folder per repository, a `[[products]]` entry in `kiln.toml`.
The owner wants a checklist in the workbench that shows what is missing, fixes it, and registers the product.

## Goals

1. An **Onboarding** page shows, for a new product, each requirement as passed, failed, warning or waiting.
2. Each failed item the workbench can fix has a button that fixes it; each other one says what to do by hand.
3. When every blocking item passes, one confirmed action adds the product to `kiln.toml`.
4. A newly registered product starts no work until a person releases its hold.
5. Each repository's stations read that repository's code and its own Sonar project.

## Non-goals

- Making Kiln build a repository whose toolchain differs from the current product's (`provision.sh`, the host checks,
  the gates' CI rules). The checklist says it does not verify this.
- Editing, renaming or removing a registered product; any other setting of `kiln.toml`.
- Converting a `[[projects]]` installation to `[workspace]`. The checklist says how, and stops there.
- Putting a hold back on a released product (project pauses remain). Any other per-repository setting.
- User accounts. Creating a Linear team or a GitHub App. Restarting the daemon.

## Anti-goals

- A web page, or a local program without the token, making the workbench write anything or use a credential.
- A `kiln.toml` that `kiln-runtime` refuses to load after the workbench wrote it.
- A fix that overwrites something that already exists (a file, a folder, a label, a state, a product).
- A secret shown in the page, a response, a log or the database.

## Approaches

| Way | Trade-off | |
|---|---|---|
| The workbench server does checks and fixes itself | Immediate, works with the daemon stopped; the web server now reads keys and writes to Linear, GitHub and disk | **chosen** by the owner |
| The workbench runs a `kiln-runtime onboard` command | Reuses the runtime's code and works from a terminal; the server starts a process | recommended, not chosen |
| The workbench queues requests for the daemon | The server holds no keys; needs a running daemon; delayed results | |

## Per-repository source and Sonar

`runner.source_repo` and `runner.source_remote` are one pair for the install, so in workspace mode every product's
triage, planner and ideate stations read the same code. Sonar settings are global too.

- With a `[workspace]`, each repository's source clone is `<dir>/<owner>/<name>/source`, fetched from
  `https://github.com/<owner>/<name>.git`. The two `[runner]` keys are ignored there (a warning if set) and no longer
  required. It is a clone of its own because `source_repo::refresh` forces its checkout, which must never happen to
  Kiln's `main` clone. Without a `[workspace]` nothing changes.
- `[[products.repos]]` takes `sonar_project_key` and optionally `sonar_pull_requests`, which override
  `[implement.sonar]` for that repository. `base_url` and `token_file` stay global. A repository without the keys uses
  the global ones, so existing files behave as before; the checklist requires them for a new repository.

## Product hold

- A table `product_holds (product TEXT PRIMARY KEY, held INTEGER NOT NULL, changed_at INTEGER NOT NULL)` in the shared
  schema, and `held` (default false) on `[[products]]`. As with pauses, the key gives only the starting value of a
  product with no row; the runtime seeds the row and never overwrites it.
- No loop starts work for a held product: intake, plan, implement, merge, deploy and ideate skip it, including issues
  in no project and projects created later. The shadow pass and recording still run, so the workbench shows it.
- A store that cannot be read refuses the pass. Dry runs write no rows.
- The Projects page marks a held product and offers **Release**, confirmed, with the team's projects and their pause
  state listed so they can be paused first. `POST /api/product/<name>/release` needs the onboarding token.
- Losing the database holds again every product whose entry still says `held = true`. The guide says so.

## The page

`#/onboarding`, in the main navigation. Inputs: product name, Linear team name, and one or more repositories
(`owner/name`), the first being the primary. Per repository: site (`https://`, optional unless the deploy loop is on),
the existing product repository whose factory folder to copy, the new factory folder's path, and the GitHub App's id,
installation id and private key **path**, and the `run` and `evidence` texts of the issue flow. The Sonar project key. Never a key or token value.

Inputs are saved as a draft in the database (table `product_drafts`, in `kiln-api/src/store.rs`), so a person can leave
to install the App and come back. A draft is removed when its product is registered or the person discards it. As with
pauses, the workbench never creates the database.

## The checklist

Blocking unless marked. "Per repo" items appear once for each repository.

| # | Item | Fix button | By hand |
|---|---|---|---|
| 1 | `kiln.toml` has `[workspace]`, and no product has this name, team or repository | none | instructions |
| 2 | The Linear team exists | none | create it in Linear |
| 3 | The team has every state `config.json` names | create the missing ones, except Triage | switch Triage on in the team's settings |
| 4 | The team has every label `config.json` names | create the missing ones | |
| 5 | Per repo: the host's git credentials reach it | none | `gh auth setup-git` |
| 6 | Per repo: Kiln's clone exists under the workspace | clone (`ensure_clone`) | |
| 7 | Per repo: the factory folder is complete, outside every checkout, its `config.json` passes the runtime's checks and names this repository and team | copy the chosen folder to the new path, setting `github.repo` and `linear.team` | |
| 8 | Per repo: no file of the factory folder still names the copied product's repository (any owner spelling, the bare name, its Sonar project key) | none | edit the prompts and scripts |
| 9 | Per repo: `.github/issue-flow.json` on the default branch has `app`, `run`, `evidence` | if the file is absent, open a pull request adding it | merge the pull request; a file that lacks a field is edited by hand |
| 10 | Per repo: the GitHub App is installed on it | none (GitHub requires consent) | link to the App's install page |
| 11 | Per repo: `site` is given when the deploy loop is on | none | fill the input |
| 12 | Per repo, when the implement or merge loop is on: the Sonar project exists | none | create it in SonarCloud |
| 13 | The daemon is one that honours holds (the `product_holds` table exists) | none | upgrade and restart it |
| 14 | Registered in `kiln.toml` | **Register** | |
| 15 | Recorded by the daemon (not blocking) | none | start the daemon; restart it for webhooks |

States and labels are those of the factory folder of item 7, or of the folder to be copied while it does not exist.
The page also states, always: "Kiln has only been proven on CityLoom's toolchain; this checklist does not verify that
it can build this repository."

Decisions behind the items (the author's calls):

- State types: working and review are `started`; done is `completed`; intake is `unstarted`; fallback and proposed are
  `backlog`; plan review and handed back are `started`. `Canceled` and
  `Duplicate` exist in every Linear team and are not created. The builder confirms against Linear's API that Triage
  cannot be created.
- The copy sets `github.base` to the new repository's default branch, which must be `main`, as the source clone assumes
  it. It rewrites no other text: item 8 blocks until a person has.
- The pull request of item 9 is opened with the host's `gh` login. Once the file is on the default branch it is
  authoritative for the App's values, over the form's.

## Registering

Allowed only when items 1–13 pass on a fresh run of all checks, after a confirmation that names the
`kiln.toml` block to be added.

- The block is appended with the file's comments and layout kept. It says `held = true` and gives each repository its Sonar keys.
- The resulting text is checked with the runtime's own load, for each repository, before it replaces the file
  atomically, keeping the file's mode. A previous copy is kept beside it as `kiln.toml.bak`.
- If the file changed since it was read, nothing is written.
- **A running daemon picks up the new repositories at its next pass**, without a restart. So it sees the new product at once, but
  the product is held, so nothing is spent until it is released. Webhooks and the health page's picture need a daemon
  restart; the page says so.

## Security

- New key `[workbench] onboarding_token_file` (mode 0600 or 0400, loaded as `hidden_token_file` is). Without it the page
  says onboarding is off and the routes do not exist.
- Every request that takes input, calls out, or writes needs the bearer token: saving a draft, running checks, fixes,
  registering, releasing a hold. Reading drafts and their last check results does not.
- The page holds the token in memory only. `Host`, `Origin` and content-type checks stay as for pause.
- Inputs are validated before use (`valid_repo`, absolute paths, `https` site). The factory folder to copy must be one
  `kiln.toml` already names, so a request cannot choose what code Kiln runs. Symbolic links are not followed out of it.
- The workbench now reads the Linear token file, which must allow creating states and labels, and the App's private key.
  Git runs with the host's credentials.
- The guide's security section is rewritten to say all of this.

## Structure

- `kiln-runtime` gets a library target beside its binary; the workbench depends on it for native builds only (not wasm),
  and uses its configuration checks, Linear client, clone code and pairing. No rule is written twice.
- New in the server: `onboarding/` (one checker and at most one fix per item, behind interfaces that tests fake).
- `kiln-api` holds the types the page and server share. The page follows the workbench's design system and its string
  catalogue (English and French).
- The request body limit (1024 bytes) is raised for the onboarding routes only.
- A check or fix may take minutes (a clone). It runs off the request: the page starts it and polls. One fix or
  registration runs at a time; a second is refused as busy.
- A failed check or fix shows the masked error on its item and leaves the others as they were. An item that cannot be
  checked (no network, rate limit) is shown as unknown and blocks registration.

## Testing

Test-first. At least: each checker passes and fails against fakes; each fix run twice changes nothing the second time and
never overwrites; a request without the token or with a foreign `Origin` changes nothing and calls nothing; registering
keeps comments, refuses a result the runtime would refuse, refuses a file changed underneath, and writes
`held = true`; no loop starts work for a held product (one test each); a stored release beats the file; each repository's
stations clone their own source; the wasm build still has no runtime dependency.

## Left to the builder

Names, the draft table's columns, message wording, page layout, the library used to edit TOML and to sign the App's
JWT (latest versions), and how background work is tracked.

## Order of work

One plan per stage, each usable alone: (1) per-repository source and Sonar; (2) the product hold; (3) the library
target, the page and the read-only checks; (4) the fixes; (5) registering.
