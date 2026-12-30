# Troubleshooting

Kiln refuses to act when it cannot tell that acting is safe. It says why on stderr, which launchd sends to
`kiln-daemon.log`.

| Symptom | Cause and what to do |
| --- | --- |
| The daemon exits 2 at once | Usage or configuration. It prints every problem found. See [Configuration](../reference/configuration.md). |
| The daemon exits 1 | Another daemon holds the database. Run one per Docker host. |
| The daemon exits 70 | A pass passed its deadline (`[daemon] deadline_<loop>_secs`); launchd restarts it. |
| `the <loop> loop (<product>) is not run: ...` | It is not enabled, or its settings are incomplete for that product. |
| `the <loop> loop (<product>) was refused: ...` | A switch, the configuration or the host is not ready. |
| `another pass is running` | A pass of that loop holds its lock file beside the database. |
| A token or secret file is refused | Its mode must be 0600 (`[sandbox]` files may be 0400). `chmod 600 <file>`. |
| `the team <team> has no state named ...` | Create the state in Linear, or remove it from [`config.json`](../reference/factory-config.md). |
| A sandbox refuses to start | Build the [toolchain and proxy images](../getting-started/installation.md#setting-up-the-sandboxes) again. |
| `Claude login failed` | Correct the file `[sandbox] api_key_file` names, then `docker restart kiln-proxy` between runs. |
| `Claude limit reached` | The provider's usage limit; the pass stops and a later one goes on. |
| `REFUSED budget: ...` | The work item spent its [cap](budget.md). |
| `REFUSED budget unreadable: ...` | The proxy is down. |
| `blocked by an open stop (...)` | [Clear the stop](loops/merge.md#clearing-a-stop) after putting the state right. |
| A work item stays handed back | Its wait label is still on. See [Handed Back](delivery-line.md#handed-back). |
| Your approval of a plan is ignored | You must be in `allowed_authors`, and Linear's key must belong to a user other than you. See [the delivery line](delivery-line.md). |
| `no GitHub webhook delivery for N min` | Check the webhook and the tunnel. The sweep still moves the work. |
| The workbench says stale | A repository has not been recorded without read errors for `stale_after_secs`. Its Health page says which. |

## Logs

- The daemon's log: lines start with `kiln-runtime daemon:`. See [Watching it](daemon.md#watching-it).
- `docker logs kiln-opa`: every decision of the network policy.
- `docker logs kiln-proxy`: when the policy could not be asked.
