# Stage 3: one sandbox for a model session and the running app: what is proven, and what the owner runs

Status: the isolation is built from machinery that already runs a model beside the app (the product owner's station); the
parts that exist only for exploring are tested here. **Not yet proven live**: no sandbox image can be built or run in the
environment that wrote this, so the end-to-end run below is the owner's, and `[explore] enabled` stays `false` until it passes.

## The question

Can a read-only model station and the running app share one sandbox so that the model reaches the model provider only through the
proxy, the app only on `127.0.0.1`, nothing else, and has no secret in its environment?

## Answer from the code: yes, by the product owner's path

The product owner already runs this way (`Station::ProductOwner`, `Role::App`, `provision_model_sandbox` in
`sandbox/runner_provision.rs`). The explore station is a second user of it, not a new mechanism. Each property and where a test
pins it:

| Property | How it holds | Pinned by |
| --- | --- | --- |
| The app runs beside the model, on loopback | The sandbox is provisioned with the `app` role: the app's tools, its own database (`DATABASE_URL`) and `E2E_PORT` | `runner_provision::tests` (product owner, `Role::App`: the database and the port reach the station) |
| The model reaches only the provider | After the fetch, `set_network(Network::Provider)`; if it cannot be set, the model never runs | `runner_provision::tests`: the last `set_network` of every provisioned role is `Provider`, and nothing else the model runs is told of a proxy |
| No secret in the model's environment | The station's environment is three in-sandbox constants (`E2E_PORT`, `DATABASE_URL`, `PLAYWRIGHT_BROWSERS_PATH`); the API key's file is never mounted | `runner_provision::tests::database_url_reaches_the_station_environment_but_no_secret_does` |
| A secret in anything that leaves is caught | `runner_scan` kills the model's processes, then scans the answer and every output (`runner_owner::take`) for the key | `runner_owner::tests`, `runner_scan::tests` |
| The model cannot write outside its scratch folder or leave anything but plain files | `runner_owner::make_dir` / `take`: plain `.png` files, size caps, never links | `runner_owner::tests` |
| The model cannot drive the browser beyond the vocabulary, or leave the app's origin | The trusted driver (`scripts/explore-driver.cjs`) and `explore::driver::parse_action` accept `goto` (a path of the app only), `read_text`, `screenshot` | `explore::driver::tests`, `explore-driver.test.cjs` |
| A session ends at its turn and time limits | The driver counts turns and minutes (`stopReason`, `session::stop_reason`; a refused action counts, an unreadable state ends the session). The driver runs as the model's user, so the model could reset its own count: the hard bounds are the station's timeout (`[runner.stations.explore]`) and the work item's token cap | `explore::session::tests`, `explore-driver.test.cjs`, the runner's timeout tests |

What is new in this stage and not yet wired: the station itself (`Station::Explore`, Task 6) and `explore::session::run`, which is a
thin builder of a `StationJob` for `run_station` once the station exists. The driver is put in the sandbox with `StationJob.files`.

## What is not proven

1. That the driver's Chromium start (`connectOverCDP` after a detached launch) works in the real image: Playwright's version and
   the browsers' place are the image's. The driver's pure parts are tested; its browser part has never run.
2. That the model, given only the driver, can explore usefully, and that one `claude` call with `EXPLORE_SCHEMA` answers within the
   schema (Stage 2's note: avoid `oneOf`/`allOf` at the top level).
3. That the app's pages reach `127.0.0.1` while the network is `Provider`: true for the product owner, whose app is loopback too.

## What the owner runs (once, by hand, before enabling `[explore]`)

1. Build the image as for any live run.
2. Start an exploring session against a checkout of the app with the driver in place, and check by hand: `curl https://example.com`
   from the sandbox fails; `env` shows no key; `goto` with an absolute address is refused; the 61st action answers `stop`.
3. Run the fixture check: the model is told to `goto /` and `read_text h1`; both answer.

## Decision

The isolation does not need a mechanism of its own. Continue with the station and the driver (Tasks 5 to 7). The design's fallback (the
crawl alone, without the model's exploring) is taken only if the owner's run above shows the isolation cannot hold; it drops
Task 6 and the `dedupe` part of Task 7, and nothing else.
