# PowerShell interface for PSAgent

This contribution adds an idiomatic PowerShell interface to the PSAgent invoker. The files in this folder are review copies of files from `module/PSAgent` in the repository.

- `Invoker.ps1` adds `Invoke-PSA` to execute script text or a script block through `psa`. It supports endpoint and session selection, SSH destinations, timeouts, row limits, output formats, and executable discovery through `-PSAgentExe`, `PSAGENT_EXE`, or `PATH`.
- It also adds `Get-PSASession`, `Remove-PSASession`, and `Get-PSAStatus`, with PowerShell parameter help and examples.
- `PSAgent.psm1` loads and exports these functions, and `PSAgent.psd1` declares the exports.

Script blocks execute as text in the worker and do not capture local variables. Named sessions retain state. `Objects` and `Result` output formats parse PSAgent JSON into PowerShell objects; CSV is returned as text. The wrapper sets `$LASTEXITCODE` to the invoker's exit code.

The original repository paths must be used when preparing the pull request; this folder is a standalone review copy.
