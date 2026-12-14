function Invoke-PSANative {
    param([string[]]$Arguments, [string]$InputScript, [string]$Executable)

    if (-not $Executable) { $Executable = $env:PSAGENT_EXE }
    if (-not $Executable) {
        $command = Get-Command psa -CommandType Application -ErrorAction Stop | Select-Object -First 1
        $Executable = $command.Source
    }
    $start = [Diagnostics.ProcessStartInfo]::new($Executable)
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.StandardOutputEncoding = [Text.UTF8Encoding]::new($false)
    $start.StandardErrorEncoding = [Text.UTF8Encoding]::new($false)
    if ($null -ne $InputScript) {
        $start.RedirectStandardInput = $true
        $start.StandardInputEncoding = [Text.UTF8Encoding]::new($false)
    }
    foreach ($argument in $Arguments) { $start.ArgumentList.Add($argument) }
    $process = [Diagnostics.Process]::new()
    $process.StartInfo = $start
    try {
        [void]$process.Start()
        $outputTask = $process.StandardOutput.ReadToEndAsync()
        $errorTask = $process.StandardError.ReadToEndAsync()
        if ($null -ne $InputScript) {
            $process.StandardInput.Write($InputScript)
            $process.StandardInput.Close()
        }
        $process.WaitForExit()
        $output = $outputTask.GetAwaiter().GetResult()
        $errorText = $errorTask.GetAwaiter().GetResult()
        $exitCode = $process.ExitCode
        $global:LASTEXITCODE = $exitCode
        if ($output) { $output.TrimEnd("`r", "`n") }
        if ($errorText -and $exitCode -eq 0) { Write-Warning $errorText.TrimEnd("`r", "`n") }
        elseif ($errorText) { Write-Error -Message $errorText.TrimEnd("`r", "`n") }
        if ($exitCode -ne 0 -and -not $errorText) {
            Write-Error -Message "psa exited with code $exitCode."
        }
    }
    finally { $process.Dispose() }
}

function Invoke-PSA {
    <#
    .SYNOPSIS
    Runs PowerShell through a PSAgent worker.
    .DESCRIPTION
    Sends script text to psa on standard input. Named sessions retain state. Without
    Session, psa uses a session associated with the calling PowerShell process.
    Script blocks are sent as text and execute in the worker, without local closures.
    PSAgentExe or the PSAGENT_EXE environment variable can locate the executable.
    .PARAMETER Script
    PowerShell source text to execute.
    .PARAMETER ScriptBlock
    PowerShell code to execute in the worker. Local variables are not captured.
    .PARAMETER Endpoint
    Name of the PSAgent endpoint. Defaults to self.
    .PARAMETER Session
    Named session whose variables, functions, and location persist between calls.
    .PARAMETER ComputerName
    SSH destination in [user@]host[:port] form.
    .PARAMETER TimeoutSeconds
    Maximum execution time in seconds. The psa default is 120 seconds.
    .PARAMETER MaxRows
    Maximum output rows. Zero requests all rows. The psa default is 50.
    .PARAMETER OutputFormat
    Text (default), Objects (PSAgent's shaped JSON), Csv, or Result (the raw result frame).
    Structured formats are returned as PowerShell objects, except Csv which is text.
    .PARAMETER NoMux
    Open a direct channel for this call instead of using the resident mux.
    .PARAMETER System
    Connect directly to the system broker.
    .PARAMETER PSAgentExe
    Path to psa. Defaults to PSAGENT_EXE, then psa on PATH.
    .EXAMPLE
    Invoke-PSA -Script 'Get-Process' -MaxRows 10
    .EXAMPLE
    Invoke-PSA -ScriptBlock { Get-Uptime } -Endpoint diagnostics
    .EXAMPLE
    Invoke-PSA -Script 'Get-Service' -Session work -OutputFormat Result
    #>
    [CmdletBinding(DefaultParameterSetName = 'Script')]
    param(
        [Parameter(Mandatory, Position = 0, ParameterSetName = 'Script', ValueFromPipeline)][string]$Script,
        [Parameter(Mandatory, Position = 0, ParameterSetName = 'Block')][scriptblock]$ScriptBlock,
        [string]$Endpoint, [string]$Session, [Alias('Host')][string]$ComputerName,
        [ValidateRange(0.001, 2147483)][double]$TimeoutSeconds,
        [ValidateRange(0, 2147483647)][int]$MaxRows,
        [ValidateSet('Text', 'Objects', 'Csv', 'Result')][string]$OutputFormat = 'Text',
        [switch]$NoMux, [switch]$System, [string]$PSAgentExe
    )
    process {
        $arguments = [Collections.Generic.List[string]]::new()
        if ($Endpoint) { $arguments.Add('--endpoint'); $arguments.Add($Endpoint) }
        if ($Session) { $arguments.Add('--session'); $arguments.Add($Session) }
        if ($ComputerName) { $arguments.Add('--host'); $arguments.Add($ComputerName) }
        if ($PSBoundParameters.ContainsKey('TimeoutSeconds')) { $arguments.Add('--timeout'); $arguments.Add($TimeoutSeconds.ToString([Globalization.CultureInfo]::InvariantCulture)) }
        if ($PSBoundParameters.ContainsKey('MaxRows')) { $arguments.Add('--max-rows'); $arguments.Add([string]$MaxRows) }
        switch ($OutputFormat) { Objects { $arguments.Add('--objects') } Csv { $arguments.Add('--csv') } Result { $arguments.Add('--json') } }
        if ($NoMux) { $arguments.Add('--no-mux') }
        if ($System) { $arguments.Add('--system') }
        $arguments.Add('-')
        $source = if ($PSCmdlet.ParameterSetName -eq 'Block') { $ScriptBlock.ToString() } else { $Script }
        $result = Invoke-PSANative -Arguments $arguments.ToArray() -InputScript $source -Executable $PSAgentExe
        if ($result -and $OutputFormat -in 'Objects', 'Result') { $result | ConvertFrom-Json -Depth 100 }
        else { $result }
    }
}

function Get-PSASession {
    <#
    .SYNOPSIS
    Lists open PSAgent sessions on an endpoint.
    .PARAMETER Endpoint
    Endpoint to query. Defaults to self.
    .PARAMETER ComputerName
    SSH destination in [user@]host[:port] form.
    .PARAMETER System
    Connect directly to the system broker.
    .PARAMETER PSAgentExe
    Path to psa. Defaults to PSAGENT_EXE, then psa on PATH.
    .EXAMPLE
    Get-PSASession -Endpoint diagnostics
    #>
    [CmdletBinding()]
    param([string]$Endpoint, [Alias('Host')][string]$ComputerName, [switch]$System, [string]$PSAgentExe)
    $arguments = [Collections.Generic.List[string]]::new()
    if ($Endpoint) { $arguments.Add('--endpoint'); $arguments.Add($Endpoint) }
    if ($ComputerName) { $arguments.Add('--host'); $arguments.Add($ComputerName) }
    if ($System) { $arguments.Add('--system') }
    $arguments.Add('--sessions')
    Invoke-PSANative -Arguments $arguments.ToArray() -Executable $PSAgentExe
}

function Remove-PSASession {
    <#
    .SYNOPSIS
    Closes a named PSAgent session.
    .PARAMETER Name
    Name of the session to close.
    .PARAMETER Endpoint
    Endpoint containing the session. Defaults to self.
    .PARAMETER ComputerName
    SSH destination in [user@]host[:port] form.
    .PARAMETER System
    Connect directly to the system broker.
    .PARAMETER PSAgentExe
    Path to psa. Defaults to PSAGENT_EXE, then psa on PATH.
    .EXAMPLE
    Remove-PSASession -Name work
    #>
    [CmdletBinding(SupportsShouldProcess)]
    param([Parameter(Mandatory, Position = 0)][string]$Name, [string]$Endpoint, [Alias('Host')][string]$ComputerName, [switch]$System, [string]$PSAgentExe)
    if ($PSCmdlet.ShouldProcess($Name, 'Close PSAgent session')) {
        $arguments = [Collections.Generic.List[string]]::new()
        if ($Endpoint) { $arguments.Add('--endpoint'); $arguments.Add($Endpoint) }
        if ($ComputerName) { $arguments.Add('--host'); $arguments.Add($ComputerName) }
        if ($System) { $arguments.Add('--system') }
        $arguments.Add('--close'); $arguments.Add($Name)
        Invoke-PSANative -Arguments $arguments.ToArray() -Executable $PSAgentExe
    }
}

function Get-PSAStatus {
    <#
    .SYNOPSIS
    Shows PSAgent broker and worker status.
    .PARAMETER ComputerName
    SSH destination in [user@]host[:port] form.
    .PARAMETER System
    Query the system broker.
    .PARAMETER PSAgentExe
    Path to psa. Defaults to PSAGENT_EXE, then psa on PATH.
    .EXAMPLE
    Get-PSAStatus
    #>
    [CmdletBinding()]
    param([Alias('Host')][string]$ComputerName, [switch]$System, [string]$PSAgentExe)
    $arguments = [Collections.Generic.List[string]]::new()
    if ($ComputerName) { $arguments.Add('--host'); $arguments.Add($ComputerName) }
    if ($System) { $arguments.Add('--system') }
    $arguments.Add('--status')
    Invoke-PSANative -Arguments $arguments.ToArray() -Executable $PSAgentExe
}
