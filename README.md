# PSAgent

PowerShell for AI agents: a warm PowerShell worker that answers in about 12 ms and
returns output sized for a context window instead of a console.

```powershell
psa 'Get-Process'
# NPM(K)  PM(M)  WS(M)  CPU(s)  Id  SI  ProcessName
# ...50 rows...
# # 50 of 438 rows; all rows in $r1

psa '$r1 | Sort-Object WorkingSet64 -Descending | Select-Object -First 3 Name, Id'
```

> **Status: prototype.** Everything here has run on one Windows 11 machine
> (PowerShell 7.6, Rust 1.96). The Linux and macOS code is type-checked and has never
> run. See [Known limits](IMPLEMENTATION.md#known-limits) before relying on it.

## Why

PowerShell was designed for a person at a console. An agent pays for that on every call:

| Cost | Plain `pwsh` | With `psa` |
| --- | --- | --- |
| Time per call (`1+1`, median) | 215 ms | 12.6 ms |
| `Get-Process` output | 27,713 characters | 2,048 characters |
| `Get-Service` output | 18,298 characters | 2,506 characters |
| State between calls | Lost | Kept per session |

Tokens are the larger cost. One unshaped `Get-Process` is roughly 6,600 tokens, and
`Get-Process | ConvertTo-Json` is roughly 630,000. Most of those are rows the model
never needed. PSAgent returns the first rows, says honestly how many were cut, and
keeps the full result in the session so the agent can sort, filter or count it there
and get back only the answer.

The full argument, with the baseline measurements, is in
[PowerShell-for-AI-Agents-Plan.md](PowerShell-for-AI-Agents-Plan.md). This repository
implements the first workstream of that plan.

## What you get

- **Speed.** Calls go to a PowerShell that is already running. No startup, no profile,
  no module import per call.
- **Output shaped for a model.** Tab-separated rows with the columns default formatting
  shows, capped at 50 rows, with a footer that names the variable holding the rest.
  `-o` returns JSON with a typed schema; `-c` returns CSV.
- **Sessions.** Variables, functions, location and loaded modules persist between
  calls. Each calling process gets its own session unless you name one with `-s`.
- **Errors an agent can act on.** One line per error on standard error, and an exit
  code to branch on: 0, 1 (errors), 124 (timeout), 2 (refused or unreachable).
- **Just enough access.** Named endpoints with an access list and a JEA session
  configuration (`.pssc`) that decides which commands a session can run, plus a linter
  that catches configurations that only look locked down.
- **Run as another identity** (Windows). A system broker starts workers as a service
  account or virtual account; the caller never holds that identity.
- **Remote.** `-H host` runs the same call on another machine over SSH.
- **Audit.** Every connection decision and every script run is logged; an endpoint
  can record full transcripts.

## Quick start

You need [Rust](https://rustup.rs) and PowerShell 7.2 or later.

```powershell
git clone https://github.com/jpsnover/PSAgent
cd PSAgent
cargo build --release
Set-Alias psa "$PWD\target\release\psa.exe"

psa '1+1'
```

The first call starts the broker and a worker (about half a second). Later calls
reuse them. `psa --stop` ends everything; do that before rebuilding, because Windows
locks the running executables.

Write scripts in single quotes so your own shell does not expand `$variables` first.

## Using it

```powershell
# Capped output and result handles
psa -s demo 'Get-Process'                  # 50 rows and a footer naming $r1
psa -s demo '$r1.Count'                    # the handle holds every row
psa -n 3 'Get-ChildItem $PSHOME -File'     # -n sets the cap; -n 0 means every row

# Let PowerShell do the counting
psa 'Get-Service | Group-Object Status -NoElement'

# Sessions keep state
psa -s work '$started = Get-Date; function Get-Double($n) { $n * 2 }'
psa -s work 'Get-Double 21'

# Output for a program to parse
psa -c 'Get-Service' | ConvertFrom-Csv     # CSV; what was cut goes to standard error
psa -o -n 2 'Get-Service'                  # one line of JSON: schema, then rows

# A locked-down endpoint
Import-Module .\module\PSAgent
Register-PSAgentEndpoint -Name diagnostics -SessionConfigurationFile .\examples\endpoints\diagnostics.pssc
psa -e diagnostics 'Get-Uptime'            # allowed
psa -e diagnostics 'whoami'                # refused

# Another machine, over SSH
psa -H server01 'Get-Date'
```

`psa -?` lists every option. [EXAMPLES.md](EXAMPLES.md) walks through all of it.

To see it rather than type it:

```powershell
pwsh examples\demo.ps1     # a ten-minute demonstration in eight acts
pwsh examples\tour.ps1     # every feature in turn
```

Both use a private broker and clean up after themselves.

## How it works

![Worker architecture: invoker, mux, sshd, stub, brokers and worker](worker-architecture.png)

| Piece | What it does |
| --- | --- |
| `psa` | The invoker. Sends one request, prints the result, sets the exit code. |
| `psa --mux` | A resident `psa`, one per user, that holds a channel per host and endpoint. |
| `psagentd` | The broker. Identifies the caller from the operating system, checks the endpoint's access list, starts or finds the worker, and connects the two. |
| Worker | A `pwsh` process with one runspace per session. It runs the script and shapes the output. |
| `PSAgent` module | `Register-PSAgentEndpoint`, `Test-PSAgentEndpoint` (the linter), `Install-PSAgentService`. |

The broker introduces callers to workers and then steps out of the data path, so it
never parses session traffic and can restart without dropping sessions. A worker never
listens for connections; the only way to reach one is through the broker's access check.

## Documentation

| File | Contents |
| --- | --- |
| [PowerShell-for-AI-Agents-Plan.md](PowerShell-for-AI-Agents-Plan.md) | The problem, the baseline measurements and the three-workstream plan |
| [IMPLEMENTATION.md](IMPLEMENTATION.md) | How the pieces work, measurements, known limits, next steps |
| [EXAMPLES.md](EXAMPLES.md) | Things to try, section by section |
| [docs/protocol.md](docs/protocol.md) | The wire format, endpoint registrations, the output contract |

## Tests

```powershell
cargo test --release       # unit tests
pwsh tests\smoke.ps1       # behaviour tests, as the caller, on a private broker
pwsh tests\bench.ps1       # latency, output size, memory
pwsh tests\system.ps1      # the system broker and run-as; needs an elevated session
```

`tests\system.ps1` changes the machine (a service, two local users, two directories)
and undoes it, with the exception described under
[Known limits](IMPLEMENTATION.md#known-limits).

## What is not done

- **Windows only in practice.** Unix has no direct handoff, resource limits, system
  broker or run-as yet.
- **Unproven where it matters most.** Character savings are measured. Whether capped
  output helps or hurts an agent's task success is not; the benchmark for that is the
  plan's first open item.
- **Not a hardened security boundary.** The lock-down is PowerShell's own JEA
  machinery, tested against a list of escape attempts, not proven. Read
  [Known limits](IMPLEMENTATION.md#known-limits) before exposing a privileged endpoint.
- **No MCP server yet.** It is planned, built on the same invoker library.
