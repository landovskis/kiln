# Installation and set-up

## What you need

- A machine you control that stays on. A Mac with launchd is the documented setup.
- The Rust stable toolchain (the crates use the 2024 edition), with the `wasm32-unknown-unknown` target for the workbench.
- [`just`](https://github.com/casey/just), `git`, `gh` (logged in as you), `python3` 3.11 or newer, `npm`, `npx` and `lsof`.
- Docker Engine 28 or newer.
- [`trunk`](https://trunkrs.dev), to build the workbench's page: `cargo install trunk --locked`.
- A Linear team, and a GitHub App for the served repository: its `.github/issue-flow.json` has the App's `id`,
  `installationId` and `privateKeyPath` under `app`.
- An Anthropic API key.

## Build

```sh
git clone https://github.com/landovskis/kiln.git
cd kiln
cargo build --release -p kiln-runtime -p kiln-workbench
./scripts/build-workbench.sh
```

The commands are `target/release/kiln-runtime` and `target/release/kiln-workbench`. On a Mac whose default rustup host is
x86_64, prefix the build commands with `RUSTUP_TOOLCHAIN=stable-aarch64-apple-darwin`. The pages here write
`kiln-runtime` and `kiln-workbench` for short: put them on your `PATH`, or give the full path.

## Set up

1. Copy `deploy/kiln.example.toml` to a private path outside the repository, for example `~/.config/kiln/kiln.toml`.
2. Create a read-only Linear API key and save it in a file with mode 0600 (`chmod 600`); set `tracker_token_file` to that
   file. Never paste the key into a chat, an issue, a commit or a command line. Kiln refuses a token file whose mode is
   not 0600. The tracker keys were renamed: `linear_token_file`, `linear_project_id`, `[hooks] linear_secret_file` and
   `linear_org` are still read as the old names of `tracker_token_file`, `tracker_project_id`, `tracker_secret_file` and
   `tracker_org`, and `[hooks] github_secret_file` as that of `code_host_secret_file`; setting both names of one key is
   refused.
3. Set `allowed_authors` (the Linear user ids whose comments count as a person's; at least one. Find yours by sending
   `{ viewer { id } }` to the Linear API with your read-only key, never pasting the key anywhere), `db_path`, and the product's projects. Without a `[workspace]`, list each Linear project by hand under `[[projects]]`
   (`name`, `tracker_project_id`, `team`, `paused`). A `[[products]]` entry needs a `[workspace]` and at least one
   `[[products.repos]]` (see [Products and repositories](../guide/products.md)); with it every project of the product's Linear `team` gets a
   loop, found in Linear each time a pass starts (a new one runs at once), and `paused_projects` lists, by name, those that
   must not start new steps. `paused_projects`, like `paused`, gives only the starting value of a project Kiln has not
   seen: the daemon's first recording, after a live run of a loop, puts it in the database at `db_path`, which decides
   from then on, so editing either key no longer pauses or unpauses it, and deleting the database loses every change made
   there. A name in `paused_projects` that no project of the team has is refused while one of them is not yet in the
   database, and only warned about after that; correct it anyway, as Kiln refuses to run once a new project appears in that
   team, until `kiln.toml` is fixed. A database that exists but cannot be read stops the pass. The factory's own
   settings (`config.json` and the
   merge scripts) are in the folder `factory_dir` names, outside every checkout; this repository carries CityLoom's in
   `crates/kiln-runtime/factory/cityloom`. The station prompts are shared by all products: set `agents_dir`
   to a copy of `crates/kiln-runtime/factory/agents`, outside every checkout. The factory folder's `scripts/` also hold the gates
   (`gate.py`) and the app capture
   (`capture-app.sh`): Kiln runs
   them from there, on the host and, mounted read-only at `/opt/kiln/factory`, in the gate and app sandboxes. `gate.py`
   is told the main checkout (`--main`) and reads CI's rules (`scripts/ci/`) there, never in the branch.
4. Build the sandbox images, make the secret files and fill in `[sandbox]` (see [Setting up the sandboxes](#setting-up-the-sandboxes)).
5. Give `gh` a GitHub token for this run: `export GH_TOKEN=$(python3 /path/to/factory_dir/scripts/app_token.py)` (run
   from the served repository's root; the token lasts about an hour).

## Setting up the sandboxes

Kiln's stations and gates run in Docker containers (Docker Engine 28 or newer; Kiln refuses an older one). A container is on an internal Docker network
of its own work item, with no route out: it reaches the package registries and the model provider only through Kiln's proxy,
which asks a policy (OPA) about every request. Kiln starts the proxy, OPA and a shared Postgres itself (`kiln-proxy`,
`kiln-opa`, `kiln-postgres`) and keeps them running. No sandbox holds a model credential: a station's Claude gets
`http://kiln-proxy:3129` as its base URL and a placeholder for the key, and the proxy puts the real key in.

1. Build the Cityloom toolchain image, from the served repository's main checkout (it reads Bazel's version
   in `.bazelversion` and Playwright's in `pnpm-lock.yaml`). It holds Bazel, the C toolchain, `just`, Node,
   Chromium and Claude Code; Bazel fetches compilers and crates itself. Kiln pins the sha256 of each Bazel release it
   installs (today 9.4.0 on amd64 and arm64), so another version or another architecture stops the build until its hash is in
   the `Dockerfile`. Cityloom requires Linux amd64 for Chromium and the crate hubs. On Apple silicon enable
   amd64 emulation in Docker. Build the image again after the `Dockerfile` or one of those versions changes; until then, a sandbox
   refuses to start. `[sandbox] image` names the tag (default `kiln-toolchain:3`):

   ```
   crates/kiln-runtime/sandbox/build-image.sh /path/to/cityloom kiln-toolchain:3
   ```

   Install `verification.toml` beside each repository's `config.json` in its trusted `factory_dir`.
   Kiln refuses sandbox verification if the file is missing or malformed. See the
   [verification profile](../guide/loops/implement.md#product-verification) for the command contract.

   Gates and the code flow's stations run from a warm image (`kiln-warm:<key>`) that Kiln builds on top of it from a commit
   of the served repository's main, with that commit's dependencies already downloaded (about 20 GB each; the two last used
   are kept). The first job after a change of those files builds it, which takes tens of minutes.

2. Build the proxy's image from the commit the `kiln-runtime` you run was built from. It is tagged `kiln-proxy:<commit>`, which
   is the version that `kiln-runtime` looks for, so build it again with each new build:

   ```
   crates/kiln-runtime/sandbox/build-proxy-image.sh
   ```

   Before you replace the binary that a daemon runs, stop the daemon and wait until its gates have ended
   (`pgrep -fl 'kiln-runtime (--|gate-sandbox)'` prints nothing; that finds only a daemon of this version, so for an older
   one see [the upgrade steps](../guide/upgrading.md#upgrading-from-kiln-workbenchtoml)). A gate is a process of its own that runs the
   binary as it is on the disk, so a new one under an old daemon gives two versions at work, and each makes the other's
   `kiln-proxy` again, which takes the running sandboxes' access away.

3. Make three secret files, each on one line and usable only by you (mode 0600 or 0400; Kiln refuses others). The first is the
   provider's API key: paste it into the file with an editor, never on a command line. The other two are random values that
   only Kiln uses. Make `db-secret` once and keep it: the database's passwords are derived from it. These commands make only
   the files that are missing:

   ```
   S=~/.config/kiln/secrets
   install -d -m 700 "$S"
   [ -e "$S/api-key" ] || install -m 600 /dev/null "$S/api-key"          # then paste the key with an editor
   [ -e "$S/proxy-admin-token" ] || (umask 077; openssl rand -hex 32 > "$S/proxy-admin-token")
   [ -e "$S/db-secret" ] || (umask 077; openssl rand -hex 32 > "$S/db-secret")
   ```

4. Fill in `[sandbox]` in `kiln.toml` with those paths and `policy_dir` (`crates/kiln-runtime/sandbox/policy`, or a copy of it that
   you edit). The table is required while `[implement]`, `[intake]`, `[ideate]` or `[feature]` is enabled, and a loop that makes a sandbox
   refuses without it.

Before stations run, Kiln checks the isolation of a sandbox made like theirs: no credential folder, main checkout, token, SSH
agent, `sudo` or Docker socket in it, and no way to the host, to an outside name or to an outside address.

What to know:

- **The source repository's git config must hold no credentials.** The repository is mounted read-only, so a sandbox can read
  its `.git/config`. Kiln refuses a remote URL with a user name or password in it. It does not look at `url.*.insteadOf` or
  `pushInsteadOf`, `http.*.extraHeader` or `credential.*`: keep credentials out of those yourself.
- **One Kiln daemon per Docker host.** Two daemons would treat each other's service containers, networks and database roles as their own.
- **A sandbox's `DATABASE_URL` can show up in its output**, password included. The password works only on Kiln's internal
  Docker networks, and only for that work item's databases.
- **The statement timeout is only a default.** Code in a sandbox can lift it for its own role. The limit that holds is the
  role's number of connections (`db_connection_limit`).
- **The live tests.** `cargo test -p kiln-runtime -- --ignored --test-threads 1` proves all of this on real Docker, with a
  made-up key and a stub for the provider. Stop the daemon first and remove `kiln-proxy` and `kiln-postgres` (`docker rm -f`;
  the database's volume stays): the tests use those names, and refuse to start while something has them.
  The gate job and the station run among them need `CITYLOOM_ROOT` (a checkout of the served repository, else they are
  skipped), and leave its warm image behind.
- **The policy decides which hosts a sandbox may reach**, by `registries` in its `data.json` (which has `github.com` and
  `gitlab.com` too). The `registries` of `kiln.toml` allow nothing: Kiln only proves, from inside the sandbox, that the first
  of them answers. To add a host, add it to `data.json`.
- **A changed policy** is taken up by the next pass or gate, which makes `kiln-opa` again; until OPA answers, a few seconds, the
  proxy refuses every request, so change it between runs. A policy file that cannot be read stops Kiln from making sandboxes.
- **A changed API key** is not taken up by itself: the proxy reads the key when it starts. Correct the file, then run
  `docker restart kiln-proxy`, between runs: a restarted proxy knows no sandbox, so a station or gate that is running loses its
  access. The next pass registers the sandboxes again.
- **Logs.** `docker logs kiln-opa` has every decision of the policy, and `docker logs kiln-proxy` says when the policy could not
  be asked (at most a line a minute). Docker keeps the last 250 MB of each service's log and 30 MB of a sandbox's, and drops a
  container's log when the container is made again: copy what you want to keep.
- **Quotas.** The policy limits each work item's provider tokens per day and each container's requests per hour
  (`data.json`). When Kiln opens the registries to a sandbox, it proves that they answer, and those requests count too.

Next: [Your first run](first-run.md).
