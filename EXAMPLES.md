# Trying out psa and psagentd

Three ways to use these examples:

- **Show someone in ten minutes:** `pwsh examples\demo.ps1`. Eight short acts (speed,
  tokens, state, errors, access, SSH, failures, audit), each ending in one line to
  remember, with a summary at the end. It stops before each act; `-NoPause` runs it
  straight through and `-Act 2,5` picks acts. In an elevated session it adds a ninth
  act that installs a temporary service and runs an endpoint as LocalService.
- **Watch them all run:** `pwsh examples\tour.ps1` (add `-Pause` to stop after each
  section). It uses a private broker and cleans up after itself.
- **Type them yourself:** follow the sections below in a PowerShell 7 window.

## Setup

```powershell
cd C:\Users\jsnov\repos\PSAgent
cargo build --release
Set-Alias psa "$PWD\target\release\psa.exe"
```

The first `psa` call starts the mux (`psa --mux`), the broker (`psagentd`) and a worker.
`psa --stop` ends all three.
Write scripts in single quotes so your own shell does not expand `$variables` first.

## 1. First call

```powershell
(Measure-Command { psa '1+1' }).TotalMilliseconds                       # cold: about 500 ms
(Measure-Command { psa '1+1' }).TotalMilliseconds                       # warm: 10 to 15 ms
(Measure-Command { pwsh -NoProfile -Command '1+1' }).TotalMilliseconds  # fresh pwsh: about 230 ms
psa '"Hello from PowerShell $($PSVersionTable.PSVersion) in process $PID"'
```

## 2. Output shaped for an agent

Objects come back as tab-separated rows under one header, capped at 50 rows. The last
line says how many rows were cut and which variable holds them all.

```powershell
psa -s demo 'Get-Process'
# NPM(K)  PM(M)  WS(M)  CPU(s)  Id  SI  ProcessName
# ...
# # 50 of 438 rows; all rows in $r1

psa -s demo '$r1.Count'                    # the handle holds every row
psa -s demo '$r1 | Sort-Object WorkingSet64 -Descending | Select-Object -First 3 Name, Id'
psa -n 3 'Get-ChildItem $PSHOME -File'     # -n sets the cap
psa -n 0 'Get-Service'                     # 0 means every row
psa 'Get-Item $PSHOME'                     # a single object comes back as name: value lines
```

`-o` returns the same columns as one line of JSON: a schema that names and types them
once, then one array per object. Text and `Format-*` output come back as lines.

```powershell
psa -o -n 2 'Get-Service'
# {"kind":"objects","count":329,"shown":2,"handle":"r1","sets":[{"type":"System.Service.ServiceController#StartupType",
#  "schema":{"Status":"ServiceControllerStatus","Name":"string","DisplayName":"string"},"rows":[["Stopped","ALG","..."],...]}]}
psa -o '"one"; "two"'                      # {"kind":"text","count":2,"shown":2,"handle":"r2","lines":["one","two"]}
psa -o 'Get-Service' | ConvertFrom-Json | ForEach-Object { $_.sets[0].rows.Count }
```

`-c` (or `--csv`) returns the same columns as CSV: a header line, then a line per
object. Standard output is only CSV; the line saying what was cut goes to standard
error, as do `Write-Host` lines.

```powershell
psa -c -n 2 'Get-Service'
# Status,Name,DisplayName
# Stopped,ALG,Application Layer Gateway Service
# Running,Dhcp,DHCP Client
# (standard error) # 2 of 329 rows; all rows in $r1
psa -c 'Get-Service' | ConvertFrom-Csv | Where-Object Status -eq Running
```

The handle number counts up per session (`$r1`, `$r2`, ...); read it from the footer.
The last ten are kept.

If you ask for a layout, you get it. Output of `Format-Table`, `Format-List`,
`Format-Wide` and `Format-Custom` comes back as the text a console would show. The
cap then counts lines, and the handle holds the lines, not the objects.

```powershell
psa 'Get-Service W32Time, Spooler | Format-List Name, Status, StartType'
psa -n 6 'Get-Process | Sort-Object WS -Descending | Format-Table Name, Id -AutoSize'
```

## 3. Let PowerShell do the counting

Return the answer, not the rows.

```powershell
psa 'Get-ChildItem $PSHOME -File | Group-Object Extension -NoElement | Sort-Object Count -Descending | Select-Object -First 5'
psa '(Get-ChildItem $PSHOME -Recurse -File | Measure-Object Length -Sum).Sum / 1MB -as [int]'
psa 'Get-Service | Group-Object Status -NoElement'
```

## 4. Sessions keep state

`-s` names a session. Variables, functions, modules and the current location persist
in it. Without `-s` you are in a session named after the process that started `psa`
(`ppid-<process id>`), so calls from one shell share state and calls from another
shell do not.

```powershell
psa -s work '$started = Get-Date; function Get-Double($n) { $n * 2 }'
psa -s work 'Get-Double 21'                # 42
psa -s other 'Get-Double 21'               # error: a different session does not have it
psa -s work 'Set-Location $env:TEMP'
psa -s work '(Get-Location).Path'          # still in TEMP
psa --sessions
psa --close other
```

## 5. Errors, exit codes and timeouts

Errors arrive one per line on standard error. The exit code is 0, 1 (the script
reported errors), 124 (timeout) or 2 (psa itself could not do the job).

```powershell
psa 'Get-Item C:\no\such\file.txt'; $LASTEXITCODE
# ObjectNotFound: Cannot find path 'C:\no\such\file.txt' because it does not exist. [PathNotFound,...] (line 1)
# 1

psa 'throw "something broke"'
psa 'Get-Process | Where-Object {'                     # ParserError: Missing closing '}' ...
psa '"first"; Write-Error "then this failed"; "last"'  # output is kept, exit code is 1
psa 'Write-Warning "disk is nearly full"; "done"'      # warnings do not change the exit code
psa -s slow -t 2 'Start-Sleep 60'; $LASTEXITCODE       # stopped after 2 seconds, 124
psa -s slow '"the session still works after a timeout"'
```

## 6. Longer scripts and native commands

`-` reads the script from the pipeline.

```powershell
@'
$files = Get-ChildItem $PSHOME -File
$big = $files | Sort-Object Length -Descending | Select-Object -First 3
$big | ForEach-Object { '{0,-40} {1,8:N0} KB' -f $_.Name, ($_.Length / 1KB) }
'@ | psa -

psa 'cmd /c ver'
psa 'git --version'
```

## 7. The raw result

```powershell
psa --json -n 2 'Get-Process' | ConvertFrom-Json | Format-List
# ok, output, errors, warnings, rows, shown, handle, ms, timed_out
```

## 8. Concurrency

Different sessions run at the same time. Requests on one session run in order.

```powershell
$exe = (Get-Alias psa).Definition
(Measure-Command { 1..4 | ForEach-Object -Parallel { & $using:exe -s "p$_" 'Start-Sleep 2' } }).TotalSeconds   # about 2
(Measure-Command { 1..2 | ForEach-Object -Parallel { & $using:exe -s same 'Start-Sleep 2' } }).TotalSeconds    # about 4
```

## 9. Endpoints and access checks

An endpoint is a named entry point with an access list. `Register-PSAgentEndpoint`
checks a definition and compiles it for the broker, which notices within a second.

```powershell
Import-Module .\module\PSAgent
Register-PSAgentEndpoint -Name relay -DataPath relay
Register-PSAgentEndpoint -Name scratch -IdleTimeoutSec 60 -MaxSessions 2
Register-PSAgentEndpoint -Name locked -Allow 'S-1-5-21-1-2-3-4999'    # a made-up account

psa --endpoints
# name     allow                run_as  data_path  worker      session
# self     @owner               caller  direct     per-caller  unconstrained
# locked   S-1-5-21-1-2-3-4999  caller  direct     per-caller  unconstrained
# relay    @owner               caller  relay      per-caller  unconstrained
# scratch  @owner               caller  direct     per-caller  unconstrained

psa -e relay '"relayed through the broker, worker $PID"'
psa -e scratch '"a separate worker for this endpoint: $PID"'

psa -e locked '"this must not run"'
# psa: AccessDenied: <you> may not use locked: the endpoint's access list does not include this caller

psa -e nowhere '1'
# psa: NotFound: unknown endpoint 'nowhere'

psa -e scratch -s second '"second session"'   # works
psa -e scratch -s third '"third session"'     # TooManySessions: this endpoint allows 2 sessions
```

To admit yourself to `locked`: `Register-PSAgentEndpoint -Name locked -Allow '@owner' -Force`.
To see or remove registrations: `Get-PSAgentEndpoint`, `Unregister-PSAgentEndpoint -Name locked`.
## 10. What the broker is doing

```powershell
psa --status
# direct_handoffs: 41      channels handed straight to a worker
# relay_channels: 1        channels the broker relays
# relayed_frames: 2        frames that passed through the broker
# refused: 1               callers turned away
# worker: self  pid 36804  connected  <you>

Get-Content "$env:LOCALAPPDATA\psagent\psagentd.log" -Tail 20   # includes every DENIED line
```

Run `psa --no-mux '1'` and check `--status` again: `direct_handoffs` goes up by one and
`relayed_frames` does not move. Ordinary calls reuse the mux's channel, so they add no handoff.

## 11. The broker can go away

Calls through the mux keep working on the channel it already holds. A call that needs
the broker starts a new one, which adopts the running worker.

```powershell
psa -s keep '$note = "written before the broker died"'
Stop-Process -Name psagentd -Force
psa -s keep '$note'                        # still answers: no broker needed
psa --status                               # psa: psagentd is not running
psa --no-mux -s keep '$note'               # starts a new broker, which adopts the worker
psa --status
```

## 12. The stub that SSH starts

`--via-stub` sends the request through a child `psa --stub`: the SSH shape without SSH.

```powershell
psa --via-stub -s keep '"through the stub: $note"'
psa --via-stub -e locked '1'
```

## 13. The mux

One resident `psa --mux` per user holds a channel per host and endpoint. It starts on
first use and exits after 30 idle minutes.

```powershell
psa --mux-status
# channels_opened: 4
# calls: 45
# channel: (local)  self  direct  40 calls  open 15 s

psa --no-mux '1+1'                         # skip the mux: a channel just for this call
psa --mux-stop
```

## 14. Over SSH

`-H [user@]host[:port]` runs on another machine. The server needs `psa`, `psagentd` and
one line in `sshd_config`: `Subsystem psagent /path/to/psa --stub`.

This machine has no SSH server, so the tour and tests use `psa-test-sshd`, a
loopback-only test server. To try it by hand:

```powershell
$d = "$env:TEMP\psa-ssh"; New-Item -ItemType Directory -Force $d | Out-Null
ssh-keygen -q -t ed25519 -N '' -f "$d\hostkey"; ssh-keygen -q -t ed25519 -N '' -f "$d\clientkey"
Set-Content "$d\known_hosts" "[127.0.0.1]:2222 $(((Get-Content "$d\hostkey.pub") -split ' ')[0..1] -join ' ')"
Start-Process target\release\psa-test-sshd.exe -WindowStyle Hidden -ArgumentList `
    '--port','2222','--host-key',"$d\hostkey",'--authorized-key',"$d\clientkey.pub",'--stub',"$PWD\target\release\psa.exe"

$env:PSAGENT_SSH_KEY = "$d\clientkey"; $env:PSAGENT_KNOWN_HOSTS = "$d\known_hosts"
psa --mux-stop                             # so the mux restarts and sees those two settings

psa -H 127.0.0.1:2222 -s far '$where = "over ssh"'    # first call: SSH handshake
psa -H 127.0.0.1:2222 -s far '"$where, worker $PID"'  # later calls reuse the connection
psa -H 127.0.0.1:2222 --endpoints
psa -H 127.0.0.1:2222 -e locked '1'                   # refusals come back over SSH
psa --mux-status                                      # channel: 127.0.0.1:2222  self ...

Stop-Process -Name psa-test-sshd                      # when you are done
```

With a real server, leave the two environment variables unset: the embedded client
uses `~/.ssh/id_ed25519`, `id_ecdsa` or `id_rsa` and `~/.ssh/known_hosts`. A host that
is not in known_hosts is refused, so connect to it once with `ssh` first. Keys in an
agent, encrypted keys and `ssh_config` settings go through the system `ssh` client,
which psa falls back to by itself (`PSAGENT_SSH=system` forces it).

To make an endpoint SSH-only, add `require_ssh = true` to its file.

## 15. A locked-down endpoint

A session configuration (`.pssc`) decides what a session can do. The sample allows
four commands and no language at all.

```powershell
Get-Content examples\endpoints\diagnostics.pssc
Register-PSAgentEndpoint -Name diagnostics -SessionConfigurationFile examples\endpoints\diagnostics.pssc

psa -e diagnostics 'Get-Uptime'
psa -e diagnostics -n 3 'Get-Service'

psa -e diagnostics 'whoami'                           # not recognized: native programs are not visible
psa -e diagnostics 'Get-Content C:\Windows\win.ini'   # not recognized: it was not listed
psa -e diagnostics '$env:USERNAME'                    # NotAllowed: no variables
psa -e diagnostics 'Get-Process | ForEach-Object { $_.Kill() }'             # NotAllowed: no script blocks
psa -e diagnostics 'Microsoft.PowerShell.Utility\Invoke-Expression whoami'  # not recognized
```

Edit the `.pssc` after registering and new sessions are refused with
`ConfigurationChanged` until you register it again with `-Force`.

Roles work as in JEA. Put `RoleDefinitions = @{ 'DOMAIN\Group' = @{ RoleCapabilityFiles = 'C:\path\role.psrc' } }`
in the `.pssc`; callers in that group get the role's commands as well.

Limits: `-MaxProcesses 1` stops the worker starting any other program, and
`-MemoryLimitMB 400` caps the memory of the worker and everything it starts.

## 16. The linter

`Test-PSAgentEndpoint` takes the same parameters as `Register-PSAgentEndpoint` and
returns findings. Registration refuses anything with an error.

```powershell
Test-PSAgentEndpoint -Name ops -RunAs svc-ops
# Error  PrivilegedWithoutConstraint  The endpoint runs as 'svc-ops' with no session configuration ...

New-PSSessionConfigurationFile -Path "$env:TEMP\leaky.pssc" -SessionType RestrictedRemoteServer `
    -LanguageMode NoLanguage -VisibleCmdlets 'Get-Date', 'Invoke-Expression', 'Start-Process'
Test-PSAgentEndpoint -Name ops -SessionConfigurationFile "$env:TEMP\leaky.pssc"
# Warning  EscapeHatch  These visible commands let a caller run code, start programs or write files ...
Test-PSAgentEndpoint -Name ops -RunAs svc-ops -SessionConfigurationFile "$env:TEMP\leaky.pssc"
# the same finding is an Error when the endpoint runs as someone else
```

## 17. Audit and transcript

```powershell
$data = Get-PSAgentDataDirectory
Get-Content "$data\audit.jsonl" | ConvertFrom-Json | Where-Object event -eq 'connect' |
    Select-Object -Last 5 decision, endpoint, caller, reason | Format-Table
Get-Content "$data\audit.jsonl" | ConvertFrom-Json | Where-Object event -eq 'run' |
    Select-Object -Last 8 endpoint, session, outcome, script_len, ms | Format-Table

Register-PSAgentEndpoint -Name recorded -DataPath relay -Transcript
psa -e recorded '"on the record"'
Get-Content "$data\transcripts\recorded.jsonl" | ConvertFrom-Json |
    ForEach-Object { '{0,-8} {1}' -f $_.direction, ($_.frame.script ?? $_.frame.output) }
# request  "on the record"
# result   on the record
```

The audit log has a hash and length for each script, not its text. The transcript
has the text and the output, and is written by the broker, so use it where the
worker's own account is not enough.

## 18. Running as another identity (elevated)

Endpoints that run as someone other than the caller are served by the system broker,
a Windows service running as LocalSystem. Everything here needs an elevated session
and changes the machine: it installs a service and creates `%ProgramData%\psagent`.

```powershell
Import-Module .\module\PSAgent
Copy-Item target\release\psa.exe, target\release\psagentd.exe 'C:\Program Files\psagent\' -Force   # somewhere users cannot write
Install-PSAgentService -BinaryPath 'C:\Program Files\psagent\psagentd.exe'

# A session configuration the worker's identity can read.
New-PSSessionConfigurationFile -Path C:\ProgramData\psagent-config\reader.pssc -SessionType RestrictedRemoteServer `
    -LanguageMode NoLanguage -VisibleCmdlets 'Get-Date', 'Get-Content' -VisibleProviders FileSystem

# An identity of the endpoint's own: PSAgent\logreader.
Register-PSAgentEndpoint -System -Name logreader -RunAs virtual -Allow 'BUILTIN\Administrators' `
    -SessionConfigurationFile C:\ProgramData\psagent-config\reader.pssc

psa -e logreader 'Get-Date'                       # found through your own broker's fallback
psa --system --status                             # worker: logreader  pid ...
psa -e logreader "Get-Content $env:USERPROFILE\secret.txt"   # denied: the worker is not you

# Grant that one endpoint a right, by name, and nothing else gets it.
icacls C:\Logs\app.log /grant 'PSAgent\logreader:(R)'
psa -e logreader 'Get-Content C:\Logs\app.log'

Uninstall-PSAgentService -RemoveData
```

`-RunAs 'MACHINE\user'` runs the endpoint as an existing user, logged on without a
password: it can act as that user on this machine and cannot reach other machines as
it. `-RunAs LocalService` and `-RunAs NetworkService` also work but share their
identity with every other service that uses those accounts. `-RunAs LocalSystem` is
refused. A run-as endpoint must name who may use it with `-Allow`, and must be no-language.

Known issue: the virtual-account names (`PSAgent\logreader`) still resolve after the
service is removed, probably until Windows restarts.

`tests\system.ps1` exercises all of this with a throwaway service and a second user.
## 19. A worker that dies

```powershell
psa '$PID'
psa '[Environment]::Exit(1)'               # WorkerExited: the channel closed before a reply arrived
psa '"new worker: $PID"'                   # a different process id
```
## Cleaning up

```powershell
psa --stop
```

## What you cannot try yet

- Domain users and managed service accounts as a run-as identity: written for domain
  users, never run. Local users work.
- A real sshd: SSH has only been run against the loopback test server.
- Linux and macOS: the code compiles for Linux but has not been run there.
