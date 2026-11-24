#requires -Version 7.2
<#
A ten-minute demonstration of psa and psagentd, in eight acts (nine when elevated).
Each act makes one point, shows the commands that prove it, and ends with the
number or the line worth remembering. For every feature in detail, run tour.ps1.

    pwsh examples/demo.ps1               # stops before each act; press Enter
    pwsh examples/demo.ps1 -NoPause      # runs straight through
    pwsh examples/demo.ps1 -Act 2,5      # only these acts
    pwsh examples/demo.ps1 -Runs 20      # more timing runs in act 1

It uses a private broker, mux and loopback SSH server and removes them at the end,
so it does not touch a broker you already have running.

Act 9 (run as another identity) runs only in an elevated session on Windows. It
installs a Windows service named psagent-demo-<pid> and two directories under
%ProgramData%, and removes them at the end. Use -SkipRunAs to leave it out.
#>
param(
    [switch]$NoPause,
    [int[]]$Act,
    [int]$Runs = 10,
    [switch]$SkipRunAs
)

$ErrorActionPreference = 'Continue'
$root = Split-Path $PSScriptRoot -Parent
$bin = Join-Path $root 'target/release'
$ext = $IsWindows ? '.exe' : ''
$exe = Join-Path $bin "psa$ext"
if (-not (Test-Path $exe)) { throw 'Build first: cargo build --release' }

$elevated = $IsWindows -and [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
$runAsAct = $elevated -and -not $SkipRunAs -and (-not $Act -or $Act -contains 9)

$env:PSAGENT_SOCKET = "psagentd-demo-$PID.sock"
$env:PSAGENT_MUX_SOCKET = "psa-mux-demo-$PID.sock"
$env:PSAGENT_HOME = Join-Path ([IO.Path]::GetTempPath()) "psagent-demo-$PID"
$null = New-Item -ItemType Directory -Force (Join-Path $env:PSAGENT_HOME 'endpoints.d')
if ($runAsAct) {
    $tag = "psagent-demo-$PID"
    $systemHome = Join-Path $env:ProgramData $tag
    $public = Join-Path $env:ProgramData "$tag-pub"
    $env:PSAGENT_SYSTEM_SOCKET = "$tag.sock"
    $env:PSAGENT_SYSTEM_HOME = $systemHome
}
Import-Module (Join-Path $root 'module/PSAgent/PSAgent.psd1') -Force

$script:score = [System.Collections.Generic.List[object]]::new()
$script:started = $false
$script:skip = $false

# psa, with its error lines (standard error) kept apart from its output.
function psa {
    $all = if ($MyInvocation.ExpectingInput) { $input | & $exe @args 2>&1 } else { & $exe @args 2>&1 }
    foreach ($line in $all) {
        if ($line -is [System.Management.Automation.ErrorRecord]) { Write-Host "stderr: $line" -ForegroundColor Yellow }
        else { $line }
    }
}

function Act([int]$Number, [string]$Title, [string]$Point) {
    $script:skip = $Act -and $Act -notcontains $Number
    if ($script:skip) { return $false }
    if (-not $NoPause -and $script:started) { $null = Read-Host "`n(Enter for act $Number)" }
    $script:started = $true
    Write-Host ''
    Write-Host ('=' * 78) -ForegroundColor Green
    Write-Host "ACT $Number. $Title" -ForegroundColor Green
    Write-Host $Point
    Write-Host ('=' * 78) -ForegroundColor Green
    return $true
}

function Say([string]$Text) { Write-Host ''; Write-Host "# $Text" -ForegroundColor DarkGray }

# Show a command, run it, show what came back.
function Show([string]$Command) {
    Write-Host "PS> $Command" -ForegroundColor Cyan
    $global:LASTEXITCODE = 0
    # psa's standard error arrives as Write-Host records; show it after the output.
    $output = @(Invoke-Expression $Command 2>&1 6>&1)
    $notes = $output.Where({ $_ -is [System.Management.Automation.InformationRecord] })
    foreach ($line in $output.Where({ $_ -is [System.Management.Automation.ErrorRecord] })) { Write-Host "$line" -ForegroundColor Yellow }
    $shown = $output.Where({ $_ -isnot [System.Management.Automation.ErrorRecord] -and $_ -isnot [System.Management.Automation.InformationRecord] })
    if ($shown.Count -gt 0) { Write-Host (($shown | Out-String -Width 160).Trim("`r", "`n")) }
    foreach ($line in $notes) { Write-Host "$line" -ForegroundColor Yellow }
    if ($Command -match '(^|\|\s*|;\s*)psa\b') { Write-Host "[exit code $LASTEXITCODE]" -ForegroundColor DarkGray }
}

# The line to remember from an act; repeated in the summary at the end.
function Headline([string]$Topic, [string]$Text) {
    Write-Host ''
    Write-Host "==> $Text" -ForegroundColor Magenta
    $script:score.Add([pscustomobject]@{ Topic = $Topic; Result = $Text })
}

function Get-Median([scriptblock]$Call, [int]$Count) {
    $ms = for ($i = 0; $i -lt $Count; $i++) {
        $watch = [Diagnostics.Stopwatch]::StartNew()
        $null = & $Call
        $watch.Elapsed.TotalMilliseconds
    }
    @($ms | Sort-Object)[[int]($Count / 2)]
}

try {
    # Start the broker and its worker before anything is timed.
    $null = & $exe '1' 2>&1

    if (Act 1 'Speed' 'A fresh pwsh pays for startup on every call. psa sends the script to a PowerShell that is already running.') {
        Say 'The same script both ways.'
        Show "pwsh -NoProfile -Command '`"PowerShell `$(`$PSVersionTable.PSVersion), process `$PID`"'"
        Show "psa '`"PowerShell `$(`$PSVersionTable.PSVersion), process `$PID`"'"
        Show "psa '`"PowerShell `$(`$PSVersionTable.PSVersion), process `$PID`"'   # the same process again"
        Say "Timing $Runs runs of each ..."
        $fresh = Get-Median { pwsh -NoProfile -NoLogo -Command '1+1' } $Runs
        $warm = Get-Median { & $exe '1+1' } $Runs
        Write-Host ('  pwsh -NoProfile -Command 1+1   median {0,6:N0} ms' -f $fresh)
        Write-Host ('  psa 1+1                        median {0,6:N0} ms' -f $warm)
        Headline 'Speed' ('{0:N0} ms per call instead of {1:N0} ms: {2:N0} times faster' -f $warm, $fresh, ($fresh / $warm))
    }

    if (Act 2 'Tokens' 'Default PowerShell output is padded for people. psa returns tab-separated rows (or CSV, or JSON), capped, with the rest held in the session.') {
        Say 'What an agent gets from Get-Process: a header, 50 rows at most, and a footer.'
        Show "psa -s shape 'Get-Process' | Select-Object -First 4"
        Show "psa -s shape 'Get-Process' | Select-Object -Last 1"
        Say 'The footer names a variable that holds every object. Ask it questions instead of reading all the rows.'
        Show "psa -s shape '`$r2.Count'"
        Show "psa -s shape '`$r2 | Sort-Object WorkingSet64 -Descending | Select-Object -First 3 Name, Id, @{n=`"MB`";e={[int](`$_.WorkingSet64/1MB)}}'"
        Say 'For a program to parse: -c returns the same columns as CSV. What was cut is reported on standard error, so the output is only CSV.'
        Show "psa -c -n 3 'Get-Service'"
        Show "psa -c -n 0 'Get-Service' | ConvertFrom-Csv | Group-Object Status -NoElement"
        Say 'Or -o: one line of JSON, with the columns named and typed once and an array per object.'
        Show "psa -o -n 2 'Get-Service'"
        Say 'Size of the same commands, in characters (about four to a token).'
        $rows = foreach ($script in 'Get-Process', 'Get-Service', 'Get-ChildItem $PSHOME') {
            $plain = (pwsh -NoProfile -NoLogo -Command $script 2>$null | Out-String).Length
            $capped = (& $exe $script 2>$null | Out-String).Length
            [pscustomobject]@{ Script = $script; Pwsh = $plain; Psa = $capped; Saved = '{0:P0}' -f (1 - $capped / $plain) }
        }
        Write-Host (($rows | Format-Table -AutoSize | Out-String).Trim("`r", "`n"))
        $plainAll = ($rows | Measure-Object Pwsh -Sum).Sum; $psaAll = ($rows | Measure-Object Psa -Sum).Sum
        Headline 'Tokens' ('{0:N0} characters instead of {1:N0} for three everyday commands: {2:P0} fewer' -f $psaAll, $plainAll, (1 - $psaAll / $plainAll))
    }

    if (Act 3 'State' 'A session is a runspace that stays alive between calls, so an agent builds on its earlier work instead of repeating it.') {
        Show "psa -s work '`$started = Get-Date; function Get-Double(`$n) { `$n * 2 }; Set-Location `$env:TEMP'"
        Show "psa -s work 'Get-Double 21'"
        Show "psa -s work '`"in {0}, session age {1:N1} s`" -f (Get-Location).Path, ((Get-Date) - `$started).TotalSeconds'"
        Say 'Sessions are isolated from each other.'
        Show "psa -s other 'Get-Double 21'"
        Say 'Without -s the session belongs to the process that started psa: this shell has one, another shell gets its own.'
        Show "psa '`$mine = `"set without -s`"'"
        Show "psa 'Test-Path variable:mine'   # this shell again (process $PID)"
        Show "pwsh -NoProfile -Command `"& '`$exe' 'Test-Path variable:mine'`"   # a different shell"
        Show 'psa --sessions'
        Headline 'State' 'Variables, functions and location persist per session; each calling process gets its own by default'
    }

    if (Act 4 'Errors and timeouts' 'One line per error on standard error, an exit code an agent can branch on, and a timeout that does not cost the session.') {
        Show "psa 'Get-Item C:\no\such\file.txt'"
        Show "psa 'Get-Process | Where-Object {'"
        Show "psa '`"first`"; Write-Error `"then this failed`"; `"last`"'"
        Say 'A script that runs too long is stopped; the session survives.'
        Show "psa -s slow -t 2 '`$kept = 42; Start-Sleep 60'"
        Show "psa -s slow '`"still here, and `$kept is `$kept`"'"
        Headline 'Errors' 'Exit code 0, 1 or 124; errors are one line each, not a red wall of text'
    }

    if (Act 5 'Just enough access' 'An endpoint is a named entry point with an access list and a session configuration that decides what its sessions can do.') {
        Say 'This configuration allows four commands and no language.'
        Show "Get-Content '$PSScriptRoot/endpoints/diagnostics.pssc' | Where-Object { `$_ -match '^\s*(SessionType|LanguageMode|VisibleCmdlets)' }"
        Show "Register-PSAgentEndpoint -Name diagnostics -SessionConfigurationFile '$PSScriptRoot/endpoints/diagnostics.pssc' | Format-List Name, LanguageMode"
        Start-Sleep -Milliseconds 1200
        Say 'What is allowed works as usual.'
        Show "psa -e diagnostics 'Get-Uptime'"
        Show "psa -e diagnostics -n 3 'Get-Service'"
        Say 'Everything else is refused: other commands, native programs, variables, script blocks.'
        Show "psa -e diagnostics 'Get-Content C:\Windows\win.ini'"
        Show "psa -e diagnostics 'whoami'"
        Show "psa -e diagnostics '`$env:USERNAME'"
        Show "psa -e diagnostics 'Get-Process | ForEach-Object { `$_.Kill() }'"
        Say 'An endpoint also has an access list. Your account is not on this one.'
        Show "Register-PSAgentEndpoint -Name locked -Allow 'S-1-5-21-1-2-3-4999' | Out-Null; Start-Sleep 1.2; psa -e locked '`"this must not run`"'"
        Say 'The linter catches configurations that only look locked down.'
        $leaky = Join-Path $env:PSAGENT_HOME 'leaky.pssc'
        New-PSSessionConfigurationFile -Path $leaky -SessionType RestrictedRemoteServer -LanguageMode NoLanguage -VisibleCmdlets 'Get-Date', 'Invoke-Expression', 'Start-Process'
        Show "Test-PSAgentEndpoint -Name ops -SessionConfigurationFile '$leaky' | Format-List Severity, Rule, Message"
        Headline 'Access' 'Four commands allowed, everything else refused, and a linter for the configuration'
    }

    if (Act 6 'Another machine' 'The same call reaches another machine over SSH. A loopback test SSH server stands in for the remote sshd here.') {
        $sshDir = Join-Path $env:PSAGENT_HOME 'ssh'; $null = New-Item -ItemType Directory -Force $sshDir
        foreach ($name in 'hostkey', 'clientkey') { $null = ssh-keygen -q -t ed25519 -N '' -C 'psa-demo' -f (Join-Path $sshDir $name) 2>&1 }
        $probe = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0); $probe.Start(); $port = $probe.LocalEndpoint.Port; $probe.Stop()
        Set-Content (Join-Path $sshDir 'known_hosts') "[127.0.0.1]:$port $(((Get-Content (Join-Path $sshDir 'hostkey.pub')) -split ' ')[0..1] -join ' ')"
        $env:PSAGENT_SSH_KEY = Join-Path $sshDir 'clientkey'
        $env:PSAGENT_KNOWN_HOSTS = Join-Path $sshDir 'known_hosts'
        $script:sshd = Start-Process (Join-Path $bin "psa-test-sshd$ext") -PassThru -WindowStyle Hidden -ArgumentList @(
            '--port', $port, '--host-key', (Join-Path $sshDir 'hostkey'), '--authorized-key', (Join-Path $sshDir 'clientkey.pub'), '--stub', $exe)
        $null = & $exe --mux-stop 2>&1; Start-Sleep -Milliseconds 300   # so the mux starts again and sees the key settings
        $target = "127.0.0.1:$port"
        Say "-H names the host. The first call pays for the SSH handshake; a resident psa keeps the connection for later calls."
        Show "(Measure-Command { psa -H $target -s far '`$where = `"over ssh`"' }).TotalMilliseconds   # first call"
        Show "psa -H $target -s far '`"`$where, worker `$PID`"'"
        $far = Get-Median { & $exe -H $target '1+1' } $Runs
        Write-Host ('  psa -H {0} 1+1   median {1:N0} ms over {2} runs' -f $target, $far, $Runs)
        Say 'Endpoints and refusals work the same way at a distance.'
        Show "psa -H $target --endpoints"
        Show "psa -H $target -e locked '1'"
        Headline 'Remote' ('{0:N0} ms per call over SSH once the connection is up' -f $far)
    }

    if (Act 7 'Things break' 'The broker only introduces callers to workers, so it can die without taking sessions with it. A worker that dies is replaced.') {
        Show "psa -s keep '`$note = `"written before the broker died`"'"
        Show "`$old = (psa --status | Select-String 'broker_pid: (\d+)').Matches[0].Groups[1].Value; Stop-Process -Id `$old -Force; `"killed broker `$old`""
        Show "psa -s keep '`$note'   # no broker is running"
        Show "psa --no-mux -s keep '`$note'   # this call needs a broker: a new one starts and adopts the worker"
        Say 'Now the worker itself.'
        Show "psa '`"worker `$PID`"'"
        Show "psa '[Environment]::Exit(1)'"
        Show "psa '`"worker `$PID`"'"
        Headline 'Resilience' 'Sessions outlive the broker; a dead worker is an error line and a new worker, not a hang'
    }

    if (Act 8 'The record' 'The broker logs every connection decision and every script run. An endpoint can also record requests and results in full.') {
        Show "Register-PSAgentEndpoint -Name recorded -DataPath relay -Transcript | Out-Null; Start-Sleep 1.2; psa -e recorded '`"on the record`"'"
        Start-Sleep 1
        Say 'Who was let in, who was refused, and why.'
        Show "Get-Content '$env:PSAGENT_HOME/audit.jsonl' | ConvertFrom-Json | Where-Object event -eq 'connect' | Select-Object -Last 5 decision, endpoint, caller, reason | Format-Table"
        Say 'What ran: length and outcome, not the script text.'
        Show "Get-Content '$env:PSAGENT_HOME/audit.jsonl' | ConvertFrom-Json | Where-Object event -eq 'run' | Select-Object -Last 5 endpoint, session, outcome, ok, script_len, ms | Format-Table"
        Say 'The transcript of the recorded endpoint has both sides in full.'
        Show "Get-Content '$env:PSAGENT_HOME/transcripts/recorded.jsonl' | ConvertFrom-Json | ForEach-Object { '{0,-8} {1}' -f `$_.direction, (`$_.frame.script ?? `$_.frame.output) }"
        Headline 'Audit' 'Every decision and every run is on record'
    }

    if ($runAsAct -and (Act 9 'Another identity' 'A broker installed as a service starts workers under the identity an endpoint names. The caller never holds that identity.')) {
        $null = New-Item -ItemType Directory -Force (Join-Path $public 'config')
        Copy-Item (Join-Path $bin 'psagentd.exe') $public
        $reader = Join-Path $public 'config/reader.pssc'
        New-PSSessionConfigurationFile -Path $reader -SessionType RestrictedRemoteServer -LanguageMode NoLanguage -VisibleCmdlets 'Get-Date', 'Get-Content' -VisibleProviders 'FileSystem'
        $mine = Join-Path $env:PSAGENT_HOME 'only-mine.txt'; Set-Content $mine 'a file in my own profile'
        $shared = Join-Path $public 'for-everyone.txt'; Set-Content $shared 'a file everyone may read'
        $me = [Environment]::UserDomainName + '\' + [Environment]::UserName
        Show "Install-PSAgentService -BinaryPath '$(Join-Path $public 'psagentd.exe')' -Name $tag -DataDirectory '$systemHome' -SocketName '$tag.sock' -StartupType Manual | Format-Table Name, Status"
        Start-Sleep -Milliseconds 800
        Show "(Get-CimInstance Win32_Service -Filter `"Name='$tag'`").StartName"
        Say 'An endpoint that runs as LocalService, for you only, limited to Get-Date and Get-Content.'
        Show "Register-PSAgentEndpoint -System -Name svc -RunAs LocalService -Allow '$me' -SessionConfigurationFile '$reader' -WarningAction SilentlyContinue | Format-List Name, RunAs, Allow, LanguageMode"
        Start-Sleep -Milliseconds 1200
        Say 'An ordinary call finds it. The worker belongs to LOCAL SERVICE, not to you.'
        Show "psa -e svc 'Get-Date -Format yyyy'"
        Show "`$id = (psa --system --status | Select-String 'worker: svc\tpid (\d+)').Matches[0].Groups[1].Value; (Get-CimInstance Win32_Process -Filter `"ProcessId=`$id`" | Invoke-CimMethod -MethodName GetOwner).User"
        Say 'It can read what LocalService may read, and not what only you may read.'
        Show "psa -e svc `"Get-Content '$shared'`""
        Show "psa -e svc `"Get-Content '$mine'`""
        Show "psa `"Get-Content '$mine'`"   # your own endpoint, as you"
        Say 'The linter will not let a privileged endpoint be registered loosely.'
        Show "Test-PSAgentEndpoint -Name x -RunAs LocalSystem -Allow '$me' -SessionConfigurationFile '$reader' | Where-Object Severity -eq Error | Format-List Rule, Message"
        Show "try { Register-PSAgentEndpoint -System -Name open -RunAs LocalService -SessionConfigurationFile '$reader' } catch { 'refused: ' + `$_.Exception.Message }"
        Headline 'Run-as' 'The worker runs as LOCAL SERVICE with its rights, behind an access list and a four-line configuration'
    }
    elseif (-not $elevated -and -not $SkipRunAs -and (-not $Act -or $Act -contains 9)) {
        Write-Host ''
        Write-Host 'Act 9 (run as another identity) needs an elevated session on Windows; skipped.' -ForegroundColor DarkGray
    }

    if ($script:score.Count -gt 0) {
        Write-Host ''
        Write-Host ('=' * 78) -ForegroundColor Green
        Write-Host 'SUMMARY' -ForegroundColor Green
        Write-Host ('=' * 78) -ForegroundColor Green
        foreach ($line in $script:score) { Write-Host ('{0,-11} {1}' -f $line.Topic, $line.Result) }
    }
}
finally {
    Write-Host ''
    Write-Host 'Stopping the demonstration''s broker, mux and workers.'
    $null = & $exe --stop 2>&1
    $null = & $exe --mux-stop 2>&1
    if ($script:sshd -and -not $script:sshd.HasExited) { Stop-Process -Id $script:sshd.Id -Force -ErrorAction SilentlyContinue }
    if ($runAsAct) {
        try { Uninstall-PSAgentService -Name $tag -DataDirectory $systemHome -RemoveData } catch { Write-Host "  service removal: $_" }
        Get-CimInstance Win32_Process -Filter "Name='pwsh.exe'" | Where-Object CommandLine -match ([regex]::Escape($systemHome)) |
            ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
    }
    Start-Sleep -Milliseconds 500
    Remove-Item $env:PSAGENT_HOME -Recurse -Force -ErrorAction SilentlyContinue
    if ($runAsAct) {
        Remove-Item $public, $systemHome -Recurse -Force -ErrorAction SilentlyContinue
        $left = @(
            if (Get-Service $tag -ErrorAction SilentlyContinue) { "service $tag" }
            if (Test-Path $systemHome) { $systemHome }
            if (Test-Path $public) { $public }
        )
        Write-Host ($left.Count ? "LEFT BEHIND: $($left -join ', ')" : 'Service and directories removed.')
    }
}
