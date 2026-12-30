# Running the daemon and the webhooks

`kiln-runtime --config <kiln.toml> --root <main checkout>` is one long-running process, run by one launchd job
(`deploy/kiln.daemon.plist.example`). It holds a queue of wake-ups, a sweep that runs every loop on a timer (`[daemon]
sweep_secs`, default 600) and, when `[hooks]` is set, a webhook receiver on `127.0.0.1` that turns GitHub and Linear events
into wake-ups for the loops. It runs only the loops `kiln.toml` enables (`--dry-run` runs every configured loop, each dry,
enabled or not). Each loop has one worker for each product it can run for (the root repository is the one unit when `kiln.toml` lists no products), and the
wake queue, back-off, in-flight slot and pass lock are kept for each loop and product: a slow or failing product does not hold
up another's pass of the same loop. Without `[hooks]`, or while the tunnel is down, the sweep alone still moves work.
Only `/hooks/github` and `/hooks/linear` answer, each checked against its secret's signature.

## Set-up, in order

You run every step.

1. **Tunnel.** Create a Cloudflare named tunnel and a DNS hostname for it (`cloudflared tunnel create <name>`,
   `cloudflared tunnel route dns <name> <public hostname>`). Copy `deploy/cloudflared.example.yml` to the tunnel's config, fill in
   the tunnel id, credentials file and hostname, and run `cloudflared tunnel run <name>`. Its own launchd job is yours to set up.
2. **Two secrets.** Make one random secret per source, each in its own file with mode 0600, never pasted into a chat, an
   issue, a log or a command line:
   `openssl rand -hex 32 > /path/to/github-webhook-secret && chmod 600 /path/to/github-webhook-secret` (the same for the
   Linear file; `umask 077` first avoids a window with a wider mode). In `kiln.toml` add `[hooks]` with `public_host` (the
   hostname from step 1), `code_host_secret_file`, `tracker_secret_file` and `tracker_org`; `deploy/kiln.example.toml` lists every key
   and its default.
3. **Register the webhooks.**
   - GitHub: the factory GitHub App's webhook. URL `https://<public hostname>/hooks/github`, the GitHub secret, events:
     pull request, pull request review, pull request review comment, check suite, workflow run, push.
   - Linear: a webhook for the team Cityloom. URL `https://<public hostname>/hooks/linear`, the Linear secret, resources:
     issues and comments.
4. **Dry run.** `kiln-runtime --dry-run --config <kiln.toml> --root <main checkout>` and watch its output. A bad `[daemon]`
   or `[hooks]` key stops it. A dry run does not check the loops' switches or `[sandbox]`: a live daemon says at start-up
   which loops it does not run and why, and refuses a sandbox pass when the sandboxes' infrastructure is not ready. Every
   configured loop runs in its own dry-run mode,
   enabled or not, so nothing is written to Linear, GitHub or git. Trigger a few events (comment on an issue, push a
   branch) and read the `hook ...` lines. Stop it with Ctrl-C or SIGTERM.
5. **Capture, once.** Set `capture = true` in `[hooks]` and restart the dry run. The receiver keeps the latest verified body of
   each source and event type in `hook-capture/`, beside the database file (`<source>-<event>.json`, mode 0600). Compare
   them with `crates/kiln-runtime/tests/fixtures/hooks/`. If a real payload has a different shape from its fixture, the event map must change
   first: do not enable any loop until then. Then set `capture` back to `false`.
6. **The switch.** One loop at a time, in this order for each: (a) unload that loop's old launchd job, if one is installed
   (`launchctl bootout gui/$(id -u)/app.cityloom.kiln.<loop>`) and confirm its process has exited (for example
   `pgrep -f 'kiln.* once'` shows none, or its log is quiet); (b) set `enabled = true` in its section of `kiln.toml` (merge
   first, then implement); (c) load the daemon job (`launchctl bootstrap gui/$(id -u)
   <file>`). If the daemon is already running, restart it with `launchctl kickstart -k gui/$(id -u)/app.cityloom.kiln.daemon`
   (or `bootout` then `bootstrap`): a stop lets a running pass finish for `grace_secs` (60; the plist's `ExitTimeOut` (120) must stay above `grace_secs` plus a clean-up margin, or launchd kills the daemon first and orphans sandboxes), and a loop that was not enabled
   is picked up only after that restart. The daemon has to be the only thing that runs a loop. An installed daemon job from an older build passes
   `daemon` as the first argument, which is now refused: remove it before loading the new binary.

## Watching it

The workbench's health page shows what the daemon last recorded (see [The workbench](workbench.md)).

The log (`kiln-daemon.log` in the plist) holds lines that start `kiln-runtime daemon:`:

- `hook <source> <event> <id> -> <outcome>`: one delivery and what became of it (queued, nothing to queue, or why it was refused).
  No secret, address or payload is logged. A `?` is a part not known. `refused <status>` and `no whole body` are a hook
  request turned down while its body was being read; `queue full, dropped` and `shutting down, dropped` name a delivery to
  send again from its source. Some requests leave no line: another path, host or method, and headers that cannot be read
  or are over the limits (16 KiB, 64 of them).
- `hook connections are being dropped: <why>`: too many are open at once, or the daemon cannot start a thread for them.
  Said once until one is served again.
- `the <loop> loop (<product>) ...`: a line about one product's loop, such as `... found its lock busy; its wake-up was dropped
  after N tries` or `... worker hit a store error: ...`.
- `running N loop(s): <product> (<loop>, ...), ...` (at start-up): the loops that run for each product, each counted once.
- `the <loop> loop (<product>) is not run: <reason>` (at start-up): it is not enabled, or its settings are incomplete, in
  `kiln.toml` or in every one of that product's repositories.
- `the <loop> loop (<product>) was refused: ...`: the pass itself refused to run (a switch, the configuration or the host is not
  ready).
- `the decisions of <product> could not be recorded: ...`: the shadow pass after a run failed; the run itself is not affected.
- `warning: no GitHub webhook delivery for N min although sweeps found changes; check the webhook and the tunnel`: see below.
- `info: no Linear webhook delivery ...`: the same for Linear, information only.
- `panic in thread ...`, `loop <loop> exceeded its deadline; exiting`: see below.

**Silent source.** A source is silent when it has delivered nothing for `[hooks] silent_secs` (default 1800) while a sweep
found changes (a run that acted). A source not heard since the daemon started counts from the start. It is logged once per
window, and the time survives a restart. GitHub's is a `warning`. Linear's is only an `info`, because whether Linear sends
events for the factory identity's own changes is not confirmed.

**Kill, sleep, hang.** A killed daemon restarts through KeepAlive (10 s apart), starts a pass again from the records, and
repeats no write. A pass that panics is recorded and the other loops, the other products' runs of that loop and the receiver
keep going; that product's loop is backed off (60 s, doubling to 10 minutes, back to nothing after a success) and the sweep
brings its work back. A hung run still restarts the whole daemon: a pass past its deadline (`deadline_<loop>_secs`) makes the
daemon exit 70, and launchd restarts it, which interrupts every product's runs. The timeout is recorded against that
product's loop alone and counts toward its back-off, so after the restart only that product's loop is backed off.
After a sleep the daemon notices the clock jump and runs a sweep. SIGTERM lets a running pass finish for
`grace_secs` (default 60), then interrupts it.

**Journal mode (a deliberate deviation).** The design asked for SQLite's WAL journal. The store keeps the default rollback
journal instead, with short `IMMEDIATE` transactions and a 10 s `busy_timeout`, because the phase 4 workbench's read-only reader must work without depending on `-wal` and `-shm` files
(a read-only open of a WAL database needs them, and cannot create them).

**Config.** `[daemon]` (sweep, merge window and cap, grace, lock retry, per-loop deadlines) and `[hooks]` (port, public host,
two secret files, Linear organisation, default branch, silent window, capture) are in `deploy/kiln.example.toml`, every key with
its default. A bad key stops the daemon from starting. A missing, empty or group- or world-readable secret file stops the
receiver only; the loops keep running on the sweep.

## Upgrading

From a daemon that kept one worker per loop:

- The old `<kind>.lock` files and the `daemon_loops` table are left behind and no longer used; the lock files may be deleted.
- Wake-ups queued before the upgrade are closed at the first start, and the start-up sweep queues one for every loop and
  product in their place. A back-off in force is forgotten.
- Passes of different products now overlap, so the sandboxes open at once and the simultaneous requests to Linear and GitHub
  grow with the number of products. Nothing caps the passes; `[implement] heavy_limit` still bounds the heavy steps of all
  products together.

Renaming a product in `kiln.toml` makes it a new one to the daemon: at the next start its queued wake-ups are retired, its
back-off is reset, and ideate, when enabled, is due at once, because its last pass is recorded under the old name.

## Unproven

- Real payload shapes (the fixtures come from the published schemas, not from deliveries).
- Linear delivery for the factory identity's own changes.
- Wake-from-sleep behaviour.
- Tunnel behaviour across sleep.
- Everything not watched live.
