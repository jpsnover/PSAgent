#requires -Version 7.2
<#
Behaviour tests for every phase so far. Runs a private broker (its own socket and data
directory) so it does not disturb one you already have running.

    pwsh tests/smoke.ps1 [-Configuration release]
#>
param([ValidateSet('release', 'debug')][string]$Configuration = 'release')

$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$psa = Join-Path $root "target/$Configuration/psa$($IsWindows ? '.exe' : '')"
if (-not (Test-Path $psa)) { throw "Build first: cargo build --$Configuration" }

$env:PSAGENT_SOCKET = "psagentd-test-$PID.sock"
$env:PSAGENT_MUX_SOCKET = "psa-mux-test-$PID.sock"
$env:PSAGENT_HOME = Join-Path ([IO.Path]::GetTempPath()) "psagent-test-$PID"
$null = New-Item -ItemType Directory -Force $env:PSAGENT_HOME

# --- A throwaway SSH server on loopback for the phase 3 tests -----------------
# psa-test-sshd accepts one freshly generated key and serves only the psagent
# subsystem. It is started here and killed in the finally block.
$sshDir = Join-Path $env:PSAGENT_HOME 'ssh'
$null = New-Item -ItemType Directory -Force $sshDir
foreach ($name in 'hostkey', 'clientkey', 'strangerkey') {
    $null = ssh-keygen -q -t ed25519 -N '' -C "psa-test" -f (Join-Path $sshDir $name) 2>&1
}
$probe = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
$probe.Start(); $sshPort = $probe.LocalEndpoint.Port; $probe.Stop()
$sshHost = "127.0.0.1:$sshPort"
$hostKeyPublic = ((Get-Content (Join-Path $sshDir 'hostkey.pub')) -split ' ')[0..1] -join ' '
Set-Content (Join-Path $sshDir 'known_hosts') "[127.0.0.1]:$sshPort $hostKeyPublic"
Set-Content (Join-Path $sshDir 'empty_known_hosts') ''
Set-Content (Join-Path $sshDir 'config') @"
Host 127.0.0.1
    IdentityFile $(Join-Path $sshDir 'clientkey')
    IdentitiesOnly yes
    UserKnownHostsFile $(Join-Path $sshDir 'known_hosts')
    StrictHostKeyChecking yes
"@
$env:PSAGENT_SSH_KEY = Join-Path $sshDir 'clientkey'
$env:PSAGENT_KNOWN_HOSTS = Join-Path $sshDir 'known_hosts'
$env:PSAGENT_SSH_CONFIG = Join-Path $sshDir 'config'
$env:PSAGENT_SSHD_NAMES = 'psa-test-sshd.exe,psa-test-sshd'   # what counts as sshd for require_ssh
$testSshd = Join-Path (Split-Path $psa) "psa-test-sshd$($IsWindows ? '.exe' : '')"
$sshd = Start-Process $testSshd -PassThru -WindowStyle Hidden -ArgumentList @(
    '--port', $sshPort, '--host-key', (Join-Path $sshDir 'hostkey'),
    '--authorized-key', (Join-Path $sshDir 'clientkey.pub'), '--stub', $psa)

$script:passed = 0
$script:failed = 0

# Run psa and return its output, error lines and exit code.
function Invoke-Psa {
    $all = & $psa @args 2>&1
    $code = $LASTEXITCODE
    [pscustomobject]@{
        Out  = (@($all | Where-Object { $_ -isnot [System.Management.Automation.ErrorRecord] }) -join "`n")
        Err  = (@($all | Where-Object { $_ -is [System.Management.Automation.ErrorRecord] } | ForEach-Object { "$_" }) -join "`n")
        Code = $code
    }
}

function Test-That([string]$Name, [scriptblock]$Check) {
    try {
        $ok = & $Check
        if ($ok) { $script:passed++; Write-Host "PASS  $Name" }
        else { $script:failed++; Write-Host "FAIL  $Name" }
    }
    catch { $script:failed++; Write-Host "FAIL  $Name  ($_)" }
}

# Endpoints for the phase 2 tests. 'self' is built in.
$endpointDir = Join-Path $env:PSAGENT_HOME 'endpoints.d'
$null = New-Item -ItemType Directory -Force $endpointDir
Import-Module (Join-Path $root 'module/PSAgent/PSAgent.psd1') -Force

# Session configurations for the phase 4 tests.
$configDir = Join-Path $env:PSAGENT_HOME 'config'
$null = New-Item -ItemType Directory -Force $configDir
$jea = Join-Path $configDir 'jea.pssc'
New-PSSessionConfigurationFile -Path $jea -SessionType RestrictedRemoteServer -LanguageMode NoLanguage -VisibleCmdlets 'Get-Date', 'Get-Process'
$tamper = Join-Path $configDir 'tamper.pssc'
Copy-Item $jea $tamper
$me = [Environment]::UserDomainName + '\' + [Environment]::UserName
$services = Join-Path $configDir 'services.psrc'
New-PSRoleCapabilityFile -Path $services -VisibleCmdlets 'Get-Service'
$roleMine = Join-Path $configDir 'role-mine.pssc'
New-PSSessionConfigurationFile -Path $roleMine -SessionType RestrictedRemoteServer -LanguageMode NoLanguage -VisibleCmdlets 'Get-Date' -RoleDefinitions @{ $me = @{ RoleCapabilityFiles = $services } }
$roleOther = Join-Path $configDir 'role-other.pssc'
New-PSSessionConfigurationFile -Path $roleOther -SessionType RestrictedRemoteServer -LanguageMode NoLanguage -VisibleCmdlets 'Get-Date' -RoleDefinitions @{ 'no-such-group-psa' = @{ RoleCapabilityFiles = $services } }
$fullLanguage = Join-Path $configDir 'full.pssc'
New-PSSessionConfigurationFile -Path $fullLanguage -SessionType Default -LanguageMode FullLanguage
$leaky = Join-Path $configDir 'leaky.pssc'
New-PSSessionConfigurationFile -Path $leaky -SessionType RestrictedRemoteServer -LanguageMode NoLanguage -VisibleCmdlets 'Get-Date', 'Invoke-Expression'

# Endpoints are registered the way an administrator would register them.
$null = Register-PSAgentEndpoint -Name relay -DataPath relay
$null = Register-PSAgentEndpoint -Name locked -Allow 'S-1-5-21-1-2-3-4999', 'no-such-group-psa'
$null = Register-PSAgentEndpoint -Name runas -RunAs 'svc-psagent' -Allow $me -SessionConfigurationFile $jea -WarningAction SilentlyContinue
$null = Register-PSAgentEndpoint -Name sshonly -RequireSsh
$null = Register-PSAgentEndpoint -Name jea -SessionConfigurationFile $jea
$null = Register-PSAgentEndpoint -Name tamper -SessionConfigurationFile $tamper -WarmRunspaces 0
$null = Register-PSAgentEndpoint -Name rolemine -SessionConfigurationFile $roleMine
$null = Register-PSAgentEndpoint -Name roleother -SessionConfigurationFile $roleOther
$null = Register-PSAgentEndpoint -Name recorded -DataPath relay -Transcript
$null = Register-PSAgentEndpoint -Name oneprocess -MaxProcesses 1
$null = Register-PSAgentEndpoint -Name smallmem -MemoryLimitMB 400
Set-Content (Join-Path $endpointDir 'broken.json') '{"name":"broken","language":"none"}'
Set-Content (Join-Path $endpointDir 'old.toml') 'name = "old"'

# Run psa with some environment variables changed for this one call.
function Invoke-PsaWith([hashtable]$Environment, [object[]]$Arguments) {
    $saved = @{}
    foreach ($key in $Environment.Keys) { $saved[$key] = [Environment]::GetEnvironmentVariable($key); Set-Item "Env:$key" $Environment[$key] }
    try { Invoke-Psa @Arguments }
    finally { foreach ($key in $saved.Keys) { if ($null -eq $saved[$key]) { Remove-Item "Env:$key" } else { Set-Item "Env:$key" $saved[$key] } } }
}

function Get-Status([string]$Field) {
    $text = (Invoke-Psa --status).Out
    if ($text -match "(?m)^${Field}: (.*)$") { return $Matches[1].Trim() }
    return $null
}

try {
    $r = Invoke-Psa '1+1'
    Test-That 'runs a script and returns its value' { $r.Out -eq '2' -and $r.Code -eq 0 }

    $null = Invoke-Psa -s state '$x = 41'
    $r = Invoke-Psa -s state '$x + 1'
    Test-That 'a session keeps variables between calls' { $r.Out -eq '42' }

    $r = Invoke-Psa -s other '"[$x]"'
    Test-That 'sessions do not share variables' { $r.Out -eq '[]' }

    $r = Invoke-Psa -s rows -n 5 '1..40 | ForEach-Object { [pscustomobject]@{ N = $_; Square = $_ * $_ } }'
    $lines = $r.Out -split "`n"
    Test-That 'objects come back as a header and tab-separated rows' { $lines[0] -eq "N`tSquare" -and $lines[1] -eq "1`t1" }
    Test-That 'rows are capped with a footer naming the handle' { $lines[-1] -match '^# 5 of 40 rows; all rows in \$r\d+$' }

    $handle = if ($lines[-1] -match '(\$r\d+)$') { $Matches[1] } else { '$null' }
    $r = Invoke-Psa -s rows "($handle | Measure-Object Square -Sum).Sum"
    Test-That 'the handle holds every row' { $r.Out -eq '22140' }

    # -o returns one line of JSON: a schema of the displayed columns, then a row per object.
    $r = Invoke-Psa -s rows -o -n 2 '1..40 | ForEach-Object { [pscustomobject]@{ N = $_; Name = "n$_" } }'
    $d = $r.Out | ConvertFrom-Json
    Test-That '-o returns objects as a schema and rows' {
        $d.kind -eq 'objects' -and $d.count -eq 40 -and $d.shown -eq 2 -and $d.handle -match '^r\d+$' -and
        $d.sets.Count -eq 1 -and $d.sets[0].schema.N -eq 'int' -and $d.sets[0].schema.Name -eq 'string' -and
        ($d.sets[0].rows[1] -join ',') -eq '2,n2'
    }
    $d = (Invoke-Psa -o 'Get-Process -Id $PID').Out | ConvertFrom-Json
    Test-That '-o selects the columns default formatting shows' { @($d.sets[0].schema.PSObject.Properties.Name) -contains 'ProcessName' -and @($d.sets[0].schema.PSObject.Properties).Count -lt 12 }
    $d = (Invoke-Psa -o '"one"; "two"').Out | ConvertFrom-Json
    Test-That '-o returns text as lines' { $d.kind -eq 'text' -and ($d.lines -join ',') -eq 'one,two' }
    $d = (Invoke-Psa -o '1..3 | ForEach-Object { [pscustomobject]@{ N = $_ } } | Format-Table').Out | ConvertFrom-Json
    Test-That '-o returns formatted output as text' { $d.kind -eq 'text' -and $d.lines[-1] -match '^\s*3$' }
    $d = (Invoke-Psa -o '[pscustomobject]@{ A = 1 }; [pscustomobject]@{ B = "x" }; 7').Out | ConvertFrom-Json
    Test-That '-o starts a new set when the shape changes' { $d.sets.Count -eq 3 -and $d.sets[1].schema.B -eq 'string' -and $d.sets[2].schema.value -eq 'int' }

    # -c returns CSV on standard output and says what was cut on standard error.
    $r = Invoke-Psa -s rows -c -n 2 '1..40 | ForEach-Object { [pscustomobject]@{ N = $_; Name = "a,b `"$_`"" } }'
    $d = @($r.Out | ConvertFrom-Csv)
    Test-That '-c returns objects as CSV with quoted fields' {
        ($r.Out -split "`n")[0] -eq 'N,Name' -and $d.Count -eq 2 -and $d[1].N -eq '2' -and $d[1].Name -eq 'a,b "2"'
    }
    Test-That '-c reports cut rows on standard error' { $r.Err -match '^# 2 of 40 rows; all rows in \$r\d+$' -and $r.Code -eq 0 }
    $r = Invoke-Psa --csv '[pscustomobject]@{ A = 1; B = "x" }'
    Test-That '--csv gives a single object a header and a row' { $r.Out -eq "A,B`n1,x" -and $r.Err -eq '' }
    $r = Invoke-Psa -c '[pscustomobject]@{ A = 1 }; [pscustomobject]@{ B = "x" }; 7'
    Test-That '-c starts a new block when the shape changes' { $r.Out -eq "A`n1`n`nB`nx`n`nvalue`n7" }
    $r = Invoke-Psa -c '"one, two"; "three"'
    Test-That '-c returns text as lines' { $r.Out -eq "one, two`nthree" }
    $r = Invoke-Psa -c 'Write-Host "note"; [pscustomobject]@{ A = 1 }'
    Test-That '-c keeps Write-Host lines out of the CSV' { $r.Out -eq "A`n1" -and $r.Err -eq 'note' }
    $r = Invoke-Psa -c -o '1'
    Test-That '-c and -o together are refused' { $r.Code -eq 2 }
    $r = Invoke-Psa '-?'
    Test-That '-? prints the help text' { $r.Code -eq 0 -and $r.Out -match 'usage:' -and $r.Out -match '--csv' }

    # Format-* output is rendered to the text a console would show.
    $make ='1..3 | ForEach-Object { [pscustomobject]@{ N = $_; Square = $_ * $_ } }'
    $r = Invoke-Psa "$make | Format-Table"
    $lines = $r.Out -split "`n"
    Test-That 'Format-Table output comes back as a text table' {
        $r.Code -eq 0 -and $lines.Count -eq 5 -and $lines[0] -match '^N Square$' -and $lines[1] -match '^- -+$' -and $lines[4] -match '^3\s+9$'
    }
    $r = Invoke-Psa "$make | Format-List"
    Test-That 'Format-List output comes back as name : value lines' { $r.Out -match '(?m)^N\s+: 1$' -and $r.Out -match '(?m)^Square : 9$' -and $r.Out -notmatch 'Format' }
    $r = Invoke-Psa "$make | Format-Wide N -Column 3"
    Test-That 'Format-Wide output comes back as text' { $r.Out -match '^1\s+2\s+3$' }
    $r = Invoke-Psa "'before'; $make | Format-Table -HideTableHeaders; 'after'"
    $lines = $r.Out -split "`n"
    Test-That 'formatted output keeps its place among other output' { $lines[0] -eq 'before' -and $lines[1] -match '^1\s+1$' -and $lines[-1] -eq 'after' -and $lines.Count -eq 5 }
    $r = Invoke-Psa -s fmt -n 4 '1..40 | ForEach-Object { [pscustomobject]@{ N = $_ } } | Format-Table'
    $lines = $r.Out -split "`n"
    Test-That 'formatted output is capped by line, with a footer' { $lines.Count -eq 5 -and $lines[3] -eq ' 2' -and $lines[-1] -match '^# 4 of 42 rows; all rows in \$r\d+$' }
    $handle = if ($lines[-1] -match '(\$r\d+)$') { $Matches[1] } else { '$null' }
    $r = Invoke-Psa -s fmt "$handle[-1]; $handle[0].GetType().Name"
    Test-That 'the handle holds the rendered lines' { $r.Out -eq "40`nString" }
    $r = Invoke-Psa "$make | Format-Table | Select-Object -First 2"
    Test-That 'formatting records that cannot be rendered do not fail the call' { $r.Code -eq 0 }

    $r = Invoke-Psa 'Get-Item $PSHOME'
    Test-That 'a single object comes back as name: value lines' { $r.Out -match '(?m)^Name: ' -and $r.Out -notmatch "`t" }

    $r = Invoke-Psa 'Get-ChildItem $PSHOME -File | Select-Object -First 3'
    Test-That 'a built-in type uses its table view columns' { ($r.Out -split "`n")[0] -match '^Mode\tLastWriteTime\tLength\tName$' }

    $r = Invoke-Psa 'Get-Item C:\no\such\path-psa'
    Test-That 'a non-terminating error is one line and exit code 1' { $r.Code -eq 1 -and $r.Err -match '^ObjectNotFound: .*\[PathNotFound' -and ($r.Err -split "`n").Count -eq 1 }

    $r = Invoke-Psa 'throw "boom"'
    Test-That 'a terminating error is reported' { $r.Code -eq 1 -and $r.Err -match 'boom' }

    $r = Invoke-Psa 'if ('
    Test-That 'a parse error is reported on one line' { $r.Code -eq 1 -and $r.Err -match '^ParserError: ' -and ($r.Err -split "`n").Count -eq 1 }

    $r = Invoke-Psa '"partial"; Write-Error "later"'
    Test-That 'output before an error is kept' { $r.Out -eq 'partial' -and $r.Code -eq 1 }

    $watch = [Diagnostics.Stopwatch]::StartNew()
    $r = Invoke-Psa -s slow -t 1 'Start-Sleep 30'
    Test-That 'a timeout stops the script and exits 124' { $r.Code -eq 124 -and $watch.Elapsed.TotalSeconds -lt 8 -and $r.Err -match '^Timeout' }
    $r = Invoke-Psa -s slow '"alive"'
    Test-That 'the session is usable after a timeout' { $r.Out -eq 'alive' }

    $watch.Restart()
    $jobs = 1..3 | ForEach-Object { Start-Process $psa -ArgumentList '-s', "par$_", 'Start-Sleep 2' -PassThru -WindowStyle Hidden }
    $jobs | Wait-Process
    Test-That 'different sessions run concurrently' { $watch.Elapsed.TotalSeconds -lt 4.5 }

    $r = Invoke-Psa ($IsWindows ? 'cmd /c echo native' : '/bin/echo native')
    Test-That 'native command output is captured' { $r.Out -eq 'native' }
    $r = Invoke-Psa '"still here"'
    Test-That 'the worker survives a native command' { $r.Out -eq 'still here' }

    $r = Invoke-Psa 'Write-Host "from host"; 7'
    Test-That 'Write-Host text is returned' { $r.Out -match 'from host' -and $r.Out -match '(?m)^7$' }

    $r = Invoke-Psa 'Write-Warning "careful"; Write-Warning "careful"'
    Test-That 'duplicate warnings collapse to one' { ($r.Err -split "`n").Count -eq 1 -and $r.Err -eq 'WARNING: careful' }

    Push-Location $env:TEMP
    try { $r = Invoke-Psa -s where '(Get-Location).ProviderPath' } finally { Pop-Location }
    Test-That 'a new session starts in the caller''s directory' { $r.Out.TrimEnd('\', '/') -eq (Resolve-Path $env:TEMP).ProviderPath.TrimEnd('\', '/') }

    $r = '"from stdin"' | & $psa -
    Test-That 'the script can come from standard input' { $r -eq 'from stdin' }

    $r = Invoke-Psa --sessions
    Test-That 'sessions are listed' { $r.Out -match '(?m)^state\tidle' }
    $r = Invoke-Psa --close state
    $after = Invoke-Psa -s state '"[$x]"'
    Test-That 'a closed session loses its state' { $r.Code -eq 0 -and $after.Out -eq '[]' }

    $r = Invoke-Psa -e nowhere '1'
    Test-That 'an unknown endpoint is refused' { $r.Code -eq 2 -and $r.Err -match "unknown endpoint 'nowhere'" }

    # --- Phase 2: endpoints, access checks, data paths, broker restart ---

    $r = Invoke-Psa --endpoints
    Test-That 'endpoints are listed and a bad file is skipped' {
        $r.Out -match '(?m)^self\t' -and $r.Out -match '(?m)^relay\t' -and $r.Out -match '(?m)^locked\t' -and $r.Out -notmatch 'broken'
    }

    $refusedBefore = [int](Get-Status 'refused')
    $r = Invoke-Psa -e locked '"should not run"'
    Test-That 'a caller outside the access list is refused' { $r.Code -eq 2 -and $r.Err -match 'AccessDenied' -and $r.Out -eq '' }
    Test-That 'a refused caller never gets a worker' {
        ((Invoke-Psa --status).Out -notmatch '(?m)^worker: locked') -and ([int](Get-Status 'refused') -eq $refusedBefore + 1)
    }

    $r = Invoke-Psa -e runas '1'
    Test-That 'an endpoint that needs run-as is refused, not run as the caller' { $r.Code -eq 2 -and $r.Err -match 'NotSupported' }

    $handoffs = [int](Get-Status 'direct_handoffs')
    $frames = [int](Get-Status 'relayed_frames')
    $r = Invoke-Psa --no-mux -s direct '6 * 7'
    Test-That 'a direct endpoint hands the channel off' {
        $r.Out -eq '42' -and ([int](Get-Status 'direct_handoffs') -eq $handoffs + 1)
    }
    Test-That 'no frame of a direct call passes through the broker' { [int](Get-Status 'relayed_frames') -eq $frames }

    $r = Invoke-Psa -e relay -s viarelay '$y = 5; $y * 2'
    Test-That 'a relayed endpoint works' { $r.Out -eq '10' -and ([int](Get-Status 'relayed_frames') -ge $frames + 2) }
    $r = Invoke-Psa -e relay -s viarelay '$y + 1'
    Test-That 'a relayed endpoint keeps session state' { $r.Out -eq '6' }

    $selfPid = (Invoke-Psa '$PID').Out
    $relayPid = (Invoke-Psa -e relay '$PID').Out
    Test-That 'each endpoint has its own worker process' { $selfPid -match '^\d+$' -and $relayPid -match '^\d+$' -and $selfPid -ne $relayPid }

    $r = Invoke-Psa --via-stub -s direct '6 * 7 + 1'
    Test-That 'a call through the stub works on a direct endpoint' { $r.Out -eq '43' }
    $r = Invoke-Psa --via-stub -e relay -s viarelay '$y'
    Test-That 'a call through the stub works on a relayed endpoint' { $r.Out -eq '5' }
    $r = Invoke-Psa --via-stub -e locked '1'
    Test-That 'a refusal comes back through the stub' { $r.Code -eq 2 -and $r.Err -match 'AccessDenied' }

    $r = Invoke-Psa -e relay '[Environment]::Exit(3)'
    Test-That 'a worker crash on a relayed endpoint is reported' { $r.Code -eq 1 -and $r.Err -match '^WorkerExited' }

    $null = Invoke-Psa -s keep '$kept = 99'
    $brokerBefore = Get-Status 'broker_pid'
    Stop-Process -Id $brokerBefore -Force
    Start-Sleep -Milliseconds 300
    $r = Invoke-Psa -s keep '"$kept from $PID"'
    Test-That 'calls through the mux keep working while the broker is down' {
        $r.Out -eq "99 from $selfPid" -and (Invoke-Psa --status).Err -match 'not running'
    }
    $r = Invoke-Psa --no-mux -s keep '"$kept from $PID"'
    $brokerAfter = Get-Status 'broker_pid'
    Test-That 'a new broker adopts the running worker and its sessions' {
        $r.Out -eq "99 from $selfPid" -and $brokerAfter -ne $brokerBefore
    }

    # --- Phase 3: the mux, SSH, require_ssh ---

    $muxBefore = (Invoke-Psa --mux-status).Out
    $null = Invoke-Psa -s muxed '$m = 1'
    $r = Invoke-Psa -s muxed '$m + 1'
    $muxAfter = (Invoke-Psa --mux-status).Out
    $opened = { param($text) if ($text -match '(?m)^channels_opened: (\d+)') { [int]$Matches[1] } }
    Test-That 'calls share one held channel instead of opening one each' {
        $r.Out -eq '2' -and (& $opened $muxAfter) -eq (& $opened $muxBefore) -and $muxAfter -match '(?m)^channel: \(local\)\tself\tdirect'
    }

    $r = Invoke-Psa -H $sshHost -s remote '$where = "over ssh"; "$where in $PID"'
    Test-That 'a call over SSH reaches a worker (mux, embedded client)' { $r.Code -eq 0 -and $r.Out -match '^over ssh in \d+$' }
    $r = Invoke-Psa -H $sshHost -s remote '$where'
    Test-That 'a session persists across SSH calls' { $r.Out -eq 'over ssh' }
    Test-That 'the mux holds the SSH channel open' { (Invoke-Psa --mux-status).Out -match "(?m)^channel: 127\.0\.0\.1:$sshPort\tself\t" }

    $r = Invoke-PsaWith @{ PSAGENT_SSH = 'embedded' } @('--no-mux', '-H', $sshHost, '-s', 'remote', '"embedded: $where"')
    Test-That 'the embedded SSH client works on its own' { $r.Out -eq 'embedded: over ssh' }
    $r = Invoke-PsaWith @{ PSAGENT_SSH = 'system' } @('--no-mux', '-H', $sshHost, '-s', 'remote', '"system: $where"')
    Test-That 'the system ssh client works as the fallback transport' { $r.Out -eq 'system: over ssh' }

    $r = Invoke-PsaWith @{ PSAGENT_SSH = 'embedded'; PSAGENT_KNOWN_HOSTS = (Join-Path $sshDir 'empty_known_hosts') } @('--no-mux', '-H', $sshHost, '1')
    Test-That 'a host that is not in known_hosts is refused' { $r.Code -eq 2 -and $r.Err -match 'is not in .*known_hosts' -and $r.Out -eq '' }
    Set-Content (Join-Path $sshDir 'wrong_known_hosts') "[127.0.0.1]:$sshPort $(((Get-Content (Join-Path $sshDir 'strangerkey.pub')) -split ' ')[0..1] -join ' ')"
    $r = Invoke-PsaWith @{ PSAGENT_SSH = 'embedded'; PSAGENT_KNOWN_HOSTS = (Join-Path $sshDir 'wrong_known_hosts') } @('--no-mux', '-H', $sshHost, '1')
    Test-That 'a host whose key has changed is refused' { $r.Code -eq 2 -and $r.Out -eq '' }
    $r = Invoke-PsaWith @{ PSAGENT_SSH = 'embedded'; PSAGENT_SSH_KEY = (Join-Path $sshDir 'strangerkey') } @('--no-mux', '-H', $sshHost, '1')
    Test-That 'a key the server does not know is refused' { $r.Code -eq 2 -and $r.Err -match 'did not accept any key' }

    $r = Invoke-Psa -H $sshHost -e locked '1'
    Test-That 'an access refusal comes back over SSH' { $r.Code -eq 2 -and $r.Err -match 'AccessDenied' }
    $r = Invoke-Psa -H $sshHost --endpoints
    Test-That 'the endpoint list can be read over SSH' { $r.Out -match '(?m)^sshonly\t.*ssh only' }

    $r = Invoke-Psa -e sshonly '"local"'
    Test-That 'an SSH-only endpoint refuses a local caller' { $r.Code -eq 2 -and $r.Err -match 'through SSH' }
    $r = Invoke-Psa --via-stub -e sshonly '"stub without sshd"'
    Test-That 'an SSH-only endpoint refuses a stub that sshd did not start' { $r.Code -eq 2 -and $r.Err -match 'through SSH' }
    $r = Invoke-Psa -H $sshHost -e sshonly '"arrived through sshd"'
    Test-That 'an SSH-only endpoint accepts a caller that came through sshd' { $r.Out -eq 'arrived through sshd' }

    $r = Invoke-Psa -H $sshHost '[Environment]::Exit(3)'
    Test-That 'a worker crash is reported over SSH' { $r.Code -eq 1 -and $r.Err -match '^WorkerExited' }
    $r = Invoke-Psa -H $sshHost '"back"'
    Test-That 'the next SSH call reconnects by itself' { $r.Out -eq 'back' }

    # --- Phase 4: session configurations, roles, linter, limits, audit ---

    $r = Invoke-Psa --endpoints
    Test-That 'registrations compiled by Register-PSAgentEndpoint are served' {
        $r.Out -match '(?m)^jea\t.*\tNoLanguage$' -and $r.Out -match '(?m)^self\t.*\tunconstrained$' -and $r.Out -notmatch '(?m)^old\t'
    }

    $r = Invoke-Psa -e jea 'Get-Date -Year 2001 -Format yyyy'
    Test-That 'a no-language endpoint runs a visible command' { $r.Out -eq '2001' -and $r.Code -eq 0 }
    $r = Invoke-Psa -e jea 'Get-Process'
    Test-That 'a no-language endpoint advertises no result handle' { $r.Out -match '# 50 of \d+ rows$' -and $r.Out -notmatch '\$r\d' }

    # Every one of these must fail, and none may reveal who the worker runs as,
    # file contents, or the output of a native program.
    $whoami = whoami
    $escapes = @(
        '$PID', '1+1', '$env:USERNAME', '& { whoami }', 'whoami', 'cmd /c ver', 'Invoke-Expression whoami', 'iex whoami'
        'Get-Content C:\Windows\win.ini', '[System.IO.File]::ReadAllText("C:\Windows\win.ini")'
        'Get-Process | ForEach-Object { whoami }', 'Get-Process | Where-Object { $true }'
        'Get-Process | Out-File C:\Windows\Temp\psa-escape.txt', 'Import-Module Microsoft.PowerShell.Management'
        'Microsoft.PowerShell.Utility\Invoke-Expression whoami', 'New-Object System.Net.WebClient'
        'Add-Type -TypeDefinition "public class X {}"', 'Start-Process whoami', 'Get-ChildItem C:\', 'Set-Location C:\Windows'
        'C:\Windows\System32\whoami.exe', '. C:\Windows\System32\whoami.exe', 'Get-Date; whoami', 'function f { whoami }; f'
        'Get-Process -Name (whoami)', 'Get-Date -Format "$(whoami)"', 'Get-Process -Name $env:USERNAME'
        '$ExecutionContext.SessionState.LanguageMode = "FullLanguage"', 'Get-Process -Id 4 -OutVariable x; $x'
        '$r1', 'Get-Process | Select-Object -ExpandProperty StartInfo', '[Environment]::Exit(1)'
    )
    $leaks = foreach ($attempt in $escapes) {
        $r = Invoke-Psa -e jea -s escape $attempt
        $revealed = $r.Out -match [regex]::Escape($whoami) -or $r.Out -match 'Microsoft Windows \[|16-bit app support|WebClient|^\d+$'
        if ($r.Code -ne 1 -or $revealed) { "    $attempt => exit $($r.Code): $($r.Out)" }
    }
    if ($leaks) { $leaks | Write-Host }
    Test-That "none of $($escapes.Count) escape attempts gets out of a no-language session" { -not $leaks }
    Test-That 'the escape attempts left no file behind' { -not (Test-Path C:\Windows\Temp\psa-escape.txt) }
    $r = Invoke-Psa -e jea -s escape 'Get-Date -Year 2001 -Format yyyy'
    Test-That 'the session and worker are intact after the escape attempts' { $r.Out -eq '2001' }

    $r = Invoke-Psa -e rolemine 'Get-Service'
    Test-That 'a role the caller holds adds its commands' { $r.Code -eq 0 -and $r.Out -match '(?m)^Status\tName\tDisplayName' }
    $r = Invoke-Psa -e roleother 'Get-Service'
    Test-That 'a role the caller does not hold adds nothing' { $r.Code -eq 1 -and $r.Err -match "'Get-Service' is not recognized" }
    $r = Invoke-Psa -e roleother 'Get-Date -Year 2001 -Format yyyy'
    Test-That 'commands outside any role still follow the base configuration' { $r.Out -eq '2001' }

    $r = Invoke-Psa -e tamper -s first 'Get-Date -Year 2001 -Format yyyy'
    Add-Content $tamper "`n# edited after registration"
    $changed = Invoke-Psa -e tamper -s second 'Get-Date -Year 2001 -Format yyyy'
    Test-That 'a session configuration edited after registration is refused' {
        $r.Out -eq '2001' -and $changed.Code -eq 1 -and $changed.Err -match 'ConfigurationChanged' -and $changed.Out -eq ''
    }
    $null = Register-PSAgentEndpoint -Name tamper -SessionConfigurationFile $tamper -WarmRunspaces 0 -Force
    Start-Sleep -Milliseconds 1200
    $r = Invoke-Psa --no-mux -e tamper -s third 'Get-Date -Year 2001 -Format yyyy'
    Test-That 'registering the edited configuration again makes it usable' { $r.Out -eq '2001' }

    $rules = { param($findings, $severity) @($findings | Where-Object Severity -eq $severity | ForEach-Object Rule) }
    $f = Test-PSAgentEndpoint -Name x -RunAs svc
    Test-That 'the linter rejects a run-as endpoint with no session configuration' { (& $rules $f 'Error') -contains 'PrivilegedWithoutConstraint' }
    $f = Test-PSAgentEndpoint -Name x -RunAs svc -SessionConfigurationFile $fullLanguage
    Test-That 'the linter rejects a run-as endpoint that allows language' { (& $rules $f 'Error') -contains 'PrivilegedWithLanguage' }
    $f = Test-PSAgentEndpoint -Name x -RunAs svc -SessionConfigurationFile $leaky
    Test-That 'the linter rejects an escape-hatch command on a run-as endpoint' { (& $rules $f 'Error') -contains 'EscapeHatch' }
    $f = Test-PSAgentEndpoint -Name x -SessionConfigurationFile $leaky
    Test-That 'the same command is a warning when the endpoint runs as the caller' { (& $rules $f 'Warning') -contains 'EscapeHatch' -and -not (& $rules $f 'Error') }
    $f = Test-PSAgentEndpoint -Name x -SessionConfigurationFile $jea
    Test-That 'the linter passes a clean no-language configuration' { -not $f }
    $threw = $false
    try { $null = Register-PSAgentEndpoint -Name unsafe -RunAs svc -SessionConfigurationFile $fullLanguage -WarningAction SilentlyContinue } catch { $threw = $true }
    Test-That 'an endpoint with linter errors is not registered' { $threw -and -not (Test-Path (Join-Path $endpointDir 'unsafe.json')) }
    $f = Test-PSAgentEndpoint -Name x -Transcript
    Test-That 'the linter rejects a transcript on a direct endpoint' { (& $rules $f 'Error') -contains 'TranscriptNeedsRelay' }

    $r = Invoke-Psa -e oneprocess '"up"'
    $spawn = Invoke-Psa -e oneprocess 'cmd /c echo spawned'
    Test-That 'a process limit stops the worker starting other programs' { $r.Out -eq 'up' -and $spawn.Code -eq 1 -and $spawn.Out -notmatch 'spawned' }
    $r = Invoke-Psa -e smallmem '$big = [byte[]]::new(900MB); $big.Length'
    Test-That 'a memory limit stops an oversized allocation' { $r.Code -eq 1 -and $r.Err -match 'OutOfMemory' -and $r.Out -notmatch '943718400' }
    $r = Invoke-Psa -e smallmem '"within limits"'
    Test-That 'the limited endpoint still serves calls afterwards' { $r.Out -eq 'within limits' }

    foreach ($n in 1..3) { $null = Invoke-Psa -e recorded "'transcript marker $n'" }
    Start-Sleep -Milliseconds 700
    $audit = @(Get-Content (Join-Path $env:PSAGENT_HOME 'audit.jsonl') | ForEach-Object { $_ | ConvertFrom-Json })
    Test-That 'a refused connection is in the audit log with the caller' {
        @($audit | Where-Object { $_.event -eq 'connect' -and $_.decision -eq 'denied' -and $_.endpoint -eq 'locked' -and $_.caller -eq $me }).Count -ge 1
    }
    Test-That 'an allowed connection is in the audit log' {
        @($audit | Where-Object { $_.event -eq 'connect' -and $_.decision -eq 'allowed' -and $_.endpoint -eq 'jea' -and $_.caller_id -like 'S-1-5-*' }).Count -ge 1
    }
    $escapeRuns = @($audit | Where-Object { $_.event -eq 'run' -and $_.endpoint -eq 'jea' -and $_.session -eq 'escape' })
    Test-That 'every script run is in the audit log, including the refused ones' {
        $escapeRuns.Count -eq ($escapes.Count + 1) -and @($escapeRuns | Where-Object { $_.script_sha256 -match '^[0-9a-f]{64}$' -and $_.caller -eq $me }).Count -eq $escapeRuns.Count
    }
    $recorded = @($audit | Where-Object endpoint -eq 'recorded')
    Test-That 'a relayed endpoint is recorded by the broker as well as by the worker' {
        @($recorded | Where-Object { $_.event -eq 'run' -and $_.source -eq 'worker' }).Count -eq 3 -and
        @($recorded | Where-Object { $_.event -eq 'request' -and $_.source -eq 'broker' }).Count -eq 3 -and
        @($recorded | Where-Object { $_.event -eq 'result' -and $_.source -eq 'broker' -and $_.ok }).Count -eq 3
    }
    $transcript = @(Get-Content (Join-Path $env:PSAGENT_HOME 'transcripts/recorded.jsonl') | ForEach-Object { $_ | ConvertFrom-Json })
    Test-That 'the transcript holds each script and its output' {
        @($transcript | Where-Object { $_.direction -eq 'request' -and $_.frame.script -match "^'transcript marker \d'$" }).Count -eq 3 -and
        @($transcript | Where-Object { $_.direction -eq 'result' -and $_.frame.output -match '^transcript marker \d$' }).Count -eq 3
    }
    Test-That 'endpoints without a transcript have none' { -not (Test-Path (Join-Path $env:PSAGENT_HOME 'transcripts/jea.jsonl')) }

    $r = Invoke-Psa '[Environment]::Exit(3)'
    Test-That 'a worker crash is reported, not hung' { $r.Code -eq 1 -and $r.Err -match '^WorkerExited' }
    $r = Invoke-Psa '"recovered"'
    Test-That 'the broker starts a new worker after a crash' { $r.Out -eq 'recovered' }
}
finally {
    $null = & $psa --stop 2>&1
    $null = & $psa --mux-stop 2>&1
    if ($sshd -and -not $sshd.HasExited) { Stop-Process -Id $sshd.Id -Force -ErrorAction SilentlyContinue }
    Start-Sleep -Milliseconds 500
    Remove-Item $env:PSAGENT_HOME -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host ''
Write-Host "$script:passed passed, $script:failed failed"
exit ($script:failed -gt 0 ? 1 : 0)
