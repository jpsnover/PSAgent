#requires -Version 7.2
<#
Latency, output size and memory, measured against the budgets in the plan.
Uses a private broker, mux and loopback test SSH server, and stops them at the end.

    pwsh tests/bench.ps1 [-Runs 30]
#>
param([int]$Runs = 30)

$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$bin = Join-Path $root 'target/release'
$ext = $IsWindows ? '.exe' : ''
$psa = Join-Path $bin "psa$ext"
if (-not (Test-Path $psa)) { throw 'Build first: cargo build --release' }

$env:PSAGENT_SOCKET = "psagentd-bench-$PID.sock"
$env:PSAGENT_MUX_SOCKET = "psa-mux-bench-$PID.sock"
$env:PSAGENT_HOME = Join-Path ([IO.Path]::GetTempPath()) "psagent-bench-$PID"
$null = New-Item -ItemType Directory -Force (Join-Path $env:PSAGENT_HOME 'endpoints.d')
Set-Content (Join-Path $env:PSAGENT_HOME 'endpoints.d/relay.json') '{"name":"relay","data_path":"relay"}'

# Loopback test SSH server with a fresh key pair.
$sshDir = Join-Path $env:PSAGENT_HOME 'ssh'
$null = New-Item -ItemType Directory -Force $sshDir
foreach ($name in 'hostkey', 'clientkey') { $null = ssh-keygen -q -t ed25519 -N '' -C 'psa-bench' -f (Join-Path $sshDir $name) 2>&1 }
$probe = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
$probe.Start(); $sshPort = $probe.LocalEndpoint.Port; $probe.Stop()
$sshHost = "127.0.0.1:$sshPort"
Set-Content (Join-Path $sshDir 'known_hosts') "[127.0.0.1]:$sshPort $(((Get-Content (Join-Path $sshDir 'hostkey.pub')) -split ' ')[0..1] -join ' ')"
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
$sshd = Start-Process (Join-Path $bin "psa-test-sshd$ext") -PassThru -WindowStyle Hidden -ArgumentList @(
    '--port', $sshPort, '--host-key', (Join-Path $sshDir 'hostkey'),
    '--authorized-key', (Join-Path $sshDir 'clientkey.pub'), '--stub', $psa)

function Measure-Runs([scriptblock]$Call, [int]$Count) {
    $ms = for ($i = 0; $i -lt $Count; $i++) {
        $watch = [Diagnostics.Stopwatch]::StartNew()
        $null = & $Call
        $watch.Elapsed.TotalMilliseconds
    }
    $sorted = @($ms | Sort-Object)
    [pscustomobject]@{
        Median = [math]::Round($sorted[[int]($Count / 2)], 1)
        P90    = [math]::Round($sorted[[int]($Count * 0.9)], 1)
        Min    = [math]::Round($sorted[0], 1)
    }
}

function Get-Memory([int]$Id) {
    $p = Get-Process -Id $Id
    '{0:N1} MB working set, {1:N1} MB private' -f ($p.WorkingSet64 / 1MB), ($p.PrivateMemorySize64 / 1MB)
}

try {
    # --- Cold starts ---------------------------------------------------------
    $watch = [Diagnostics.Stopwatch]::StartNew()
    $null = & $psa '1'
    $coldAll = [math]::Round($watch.Elapsed.TotalMilliseconds)

    # The same first call when the broker has had time to pre-warm its worker.
    $null = & $psa --stop 2>&1
    Start-Sleep -Milliseconds 800
    Start-Process (Join-Path $bin "psagentd$ext") -WindowStyle Hidden
    Start-Sleep 4
    $watch.Restart()
    $null = & $psa '1'
    $coldPrewarmed = [math]::Round($watch.Elapsed.TotalMilliseconds)

    $watch.Restart(); $null = & $psa -H $sshHost '1'; $coldSsh = [math]::Round($watch.Elapsed.TotalMilliseconds)

    $null = & $psa 'Get-Process | Out-Null; Get-ChildItem | Out-Null'
    $null = & $psa -e relay '1'

    # --- Latency ---------------------------------------------------------------
    Write-Host "Latency, $Runs runs each (ms)"
    $n = 0
    $rows = @(
        @{ Name = 'psa --help (process start and exit only)'; Call = { & $psa --help } }
        @{ Name = "psa '1+1', mux, local"; Call = { & $psa '1+1' } }
        @{ Name = "psa '1+1', mux, relayed endpoint"; Call = { & $psa -e relay '1+1' } }
        @{ Name = "psa '1+1', mux, over SSH"; Call = { & $psa -H $sshHost '1+1' } }
        @{ Name = "psa '1+1', mux, new session each call"; Call = { $script:n++; & $psa -s "fresh$script:n" '1+1' } }
        @{ Name = "psa '1+1', no mux, local"; Call = { & $psa --no-mux '1+1' } }
        @{ Name = "psa '1+1', no mux, SSH embedded (handshake per call)"; Call = { $env:PSAGENT_SSH = 'embedded'; & $psa --no-mux -H $sshHost '1+1' } }
        @{ Name = "psa '1+1', no mux, SSH system client (handshake per call)"; Call = { $env:PSAGENT_SSH = 'system'; & $psa --no-mux -H $sshHost '1+1' } }
        @{ Name = "pwsh -NoProfile -Command '1+1'"; Call = { pwsh -NoProfile -NoLogo -Command '1+1' } }
        @{ Name = 'psa Get-ChildItem $PSHOME, mux, local'; Call = { & $psa 'Get-ChildItem $PSHOME' } }
        @{ Name = 'pwsh -NoProfile -Command Get-ChildItem $PSHOME'; Call = { pwsh -NoProfile -NoLogo -Command 'Get-ChildItem $PSHOME' } }
    ) | ForEach-Object {
        $m = Measure-Runs $_.Call $Runs
        [pscustomobject]@{ Call = $_.Name; Median = $m.Median; P90 = $m.P90; Min = $m.Min }
    }
    Remove-Item Env:PSAGENT_SSH -ErrorAction SilentlyContinue
    $rows | Format-Table -AutoSize | Out-String -Width 200 | Write-Host

    Write-Host 'First calls (ms)'
    Write-Host "  nothing running (starts mux, broker and worker): $coldAll"
    Write-Host "  broker already up with its worker pre-warmed:    $coldPrewarmed"
    Write-Host "  first call to a host over SSH (mux running):     $coldSsh"
    Write-Host ''

    # --- Output size -------------------------------------------------------------
    Write-Host 'Output size (characters)'
    $sizes = foreach ($script in 'Get-Process', 'Get-ChildItem $PSHOME', 'Get-Service') {
        $default = (pwsh -NoProfile -NoLogo -Command $script | Out-String).Length
        $capped = (& $psa $script | Out-String).Length
        $all = (& $psa -n 0 $script | Out-String).Length
        [pscustomobject]@{
            Script = $script; PwshDefault = $default; PsaAllRows = $all; PsaCapped50 = $capped
            AllRowsSaving = '{0:P0}' -f (1 - $all / $default)
        }
    }
    $sizes | Format-Table -AutoSize | Out-String | Write-Host

    # --- Memory --------------------------------------------------------------------
    Write-Host 'Memory'
    $muxPid = [int]((& $psa --mux-status | Select-String '^mux_pid: (\d+)').Matches[0].Groups[1].Value)
    Write-Host "  mux:    $(Get-Memory $muxPid)"
    $status = & $psa --status
    Write-Host "  broker: $(Get-Memory ([int]($status | Select-String '^broker_pid: (\d+)').Matches[0].Groups[1].Value))"
    $stub = Get-CimInstance Win32_Process -Filter "Name='psa$ext'" | Where-Object { $_.CommandLine -match '--stub' -and $_.ParentProcessId -eq $sshd.Id } | Select-Object -First 1
    if ($stub) { Write-Host "  stub:   $(Get-Memory $stub.ProcessId)" }
    foreach ($m in ($status | Select-String '^worker: (\S+)\tpid (\d+)')) {
        Write-Host "  worker ($($m.Matches[0].Groups[1].Value)): $(Get-Memory ([int]$m.Matches[0].Groups[2].Value))"
    }
    Write-Host ''
    Write-Host ('Binaries: psa {0:N0} KB, psagentd {1:N0} KB' -f ((Get-Item $psa).Length / 1KB), ((Get-Item (Join-Path $bin "psagentd$ext")).Length / 1KB))
}
finally {
    $null = & $psa --stop 2>&1
    $null = & $psa --mux-stop 2>&1
    if ($sshd -and -not $sshd.HasExited) { Stop-Process -Id $sshd.Id -Force -ErrorAction SilentlyContinue }
    Start-Sleep -Milliseconds 500
    Remove-Item $env:PSAGENT_HOME -Recurse -Force -ErrorAction SilentlyContinue
}
