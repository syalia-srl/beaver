# beaver 3.0 CLI

`beaver.cli` is the installed console script for the 3.0 release-candidate
wheel. It is the bounded CLI delivery under #125 and #136, not a claim of full
2.5 parity. The local engine and the HTTP transport are the same code paths the
Python API uses; the CLI adds argument parsing, JSON I/O and process exit
codes.

## Install

The console script is declared in the wheel unconditionally, but `typer`
belongs to the optional `cli` extra:

```bash
pip install 'beaver-db[cli]'           # local commands
pip install 'beaver-db[cli,remote]'    # local commands, `serve`, and --url
```

Behavior by install set:

| Installed | `beaver --version` / `--help` | local commands | `--url` commands | `serve` |
|---|---|---|---|---|
| base wheel | exits 1 (`No module named 'typer'`) | exits 1 | exits 1 | exits 1 |
| `[cli]` | works | works | exits 1 (`httpx` missing) | exits 1 naming the `remote` extra |
| `[cli,remote]` | works | works | works | works |

`[remote]` without `[cli]` installs the Python server and client but not the
console script's argument parser; `beaver serve` needs both extras. `remote`
resolves `fastapi`, `uvicorn` and `httpx`, not `fastapi[standard]`, plus the
temporary `opentelemetry-api<1.46` bound described in
[`PACKAGING.md`](PACKAGING.md).

The base wheel keeps its single runtime dependency, `pydantic`; `typer`,
`fastapi`/`uvicorn` and `httpx` are extras. The test suite asserts this metadata
directly instead of relying on the install command.

## Grammar

```text
beaver [--db PATH | --url URL] [--api-key TOKEN] [--raw] [--version] \
       GROUP NAME COMMAND [ARGS]...
beaver serve --db PATH [--host HOST] [--port PORT] [--api-key TOKEN]
beaver migrate SOURCE [--output PATH] [--dry-run]
```

- Exactly one of `--db` and `--url` is required for `GROUP` commands. `serve`
  and `migrate` own their source options.
- `--api-key` is a root option for remote commands and a `serve` option for the
  server. `serve` also reads `BEAVER_API_KEY`.
- Global options must come before the group: `beaver --db f --raw dict d get k`.
- JSON arguments are parsed as JSON. `-` reads the argument from standard input.
  Strings therefore need quotes at the shell level (`'"dark"'`).
- Output is JSON with `indent=2`; `--raw` prints one line. A `None` result prints
  nothing. Binary values are base64 strings unless `--output` writes raw bytes.
- Exit codes: `0` success, `1` typed failure or refusal (missing key, empty
  non-blocking queue, auth failure, `LocalOnlyError`, missing server), `2` usage
  error from the argument parser.

`serve` boots uvicorn on a loopback address by default and serves the 56 wire
operations described in `TRANSPORT.md`. `migrate` keeps the 2.5 report and the
"original is untouched" workflow.

## Command matrix

The eight groups carry 56 wire commands plus four local-only file commands
(`blob dump/load`, `docs dump/load`), 60 command leaves in all.

### Root

| Command | Arguments | Options |
|---|---|---|
| `serve` | — | `--db` (required), `--host`, `--port`, `--api-key` |
| `migrate` | `SOURCE` | `--output/-o`, `--dry-run` |

### `dict NAME`

| Command | Arguments | Options |
|---|---|---|
| `clear`, `count` | — | — |
| `contains`, `delete`, `get` | `KEY` | — |
| `fetch`, `pop` | `KEY` | `--default JSON` |
| `set` | `KEY [VALUE]` | `--ttl FLOAT` |

### `list NAME`

| Command | Arguments | Options |
|---|---|---|
| `clear`, `count`, `pop`, `deque` | — | — |
| `contains` | `VALUE` | — |
| `get`, `delete` | `INDEX` | — |
| `insert` | `INDEX VALUE` | — |
| `push`, `prepend` | `VALUE` | — |
| `set` | `INDEX VALUE` | — |

### `queue NAME`

| Command | Arguments | Options |
|---|---|---|
| `clear`, `count`, `peek` | — | — |
| `get` | — | `--block/--no-block`, `--timeout FLOAT` |
| `put` | `DATA` | `--priority FLOAT` (required) |

### `log NAME`

| Command | Arguments | Options |
|---|---|---|
| `clear`, `count`, `indexes` | — | — |
| `log` | `[DATA]` | `--timestamp FLOAT` |
| `range` | — | `--start FLOAT`, `--end FLOAT`, `--limit INT` |

### `sketch NAME`

Group options: `--capacity INT` (default 1,000,000), `--error-rate FLOAT`
(default 0.01).

| Command | Arguments | Options |
|---|---|---|
| `add`, `contains` | `ITEM` | — |
| `clear`, `count` | — | — |

### `blob NAME`

| Command | Arguments | Options |
|---|---|---|
| `clear`, `count`, `keys`, `items` | — | — |
| `contains`, `delete`, `fetch` | `KEY` | — |
| `get` | `KEY` | `--output/-o PATH` (raw bytes) |
| `put` | `KEY [DATA]` | `--file PATH`, `--metadata JSON` |
| `set` | `KEY [DATA]` | `--file PATH` |
| `dump` | — | `--format`, `--output/-o`, `--indent`, `--payload/--no-payload` |
| `load` | — | `--file` (required), `--format`, `--strategy` |

`DATA` is a JSON string or `{"base64": "..."}`; `--file` supplies raw bytes.
`dump` omits blob bytes by default, so restoring a blob dump needs
`--payload`.

### `docs NAME`

| Command | Arguments | Options |
|---|---|---|
| `clear`, `count` | — | — |
| `drop`, `get` | `ID` | — |
| `get_many` | `IDS` (JSON array) | — |
| `index` | `[BODY]` | `--id`, `--fts/--no-fts`, `--fuzzy` |
| `search` | `[QUERY]` | `--on FIELD` (repeatable), `--fuzzy`, `--where JSON`, `--sort JSON`, `--limit`, `--offset` |
| `dump` | — | `--format`, `--output/-o`, `--indent` |
| `load` | — | `--file` (required), `--format`, `--strategy` |

`--where` is a JSON array of `{"path","operator","value"}` objects.
`--sort` is a JSON object of field to direction.

### `vectors NAME`

Group options: `--dim INT`, `--metric {l2,cosine,dot}`, `--exact-bytes INT`.

| Command | Arguments | Options |
|---|---|---|
| `clear`, `count` | — | — |
| `delete`, `get` | `ID` | — |
| `set` | `ID VECTOR` | `--metadata JSON` |
| `near` | `VECTOR` | `--k`, `--candidate-ids JSON`, `--where JSON`, `--recall`, `--exact` |

`VECTOR` is a JSON float array. `near` prints `{"hits": [...], "stats": {...}}`
with the native distance, score and search statistics.

## Local and remote

A local call opens the native engine directly:

```bash
beaver --db notes.db dict settings set theme '"dark"'
beaver --db notes.db dict settings get theme
```

A remote call uses `AsyncBeaverClient`; it never falls back to a local engine:

```bash
beaver serve --db notes.db --host 127.0.0.1 --port 8000 --api-key secret
beaver --url http://127.0.0.1:8000 --api-key secret dict settings get theme
```

Every command in the matrix works remotely except the four local-only file
commands. A missing or wrong bearer token exits 1 before the command touches
state. The C14 families use the same base64/JSON encoding on the wire as on the
local CLI.

`blob dump/load` and `docs dump/load` are local-only by declaration. A remote
call exits 1 with the recorded reason (`... only available on local databases
...`) before sending a request, and publishes no output file. The server state
is unchanged.

## 2.5 compatibility

The root grammar and the `dict`, `list`, `queue` and `log` groups match
installed `beaver-db==2.5.0`: command names, option names and argument arity.
Their JSON output is compared byte for byte for deterministic operations
(queue timestamps excepted). The `sketch` group matches 2.5 main, which added
it after the 2.5.0 release; installed 2.5.0 has no sketch command to compare.

One deliberate difference: 2.5 let a typed failure escape as a traceback. The
3.0 CLI catches it, prints one `error: ...` line on standard error and exits 1.

## Evidence

`tests/test_python_cli.py` runs every call as a subprocess against the console
script of the interpreter that installed the wheel, with the checkout absent
from the environment. It covers:

- help and version for the root, every group and every command without opening
  a database, plus the installed distribution/module identity and the wheel
  metadata extras;
- a real SQLite file, every local family, JSON stdin, `--raw`, SQLite
  `integrity_check` and the all-dunder table promise;
- a real `beaver serve` process on a loopback port with bearer auth, every
  remote family, wrong/missing keys, and the four local-only refusals with
  unchanged counts and no output file;
- C14 raw bytes through `--file`/`--output`, base64 JSON, document paging and
  filters, and vector hits/statistics;
- isolated `beaver-db==2.5.0` grammar and runtime output for the four released
  families;
- the base wheel and the `[cli]`-only wheel, including the `serve` message that
  names the `remote` extra.

`.github/workflows/release-candidate.yml` builds each documented extra
environment from the same retained wheel, installs it with the normal resolver
and no constraints file, runs this suite in the "Wheel identity, smoke and
eligibility" job, and runs `tests/rc_remote_install.py` once per install line.
The uploaded `cli.txt`, `extras/*.json` and `otel-control.txt` carry the
evidence and the resolved versions.

## Limitations

- The wheel is CPython 3.12, Linux x86_64 only; see `PACKAGING.md` for the tag
  and glibc floor. There is no Windows, macOS, abi3 or manylinux promise.
- The base wheel ships the console script but not `typer`; without `[cli]` the
  script exits 1 with the interpreter's `ModuleNotFoundError`. Install the
  extra.
- There are no commands for graph, lock, channel or events. Decision C2 keeps
  those families local-only on the wire, with public client factories that
  refuse every operation; `TRANSPORT.md` records the reasons.
- There is no raw SQL command or route, and no speculative #15 admin, shell or
  interactive mode.
- `dump`/`load` are file-level local operations. Remote streaming, resumable
  transfer and a server-side import/export route do not exist.
- Blob dumps need `--payload` to be restorable; the default omits bytes.
- `--raw`, `--api-key` and the source selection are root options and must come
  before the group.
- The CLI has no YAML/CSV/table output and no pagination cursor beyond the
  per-command `--limit`/`--offset`.
- `migrate` keeps the 2.5 report and file-copy contract, but the CLI matrix does
  not re-test it; the migration suites do.
