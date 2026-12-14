# The local engine

The engine runs a project's services on one machine from the project's Railway file (`.railway/railway.ts`): it
builds them, starts them in containers, makes each edit live and answers requests about them. It runs on a
person's laptop through `railway stack`, and in a Railway sandbox, where Railway's tools talk to it. It serves one
project directory and stops on SIGTERM (or Ctrl-C).

## The way in

A person uses `railway stack`:

| Command | What it does |
|---|---|
| `railway stack up [--service <name>]…` | starts the engine for the directory if none runs, then brings up the services (all of them, or those named) |
| `railway stack status [--json]` | the engine, the workspace's lock and each service's state and address |
| `railway stack logs [<service>] [--follow]` | a service's output |
| `railway stack exec <service> -- <command>` | runs a command in a service's container |
| `railway stack down` | stops the services, then the engine |

`railway stack serve` is the engine itself; `railway stack relay` carries JSON lines between a caller's standard
input and output and the engine's socket (Railway's tools reach a sandbox's engine through it).

## Transport

HTTP/1.1 on a Unix socket readable only by its user, in a private directory (`$XDG_RUNTIME_DIR/railway-dev`, else
`<temp>/railway-dev-<uid>`). Its path is in `engine.json` in the state directory (see Files). Bodies are JSON. A
request's body may be at most 32 MiB.

- A GET takes its arguments in the query string, with the names listed below (`true`/`false`, numbers, a list as
  the key repeated). A wrong type is a 400 that names the key. GETs are never cached.
- A write (POST, PUT, PATCH) takes a JSON body. Send `Idempotency-Key: <id>` (letters, digits and `._:-`, up to 120)
  to make a retry safe: a write asked again under the same key is answered from its first asking, never carried
  out twice. A write cut short by a restart answers 409 `interrupted` when asked again.
- While a forked sandbox is being made ready, or after that failed, most routes answer 503 with the step reached.
  While the workspace is sealed for a snapshot, edits, runs and bring-ups wait up to 20 s, then answer 423.
- Replies carry `where`: the sandbox, the branch, the workspace's generation and the one live now.

## Routes

| Method and path | What it does |
|---|---|
| `GET /v1` | who the engine is (`pid`, `stamp`, `sandbox`, `startedAt`), `api: "v1"`, its `features`, and `doors`: `{ v1: { total, noRoute }, legacy: { total: 0, routes: {} } }`, the requests taken on `/v1` and those it answered "no route" (`legacy` is always nothing: the older door is gone) |
| `GET /v1/status?look=` | the workspace and every service: lock, modes, addresses, restarts, databases; `look` adds a named look |
| `POST /v1/up` | brings services up: `{ services: [] }` (or no body) from the Railway file, `{ services: ["web"] }` only those, or a plan or start document |
| `GET /v1/up` | the bring-up in hand or last ended: its state, step, services and failure |
| `GET /v1/plan/source` | where the plan in force comes from |
| `POST /v1/down` | stops the services, and keeps them stopped |
| `POST /v1/start` | starts again what `down` stopped |
| `GET /v1/services/{service}/logs?lines=&since=` | a service's recent output |
| `GET /v1/dev` | every service's mode (dev server, restarts on edit, production image) |
| `GET /v1/services/{service}/dev` | one service's mode |
| `PUT /v1/services/{service}/dev` | sets how a service runs in dev: `{ command }`, `{ forbid: true }` or `{ clear: true }` |
| `GET /v1/files?glob=` or `?path=` | lists the workspace's files |
| `GET /v1/files/{path}?from=&to=` | reads one file (lines `from` to `to`) |
| `POST /v1/files/read` | reads several files: `{ files: [{ path, from?, to? }] }` |
| `PATCH /v1/files` | edits files: `{ operations: [...] }`, each with the hash of what it replaces; `confirm: true` waits until the edit is live |
| `GET /v1/search?pattern=&globs=&context=&max=` | searches the workspace |
| `GET /v1/git` | the repository's state |
| `POST /v1/runs` | runs a command in the workspace or a service (`{ command, in? }`), a cron service's job (`{ job }`), or an edit then a command |
| `GET /v1/runs/{name}?timeoutSec=` | a named run as it stands, waiting up to `timeoutSec` for it to end; 404 when no run has that name |
| `POST /v1/checks` | builds the production images and checks the services against them |
| `GET /v1/checks/{id}` | a check's whole result, by its id |
| `GET /v1/wait?needs=&timeoutSec=` | waits until the workspace's generation `needs` is live, or it failed |
| `GET /v1/railway-file` | the Railway file, evaluated |
| `GET /v1/proposal?asked=` | a Railway file proposed from the code |
| `POST /v1/proposal` | writes the proposed Railway file |

### In a sandbox

These exist only when the engine runs in a Railway sandbox (named by `RAILWAY_SANDBOX_ID`, or by the sandbox's seed
record beside its workspace). Anywhere else they answer 404.

| Method and path | What it does |
|---|---|
| `GET /v1/sandbox/alive` | whether there is work in hand, and how long the sandbox has been idle |
| `POST /v1/sandbox/host` | records the address the sandbox is reached at |
| `GET /v1/sandbox/attach` | held open by a relay as a stream of JSON lines: requests the engine sends up to the caller |
| `POST /v1/sandbox/upward` | sends a request up the attached stream and waits for its answer |
| `POST /v1/sandbox/upward/reply` | a caller's answer to a request that went up |
| `POST /v1/sandbox/fork-ready` | makes a fork of a sandbox ready and starts its services |
| `PUT /v1/sandbox/forks` | the sandbox's record of its forks |
| `POST /v1/sandbox/take-check` | takes a check's result over from a fork |
| `POST /v1/sandbox/seal` | seals the workspace for a snapshot |
| `POST /v1/sandbox/unseal` | lifts the seal |

### The router's port

The project's router (a container the engine runs) asks the engine before it answers a request: `GET /hold?service=`
on the hold port (its number in `hold-port` in the state directory) answers once that service's newest generation is live,
or at most 60 s later. It is not part of the API.

## Files

The engine keeps its state in one private directory, the state directory. In a sandbox it is `.railway/local/` in
the project (kept out of git by its own `.gitignore`). Anywhere else it is outside the checkout, so nothing a
repository carries is ever read as state: `<state home>/<folder>-<hash>`, named by the project's folder and a hash of
its real path. The state home is `$XDG_STATE_HOME/railway/stacks`; without it, `~/.railway/stacks` on macOS and
`~/.local/state/railway/stacks` elsewhere. `railway stack status` prints the directory. Nothing in it is for editing.

| Path | What it is |
|---|---|
| `.railway/railway.ts` | the project's Railway file: what runs |
| `.railway/local.env` | the person's own values for variables, read at every bring-up |
| `engine.json` | in the state directory: how a client finds the engine, `{ pid, socket, stamp, startedAt, args, instance, mode, sandbox }` |
| `engine.log` | in the state directory: what the engine printed when started in the background (set aside as `engine.log.1` past 10 MiB) |
| `compose.json` | in the state directory: the Compose project the engine renders and runs |
| `events.ndjson` | in the state directory: the bring-up's events, one JSON line each |
| `/_railway/state.json`, `/_railway/changes.json` | on the router: the project's state and its uncommitted changes, for the Railway panel |

## Settings

| Variable | What it changes |
|---|---|
| `RAILWAY_DEV_START_TIMEOUT` | how long a service has to become healthy |
| `RAILWAY_DEV_START_TIMEOUT_SCALE` | a factor on every start timeout (a slow machine) |
| `RAILWAY_DEV_RAILPACK` | the Railpack binary to build with, in place of the one the engine fetches |
| `RAILWAY_DEV_NETWORK_GUARD` | `off` leaves the network guard uninstalled |
| `RAILWAY_DEV_PRODUCTION_BUILD` | when the production image is built: `check` only when a check asks for it, `background` by itself once edits have been quiet for 60 s (the default on two or more CPUs) |
| `RAILWAY_DEV_LEND_DIR` | where the Railway SDK lent to the Railway file is written, in place of the CLI's cache |
| `RAILWAY_SANDBOX_ID` | set by Railway in a sandbox: the sandbox the engine serves |

## Stopping

SIGTERM, SIGINT and, off a sandbox, SIGHUP stop the engine: it removes its socket and stops watching the workspace.
The services' containers keep running; `railway stack down` stops them first.
