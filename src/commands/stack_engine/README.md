# The local engine

The engine runs a project's services on one machine from the project's Railway file (`.railway/railway.ts`): it
builds them, starts them in containers, makes each edit live and answers requests about them. Anyone runs it on
their own machine through `railway stack`; a program that hosts machines for others can start it too and drive it
with the operations under [Operations a host asks for](#operations-a-host-asks-for). It serves one project directory
and stops on SIGTERM (or Ctrl-C).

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
input and output and the engine's socket (a program on another machine reaches the engine through it).

## Transport

HTTP/1.1 on a Unix socket readable only by its user, in a private directory (`$XDG_RUNTIME_DIR/railway-stack`, else
`<temp>/railway-stack-<uid>`). Its path is in `engine.json` in the state directory (see Files). Bodies are JSON. A
request's body may be at most 32 MiB.

- A GET takes its arguments in the query string, with the names listed below (`true`/`false`, numbers, a list as
  the key repeated). A wrong type is a 400 that names the key. GETs are never cached.
- A write (POST, PUT, PATCH) takes a JSON body. Send `Idempotency-Key: <id>` (letters, digits and `._:-`, up to 120)
  to make a retry safe: a write asked again under the same key is answered from its first asking, never carried
  out twice. A write cut short by a restart answers 409 `interrupted` when asked again.
- While a cloned machine is being rebound, or after that failed, most routes answer 503 with the step reached.
  While the workspace is sealed for a snapshot, edits, runs and bring-ups wait up to 20 s, then answer 423.
- Replies carry `where`: the machine (`machine`: `{ id }`, when the engine was started with `--machine-id`), the clone's label (`clone`), the branch, the workspace's generation and the one live now.

## Routes

| Method and path | What it does |
|---|---|
| `GET /v1` | who the engine is (`pid`, `stamp`, `machineId`, `startedAt`), `api: "v1"`, its `features`, and `doors`: `{ v1: { total, noRoute } }`, the requests taken on `/v1` and those it answered "no route" |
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

### Operations a host asks for

A program that runs machines for others (a host) starts the engine with flags saying what the machine is, and asks
for these operations. They answer 409 when the engine was started without `--machine-id`.

| Method and path | What it does |
|---|---|
| `GET /v1/machine/alive` | whether there is work in hand, and how long the machine has been idle |
| `POST /v1/machine/rebind` | the machine was cloned or restored: takes its new identity and addresses, adopts the state the disk carried, and starts its services |
| `PUT /v1/machine/related` | the host's record of machines cloned from this one |
| `POST /v1/machine/adopt-check` | takes over a check's result recorded by the machine this one was cloned from |
| `POST /v1/machine/pause` | stops writing and lets services settle so the disk can be snapshotted |
| `POST /v1/machine/resume` | carries on after a pause |
| `GET /v1/upward/attach` | held open by a relay as a stream of JSON lines: requests the engine sends up to the host |
| `POST /v1/upward` | sends a request up the attached stream and waits for its answer |
| `POST /v1/upward/reply` | the host's answer to a request that went up |

`railway stack serve` flags a host passes:

| Flag | Meaning |
|---|---|
| `--machine-id <id>` | the machine's identity; state on the disk recorded under another identity is adopted only by a rebind |
| `--dedicated-machine` | the machine is dedicated to the engine, never a person's own computer (needs `--machine-id`) |
| `--state-in-project` | keep the state in `<project>/.railway/local`, where the host reads it |
| `--rebind <file>` | rebind once serving, with this document |
| `--prepare-stop-file <file>` | where to write the prepare-to-stop script the host runs before it stops the machine |
| `--volume-root <dir>` | subdirectories of `<dir>` may be mounted into containers as volumes |
| `--listen-all` | publish the project's routes on every address |
| `--pass-environment` | children keep the engine's whole environment |
| `--may-stop-docker` | the prepare-to-stop may stop the machine's Docker |
| `--block-network <cidr>` | block new connections from the machine and its containers to this network (repeatable) |
| `--records-dir <dir>` | where the host keeps records for the engine (`seed.json`, `origin.json`, `clone.json`); without it nothing outside the project is read |
| `--snapshot-file <file>` | a file outside the project every snapshot also vouches for (repeatable) |
| `--snapshot-store <dir>` | a directory outside the project (a data store, such as Docker's volume directory) every snapshot also checks for writes (repeatable); without it none is walked |
| `--dns <ip>` | a resolver containers are given while networks are blocked (repeatable); default: the machine's own |
| `--rebind-record <file>` | where a `--rebind` start writes its record; without it none is written |
| `--prepare-stop-deadline-secs <n>` | the prepare-to-stop script ends its run within `n` seconds |

The last four change the machine itself, so each also needs `--dedicated-machine`; without it they do nothing, and
`--block-network` refuses to start. Only `--dedicated-machine` makes a machine dedicated; where a project sits never
matters. A command `/runs` starts in the workspace or a service starts from a cleared environment unless
`--pass-environment` is given on a dedicated machine, and the engine's stop ends it.
`--block-network` installs an nftables table of its own (`inet railway_stack_guard`) before anything starts, and the
engine starts nothing when `nft` cannot install it; without the flag no firewall is touched. With
`--listen-all`, nothing guards the apps and the hold port but the machine's own network policy. With
`--prepare-stop-file` the engine writes there a script the host runs before it stops the machine (`serve --prepare-stop`
with the engine's own flags, and any the host adds when it runs the script).
What a hosting caller must now pass for the behaviour it may expect:

- **DNS while networks are blocked.** No resolver is chosen for the caller. Without `--dns`, containers use the
  machine's own resolvers, which the block keeps open, so a resolver inside a blocked network answers them. To keep
  containers off those resolvers, pass the public ones you want (for example `--dns 8.8.8.8 --dns 1.1.1.1`).
- **Data stores in a snapshot.** Docker's volume directory is no longer walked by default. To have a snapshot check
  it, pass `--snapshot-store <docker root>/volumes`.
- **Commands from `/runs`.** They start from a cleared environment, so one that needs the machine's credentials
  (`git push` through a credential helper) needs `--pass-environment` with `--dedicated-machine`. Every engine stop
  ends them, including the stop of an engine whose binary was replaced.

`railway stack relay` takes `--machine-id`, `--state-in-project` and `--search-root <dir>` (the newest engine of a
project directly under `<dir>`).

### The router's port

The project's router (a container the engine runs) asks the engine before it answers a request: `GET /hold?service=`
on the hold port (its number in `hold-port` in the state directory) answers once that service's newest generation is live,
or at most 60 s later. It is not part of the API.

## Files

The engine keeps its state in one private directory, the state directory. With `--state-in-project` it is
`.railway/local/` in the project (kept out of git by its own `.gitignore`). Otherwise it is outside the checkout, so nothing a
repository carries is ever read as state: `<state home>/<folder>-<hash>`, named by the project's folder and a hash of
its real path. The state home is `$XDG_STATE_HOME/railway/stacks`; without it, `~/.railway/stacks` on macOS and
`~/.local/state/railway/stacks` elsewhere. `railway stack status` prints the directory. Nothing in it is for editing.

| Path | What it is |
|---|---|
| `.railway/railway.ts` | the project's Railway file: what runs |
| `.railway/local.env` | the person's own values for variables, read at every bring-up |
| `engine.json` | in the state directory: how a client finds the engine, `{ pid, socket, stamp, startedAt, args, instance, mode, machineId? }` |
| `engine.log` | in the state directory: what the engine printed when started in the background (set aside as `engine.log.1` past 10 MiB) |
| `compose.json` | in the state directory: the Compose project the engine renders and runs |
| `events.ndjson` | in the state directory: the bring-up's events, one JSON line each |
| `/_railway/state.json`, `/_railway/changes.json` | on the router: the project's state and its uncommitted changes, for Railway's dashboard |

## Settings

The engine reads no environment variable to decide what it does. These `railway stack serve` flags change it:

| Flag | What it changes |
|---|---|
| `--start-timeout <seconds>` | how long a service has to become healthy, at least |
| `--start-timeout-scale <factor>` | a factor on every start timeout (a slow machine) |
| `--railpack <path>` | the Railpack binary to build with, in place of the one on PATH or the one the engine fetches |
| `--production-build check\|background` | when the production image is built: `check` only when a check asks for it, `background` by itself once edits have been quiet for 60 s (the default on two or more CPUs) |

`railway mcp --engine-dir <dir>` sends every MCP message through the engine of the project at `<dir>` instead of
Railway's MCP server, with no login.

## Stopping

SIGTERM, SIGINT and, without `--machine-id`, SIGHUP stop the engine: it removes its socket and stops watching the workspace.
The services' containers keep running; `railway stack down` stops them, with or without a running engine.
