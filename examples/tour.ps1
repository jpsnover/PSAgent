#requires -Version 7.2
<#
A guided tour of psa and psagentd. Runs every example in EXAMPLES.md and shows
the command, its output and its exit code.

    pwsh examples/tour.ps1            # run everything
    pwsh examples/tour.ps1 -Pause     # stop after each section

It uses a private broker (its own socket and data directory) and stops it at
the end, so it does not touch a broker you already have running.
#>
param([switch]$Pause)

$ErrorActionPreference = 'Continue'
$root = Split-Path $PSScriptRoot -Parent
$exe = Join-Path $root "target/release/psa$($IsWindows ? '.exe' : '')"
if (-not (Test-Path $exe)) { throw 'Build first: cargo build --release' }

$env:PSAGENT_SOCKET = "psagentd-tour-$PID.sock"
$env:PSAGENT_MUX_SOCKET = "psa-mux-tour-$PID.sock"
$env:PSAGENT_HOME = Join-Path ([IO.Path]::GetTempPath()) "psagent-tour-$PID"
$endpointDir = Join-Path $env:PSAGENT_HOME 'endpoints.d'
$null = New-Item -ItemType Directory -Force $endpointDir

# psa, with its error lines (standard error) shown in yellow beside its output.
function psa {
    $all = if ($MyInvocation.ExpectingInput) { $input | & $exe @args 2>&1 } else { & $exe @args 2>&1 }
    foreach ($line in $all) {
        if ($line -is [System.Management.Automation.ErrorRecord]) { Write-Host "stderr: $line" -ForegroundColor Yellow }
        else { $line }
    }
}

function Section([string]$Title, [string]$Why) {
    if ($Pause -and $script:started) { $null = Read-Host "`n(Enter for the next section)" }
    $script:started = $true
    Write-Host ''
    Write-Host ('=' * 78)
    Write-Host $Title
    Write-Host $Why
    Write-Host ('=' * 78)
}

# Show a command, run it, show what came back.
function Try-It([string]$Command) {
    Write-Host ''
    Write-Host "PS> $Command" -ForegroundColor Cyan
    $global:LASTEXITCODE = 0
    # psa's standard error arrives as Write-Host records; show it after the output.
    $output = @(Invoke-Expression $Command 2>&1 6>&1)
    $notes = $output.Where({ $_ -is [System.Management.Automation.InformationRecord] })
    foreach ($line in $output.Where({ $_ -is [System.Management.Automation.ErrorRecord] })) { Write-Host "$line" -ForegroundColor Yellow }
    $shown = $output.Where({ $_ -isnot [System.Management.Automation.ErrorRecord] -and $_ -isnot [System.Management.Automation.InformationRecord] })
    if ($shown.Count -gt 0) { Write-Host (($shown | Out-String -Width 170).Trim("`r", "`n")) }
    foreach ($line in $notes) { Write-Host "$line" -ForegroundColor Yellow }
    if ($Command -match '^\s*(\S+\s*\|\s*)?psa\b' -or $Command -match '\|\s*psa\b') {
        Write-Host "[exit code $LASTEXITCODE]" -ForegroundColor DarkGray
    }
}

try {
    Section '1. First call' 'The first call starts the broker and a worker. Later calls reuse them.'
    Try-It "(Measure-Command { psa '1+1' }).TotalMilliseconds   # cold"
    Try-It "(Measure-Command { psa '1+1' }).TotalMilliseconds   # warm"
    Try-It "(Measure-Command { pwsh -NoProfile -Command '1+1' }).TotalMilliseconds   # a fresh pwsh, for comparison"
    Try-It "psa '`"Hello from PowerShell `$(`$PSVersionTable.PSVersion) in process `$PID`"'"
    Try-It "psa '-?' | Select-Object -First 10   # help: -?, -h or --help (quoted only because this tour wraps psa in a function)"

    Section '2. Output shaped for an agent' 'Tab-separated rows, capped at 50, with a footer saying what was cut and where the rest is. -o returns JSON and -c returns CSV.'
    Try-It "psa -s demo 'Get-Process' | Select-Object -First 4"
    Try-It "psa -s demo 'Get-Process' | Select-Object -Last 1"
    Try-It "psa -s demo '`$r2.Count'"
    Try-It "psa -s demo '`$r2 | Sort-Object WorkingSet64 -Descending | Select-Object -First 3 Name, Id, @{n=`"MB`";e={[int](`$_.WorkingSet64/1MB)}}'"
    Try-It "psa -n 3 'Get-ChildItem `$PSHOME -File'"
    Try-It "psa 'Get-Item `$PSHOME'   # one object comes back as name: value lines"
    Try-It "(psa -n 0 'Get-Service' | Measure-Object -Line).Lines   # -n 0 returns every row"
    Try-It "psa -o -n 2 'Get-Service'   # -o: one line of JSON, a schema of the columns and an array per object"
    Try-It "psa -o '`"one`"; `"two`"'   # text comes back as lines"
    Try-It "psa -c -n 3 'Get-Service'   # -c: CSV; the line about cut rows goes to standard error"
    Try-It "psa -c -n 0 'Get-Service' | ConvertFrom-Csv | Group-Object Status -NoElement   # so the output parses as it is"
    Try-It "psa --csv 'Get-Item `$PSHOME'   # one object is still a header and a row"

    Section '3. Let PowerShell do the counting' 'Aggregate in the worker and return the answer, not the rows.'
    Try-It "psa 'Get-ChildItem `$PSHOME -File | Group-Object Extension -NoElement | Sort-Object Count -Descending | Select-Object -First 5'"
    Try-It "psa '(Get-ChildItem `$PSHOME -Recurse -File | Measure-Object Length -Sum).Sum / 1MB -as [int]'"
    Try-It "psa 'Get-Service | Group-Object Status -NoElement'"

    Section '4. Sessions keep state' 'A session is a runspace that stays alive between calls. Different sessions are isolated. Without -s, each calling process gets its own.'
    Try-It "psa -s work '`$started = Get-Date; function Get-Double(`$n) { `$n * 2 }'"
    Try-It "psa -s work 'Get-Double 21'"
    Try-It "psa -s work '`"session age: {0:N1} s`" -f ((Get-Date) - `$started).TotalSeconds'"
    Try-It "psa -s other 'Get-Double 21'   # a different session does not have the function"
    Try-It "psa -s work 'Set-Location `$env:TEMP'"
    Try-It "psa -s work '(Get-Location).Path'   # the location persists too"
    Try-It "psa '`$mine = `"set without -s`"'   # no -s: the session of the process that started psa (ppid-$PID)"
    Try-It "psa 'Test-Path variable:mine'   # this shell again"
    Try-It "pwsh -NoProfile -Command `"& '`$exe' 'Test-Path variable:mine'`"   # a different shell gets its own session"
    Try-It 'psa --sessions'
    Try-It 'psa --close other'

    Section '5. Errors, exit codes and timeouts' 'One line per error on standard error. Exit code 0, 1 (errors) or 124 (timeout).'
    Try-It "psa 'Get-Item C:\no\such\file.txt'"
    Try-It "psa 'throw `"something broke`"'"
    Try-It "psa 'Get-Process | Where-Object {'"
    Try-It "psa '`"first`"; Write-Error `"then this failed`"; `"last`"'"
    Try-It "psa 'Write-Warning `"disk is nearly full`"; `"done`"'"
    Try-It "psa -s slow -t 2 'Start-Sleep 60; `"never printed`"'"
    Try-It "psa -s slow '`"the session still works after a timeout`"'"

    Section '6. Scripts from standard input, and native commands' 'Use - to read a longer script from the pipeline. Native programs run in the worker too.'
    Try-It "@'`n`$files = Get-ChildItem `$PSHOME -File`n`$big = `$files | Sort-Object Length -Descending | Select-Object -First 3`n`$big | ForEach-Object { '{0,-40} {1,8:N0} KB' -f `$_.Name, (`$_.Length / 1KB) }`n'@ | psa -"
    Try-It "psa 'cmd /c ver'"
    Try-It "psa 'git --version'"

    Section '7. Raw result frame' '--json prints what the worker actually sent: output, errors, row counts, handle and time taken.'
    Try-It "psa --json -n 2 'Get-Process' | ConvertFrom-Json | Select-Object ok, rows, shown, handle, ms"

    Section '8. Concurrency' 'Different sessions run at the same time. Requests on one session run in order.'
    Try-It "(Measure-Command { 1..4 | ForEach-Object -Parallel { & `$using:exe -s `"p`$_`" 'Start-Sleep 2' } }).TotalSeconds   # four sessions, 2 s each"
    Try-It "(Measure-Command { 1..2 | ForEach-Object -Parallel { & `$using:exe -s same 'Start-Sleep 2' } }).TotalSeconds   # one session, so they queue"

    Section '9. Endpoints and access checks' 'An endpoint is a named entry point with an access list. Register-PSAgentEndpoint checks a definition and compiles it for the broker.'
    Try-It "Import-Module '$root/module/PSAgent/PSAgent.psd1'"
    Try-It "Register-PSAgentEndpoint -Name relay -DataPath relay | Format-Table Name, DataPath, Allow"
    Try-It "Register-PSAgentEndpoint -Name scratch -IdleTimeoutSec 60 -MaxSessions 2 | Out-Null; Register-PSAgentEndpoint -Name locked -Allow 'S-1-5-21-1-2-3-4999' | Out-Null; Start-Sleep 1.2"
    Try-It 'psa --endpoints'
    Try-It "psa -e relay '`"relayed through the broker, worker `$PID`"'"
    Try-It "psa -e scratch '`"a separate worker for this endpoint: `$PID`"'"
    Try-It "psa -e locked '`"this must not run`"'   # your account is not on its access list"
    Try-It "psa -e nowhere '1'"
    Try-It "psa -e scratch -s second '`"second session`"'; psa -e scratch -s third '`"third session`"'   # this endpoint allows two sessions"

    Section '10. What the broker is doing' 'Handoffs, relayed frames, refusals, and one worker per endpoint.'
    Try-It 'psa --status'

    Section '11. The broker can go away' 'Kill the broker. Calls through the mux keep working on the channel it holds; a call that needs the broker starts a new one, which adopts the running worker.'
    Try-It "psa -s keep '`$note = `"written before the broker died`"'"
    Try-It "`$old = (psa --status | Select-String 'broker_pid: (\d+)').Matches[0].Groups[1].Value; Stop-Process -Id `$old -Force; `"killed broker `$old`""
    Try-It "psa -s keep '`$note'   # no broker is running; the mux still holds its channel to the worker"
    Try-It 'psa --status'
    Try-It "psa --no-mux -s keep '`$note'   # needs the broker, so a new one starts and adopts the worker"
    Try-It "Start-Sleep 2; psa --status | Select-String 'broker_pid|worker:'   # idle workers reconnect within a second or two"

    Section '12. The stub that SSH will start' '--via-stub sends the same request through a child "psa --stub", the shape phase 3 uses over SSH.'
    Try-It "psa --via-stub -s keep '`"through the stub: `$note`"'"
    Try-It "psa --via-stub -e locked '1'"

    Section '13. The mux' 'One resident psa per user holds a channel per host and endpoint. One-shot calls hand their request to it.'
    Try-It 'psa --mux-status'
    Try-It "(Measure-Command { psa '1+1' }).TotalMilliseconds            # through the mux"
    Try-It "(Measure-Command { psa --no-mux '1+1' }).TotalMilliseconds   # its own channel for this call"

    Section '14. Over SSH' 'A loopback test SSH server stands in for sshd on another machine. -H names the host; the mux holds the SSH connection.'
    $sshDir = Join-Path $env:PSAGENT_HOME 'ssh'; $null = New-Item -ItemType Directory -Force $sshDir
    foreach ($name in 'hostkey', 'clientkey') { $null = ssh-keygen -q -t ed25519 -N '' -C 'psa-tour' -f (Join-Path $sshDir $name) 2>&1 }
    $probe = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0); $probe.Start(); $port = $probe.LocalEndpoint.Port; $probe.Stop()
    Set-Content (Join-Path $sshDir 'known_hosts') "[127.0.0.1]:$port $(((Get-Content (Join-Path $sshDir 'hostkey.pub')) -split ' ')[0..1] -join ' ')"
    Set-Content (Join-Path $sshDir 'no_hosts') ''
    $env:PSAGENT_SSH_KEY = Join-Path $sshDir 'clientkey'
    $env:PSAGENT_KNOWN_HOSTS = Join-Path $sshDir 'known_hosts'
    $script:sshd = Start-Process (Join-Path (Split-Path $exe) "psa-test-sshd$($IsWindows ? '.exe' : '')") -PassThru -WindowStyle Hidden -ArgumentList @(
        '--port', $port, '--host-key', (Join-Path $sshDir 'hostkey'), '--authorized-key', (Join-Path $sshDir 'clientkey.pub'), '--stub', $exe)
    $null = psa --mux-stop; Start-Sleep -Milliseconds 300   # so the mux starts again and sees the key settings above
    Write-Host "(test SSH server on 127.0.0.1:$port; key and known_hosts in $sshDir)"
    Try-It "(Measure-Command { psa -H 127.0.0.1:$port -s far '`$where = `"over ssh`"' }).TotalMilliseconds   # first call: SSH handshake"
    Try-It "(Measure-Command { psa -H 127.0.0.1:$port -s far '`$where' }).TotalMilliseconds                 # later calls reuse the connection"
    Try-It "psa -H 127.0.0.1:$port -s far '`"`$where, worker `$PID`"'"
    Try-It "psa -H 127.0.0.1:$port --endpoints"
    Try-It "psa -H 127.0.0.1:$port -e locked '1'   # refusals come back over SSH"
    Try-It 'psa --mux-status'
    Try-It "`$env:PSAGENT_KNOWN_HOSTS = '$(Join-Path $sshDir 'no_hosts')'; psa --no-mux -H 127.0.0.1:$port '1'; `$env:PSAGENT_KNOWN_HOSTS = '$(Join-Path $sshDir 'known_hosts')'   # unknown host key: refused"

    Section '15. A locked-down endpoint' 'A session configuration (.pssc) decides what a session can do. This one allows four commands and no language at all.'
    Try-It "Get-Content '$PSScriptRoot/endpoints/diagnostics.pssc' | Where-Object { `$_ -match '^\s*(SessionType|LanguageMode|VisibleCmdlets)' }"
    Try-It "Register-PSAgentEndpoint -Name diagnostics -SessionConfigurationFile '$PSScriptRoot/endpoints/diagnostics.pssc' | Format-List Name, LanguageMode, RunAs; Start-Sleep 1.2"
    Try-It "psa -e diagnostics 'Get-Uptime'"
    Try-It "psa -e diagnostics -n 3 'Get-Service'"
    Try-It "psa -e diagnostics 'whoami'                          # native programs are not visible"
    Try-It "psa -e diagnostics 'Get-Content C:\Windows\win.ini'   # nor is any command that was not listed"
    Try-It "psa -e diagnostics '`$env:USERNAME'                    # no variables"
    Try-It "psa -e diagnostics 'Get-Process | ForEach-Object { `$_.Kill() }'   # no script blocks"
    Try-It "psa -e diagnostics 'Microsoft.PowerShell.Utility\Invoke-Expression whoami'   # no way round by module name"

    Section '16. The linter' 'Test-PSAgentEndpoint finds configurations that only look locked down. Register-PSAgentEndpoint refuses the ones with errors.'
    $script:demoDir = Join-Path $env:PSAGENT_HOME 'demo'; $null = New-Item -ItemType Directory -Force $script:demoDir
    New-PSSessionConfigurationFile -Path (Join-Path $script:demoDir 'leaky.pssc') -SessionType RestrictedRemoteServer -LanguageMode NoLanguage -VisibleCmdlets 'Get-Date', 'Invoke-Expression', 'Start-Process'
    New-PSSessionConfigurationFile -Path (Join-Path $script:demoDir 'full.pssc') -SessionType Default -LanguageMode FullLanguage
    Try-It "Test-PSAgentEndpoint -Name ops -RunAs svc-ops | Format-List Severity, Rule, Message"
    Try-It "Test-PSAgentEndpoint -Name ops -RunAs svc-ops -SessionConfigurationFile '$(Join-Path $script:demoDir 'full.pssc')' | Format-Table Severity, Rule"
    Try-It "Test-PSAgentEndpoint -Name ops -SessionConfigurationFile '$(Join-Path $script:demoDir 'leaky.pssc')' | Format-List Severity, Rule, Message"
    Try-It "try { Register-PSAgentEndpoint -Name ops -RunAs svc-ops } catch { 'refused: ' + `$_.Exception.Message }"

    Section '17. Audit and transcript' 'The broker logs every connection decision and every script run. A relayed endpoint can also record requests and results in full.'
    Try-It "Register-PSAgentEndpoint -Name recorded -DataPath relay -Transcript | Out-Null; Start-Sleep 1.2; psa -e recorded '`"on the record`"'"
    Try-It "Start-Sleep 1; Get-Content '$env:PSAGENT_HOME/audit.jsonl' | ConvertFrom-Json | Where-Object event -eq 'connect' | Select-Object -Last 4 decision, endpoint, caller, reason | Format-Table"
    Try-It "Get-Content '$env:PSAGENT_HOME/audit.jsonl' | ConvertFrom-Json | Where-Object { `$_.event -eq 'run' -and `$_.endpoint -eq 'diagnostics' } | Select-Object session, outcome, ok, script_len, ms | Format-Table"
    Try-It "Get-Content '$env:PSAGENT_HOME/transcripts/recorded.jsonl' | ConvertFrom-Json | ForEach-Object { '{0,-8} {1}' -f `$_.direction, (`$_.frame.script ?? `$_.frame.output) }"

    Section '18. A worker that dies' 'The caller gets an error instead of hanging, and the next call gets a new worker.'
    Try-It "psa '`$PID'"
    Try-It "psa '[Environment]::Exit(1)'"
    Try-It "psa '`"new worker: `$PID`"'"
}
finally {
    Write-Host ''
    Write-Host 'Stopping the tour''s broker and workers.'
    $null = & $exe --stop 2>&1
    $null = & $exe --mux-stop 2>&1
    if ($script:sshd -and -not $script:sshd.HasExited) { Stop-Process -Id $script:sshd.Id -Force -ErrorAction SilentlyContinue }
    Start-Sleep -Milliseconds 500
    Remove-Item $env:PSAGENT_HOME -Recurse -Force -ErrorAction SilentlyContinue
}
