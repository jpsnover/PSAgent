# PowerShell for AI Agents: A Plan

Nov 19, 2026 · Source doc: https://claude.ai/artifact/Qg2GY1RWQHS4N54NhBKuVf

## Summary

PowerShell was designed for a human at a console; an agent pays for that design in tokens, latency and compute on every call. This plan fixes it in three workstreams that ship in order of how much they depend on Microsoft changing the product.

1. **Change how agents use PowerShell.** Persistent workers behind named, JEA-style endpoints, reached over SSH by a thin Rust invoker, plus token-lean script conventions, and an agent profile. Ships out of band, works on PowerShell 7.4+, needs no engine change.
2. **Change what PowerShell uses.** Instrument real agent sessions, then use the data to build composite cmdlets and to pick the cmdlets worth optimizing.
3. **Change the language and runtime.** A first-class agent mode: compact output, structured errors, machine-readable discovery, a trimmed host and faster startup.

The largest win is tokens, not startup. On the test machine a bare `pwsh` starts in about 190 ms, but one unshaped `Get-Process` costs roughly 6,600 tokens and the common "just give me JSON" pattern costs roughly 630,000. Output shaping comes first for that reason.

## Problem and baseline

The three problems are real but unequal: token cost is one to three orders of magnitude off, startup and resource cost are off by a small multiple. The figures below were measured on 2026-11-19 on one 16-core Windows 11 machine with PowerShell 7.6.10. Tokens are estimated at 4 characters per token. Treat them as a starting point, not a benchmark.

### Tokens

| Call | Default output | Shaped alternative | Reduction |
| --- | --- | --- | --- |
| `Get-Process` (411 processes) | Table: 26,339 chars, ~6,600 tokens | 4-column CSV: 17,629 chars, ~4,400 tokens | 1.5x |
| `Get-Process \| ConvertTo-Json -Depth 1` | 2,514,731 chars, ~630,000 tokens | Same 4-column CSV | 143x |
| `Get-ChildItem $env:WINDIR` | Table: 7,416 chars, ~1,850 tokens | Names only: 1,303 chars, ~325 tokens | 5.7x |
| `Get-Help Get-ChildItem -Full` | 36,470 chars, ~9,100 tokens | `Get-Command -Syntax`: 577 chars, ~145 tokens | 63x |

Four causes account for most of the waste.

- **Formatting for eyes.** Padded columns, repeated headers, blank lines and truncation with `...` that forces a second call.
- **Serialization without a schema.** `ConvertTo-Json` emits every property of every object and repeats every key on every row.
- **Verbose language surface.** `Verb-Noun` names, long parameter names and `$_` scriptblocks cost input tokens on every call the model writes.
- **Discovery by help text.** Agents read prose help to learn parameters that a compact signature would convey.

### Startup

| Scenario | Time |
| --- | --- |
| `pwsh -NoProfile`, exit immediately | 186 to 214 ms |
| `pwsh` with a user profile | 301 to 682 ms |
| `pwsh -NoProfile`, then `Get-ChildItem \| Out-String` | 251 to 271 ms |
| `pwsh -NoProfile`, then one `Get-CimInstance` | 358 to 403 ms |
| New runspace in a warm process, first / later | 145 ms / 5 to 12 ms |

Bare startup is tolerable. The cost comes from multiplication: an agent that spawns a process per tool call pays it 50 to 200 times per task, plus profile and module import each time. Large modules such as Az and Microsoft.Graph add import time on top; that was not measured here and is the first gap to close in the baseline. A warm runspace is about 30 times cheaper than a new process.

### CPU and memory

One idle `pwsh` held an 82 MB working set (31 MB private) and burned about 310 ms of CPU just starting. Ten concurrent agents with one process each cost roughly 800 MB before any work is done. State is also lost between calls, so agents repeat imports, authentication and queries.

## Goals and metrics

Success is measured on a fixed benchmark of agent tasks, not on microbenchmarks. The first deliverable of the program is that benchmark: 50 to 100 representative tasks (file triage, service diagnosis, Azure and Graph queries, AD and Exchange administration) run by at least two agent harnesses, recording tokens, wall time, CPU seconds and peak memory per task.

The targets below are proposals to confirm once the benchmark exists.

| Metric | Baseline | Target after WS1 | Target after WS3 |
| --- | --- | --- | --- |
| Output tokens per task (benchmark median) | Measure | 3x lower | 10x lower |
| Input tokens per task (script text plus discovery) | Measure | 1.5x lower | 3x lower |
| Per-call latency overhead, simple command | ~190 ms and up | Under 15 ms | Under 10 ms |
| Cold start to first result | ~250 ms | ~250 ms (once per session) | Under 80 ms |
| Memory per concurrent agent session | ~80 MB | Under 15 MB incremental | Under 10 MB incremental |
| Task success rate | Measure | No regression | Higher, from fewer retries |

Non-goals:

- Replacing PowerShell with another shell, or forking the language.
- Breaking existing scripts or the interactive experience. Every change is opt-in or additive.
- Supporting Windows PowerShell 5.1 beyond the worker being able to host it for legacy modules.

## Workstream 1: Change how agents use PowerShell

This workstream needs no engine change and can ship as an out-of-band package for PowerShell 7.4 and later. It has four parts: a persistent worker, an output contract, authoring conventions, and an agent profile.

### 1.1 Broker, endpoints and workers over SSH

A broker service, `psagentd`, runs on each host that agents work on, and the Rust invoker reaches it over SSH whether the host is local or remote. The invoker asks for a named endpoint. The broker checks that the caller may use it, then starts or reuses a separate worker process that runs under the endpoint's identity with the endpoint's session configuration.

![Worker architecture: invoker, mux, sshd, stub, per-user and system brokers, worker](worker-architecture.png)

SSH authenticates the caller, the broker authorizes and spawns, and after the handoff in step 3 session traffic flows between the stub and the worker without passing through the broker.

#### Components

- **Invoker (`psa`).** A static Rust binary. It opens an SSH connection to the host, requests the `psagent` subsystem, names the endpoint in its first frame, then sends framed requests (session id, script, output profile, limits) and streams frames back. The MCP server and other front ends are built on the same client library.
- **sshd.** The platform's OpenSSH server. It authenticates the caller with whatever the host already trusts (keys, certificates, Kerberos) and encrypts the connection. `psagentd` adds no authentication code and opens no network port of its own.
- **Stub.** The `psagent` subsystem that sshd starts as the authenticated caller. It is the same `psa` binary in server mode. It connects to the broker over local IPC and relays bytes. It holds no privilege.
- **Broker (`psagentd`).** A small native service: a systemd unit, a launchd daemon or a Windows service. It takes the caller's identity from the operating system, not from the request, looks up the endpoint, checks the ACL, and creates or reuses the worker. It does not host PowerShell.
- **Worker.** A `pwsh` process running as the endpoint's run-as identity. It hosts a runspace pool in which every runspace is built from the endpoint's session configuration. Each agent session binds to one runspace, so variables, modules and connections survive between calls.

#### Endpoints

An endpoint is the unit of authorization: the Just Enough Administration model applied to agents. JEA itself works only on Windows over WinRM, and PowerShell's SSH remoting does not support it, so this design reuses JEA's file formats and semantics, not its plumbing.

| Setting | Meaning |
| --- | --- |
| Name | What the invoker asks for, for example `self`, `diagnostics-readonly` or `iis-operator` |
| ACL | The users and groups allowed to connect, and the role each one maps to |
| Run-as | The identity the worker runs under: the caller, a dedicated service account, or an ephemeral account |
| Session configuration | A `.pssc` file plus role capability files: language mode, visible commands and providers, modules to import, transcript location |
| Worker policy | One worker per caller or shared; runspace limits, idle timeout, CPU and memory limits, modules to preload |
| Data path | Direct handoff (default) or relayed through the broker |

Two building blocks were confirmed on PowerShell 7.6. `pwsh -ConfigurationFile` starts a process from a session configuration file, and `InitialSessionState.CreateFromSessionConfigurationFile` accepts a role-check callback, which lets the broker supply group membership on any platform. How completely both behave on Linux and macOS still needs testing.

A built-in endpoint named `self` runs as the caller with full language. It needs no privilege and covers the developer workstation.

An endpoint that runs as a more privileged identity is a security boundary only if its session is locked down: no-language mode and an explicit list of visible commands, as JEA guidance requires. In those sessions an agent cannot write script blocks or loops. The composite cmdlets from Workstream 2 then become the main way to do multi-step work in one call.

#### Worker processes and isolation

Run-as makes the worker a separate process from the broker and from every other endpoint.

| Boundary | Separates | Default |
| --- | --- | --- |
| Worker process | Endpoints, run-as identities and callers | One worker per endpoint and caller, kept warm while that caller has sessions |
| Runspace | Sessions of the same caller on the same endpoint | One runspace per agent session, drawn from the worker's pool |

An endpoint can opt into one shared worker for all callers. That saves memory, but callers then share environment variables, loaded assemblies and one process, so it suits only locked-down, read-only endpoints.

#### Does traffic have to go through psagentd?

No. The broker stays in the control path and leaves the data path. sshd and the stub are always in the path, because the SSH connection ends there; the broker need not be.

1. The stub connects to the broker and names the endpoint. The broker authorizes the caller.
2. The broker starts or selects the worker and creates a private channel, a socket pair or pipe pair.
3. The broker passes one end to the worker and the other to the stub, by descriptor passing on Unix and handle duplication on Windows. From here session bytes flow between stub and worker directly.
4. The broker keeps a separate control channel to the worker for lifecycle, limits and audit events, and can stop the worker at any time.

Three reasons favor the handoff.

- **No bypass.** The worker never listens on anything a client can connect to. The only way to get a channel is from the broker, so every connection, including a reconnect to an existing session, passes the ACL check.
- **Smaller privileged surface.** The broker is the most privileged process in the design, and it never parses session traffic.
- **No bottleneck.** There is no extra copy per frame, and a broker restart does not drop live sessions.

The cost is that the broker cannot independently record or filter session content. Transcripts come from the worker, which runs as the run-as identity. An endpoint that needs a record the worker cannot tamper with sets its data path to relayed and accepts the extra hop.

#### Cross-platform

The design runs wherever PowerShell 7 and OpenSSH run. Platform-specific code is confined to the broker and to five primitives.

| Primitive | Windows | Linux | macOS and BSD |
| --- | --- | --- | --- |
| Service host | Windows service | systemd unit | launchd daemon or rc service |
| Stub-to-broker IPC | Named pipe | Unix domain socket | Unix domain socket |
| Caller identity | Pipe client token | Socket peer credentials | Socket peer credentials |
| Run-as | Virtual account, managed service account, service account | Dedicated service user; systemd dynamic user for ephemeral accounts | Dedicated service user |
| Channel handoff | Handle duplication | Descriptor passing | Descriptor passing |
| Resource limits | Job objects | cgroups | Process resource limits |

Run-as identities that need no stored password are preferred on every platform.

#### Connection cost and local use

SSH adds key exchange and authentication to every new connection. That cost was not measured here, and paying it on every call would break the per-call latency target. The invoker therefore holds one connection per host open and multiplexes calls over it; a one-shot `psa` invocation attaches to the held connection. Measuring this is part of the prototype.

Local use requires an SSH server on the same machine. OpenSSH Server is an optional component on Windows and is off by default on macOS, and it was not installed on the test machine. The open questions cover whether local callers should be allowed to skip sshd.

Security must not regress. Execution policy, AMSI, script block logging, transcription and App Control keep working in a worker exactly as in `pwsh`. Each connection is logged with the caller, the endpoint and the run-as identity.

### 1.2 Output contract

This is the largest token saving in the plan, and the worker can apply it today. The worker shapes every result before returning it.

- **Compact tabular format.** Homogeneous objects are emitted as a header row plus delimited rows, with no padding. Single objects are emitted as `key: value` lines.
- **Default property sets.** Emit the type's default display properties, not every property. The agent asks for more with `Select-Object`.
- **Row caps with an honest footer.** Return the first N rows and a line such as `50 of 411 rows; result saved as $r3`. Nothing is silently cut.
- **Result handles.** The worker keeps recent results in session variables, so the agent filters `$r3` instead of re-running the command and re-reading its output.
- **One-line errors.** Category, message, target and a suggested fix. No stack, no position banner, unless asked.
- **No decoration.** No ANSI sequences, no progress records, no banners; duplicate warnings collapsed.

### 1.3 Authoring conventions for agent-written scripts

Publish a short guide (about 300 tokens, suitable for a system prompt or tool description) and back it with a PSScriptAnalyzer rule set so harness vendors can lint what their models produce.

| Rule | Why |
| --- | --- |
| Filter at the source (`-Filter`, `-Include`, server-side queries) before `Where-Object` | Less data crosses the pipeline and the context window |
| Select and cap early (`Select-Object`, `-First`) | Output tokens scale with properties times rows |
| Compose with pipelines, not loops that accumulate into arrays | Shorter text, streaming, constant memory; `+=` on arrays is quadratic |
| Aggregate in PowerShell (`Group-Object -NoElement`, `Measure-Object`), return the answer, not the rows | The model should not count things by reading them |
| Use the stable alias set and positional parameters in one-shot commands | Fewer input tokens; saved scripts for humans keep full names |
| Batch related steps into one call that returns one compact result | Each round trip re-sends context |
| Never pipe to `Format-*`, `Out-String` or unbounded `ConvertTo-Json` | These are the worst token offenders in the baseline |

Pipelines are the default, with one stated exception. The pipeline has per-object overhead, so a CPU-bound loop over a very large in-memory collection is faster as a `foreach` statement or a `.Where()` / `.ForEach()` method call. The guide says so, and Workstream 3 reduces that overhead.

Before and after, same task:

```powershell
# Before: about 200 characters, unbounded output
$results = @()
foreach ($file in Get-ChildItem -Path C:\Logs -Recurse) {
    if ($file.Extension -eq '.log' -and $file.Length -gt 1MB) {
        $results += $file
    }
}
$results | Format-Table Name, Length

# After: 66 characters, capped output
gci C:\Logs *.log -r | ? Length -gt 1mb | select Name,Length -f 20
```

Microsoft should apply the same rules to its own agent-facing content: the scripts, skills, MCP tool descriptions and samples shipped for Copilot, Azure and Microsoft 365 agents. An audit with the lint rules and a token counter is a quick first deliverable.

### 1.4 Agent profile and other changes

- **Agent profile.** A documented launch configuration: no user profile, no PSReadLine, no update check, no logo, plain-text rendering, progress off, invariant culture for parseable dates and numbers.
- **Discovery cache.** The worker answers `Get-Command` and parameter queries from a prebuilt index and returns signatures, not help prose.
- **Structured dry run.** `-WhatIf` returns a compact list of intended changes, so an agent can plan and a human can approve.
- **Idempotent retries.** Each request carries an id; a retry after a dropped connection returns the stored result instead of running twice.

## Workstream 2: Change the things PowerShell uses

Decide what to build from measured agent behavior, not from intuition. The worker from Workstream 1 is the natural collection point, so this workstream starts as soon as the worker has its first users.

### 2.1 Instrument actual usage

Record one event per pipeline, per command and per result. Collection is opt-in, and events carry shapes and counts, never argument values or output content.

| Event | Fields | Answers |
| --- | --- | --- |
| Pipeline | Ordered command names, parameter names used, AST shape hash, script length | Which combinations recur; which language constructs agents write |
| Command | Module, wall time, CPU time, allocations, objects in and out | Where time and memory go |
| Result | Output type, row count, bytes and estimated tokens before and after shaping, truncated or not | Which cmdlets cost the most tokens |
| Outcome | Error category, whether the next call was a retry or a help lookup | Where agents get stuck |
| Session | Module import times, peak memory, call count, idle time | How to size and preload the worker |

Two sources feed the data set: live opt-in telemetry from the worker, and offline replay of the benchmark from the Goals section. The replay is available from day one and has no privacy constraints.

### 2.2 Composite cmdlets

Mine the pipeline events for frequent sequences, then promote the top sequences into single cmdlets that do the work in one call and return one compact result. A candidate qualifies when it is frequent, when the intermediate output is large relative to the final answer, and when its parameters are stable across uses.

The candidates below are hypotheses for the data to confirm or reject, not commitments.

| Composite | Replaces | Saves |
| --- | --- | --- |
| Search files and return matches with context | `Get-ChildItem -Recurse` + `Select-String` + `Select-Object` | Intermediate file lists; one call instead of three |
| Read a slice of a file | `Get-Content` + `Select-Object -Skip -First`, or a full read | Reading whole files to see 20 lines |
| Edit a file in place | `Get-Content` + `-replace` + `Set-Content` | Echoing the file through the context twice; encoding mistakes |
| Directory summary | Recursive listing + `Group-Object` + `Measure-Object` | Thousands of rows reduced to counts and sizes by type |
| Top processes or services by a measure | `Get-Process` + `Sort-Object` + `Select-Object -First` | The 6,600-token table in the baseline |
| Test many endpoints | Loops over `Test-NetConnection` or `Invoke-WebRequest` | One round trip, parallel inside the cmdlet |
| System snapshot | Five to ten separate CIM and service queries | A single compact report for diagnosis tasks |
| Query events with a summary | `Get-WinEvent` + filtering + grouping | Raw event text, which is extremely token-heavy |

Composite cmdlets ship first as a script module on the PowerShell Gallery so they can change quickly. The ones that hold up move into a compiled module in the box. Each one follows the output contract and supports `-WhatIf` where it changes state.

### 2.3 Optimize the hot cmdlets

Rank cmdlets by total cost, which is call frequency multiplied by per-call cost, separately for tokens, wall time and allocations. Fix the top 20 on each list. Expected work, to be confirmed by the ranking:

- **Token-heavy defaults.** Give the top cmdlets a compact default view and a tighter default property set.
- **Slow first call.** Remove lazy-initialization stalls, such as the CIM and provider setup behind the 360 to 400 ms `Get-CimInstance` first call in the baseline.
- **Per-object overhead.** Profile `Where-Object`, `ForEach-Object`, `Select-Object` and `Sort-Object`, which sit in almost every agent pipeline.
- **Module import.** Publish an import-time budget and report for the largest Microsoft modules (Az, Microsoft.Graph, ExchangeOnlineManagement), and move them toward lazy, per-command loading.

### 2.4 Machine-readable discovery

Agents discover commands by reading help written for people, at about 9,100 tokens for one cmdlet's full help in the baseline. Add a compact command manifest per module: name, one-line purpose, parameters with types and sets, output type, and whether the command changes state. Generate it at build time, ship it in the module, and serve it from the worker's discovery cache.

## Workstream 3: Change the language and runtime

Move what Workstream 1 proves into the product, and fix what only the engine can fix. Everything here ships behind experimental features, goes through the PowerShell RFC process, and stays off unless agent mode is on.

One principle governs the language proposals: prefer changes that make PowerShell emit less over changes that require models to write new syntax. Models write the PowerShell found in their training data. New syntax saves nothing until models learn it, while a leaner default output saves tokens the day it ships.

### 3.1 Agent mode

A single switch, for example `pwsh -Agent`, that turns the Workstream 1 agent profile into supported engine behavior.

- Skips user profiles, PSReadLine, the logo and update checks.
- Selects the compact formatter and the agent error view by default.
- Sets plain-text rendering, invariant culture and silent progress.
- Is visible to commands through the host, so module authors can adapt their output.

### 3.2 Compact output in the formatting system

- **A compact formatter.** A new default formatter for agent mode: header once, delimited rows, no padding, no truncation of values. Exposed as a cmdlet and through `-OutputFormat`.
- **Agent views in format data.** Module authors declare a compact view per type, the same way they declare table views today. Types with no declared view fall back to their default display property set.
- **Output budgets.** A preference variable that caps rows and bytes per pipeline. The engine appends a machine-readable footer with the true count when it truncates.
- **Schema-first serialization.** A `ConvertTo-Json` option that emits column names once followed by value rows, and a default that serializes the display property set instead of every property. This addresses the 630,000-token case in the baseline.

### 3.3 Errors an agent can act on

- **Agent error view.** One line per error: stable error id, category, target, message and a recommended action when the engine has one.
- **Suggestions as data.** Extend the existing suggestion and feedback mechanisms so that "command not found", ambiguous parameters and missing modules return the likely fix as a field.
- **Predictable failure.** In agent mode, errors stop the pipeline by default, and native command failures follow the same rule, so an agent never reasons over partial output it believes is complete.

### 3.4 Language surface

- **A guaranteed terse alias set.** Aliases differ by platform today, since several are removed on Linux and macOS to avoid shadowing native commands. Define a small cross-platform set that agent mode guarantees, so short commands are portable.
- **Syntax candidates, decided by data.** Use the AST shape telemetry from Workstream 2 to find the constructs agents write most. Propose shorthand only for the top few, each as its own RFC. Projection and limit in one step is the likeliest first candidate.
- **No breaking changes.** Agent mode changes defaults and adds features. It does not change the meaning of any existing script.

### 3.5 Runtime: startup, concurrency and footprint

- **Built-in server mode.** Promote the worker into the engine as `pwsh -Server` with the lightweight framed protocol. The existing remoting protocol stays for remoting; it is too heavy for local per-call use.
- **Startup work.** Profile startup in agent mode and defer everything a non-interactive session does not need. Evaluate a precomputed initial session state. Target under 80 ms to first result.
- **A minimal host.** Investigate a trimmed host for agent use. The full engine depends on reflection and runtime code generation, so ahead-of-time compilation of all of PowerShell is not assumed to be feasible. This item ends with a go or no-go decision, not a commitment.
- **Cheaper runspaces.** Cut first-runspace creation from the 145 ms measured in the baseline, and add per-runspace views of environment variables and the working directory so fewer sessions need the process tier.
- **Module isolation.** Load module assemblies in separate load contexts where possible, so conflicting dependency versions stop forcing a new process.
- **Pipeline cost.** Reduce per-object overhead in `ForEach-Object`, `Where-Object` and parameter binding. Compile simple filter script blocks directly. This removes the main reason to prefer loops over pipelines.
- **Memory.** Ship a tuned garbage collector configuration for the worker, release idle runspace memory, and publish a per-session memory budget that the worker enforces.
- **Session configurations everywhere.** Support session configuration and role capability files over SSH and on Linux and macOS in the engine, so the endpoint model in Workstream 1 rests on supported behavior and JEA stops being Windows-only.

### 3.6 Safety primitives

Agents make speed and cost matter more, and they make safety matter more too. Three engine features support that.

- **Structured dry run.** `-WhatIf` returns objects describing each intended change, not console text.
- **Declared side effects.** The command manifest from Workstream 2 exposes whether a command changes state and its impact level, using the metadata cmdlets already declare.
- **Read-only sessions.** A session mode that refuses commands declared as state-changing. It is only as accurate as those declarations, and .NET calls and native commands bypass it, so it complements Constrained Language Mode and App Control rather than replacing them.

## Phasing

The program runs in four phases, each opened by a gate rather than a date. Dates are set once the benchmark exists and owners are named.

![Roadmap: 4 phases, 3 workstreams, 3 gates](roadmap.png)

Phase 1 carries most of the value and depends on no engine release. Phase 2 starts only when the output contract has shown a 3x reduction in output tokens with no drop in task success. Phase 3 follows the PowerShell release train after the RFCs are accepted.

## Risks

| Risk | Impact | Mitigation |
| --- | --- | --- |
| A shared worker leaks state between sessions (environment, working directory, assemblies, credentials) | Wrong results or a security boundary crossed | One worker process per endpoint and caller by default; shared workers only for locked-down, read-only endpoints |
| A long-lived worker becomes an attack surface | Local privilege or lateral abuse | SSH authentication, endpoint ACLs, a small broker kept out of the data path, workers with no listening endpoint, full logging and AMSI parity, idle shutdown |
| Compact output hides information the agent needed | Wrong conclusions, extra round trips | Honest truncation footers, result handles, success rate tracked alongside tokens |
| Composite cmdlets multiply and overlap | A larger surface for models to learn, more to maintain | Admission bar based on telemetry; Gallery first, in-box only after proving out; retire unused ones |
| New syntax or aliases that models do not know | No benefit, or more errors | Emit-less-first principle; ship terse forms only with the prompt guide and evaluation data |
| Telemetry captures sensitive data | Privacy and compliance exposure | Opt-in, shapes and counts only, no argument values or output, documented schema, local-only mode |
| Agent mode diverges from normal PowerShell | Scripts behave differently for agents and people | Agent mode changes defaults only; every behavior is reachable by explicit settings in normal mode |
| Engine changes take several release cycles | Benefits arrive late | Workstream 1 delivers most of the value out of band first |
| SSH connection setup dominates per-call latency | The latency target is missed | Held, multiplexed connections; measured in the prototype before the design is fixed |
| A privileged run-as endpoint is configured with too much language or too many commands | An agent, or whoever steers it, escalates to the run-as identity | No-language default for run-as endpoints, a configuration linter, composite cmdlets so locked-down sessions stay useful |

## Open questions and next steps

Open questions:

- Which team owns the worker and invoker: the PowerShell team, or the agent platform teams that consume it?
- Is Rust acceptable for an in-box Microsoft component here, or should the invoker be a small native C# or C++ binary with the same protocol?
- Should the worker protocol be MCP itself, or a leaner private protocol with MCP as one front end?
- What delimiter and escaping rules does the compact format use, and is it one format or a small family (rows, single object, tree)?
- How much of this is backported to Windows PowerShell 5.1, given how many administrative modules still require it?
- What is the admission bar for a composite cmdlet, in call share and tokens saved?
- Which large first-party modules commit to an import-time budget, and who enforces it?
- Should local callers be able to skip sshd? The stub-to-broker hop is already an authenticated local channel, so the invoker could use it directly on the same machine. That removes the SSH server requirement for workstations but creates a second entry path.
- Does the invoker drive the system `ssh` client, which honors existing keys, agents and policy, or embed an SSH library, which makes holding and multiplexing a connection easier on every platform?
- Which run-as identity kinds are supported on Linux and macOS at first release, and is an ephemeral per-session account required there?
- What is the default language mode for endpoints that run as someone other than the caller, and is anything weaker than no-language allowed?

Next steps:

- [ ] Build the agent task benchmark and publish the measured baseline, including large-module import times.
- [ ] Prototype the broker, one endpoint, a worker and the invoker over SSH; measure connection setup, then rerun the benchmark for latency, memory and concurrency.
- [ ] Prototype the output contract in the worker and measure output tokens and task success.
- [ ] Write the 300-token authoring guide and the PSScriptAnalyzer rule set; audit Microsoft's agent-facing scripts with them.
- [ ] Define the telemetry schema and take it through privacy review.
- [ ] Draft RFCs for agent mode, the compact formatter and the agent error view.
