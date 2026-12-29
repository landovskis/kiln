# Upgrading

## Each repository's own source clone (`[workspace]` only)

With a `[workspace]`, the stations no longer read `[runner] source_repo` and `source_remote`. The first pass of each
repository that runs a station clones `<dir>/<owner>/<repo>/source` from `https://github.com/<repo>.git`, with the
host's git credentials (`gh auth setup-git`), even if `source_remote` was an SSH address. The old `source_repo` folder is
left on disk and may be deleted, and the two keys may be removed. Without a `[workspace]` nothing changes.

## Upgrading from `kiln-workbench.toml`

The workbench used to have a file of its own, which is not read any more. It can now also pause a project, and only a
`kiln-runtime` of this version obeys that: a new workbench beside an old daemon accepts a pause that the daemon ignores,
and it keeps starting paid work. `kiln-runtime` is also only the daemon now: it refuses the old commands. Upgrade in this
order:

1. Stop what runs the old `kiln-runtime`: the daemon (`launchctl bootout gui/$(id -u)/app.cityloom.kiln.daemon`, or stop
   the one you started by hand) and every scheduled loop job. Unload each
   `app.cityloom.kiln.<loop>` job and delete its file from `~/Library/LaunchAgents/`, and remove the cron lines: the new
   `kiln-runtime` refuses their commands. The daemon runs those loops instead, each one that has `enabled = true` in
   `kiln.toml`. Then wait until `pgrep -fl kiln-runtime` prints nothing: it lists every old daemon, loop run and gate that
   is still going (and any other process with `kiln-runtime` in its command line, such as an open log or editor; the
   workbench is `kiln-workbench`, so it is not listed for its name).
2. Build both commands and the front end, from the repository root, and put the commands where your launchd jobs run them
   from: `cargo build --release -p kiln-runtime -p kiln-workbench`, then `./scripts/build-workbench.sh`. Build the proxy's
   image again too, if you use the sandboxes.
3. In the daemon's launchd job, delete the `daemon` argument (`deploy/kiln.daemon.plist.example` shows the arguments), then
   start it: `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/app.cityloom.kiln.daemon.plist`. (`kickstart` does
   not read a changed file.) Leave `paused_projects` and `paused` in `kiln.toml` as they are: the daemon obeys them until
   its first recording, after the first live run of a loop, copies them to the database. A `--dry-run` daemon copies
   nothing. Before you go on, read the daemon's log (`kiln-daemon.log` in the plist): it must say
   `kiln-runtime daemon: running N loop(s); stop it with SIGTERM`, with N at least 1. If it says
   `another daemon already holds the lock beside <db_path>; this one does not start`, an old daemon is still running: go back
   to step 1.
4. Move the settings and restart the workbench:
   - In `kiln.toml`, add a `[workbench]` table and move `port`, `static_dir`, `hidden_token_file` and `stale_after_secs`
     into it (the last two only if you set them). `db_path` is already there; the old `repo` and `[[projects]]` keys of
     the workbench's file have no successor.
   - Delete `kiln-workbench.toml`.
   - Point `--config` at `kiln.toml`: in your launchd job (`~/Library/LaunchAgents/app.cityloom.kiln.workbench.plist`,
     then `launchctl bootout` and `bootstrap` it as above), or wherever you start it by hand.

Going back to an older `kiln-runtime` returns control of pauses to `kiln.toml`, as it does not read them from the
database: first set `paused_projects` (for a project listed by hand, `paused`) there to what the Projects page shows. Its
daemon also needs the `daemon` argument back. When you upgrade again, the pauses still in the database apply at once, over
what you set in `kiln.toml` in the meantime. So do step 4 before you start the daemon in step 3 (the workbench works
without it), check the Projects page, and pause there what must not run.

## Upgrading from `kiln-gui`

The command, its config file and its launchd job were called `kiln-gui`; the old names are not read. First build and
restart the daemon (steps 1 to 3 of the section above). Then do these in order, so that the old service no longer holds
the port:

1. Stop the old service: `launchctl bootout gui/$(id -u)/app.cityloom.kiln.gui`, then delete
   `~/Library/LaunchAgents/app.cityloom.kiln.gui.plist`. If you started it by hand instead, stop that process.
2. In the checkout, delete what is left of the old crates: `rm -rf crates/kiln-gui crates/kiln-gui-server crates/kiln-gui-bin`.
   Git leaves their untracked build output (`dist`) behind, and a folder under `crates/` without a `Cargo.toml` stops
   every cargo command.
3. Move the settings of your `kiln-gui.toml` into `kiln.toml` (see the section above), then delete it.
4. In `[workbench]`, set `static_dir` to the checkout's `crates/kiln-workbench/dist`.
5. Build the front end (`./scripts/build-workbench.sh`) and the command (`cargo build --release -p kiln-workbench`).
6. Copy `deploy/kiln.workbench.plist.example` to `~/Library/LaunchAgents/app.cityloom.kiln.workbench.plist`, replace
   the placeholders, and `launchctl bootstrap` it as above.

To look at the workbench without a real store, write a fixture database and a matching config, a `kiln.toml` for the
workbench alone (it refuses to overwrite a file, reads nothing real, and `--stale` makes the newest decision two hours old). It includes running work, a feed and a
withheld feed, whose leases last six hours:

```
cargo run -p kiln-workbench --example make_fixture --features test-support -- /path/fixture.db
kiln-workbench --config /path/kiln-workbench.fixture.toml
```

## Before this binary replaces the live loops

- **It changes the live merge and deploy loops at once**, whatever the new settings say: a red batch is bisected instead of
  handed back whole; a failed deploy files an Urgent fix work item in the intake state; a failure a person cleared makes the
  deploy loop wait. The off switches are `[merge] bisect_max_runs = 0` and `[deploy] file_fix = false`. Set them before the
  first pass if the old behaviour is wanted while the new one is watched.
- **Check CityLoom's real `kiln.toml` for stray keys** in `[merge]`, `[deploy]`, `[plan]`, `[notify]` and `[budget]`. Unknown
  keys there are now refused (`merge.<key> is not a setting of the merge loop`, and so on), which stops that loop or command
  rather than ignoring the key. `[intake]` and `[implement]` keys are still not checked.
