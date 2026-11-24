# psagent: how it works and what is next

This describes the implementation of section 1.1 of `PowerShell-for-AI-Agents-Plan.md`
as it stands: the Rust invoker (`psa`), the Rust broker (`psagentd`) and the PowerShell
worker. The wire format is in `docs/protocol.md`; things to try are in `EXAMPLES.md`.

Everything here has run on one Windows 11 machine (PowerShell 7.6, Rust 1.96).
Linux and macOS code is type-checked and has never run.

## Build, run, test

```
cargo build --release
target\release\psa 'Get-Process | Sort-Object CPU -Descending | Select-Object -First 5'
target\release\psa -s work '$x = 41'      # a session keeps state between calls
target\release\psa --status               # also --sessions, --endpoints, --stop

cargo test --release                      # 8 unit tests
pwsh tests\smoke.ps1                      # 91 behaviour tests, as the caller
pwsh tests\system.ps1                     # 49 checks of the system broker; elevated
pwsh tests\bench.ps1                      # latency, output size, memory
pwsh examples\demo.ps1                    # ten-minute demonstration
pwsh examples\tour.ps1                    # every feature in turn
```

Stop the broker (`psa --stop`) before rebuilding; Windows locks the running executable.
`tests\system.ps1` changes the machine (a service, two local users, two directories)
and undoes it, except for the virtual-account names described under Known limits.

## The pieces

| Piece | What it is | Lifetime |
| --- | --- | --- |
| `psa` | The invoker. Sends one request, prints the result, sets the exit code (0, 1 for errors, 124 for timeout, 2 for a refusal). | One call |
| `psa --mux` | A resident `psa`, one per user. Holds one channel per host and endpoint so one-shot calls pay for no handshake. | Started on first use; exits after 30 idle minutes |
| `psa --stub` | Serves one connection on standard input and output. It is what sshd starts for the `psagent` subsystem. | One SSH channel |
| `psagentd` | The broker. Identifies the caller, checks the endpoint's access list, starts or finds the worker, and connects the two. | Per user, started by `psa`; or a Windows service |
| Worker | A `pwsh` running `worker/worker.ps1` (embedded in the broker). One runspace per session. | Until idle for the endpoint's timeout |
| `PSAgent` module | `Register-PSAgentEndpoint`, `Test-PSAgentEndpoint` (the linter), `Install-PSAgentService` and their counterparts. | Administration only |

## The path of a call

1. `psa` hands its request to the mux, starting the mux if there is none. With
   `--no-mux` it opens its own channel instead.
2. For a host and endpoint it has no channel to, the mux connects to the broker: the
   local socket, or over SSH to a stub that connects to the broker on that machine.
3. The broker reads the caller's identity from the operating system (on Windows, the
   pipe client's token: user SID and groups). Nothing the caller sends is trusted.
4. The broker checks the endpoint's access list. A caller outside it is refused and
   logged, and no worker is started.
5. The broker starts the endpoint's worker, or finds the one already running. The
   worker connects back to the broker and presents the token it was started with.
6. The broker hands the caller a channel to the worker. On Windows it creates two
   pipes, duplicates the ends into the caller and the worker, and keeps none: later
   traffic does not pass through the broker. An endpoint can ask for relaying instead,
   and Unix always relays.
7. The worker runs the script in the named session's runspace, shapes the output and
   returns one result frame.

Because of step 6, the broker can die without taking sessions with it. Calls on
channels the mux already holds keep working. A new broker reads `workers.json`, and
running workers reconnect with their tokens and are adopted.

## Worker and output

- **Sessions.** A session is a runspace that stays alive. Requests on one session run
  in order; different sessions run concurrently. Each request has a timeout and can be
  cancelled; the session survives both.
- **Output contract.** Tab-separated rows using the columns of the type's table view,
  capped at 50 rows (`-n` changes it), with a footer saying what was cut. The full
  result stays in the session as `$r1`, `$r2`, ... Errors are one line each on
  standard error.
- **Explicit formatting is honoured.** When a script uses `Format-Table`, `Format-List`,
  `Format-Wide` or `Format-Custom`, the worker finds the formatting records in the
  output and renders them to the text a console would show (120 columns, trailing
  spaces removed). The row cap then counts lines, and the handle holds the lines.
- **Warm start.** The broker starts the `self` worker when it starts, plus any endpoint
  registered with `-Prewarm`. Each worker builds runspaces ahead of demand.
- **Worker failure.** A worker that dies gives the caller an error line, and the next
  call gets a new worker.

## Endpoints

An endpoint is a named entry point. `self` always exists in a user's own broker: run
as the caller, full language. Others are registered with `Register-PSAgentEndpoint`,
which validates the definition, runs the linter, and writes a JSON registration to
`endpoints.d`. The broker reads only those files and never runs PowerShell to do so.

An endpoint defines:

- **Who may call it:** an access list of users and groups.
- **What its sessions can do:** a session configuration file (`.pssc`). Every runspace
  is built from it by PowerShell's own JEA machinery. In a no-language session the
  worker accepts only commands with constant arguments. The caller's roles are worked
  out by the broker from the operating system's identity. The registration records the
  file's SHA-256, and a worker refuses a file that has changed since.
- **Who it runs as:** the caller, or another identity (next section).
- **Limits:** memory and process count, enforced on Windows by a job object over the
  worker and everything it starts; session count; idle timeout.
- **Other settings:** direct or relayed data path, per-caller or shared worker,
  SSH-only access, full transcript (relayed endpoints only).

The linter refuses a run-as endpoint with no access list, no session configuration,
any language mode but NoLanguage, or visible commands that run code, start programs
or write files. It warns about weaker combinations.

## Running as another identity (Windows)

A user's own broker only starts workers as that user. Endpoints that run as someone
else are served by the **system broker**: `psagentd --service`, a Windows service
under LocalSystem, installed with `Install-PSAgentService`.

- Its data directory (`%ProgramData%\psagent`) admits only the system and administrators.
- Any logged-on user may connect to its pipe; only the system and administrators can
  serve it. Clients connect so the broker can identify them but not act as them, and
  refuse a pipe not owned by the system or administrators.
- `psa -e name` asks the caller's own broker first and the system broker if that one
  has no such endpoint. `psa --system` goes straight there.
- Broker control (`--status`, `--stop`) is for administrators.

| `-RunAs` | Identity | How the token is obtained | State |
| --- | --- | --- | --- |
| `LocalService`, `NetworkService` | The built-in account, shared with other services | Service logon | Works; linter warns it is shared |
| `virtual` | `<domain>\<endpoint>`, one per endpoint, no password, no account database entry; SID derived from the endpoint name | Name registered with the security authority, then a logon through the virtual provider | Works; see limits |
| `MACHINE\user` | An existing local user | Passwordless "service for user" logon: network type first, batch type as fallback | Works |
| `DOMAIN\user` | An existing domain user | The same, through Kerberos | Written, never run |
| `LocalSystem` | | | Refused by linter and broker |

In every working case the tests confirm the worker's owner, that it can read what its
identity may read and not a file in the caller's profile, and that the no-language
lock-down holds.

## Remote calls

`-H [user@]host[:port]` works on every command. The mux holds the SSH connection.
`psa` has an embedded SSH client (host key checked against known_hosts with no
trust-on-first-use, key files only) and falls back to the system `ssh` when that
cannot connect or authenticate. An endpoint registered with `-RequireSsh` is served
only to callers whose process ancestry includes sshd.

## Audit

The broker appends to `audit.jsonl`: every connection decision with the caller's name
and id, and one record per request with session, script hash and length, outcome and
time, including requests refused before running. A relayed endpoint with `-Transcript`
also has every request and result recorded in full by the broker.

## Measurements

From `tests\bench.ps1`, 30 runs each, one machine.

| `1+1`, median | ms |
| --- | --- |
| Local, through the mux | 12.6 |
| Local, own channel per call | 12.3 |
| Over SSH (loopback), through the mux | 12.4 |
| Over SSH, embedded client, handshake per call | 22.3 |
| Over SSH, system `ssh`, handshake per call | 62.5 |
| Fresh `pwsh -NoProfile` | 215 |
| `psa --help` (process start and exit only) | 8.6 |

First calls: 500 ms with nothing running, 135 ms with the broker up and its worker
pre-warmed, 34 ms for the first call to a host over SSH.

| Output characters | pwsh default | psa, all rows | psa, 50-row cap |
| --- | --- | --- | --- |
| `Get-Process` | 27,713 | 17,297 | 2,048 |
| `Get-ChildItem $PSHOME` | 26,923 | 20,521 | 2,442 |
| `Get-Service` | 18,298 | 16,368 | 2,506 |

The cap, not the tab-separated format, gives most of the saving.

| Component | Budget in the plan | Measured | Verdict |
| --- | --- | --- | --- |
| `psa` one-shot | Under 5 ms | About 4 ms on top of a 9 to 11 ms process launch | Cannot be separated from launch cost |
| Mux | Under 10 MB | 8.4 MB working set | Met |
| Stub | Under 3 MB | 6.9 MB working set, 1.4 MB private | Over on working set |
| Broker | Under 5 MB, one thread | 6.3 MB working set, a thread per connection | Not met |
| Worker | About 80 MB working set | 108 MB pre-warmed and idle | Not met |
| Runspace | Under 15 MB each | About 5 MB private each | Met |

## Known limits

Platform and coverage:

- **Windows only in practice.** On Unix there is no direct handoff, no resource
  limits, no system broker and no run-as.
- **A real sshd has had one manual check only.** Windows OpenSSH Server on loopback,
  with `Subsystem psagent <path>/psa.exe --stub`, served a call through the mux, the
  embedded client and the system client. The tests still use `psa-test-sshd`, a
  loopback server in this repository; `-RequireSsh` against a real sshd is untested.
- **Domain users and managed service accounts have never run.** The domain logon sends
  `user@DOMAIN` with the short domain name, which may need to be the DNS name.

Run-as:

- **No network identity.** A passwordless token cannot reach other machines as the account.
- **No profile is loaded** for virtual or named accounts.
- **Virtual accounts use an interactive-type logon,** the only type Windows accepted,
  so their token carries the INTERACTIVE group.
- **Virtual-account names are not reliably removed.** Windows reports success, yet the
  names still resolve afterwards; the cause is unknown. `PSAgentTest\virt` and
  `PSAgentTest\virt2` remain on the development machine from the tests.
- **One identity per endpoint.** Callers of one run-as endpoint are not separated from
  each other by the operating system.
- **Pipe-squatting protection is untested,** and registrations planted in the system
  data directory before the service first starts are not detected.

Constraint and audit:

- **The escape tests are a list, not a proof.** 32 attempts against a no-language
  endpoint all fail; the enforcement itself is PowerShell's.
- **Constrained-language endpoints are weaker than they look.** Output shaping runs in
  the worker's unconstrained dispatcher and could evaluate script members a caller
  attached to objects. Run-as endpoints must be NoLanguage for this reason.
- **Only the `.pssc` is hashed,** not the role capability files it points to. Sessions
  already running keep going after the file changes.
- **On a direct endpoint the worker's own records are the only account of what ran.**
- **Audit and transcript files grow without bound.**
- **`-RequireSsh` matches process names,** so it is a boundary only under the system broker.

Behaviour:

- `Write-Host` text is returned after the objects, not interleaved.
- Parse errors carry no line and column.
- Only whole workers are reclaimed when idle, not individual sessions.
- On a shared-worker endpoint, callers see each other's sessions.
- A handoff that fails midway can leave a duplicated handle until that process exits.
- The mux does not make local calls faster; its value is over SSH and while the broker is down.

Differences from the spec (doc revision 34):

| Spec says | Built |
| --- | --- |
| Broker runs on one thread | A thread per connection |
| Broker is socket-activated on Linux and macOS and exits when idle | Started by `psa`; never exits on its own |
| One channel per host, multiplexed by session id | One channel per host and endpoint |
| Mux uses ssh-agent | Key files only; the system client covers agents |
| `self` worker starts at user login | Starts when the broker starts |
| One idle worker kept per recently used endpoint | `self` and pre-warm endpoints only |
| Stub uses `splice()` on Linux | Plain copy loop |
| Unix handoff through a `recvmsg` shim | Unix relays everything |
| Worker within 80 MB working set | 108 MB |

The spec says the broker "never starts or hosts PowerShell" and also that it "creates
or reuses the worker". This implementation reads the first as "never runs pwsh to read
endpoint definitions"; the broker still launches workers.

## Next steps

Needs a domain-joined machine:

- Run and fix domain-user logon; add managed service accounts.
- A network identity for endpoints that need one.

Run-as loose ends:

- Find out why removed virtual-account names still resolve.
- Decide whether virtual accounts should move to a service logon, at the cost of
  writing a logon right into the security policy.
- Load a profile for named and virtual accounts where an endpoint asks for it.

Worker:

- Replace the script worker with a compiled module: lower memory, no caller-supplied
  script members evaluated during shaping, faster wide listings.
- Per-session idle timeout.
- `Write-Host` ordering and parse-error positions.

Broker and transport:

- Single-threaded broker.
- One SSH connection per host with a channel per endpoint; ssh-agent in the embedded client.
- Start at login and installers, so pre-warming happens before the first call.
- Add a real sshd to the tests, including `-RequireSsh`.

Linux and macOS:

- Run what is written; direct handoff; cgroup limits; socket activation; service users.
- CI on all three platforms.

Constraint and audit:

- Hash role capability files with the session configuration.
- Rotate audit and transcript files.
- CPU limits.

Beyond the invoker:

- MCP server built on the invoker library.
- Telemetry events from Workstream 2 of the plan.
