# psagent wire protocol v2

Every frame is one JSON object on one line, UTF-8, terminated by `\n`.

There are three conversations: caller to broker (the handshake), caller to worker
(requests and results, over a channel), and worker to broker (the control channel).

## 1. Handshake: caller and broker

The caller connects to the broker's local socket and names an endpoint.

```
-> {"op":"hello","v":2,"endpoint":"self"}
```

The broker takes the caller's identity from the operating system, never from the
frame, checks the endpoint's access list, and finds or starts the worker. It then
answers in one of three ways.

Direct data path. `in` and `out` are pipe handles the broker has already
duplicated into the caller's process. The caller closes the broker connection and
uses them as its channel to the worker.

```
<- {"op":"hello","v":2,"ok":true,"endpoint":"self","data_path":"direct","in":812,"out":816}
```

Relayed data path. The broker connection itself is the channel.

```
<- {"op":"hello","v":2,"ok":true,"endpoint":"audit","data_path":"relay"}
```

Refusal. The broker closes the connection. No worker is started for a refused caller.

```
<- {"op":"hello","v":2,"ok":false,"error":"AccessDenied: ..."}
```

A hello with `"control":true` and no endpoint opens a control conversation with the
broker instead. Only the broker's owner may do this. It accepts `status`,
`endpoints` and `shutdown`, each answered with a `result` frame.

## 2. Requests and results: caller and worker

Every request carries an `id` chosen by the caller and gets exactly one `result`
with the same `id`.

| op | Fields | Meaning |
| --- | --- | --- |
| `run` | `id`, `script`, `session`, `cwd`, `timeout_ms`, `max_rows`, `objects`, `csv` | Run `script` in the named session. The session is created on first use, starting in `cwd`. `max_rows` 0 means no cap. `objects` true returns `output` as JSON (see Objects as JSON). `csv` true returns it as CSV (see Objects as CSV); `objects` wins if both are set. |
| `cancel` | `id` | Stop the running or queued request with this id. No reply of its own; the cancelled request gets its `result`. |
| `close` | `id`, `session` | Close a session and its runspace. |
| `sessions` | `id` | List open sessions. |

```
{"op":"result","id":"1","ok":true,"output":"...","errors":[],"warnings":[],
 "rows":411,"shown":50,"handle":"r3","ms":12,"timed_out":false}
```

- `ok` is false when the script raised any error, timed out or was cancelled.
- `output` is the shaped text (see the output contract). `rows` is the number of
  objects the script produced and `shown` how many are in `output`.
- `handle` names the session variable that holds all the objects, when there were any.
- `errors` and `warnings` are one line each.

If the channel closes before a result arrives, the worker exited. On a relayed
channel the broker says so with `{"op":"gone","error":"WorkerExited: ..."}`.
When a caller's channel closes, the worker stops whatever that caller was running.

## 3. Control channel: worker and broker

The broker starts a worker with a random token in its environment. The worker
connects to the broker's socket and presents it. The broker never connects to a
worker, and a worker never listens for connections.

```
worker -> {"op":"worker","token":"...","pid":4242,"ps":"7.6.10"}
broker -> {"op":"worker","ok":true}
```

| Direction | Frame | Meaning |
| --- | --- | --- |
| broker to worker | `{"op":"attach","chan":7,"in":h,"out":h,"endpoint":..,"caller":..}` | A direct channel: two pipe handles duplicated into the worker. |
| broker to worker | `{"op":"open","chan":7,"endpoint":..,"caller":..}` | A relayed channel. |
| worker to broker | `{"op":"attached","chan":7}` | The channel is ready. The broker answers the caller's hello only after this. |
| both | `{"op":"data","chan":7,"frame":{...}}` | One request or result on a relayed channel. |
| broker to worker | `{"op":"close_chan","chan":7}` | The relayed caller left. |
| broker to worker | `{"op":"exit"}` | Stop now. |

If the control channel drops, the worker keeps serving its direct channels and
tries to reconnect once a second with the same token. A restarted broker reads the
tokens of its predecessor's workers from `workers.json` and adopts the ones that
reconnect, so sessions survive a broker restart. A worker gives up when it has had
no broker and no callers for two minutes, or when the broker rejects its token.

## 4. One-shot call and mux

A one-shot `psa` connects to the mux's local socket and sends one request frame with
a `route` added. The mux removes `route`, replaces `id` with one of its own, sends the
frame down the channel it holds for that host and endpoint, and returns the result
with the caller's `id` restored.

```n-> {"op":"run","id":"1","script":"1+1","session":"default",
    "route":{"host":"server01","endpoint":"self","control":false}}
<- {"op":"result","id":"1","ok":true,"output":"2", ...}
```

`host` is null for this machine. A result with `"transport":true` means the mux could
not reach, or was refused by, the other end; `psa` exits with code 2. `mux-status` and
`mux-stop` are answered by the mux itself. Only the mux's owner may connect to it.

## 5. Over SSH

The mux (or `psa --no-mux`) opens an SSH connection, requests the `psagent` subsystem,
and then speaks section 1's handshake over it. On the server, sshd runs `psa --stub`,
which forwards the hello to the local broker, returns the reply without the handle
values, and from then on copies bytes both ways.

```n# sshd_config on the server
Subsystem psagent /usr/local/bin/psa --stub
```

## Endpoints

An endpoint is a JSON registration in `<data dir>/endpoints.d/<name>.json`, written by
`Register-PSAgentEndpoint`. The broker reads only these files. `self` always exists.
A file with an unknown key is skipped and logged.

```powershell
Import-Module .\module\PSAgent
Register-PSAgentEndpoint -Name diagnostics -SessionConfigurationFile .\diagnostics.pssc -Allow ops-team
```

```json
{
  "name": "diagnostics",
  "allow": ["ops-team"],
  "run_as": "caller",
  "data_path": "direct",
  "worker": "per-caller",
  "idle_timeout_s": 900,
  "max_sessions": 32,
  "warm_runspaces": 2,
  "prewarm": false,
  "require_ssh": false,
  "transcript": false,
  "memory_limit_mb": 512,
  "max_processes": 4,
  "session_configuration": "C:\\endpoints\\diagnostics.pssc",
  "configuration_hash": "9F86D0...",
  "language_mode": "NoLanguage",
  "role_names": ["CONTOSO\\Operators"]
}
```

- `allow` entries are `*` (anyone who can reach the socket), `@owner` (the user the
  broker runs as), an account or group name, or an id: a SID on Windows, `uid:n` or
  `gid:n` on Unix.
- `run_as` is `caller` (the default), `virtual` (an account of the endpoint's own,
  `<domain>\<endpoint>`), `LocalService`, `NetworkService`, or the name of an existing
  user (`MACHINE\user`), which is logged on without a password. Anything but `caller` is
  served only by the system broker (`psagentd --service`, running as LocalSystem), and
  must be registered there with `Register-PSAgentEndpoint -System`. A user's own broker
  refuses it. `psa` asks the user's broker first and the system broker when that one
  has no such endpoint; `psa --system` asks the system broker only.
- `session_configuration` is a `.pssc` file. The worker verifies `configuration_hash`
  before it builds a runspace from it. `role_names` are the keys of the file's
  RoleDefinitions; the broker sends the worker the ones the caller belongs to
  (`"roles":[...]` in `attach` and `open`).
- In a no-language session a `run` request must be commands with constant arguments.
  The worker converts the text to commands and refuses anything else with `NotAllowed:`.
- `memory_limit_mb` and `max_processes` cover the worker and everything it starts.
- `transcript` requires `data_path` `relay`.

## Audit

The broker appends one JSON object per line to `<data dir>/audit.jsonl`.

| `event` | `source` | Fields |
| --- | --- | --- |
| `connect` | broker | `decision` (`allowed`, `denied`), `endpoint`, `caller`, `caller_id`, `reason`, `data_path`, `chan` |
| `run` | worker | `endpoint`, `caller`, `session`, `script_sha256`, `script_len`, `ok`, `outcome` (`completed`, `failed`, `refused`, `timeout`, `cancelled`), `ms`, `rows`, `worker_pid` |
| `request`, `result` | broker | Relayed channels only: what the broker itself saw. `session`, `script_len`; `ok`, `ms`, `rows` |

Workers report `run` records over the control channel
(`{"op":"audit", ...}`) and hold them while the broker is away. With `transcript` set,
the broker also writes every relayed frame to `<data dir>/transcripts/<endpoint>.jsonl`.
## Output contract v0

- Strings and simple values are emitted one per line, unchanged.
- Other objects are emitted as tab-separated rows under one header line. The columns
  are those of the type's table view, then its default display property set, then its
  first properties. Tabs and newlines inside values become spaces.
- A single object is emitted as `name: value` lines.
- A change of object type starts a new block after a blank line.
- When rows are cut, the last line is `# 50 of 411 rows; all rows in $r3`.
- Output of `Format-Table`, `Format-List`, `Format-Wide` and `Format-Custom` is
  rendered by the worker to the text a console would show, 120 columns wide, with
  trailing spaces and surrounding blank lines removed. Each rendered line then counts
  as one row: the cap and `rows` count lines (headers included), and the handle holds
  the lines as strings, not the objects that were formatted.

The columns for a shape are worked out once and kept for the life of the worker. A
shape is a type name, or for a custom object its type name and property names.

## Objects as JSON

With `objects` true (`psa -o`), `output` is one line of JSON instead of the text
above. `kind` says what the pipeline produced:

```
{"kind":"objects","count":329,"shown":2,"handle":"r1","sets":[
  {"type":"System.Service.ServiceController","schema":{"Status":"ServiceControllerStatus","Name":"string","DisplayName":"string"},
   "rows":[["Stopped","ALG","Application Layer Gateway Service"],["Running","Dhcp","DHCP Client"]]}]}
{"kind":"text","count":2,"shown":2,"handle":"r2","lines":["one","two"]}
{"kind":"none","count":0,"shown":0}
```

- `text`: every item is a string. That includes the output of `Format-Table` and its
  relatives, which the worker renders to lines first.
- `objects`: anything else. Each run of objects of one shape is a set. `schema` names
  the columns in order and gives each a type; each row is an array in that order.
  The columns are the ones the text contract uses. A simple value (a number, a date, a
  string among objects) is a set with the one column `value`.
- Schema types are `string`, `int`, `number`, `bool`, `datetime`, `array`, `object`,
  `null` (no row had a value), or a .NET type name (an enumeration, `TimeSpan`, ...)
  whose values are given as text. The type is that of the first value in the column.
- Values: numbers and booleans as they are, dates as `2026-11-23T07:32:08`,
  collections as arrays of at most ten items followed by `"..."`, anything else as
  its text. A column a table view computes is whatever that view computes, often
  text that is already formatted.
- `count` is the number of items, `shown` how many are here (`max_rows` applies),
  `handle` the variable holding all of them. `host` holds `Write-Host` lines, if any.
- Errors and warnings stay in the result's `errors` and `warnings`.

## Objects as CSV

With `csv` true (`psa -c`, `psa --csv`), `output` is CSV instead of the text above.

- Each run of objects of one shape is a header line and one line per object. A single
  object gets a header and a row too. The columns are the ones the text contract uses.
- A change of shape starts a new block after a blank line. A simple value among
  objects is a block with the one column `value`.
- A field is quoted when it holds a comma, a quote or space at either end; quotes
  inside it are doubled. Values are the text contract's cells, so each is one line.
- Output that is all strings, including rendered `Format-*` output, is returned as
  lines, unchanged.
- `output` has no footer. `rows`, `shown` and `handle` say what was cut, and
  `Write-Host` lines are in the result's `host` array. `psa` prints both to standard
  error, the cut as `# 50 of 411 rows; all rows in $r3`.

## Sessions

A session is one runspace in one worker. Requests on the same session run one at a
time in arrival order; different sessions run concurrently. Variables, functions,
imported modules and the current location persist until the session is closed or
the worker exits. Sessions belong to the worker, so every caller of the same
endpoint and worker sees the same session names.
