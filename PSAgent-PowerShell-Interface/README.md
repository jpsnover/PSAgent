# PowerShell interface for PSAgent

This folder is a PowerShell module for calling PSAgent with named parameters and PowerShell help. It includes the PSAgent endpoint administration commands and an interface to the `psa` invoker.

## Requirements

- PowerShell 7.2 or later
- A built `psa` executable and its companion `psagentd` executable

Build PSAgent from the repository root with `cargo build --release`. Cargo normally writes the executables to `target/release`, although your Cargo configuration may select a different target directory.

## Import and use

From the PSAgent repository root, import the module directly from this folder:

```powershell
Import-Module .\PSAgent-PowerShell-Interface\PSAgent.psd1
```

Make `psa` available on `PATH`, set `PSAGENT_EXE` to its full path, or pass `-PSAgentExe` on a command. For example, if Cargo uses its default target directory:

```powershell
$env:PSAGENT_EXE = (Resolve-Path .\target\release\psa.exe).Path

Invoke-PSA -Script 'Get-Process' -MaxRows 5
Invoke-PSA -ScriptBlock { Get-Uptime }
Invoke-PSA -Script 'Get-Service' -Session work -OutputFormat Result
Get-PSASession
Remove-PSASession -Name work
Get-PSAStatus
```

The first invocation can start PSAgent's broker and worker. A named session retains its variables, functions, and location across calls. Script blocks are sent as text and execute in the worker; they do not capture local variables.

Use `-Endpoint` to select a registered PSAgent endpoint. The `self` endpoint is used by default. For example, after registering a `diagnostics` endpoint:

```powershell
Invoke-PSA -Endpoint diagnostics -ScriptBlock { Get-Uptime }
```

`-OutputFormat` accepts `Text`, `Objects`, `Csv`, and `Result`. `Objects` and `Result` parse PSAgent JSON into PowerShell objects; CSV is returned as text. `$LASTEXITCODE` records the invoker's exit code.

## Help

```powershell
Get-Help Invoke-PSA -Full
Get-Help Invoke-PSA -Parameter Endpoint
Get-Help Get-PSASession -Full
Get-Help Remove-PSASession -Full
Get-Help Get-PSAStatus -Full
```

`PSAgent.psd1` is the module manifest, `PSAgent.psm1` loads the commands, and `Invoker.ps1` implements the invoker interface.
