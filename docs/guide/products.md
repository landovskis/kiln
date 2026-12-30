# Products and repositories

By default Kiln works on the one repository named by `--root`. A `[workspace]` section lets a `[[products]]` entry list the
GitHub repositories its Linear team ships from, so several products can work in several repositories from one Kiln:

```toml
[workspace]
dir = "/srv/kiln/workspace"

[[products]]
name = "Cityloom"
team = "Cityloom"

[[products.repos]]
repo = "alandovskis/cityloom"
site = "https://cityloom.app"

[[products.repos]]
repo = "alandovskis/cityloom-site"
site = "https://site.example.com"
```

- `dir` is an absolute path. A product needs a `[workspace]` and at least one repository (`repo`, `owner/name`); both are
  refused without it. `[[projects]]` entries cannot be combined with `[workspace]`; list a team's projects by team. The old
  `[[teams]]` section is refused, with a hint to rename it. A repository belongs to at most one product, and a Linear team to at
  most one product.
- The first repository a product lists is its **primary**. The intake and plan loops run once per product, in the primary's
  clone only, for every issue of the product's team. A failed primary clone means no intake or plan that pass, with one `skipped` line
  on stderr; the other repositories' implement, merge and deploy loops still run.
- For a product of several repositories the planner's plan must start with the line `Repo: owner/name`, naming one of the
  product's repositories (matched in any case). A missing or foreign one goes back to the planner once, then the issue is handed
  back. A single-repository product needs no line, and an older plan with no line belongs to the primary. The implement, merge
  and deploy loops run once per repository, and each takes only the issues whose plan names it.
- An issue whose newest counting plan names a repository the product no longer lists is skipped by every repository's loops,
  with one `<issue>: skipped, its plan names a repository that is not one of the product's` line on stderr per pass. To
  recover, have an allowed author post a new plan comment: the header line `**Factory · plan**`, a blank line, then
  `Repo: owner/name` naming a listed repository as the plan's first line, then the plan. The newest counting plan wins.
- What runs for what: intake and plan once per product, in its primary clone; implement, merge and deploy once per repository
  of the product; ideate and feature once per product, in its primary clone. The daemon keeps a worker for each loop and product, and the wake queue, back-off,
  in-flight slot and pass lock ([`<kind>-<product>.lock`](#lock-files)) are for each loop and product, so
  one product's slow or backed-off pass leaves the others alone. Without products the root repository is the one unit. A hung
  run still restarts the whole daemon; only that product's loop is then backed off.
- The shadow pass, in a secondary repository, places the whole team's issues without plan routing.
- `site` (an `https://` address) is set on the repository entry: it is what the deploy loop probes after a deploy of that
  repository. A repository with no `site` is refused by the deploy loop with a line saying so, and the other repositories still
  run. `site` needs `[workspace]`: without it the deploy loop probes `https://cityloom.app`.
- The layout under `dir`, per paired repository, is `<dir>/<owner>/<repo>/main` (Kiln's own clone) and
  `<dir>/<owner>/<repo>/worktrees` (issue worktrees, integration, scratch and logs). Each repository's
  `config.json` (in its `factory_dir`) must keep `"worktrees": "../worktrees"`.
- Kiln makes the clone itself with `git clone https://github.com/<repo>.git` and runs `git fetch --prune origin` in it before
  each pass, then fast-forwards it (`git merge --ff-only origin/<branch>`) so the configuration and gate scripts
  it reads are current. A clone that is detached, has uncommitted changes, cannot fast-forward or is not the top of its own git
  checkout is refused (that repository is skipped). Both use the host's git credentials, so set them up once, for example with `gh auth setup-git`. A clone whose
  `origin` is another repository is refused. Kiln never deletes or resets anything in a clone.
- In workspace mode `--root` is ignored by the loops, which run once per repository, except that intake, plan, ideate and
  feature run once per product, in its primary's clone. A repository whose clone fails is skipped with a line on stderr; the daemon refuses
  to start only if every repository failed.
- Each repository's `config.json` is read from its `factory_dir`. The loop switches (`[deploy]`, `[intake]`, `[plan]`, `[merge]`,
  `[implement]`, `[ideate]` and `[feature]` `enabled`) are in the one `kiln.toml`, so they apply to every paired repository alike.
- The webhook receiver accepts deliveries for every paired repository, and the daemon serves all of them. The receiver
  learns a Linear project created after start-up only at the next daemon start; the sweep still covers it.
- Each repository has a source clone of its own for the stations, `<dir>/<owner>/<repo>/source`, fetched from
  `https://github.com/<repo>.git`. `[runner] source_repo` and `source_remote` are not read with a `[workspace]`; the
  daemon says so at start-up if they are set.
- A repository may name its Sonar project with `sonar_project_key`, and `sonar_pull_requests`, on its
  `[[products.repos]]` entry. They take the place of `[implement.sonar] project_key` and `pull_requests` for that
  repository, and need that table. Without them the table's values apply. The station prompts are not told the key: one
  that names a Sonar project, as the shared `merge.md` does, must be replaced in that repository's factory folder
  (`agents/merge.md`).
- The rest of `[runner]`, the sandbox settings and Sonar's `base_url` and `token_file` are one for all repositories.
- A loop runs for a product only when at least one of the product's repositories could run it: a repository's own settings can
  rule out a loop there. The daemon says at start-up which loops it runs for each product, and why it leaves one out. A product
  none of whose repositories could be loaded at start-up keeps every loop, since its clones may come back.

## Lock files

A pass holds the file `<kind>-<product>.lock` beside the database, where `<product>` is the product's name in lowercase with
every character other than an ASCII letter or digit replaced by `-`. The merge loop of the product `City Loom` locks
`merge-city-loom.lock`; without products the root repository `owner/name` locks `merge-owner-name.lock`. Two products whose
names come out the same (`City Loom` and `city-loom`) would share a lock, so the daemon refuses to start and names both.
