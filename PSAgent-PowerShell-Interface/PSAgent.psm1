#requires -Version 7.2
<#
PSAgent: register and check psagentd endpoints.

Register-PSAgentEndpoint validates an endpoint definition and its session
configuration (.pssc) and compiles what the broker needs into a small JSON
registration. The broker reads only those registrations, so it never parses
PowerShell data files or starts PowerShell to learn what an endpoint is.
This mirrors how Register-PSSessionConfiguration registers JEA endpoints with WinRM.
#>

Set-StrictMode -Version 3

# Commands that let a caller leave a locked-down session: they run arbitrary
# code, start programs, load code, or reach other machines and files.
$script:EscapeHatches = @(
    'Invoke-Expression', 'Invoke-Command', 'Invoke-Item', 'Start-Process', 'Start-Job', 'Start-ThreadJob',
    'Add-Type', 'New-Object', 'Import-Module', 'Install-Module', 'Save-Module', 'Enter-PSSession', 'New-PSSession',
    'Set-ExecutionPolicy', 'Invoke-WebRequest', 'Invoke-RestMethod', 'ForEach-Object', 'Where-Object',
    'Set-Content', 'Add-Content', 'Out-File', 'New-Item', 'Copy-Item', 'Move-Item', 'Remove-Item', 'Set-Item',
    'Export-Csv', 'Export-Clixml', 'Set-Variable', 'New-Variable', 'Set-Alias', 'New-Alias', 'Register-ScheduledTask',
    'Invoke-CimMethod', 'Invoke-WmiMethod', 'New-Service', 'Set-Service', 'Set-ItemProperty', 'New-ItemProperty'
)

function Get-PSAgentDataDirectory {
    <#
    .SYNOPSIS
    The directory psagentd keeps its registrations, state and logs in.
    #>
    [CmdletBinding()]
    [OutputType([string])]
    param()
    if ($env:PSAGENT_HOME) { return $env:PSAGENT_HOME }
    if ($IsWindows -and $env:LOCALAPPDATA) { return (Join-Path $env:LOCALAPPDATA 'psagent') }
    if ($env:XDG_STATE_HOME) { return (Join-Path $env:XDG_STATE_HOME 'psagent') }
    return (Join-Path $HOME '.local/state/psagent')
}

function Get-PSAgentSystemDirectory {
    <#
    .SYNOPSIS
    The data directory of the system broker, which serves endpoints that run as another identity.
    #>
    [CmdletBinding()]
    [OutputType([string])]
    param()
    if ($env:PSAGENT_SYSTEM_HOME) { return $env:PSAGENT_SYSTEM_HOME }
    if ($IsWindows) { return (Join-Path ($env:ProgramData ?? 'C:\ProgramData') 'psagent') }
    return '/var/lib/psagent'
}

function Test-Elevated {
    if (-not $IsWindows) { return ((id -u) -eq 0) }
    $me = [System.Security.Principal.WindowsPrincipal]::new([System.Security.Principal.WindowsIdentity]::GetCurrent())
    return $me.IsInRole([System.Security.Principal.WindowsBuiltInRole]::Administrator)
}

function New-Finding([string]$Severity, [string]$Rule, [string]$Message) {
    [pscustomobject]@{ PSTypeName = 'PSAgent.Finding'; Severity = $Severity; Rule = $Rule; Message = $Message }
}

# The names in a VisibleCmdlets-style list, whose entries are strings or @{ Name = ... } tables.
function Get-VisibleNames($Entries) {
    foreach ($entry in @($Entries)) {
        if ($null -eq $entry) { continue }
        if ($entry -is [System.Collections.IDictionary]) { if ($entry.Contains('Name')) { [string]$entry['Name'] } }
        else { [string]$entry }
    }
}

function Get-Setting($Table, [string]$Key) {
    if ($Table -is [System.Collections.IDictionary] -and $Table.Contains($Key)) { return $Table[$Key] }
    return $null
}

# Read a session configuration and everything it points at into one description.
function Read-SessionConfiguration([string]$Path) {
    $config = Import-PowerShellDataFile -LiteralPath $Path
    $sessionType = [string](Get-Setting $config 'SessionType')
    $language = [string](Get-Setting $config 'LanguageMode')
    if (-not $language) {
        # What PowerShell itself assumes when the file does not say.
        $language = if ($sessionType -in 'RestrictedRemoteServer', 'Empty') { 'NoLanguage' } else { 'FullLanguage' }
    }
    $visible = [System.Collections.Generic.List[string]]::new()
    $external = [System.Collections.Generic.List[string]]::new()
    $providers = [System.Collections.Generic.List[string]]::new()
    $missing = [System.Collections.Generic.List[string]]::new()
    $byName = $false

    $sources = [System.Collections.Generic.List[object]]::new()
    $sources.Add($config)
    $roles = Get-Setting $config 'RoleDefinitions'
    $roleNames = @()
    if ($roles -is [System.Collections.IDictionary]) {
        $roleNames = @($roles.Keys | ForEach-Object { [string]$_ })
        foreach ($role in $roles.Values) {
            if (Get-Setting $role 'RoleCapabilities') { $byName = $true }
            foreach ($file in @(Get-Setting $role 'RoleCapabilityFiles')) {
                if (-not $file) { continue }
                if (Test-Path -LiteralPath $file) { $sources.Add((Import-PowerShellDataFile -LiteralPath $file)) }
                else { $missing.Add([string]$file) }
            }
        }
    }
    foreach ($source in $sources) {
        foreach ($key in 'VisibleCmdlets', 'VisibleFunctions', 'VisibleAliases') {
            foreach ($name in (Get-VisibleNames (Get-Setting $source $key))) { $visible.Add($name) }
        }
        foreach ($name in (Get-VisibleNames (Get-Setting $source 'VisibleExternalCommands'))) { $external.Add($name) }
        foreach ($name in (Get-VisibleNames (Get-Setting $source 'VisibleProviders'))) { $providers.Add($name) }
    }
    [pscustomobject]@{
        SessionType       = $sessionType
        LanguageMode      = $language
        RoleNames         = $roleNames
        Visible           = @($visible)
        External          = @($external)
        Providers         = @($providers)
        MissingRoleFiles  = @($missing)
        RolesByName       = $byName
        ScriptsToProcess  = @(Get-Setting $config 'ScriptsToProcess')
    }
}

# Every check, as findings. Errors stop a registration; warnings do not.
function Get-EndpointFindings($Definition) {
    $privileged = ($Definition.RunAs -ne 'caller')
    if ($Definition.Name -notmatch '^[A-Za-z0-9_-]{1,64}$') {
        New-Finding Error 'Name' "The name '$($Definition.Name)' must be 1 to 64 letters, digits, '-' or '_'."
    }
    if (@($Definition.Allow) -contains '*') {
        New-Finding Warning 'OpenAccess' "The access list contains '*': anyone who can reach the broker may use this endpoint."
    }
    if ($Definition.Transcript -and $Definition.DataPath -ne 'relay') {
        New-Finding Error 'TranscriptNeedsRelay' 'A transcript is recorded by the broker, which only sees relayed traffic. Use -DataPath relay.'
    }
    if ($null -ne $Definition.MemoryLimitMB -and $Definition.MemoryLimitMB -lt 256) {
        New-Finding Warning 'TightMemory' "A $($Definition.MemoryLimitMB) MB limit is below what a PowerShell worker needs to start reliably (about 256 MB)."
    }

    if ($privileged) {
        $account = ($Definition.RunAs -replace '\s', '') -replace '^NTAUTHORITY\\', ''
        if ($account -in 'LocalSystem', 'System') {
            New-Finding Error 'RunAsSystem' 'LocalSystem is the broker''s own identity and can do anything on the machine. No endpoint may run as it.'
        }
        elseif ($account -in 'LocalService', 'NetworkService') {
            New-Finding Warning 'SharedIdentity' "$account is shared with every other service and endpoint that uses it, so it does not separate this endpoint from them, and rights cannot be granted to this endpoint alone."
        }
        elseif ($account -ne 'virtual') {
            # A named user. The broker logs it on without a password, so there is none to give here.
            $sid = $null
            try {
                $sid = [System.Security.Principal.NTAccount]::new(($Definition.RunAs -replace '^\.\\', '')).Translate([System.Security.Principal.SecurityIdentifier])
            }
            catch { $sid = $null }
            if (-not $sid) {
                New-Finding Warning 'RunAsUnknownAccount' "No user account named '$($Definition.RunAs)' is known to this machine. The endpoint will register, and refuse callers until there is one."
            }
            elseif ($IsWindows) {
                $administrators = @()
                try { $administrators = @(Get-LocalGroupMember -SID 'S-1-5-32-544' -ErrorAction Stop | ForEach-Object { $_.SID.Value }) } catch { $administrators = @() }
                if ($administrators -contains $sid.Value) {
                    New-Finding Warning 'RunAsAdministrator' "'$($Definition.RunAs)' is a member of Administrators. Whatever the session allows, callers do with full control of this machine."
                }
            }
        }
        $named = @($Definition.Allow | Where-Object { $_ -and $_ -ne '@owner' })
        if ($named.Count -eq 0) {
            New-Finding Error 'PrivilegedNeedsAllow' 'An endpoint that runs as another identity must say who may use it. Give -Allow the accounts or groups.'
        }
    }

    $path = $Definition.SessionConfigurationFile
    if (-not $path) {
        if ($privileged) {
            New-Finding Error 'PrivilegedWithoutConstraint' "The endpoint runs as '$($Definition.RunAs)' with no session configuration: every caller would get that identity with full language."
        }
        return
    }
    if (-not (Test-Path -LiteralPath $path)) {
        New-Finding Error 'ConfigurationMissing' "The session configuration '$path' does not exist."
        return
    }
    $valid = $false
    try { $valid = Test-PSSessionConfigurationFile -Path $path -ErrorAction Stop }
    catch { New-Finding Error 'ConfigurationInvalid' "The session configuration is not valid: $($_.Exception.Message)" ; return }
    if (-not $valid) { New-Finding Error 'ConfigurationInvalid' 'The session configuration is not valid.'; return }

    $config = Read-SessionConfiguration $path
    foreach ($file in $config.MissingRoleFiles) {
        New-Finding Error 'RoleFileMissing' "The role capability file '$file' does not exist."
    }
    if ($config.RolesByName) {
        New-Finding Warning 'RolesByName' 'Some roles use RoleCapabilities (looked up by name in modules). Those files are found by the worker and were not checked here; RoleCapabilityFiles are.'
    }
    if ($config.RoleNames.Count -gt 0 -and $Definition.WorkerScope -eq 'shared') {
        New-Finding Error 'SharedWorkerWithRoles' 'A shared worker cannot serve callers with different roles. Use -WorkerScope per-caller.'
    }
    if ($privileged -and $config.LanguageMode -ne 'NoLanguage') {
        New-Finding Error 'PrivilegedWithLanguage' "The endpoint runs as '$($Definition.RunAs)' with LanguageMode $($config.LanguageMode). Only NoLanguage is a boundary: any other mode lets a caller run code as that identity."
    }
    if ($privileged -and $config.SessionType -notin 'RestrictedRemoteServer', 'Empty') {
        New-Finding Warning 'PrivilegedSessionType' "SessionType is '$($config.SessionType)'. RestrictedRemoteServer or Empty starts from nothing visible, which is the safer base for a privileged endpoint."
    }
    if ($privileged -and @($config.ScriptsToProcess | Where-Object { $_ }).Count -gt 0) {
        New-Finding Warning 'ScriptsToProcess' 'ScriptsToProcess run with full language as the run-as identity when a session starts. Make sure callers cannot write to those files.'
    }

    $locked = ($config.LanguageMode -eq 'NoLanguage')
    if ($locked -or $privileged) {
        $severity = if ($privileged) { 'Error' } else { 'Warning' }
        if ($config.Visible -contains '*') {
            New-Finding $severity 'EverythingVisible' "A visible-command list contains '*', which exposes every command and defeats the lock-down."
        }
        $hatches = @($config.Visible | Where-Object { $_ -in $script:EscapeHatches } | Sort-Object -Unique)
        if ($hatches.Count -gt 0) {
            New-Finding $severity 'EscapeHatch' "These visible commands let a caller run code, start programs or write files outside the session's limits: $($hatches -join ', ')."
        }
        $wild = @($config.Visible | Where-Object { $_ -ne '*' -and $_ -match '[*?]' } | Sort-Object -Unique)
        if ($wild.Count -gt 0) {
            New-Finding Warning 'WildcardCommands' "These patterns expose commands by wildcard, including ones added later: $($wild -join ', ')."
        }
        if ($config.External.Count -gt 0) {
            $externalSeverity = if ($config.External -contains '*') { $severity } else { 'Warning' }
            New-Finding $externalSeverity 'ExternalCommands' "Native programs run outside the session's constraints: $($config.External -join ', ')."
        }
        if ($config.Providers -contains 'FileSystem' -or $config.Providers -contains '*') {
            New-Finding Warning 'FileSystemVisible' 'The FileSystem provider is visible, so paths can be read with whatever commands are allowed.'
        }
    }
}

function New-EndpointDefinition($Bound) {
    $value = { param($key, $default) if ($Bound.ContainsKey($key)) { $Bound[$key] } else { $default } }
    $file = & $value 'SessionConfigurationFile' $null
    if ($file) { $file = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($file) }
    [pscustomobject]@{
        Name                     = [string]$Bound['Name']
        Allow                    = @(& $value 'Allow' @('@owner'))
        RunAs                    = [string](& $value 'RunAs' 'caller')
        DataPath                 = [string](& $value 'DataPath' 'direct')
        WorkerScope              = [string](& $value 'WorkerScope' 'per-caller')
        SessionConfigurationFile = $file
        IdleTimeoutSec           = [int](& $value 'IdleTimeoutSec' 900)
        MaxSessions              = [int](& $value 'MaxSessions' 32)
        WarmRunspaces            = [int](& $value 'WarmRunspaces' 2)
        Prewarm                  = [bool](& $value 'Prewarm' $false)
        RequireSsh               = [bool](& $value 'RequireSsh' $false)
        Transcript               = [bool](& $value 'Transcript' $false)
        MemoryLimitMB            = (& $value 'MemoryLimitMB' $null)
        MaxProcesses             = (& $value 'MaxProcesses' $null)
    }
}

function Test-PSAgentEndpoint {
    <#
    .SYNOPSIS
    Check an endpoint definition and its session configuration for mistakes that
    would make it unsafe or unusable.

    .DESCRIPTION
    Returns one finding per problem, with Severity Error or Warning. Takes the same
    parameters as Register-PSAgentEndpoint, which runs these checks itself and
    refuses to register an endpoint that has errors.

    .EXAMPLE
    Test-PSAgentEndpoint -Name ops -RunAs svc-ops -SessionConfigurationFile .\ops.pssc
    #>
    [CmdletBinding()]
    [OutputType('PSAgent.Finding')]
    param(
        [Parameter(Mandatory)][string]$Name,
        [string[]]$Allow,
        [string]$RunAs,
        [ValidateSet('direct', 'relay')][string]$DataPath,
        [ValidateSet('per-caller', 'shared')][string]$WorkerScope,
        [string]$SessionConfigurationFile,
        [int]$IdleTimeoutSec,
        [int]$MaxSessions,
        [int]$WarmRunspaces,
        [switch]$Prewarm,
        [switch]$RequireSsh,
        [switch]$Transcript,
        [int]$MemoryLimitMB,
        [int]$MaxProcesses
    )
    Get-EndpointFindings (New-EndpointDefinition $PSBoundParameters)
}

function Register-PSAgentEndpoint {
    <#
    .SYNOPSIS
    Register an endpoint with psagentd.

    .DESCRIPTION
    Checks the definition (see Test-PSAgentEndpoint), then writes a compiled JSON
    registration to the broker's endpoints.d directory. The broker picks it up
    within a second. Warnings are shown; errors stop the registration.

    The session configuration file's SHA-256 is recorded. A worker refuses to build
    sessions from a file that has changed since, so edit the file and register again.

    .EXAMPLE
    Register-PSAgentEndpoint -Name diagnostics -SessionConfigurationFile .\diagnostics.pssc

    .EXAMPLE
    Register-PSAgentEndpoint -Name audited -DataPath relay -Transcript
    #>
    [CmdletBinding(SupportsShouldProcess)]
    param(
        [Parameter(Mandatory)][string]$Name,
        # Who may connect: '*', '@owner', account or group names, or ids (S-1-..., uid:n, gid:n).
        [string[]]$Allow,
        # The identity workers run under: 'caller' (the default), 'virtual' (an account of the
        # endpoint's own, created by the system broker), LocalService, NetworkService, or the
        # name of an existing user (MACHINE\user or DOMAIN\user), logged on without a password.
        [string]$RunAs,
        [ValidateSet('direct', 'relay')][string]$DataPath,
        [ValidateSet('per-caller', 'shared')][string]$WorkerScope,
        # A .pssc file every runspace of the endpoint is built from.
        [string]$SessionConfigurationFile,
        [int]$IdleTimeoutSec,
        [int]$MaxSessions,
        [int]$WarmRunspaces,
        [switch]$Prewarm,
        [switch]$RequireSsh,
        # Record every request and result in the broker (relay only).
        [switch]$Transcript,
        [int]$MemoryLimitMB,
        [int]$MaxProcesses,
        [string]$DataDirectory,
        # Register with the system broker, which serves endpoints that run as another identity. Needs elevation.
        [switch]$System,
        # Replace an existing registration of the same name.
        [switch]$Force
    )
    if (-not $DataDirectory) { $DataDirectory = if ($System) { Get-PSAgentSystemDirectory } else { Get-PSAgentDataDirectory } }
    $runAsOther = ($PSBoundParameters.ContainsKey('RunAs') -and $RunAs -ne 'caller')
    if ($runAsOther -and -not $System) {
        Write-Warning "Endpoint '$Name' runs as '$RunAs', which only the system broker can serve. Register it with -System, or it will refuse every caller."
    }
    if ($System -and -not $runAsOther) {
        throw "The system broker serves endpoints that run as another identity. '$Name' runs as the caller, so register it without -System."
    }
    if ($System -and -not (Test-Elevated)) { throw 'Registering with the system broker needs an elevated session.' }
    $bound = @{} + $PSBoundParameters
    'DataDirectory', 'System', 'Force', 'WhatIf', 'Confirm', 'Verbose', 'Debug', 'ErrorAction', 'WarningAction' | ForEach-Object { $bound.Remove($_) }
    $definition = New-EndpointDefinition $bound

    $findings = @(Get-EndpointFindings $definition)
    foreach ($finding in $findings.Where({ $_.Severity -eq 'Warning' })) { Write-Warning "[$($finding.Rule)] $($finding.Message)" }
    $errors = $findings.Where({ $_.Severity -eq 'Error' })
    if ($errors.Count -gt 0) {
        throw "Endpoint '$Name' was not registered. " + (($errors | ForEach-Object { "[$($_.Rule)] $($_.Message)" }) -join ' ')
    }

    $directory = Join-Path $DataDirectory 'endpoints.d'
    $target = Join-Path $directory "$Name.json"
    if ((Test-Path -LiteralPath $target) -and -not $Force) {
        throw "Endpoint '$Name' is already registered. Use -Force to replace it."
    }

    $registration = [ordered]@{
        name           = $definition.Name
        allow          = @($definition.Allow)
        run_as         = $definition.RunAs
        data_path      = $definition.DataPath
        worker         = $definition.WorkerScope
        idle_timeout_s = $definition.IdleTimeoutSec
        max_sessions   = $definition.MaxSessions
        warm_runspaces = $definition.WarmRunspaces
        prewarm        = $definition.Prewarm
        require_ssh    = $definition.RequireSsh
        transcript     = $definition.Transcript
        registered_by  = [Environment]::UserName
        registered_at  = (Get-Date).ToUniversalTime().ToString('s') + 'Z'
    }
    if ($null -ne $definition.MemoryLimitMB) { $registration.memory_limit_mb = [int]$definition.MemoryLimitMB }
    if ($null -ne $definition.MaxProcesses) { $registration.max_processes = [int]$definition.MaxProcesses }
    if ($definition.SessionConfigurationFile) {
        $config = Read-SessionConfiguration $definition.SessionConfigurationFile
        $registration.session_configuration = $definition.SessionConfigurationFile
        $registration.configuration_hash = (Get-FileHash -LiteralPath $definition.SessionConfigurationFile -Algorithm SHA256).Hash
        $registration.language_mode = $config.LanguageMode
        $registration.role_names = @($config.RoleNames)
    }

    if ($PSCmdlet.ShouldProcess($target, 'Write endpoint registration')) {
        $null = New-Item -ItemType Directory -Force -Path $directory
        # Write beside the target and rename, so the broker never reads half a file.
        $temporary = "$target.tmp"
        [System.IO.File]::WriteAllText($temporary, ($registration | ConvertTo-Json -Depth 4))
        Move-Item -LiteralPath $temporary -Destination $target -Force
        Get-PSAgentEndpoint -Name $Name -DataDirectory $DataDirectory
    }
}

function Get-PSAgentEndpoint {
    <#
    .SYNOPSIS
    List the endpoints registered with psagentd. The built-in 'self' endpoint is not a file and is not listed.
    #>
    [CmdletBinding()]
    param(
        [string]$Name = '*',
        [string]$DataDirectory,
        # List the system broker's endpoints instead of your own broker's.
        [switch]$System
    )
    if (-not $DataDirectory) { $DataDirectory = if ($System) { Get-PSAgentSystemDirectory } else { Get-PSAgentDataDirectory } }
    $directory = Join-Path $DataDirectory 'endpoints.d'
    if (-not (Test-Path -LiteralPath $directory)) { return }
    foreach ($file in (Get-ChildItem -LiteralPath $directory -Filter '*.json' | Sort-Object Name)) {
        try { $data = Get-Content -LiteralPath $file.FullName -Raw | ConvertFrom-Json -AsHashtable }
        catch { Write-Warning "$($file.FullName) is not a valid registration: $($_.Exception.Message)"; continue }
        if ($data['name'] -notlike $Name) { continue }
        [pscustomobject]@{
            PSTypeName           = 'PSAgent.Endpoint'
            Name                 = $data['name']
            Allow                = @($data['allow'])
            RunAs                = $data['run_as']
            DataPath             = $data['data_path']
            WorkerScope          = $data['worker']
            LanguageMode         = $data['language_mode']
            SessionConfiguration = $data['session_configuration']
            Roles                = @($data['role_names'])
            Transcript           = [bool]$data['transcript']
            RequireSsh           = [bool]$data['require_ssh']
            MemoryLimitMB        = $data['memory_limit_mb']
            MaxProcesses         = $data['max_processes']
            RegisteredBy         = $data['registered_by']
            RegisteredAt         = $data['registered_at']
            Path                 = $file.FullName
        }
    }
}

function Unregister-PSAgentEndpoint {
    <#
    .SYNOPSIS
    Remove an endpoint's registration. Workers already running for it finish their sessions and idle out.
    #>
    [CmdletBinding(SupportsShouldProcess)]
    param(
        [Parameter(Mandatory)][string]$Name,
        [string]$DataDirectory,
        [switch]$System
    )
    if (-not $DataDirectory) { $DataDirectory = if ($System) { Get-PSAgentSystemDirectory } else { Get-PSAgentDataDirectory } }
    $target = Join-Path (Join-Path $DataDirectory 'endpoints.d') "$Name.json"
    if (-not (Test-Path -LiteralPath $target)) { throw "No endpoint named '$Name' is registered." }
    if ($PSCmdlet.ShouldProcess($target, 'Remove endpoint registration')) { Remove-Item -LiteralPath $target }
}

function Install-PSAgentService {
    <#
    .SYNOPSIS
    Install psagentd as a Windows service running as LocalSystem: the system broker.

    .DESCRIPTION
    The system broker serves endpoints that run as another identity. It keeps its
    registrations, state, audit log and transcripts in a directory only the system
    and administrators can read, and listens on a pipe that any logged-on user may
    connect to but only the system can serve. Needs an elevated session.

    .EXAMPLE
    Install-PSAgentService -BinaryPath 'C:\Program Files\psagent\psagentd.exe'
    #>
    [CmdletBinding(SupportsShouldProcess)]
    param(
        # psagentd.exe, in a place ordinary users cannot write to.
        [Parameter(Mandatory)][string]$BinaryPath,
        [string]$Name = 'psagentd',
        [string]$DataDirectory = (Get-PSAgentSystemDirectory),
        [string]$SocketName = 'psagentd-system.sock',
        [ValidateSet('Automatic', 'Manual')][string]$StartupType = 'Automatic',
        # The domain name virtual accounts appear under, as in PSAgent\endpoint-name.
        [string]$VirtualAccountDomain = 'PSAgent',
        # The number that makes their SIDs, S-1-5-<number>-... Windows reserves 80 to 111.
        [ValidateRange(80, 111)][int]$VirtualAccountRid = 103,
        [switch]$NoStart
    )
    if (-not $IsWindows) { throw 'The system broker is only implemented on Windows so far.' }
    if (-not (Test-Elevated)) { throw 'Installing the service needs an elevated session.' }
    $binary = (Resolve-Path -LiteralPath $BinaryPath).ProviderPath
    $command = '"{0}" --service --service-name "{1}" --home "{2}" --socket "{3}" --virtual-domain "{4}" --virtual-rid {5}' -f $binary, $Name, $DataDirectory, $SocketName, $VirtualAccountDomain, $VirtualAccountRid
    if ($PSCmdlet.ShouldProcess($Name, 'Install service')) {
        $null = New-Service -Name $Name -BinaryPathName $command -DisplayName "psagent broker ($Name)" `
            -Description 'Starts PowerShell workers for agents under the identities their endpoints specify.' -StartupType $StartupType
        if (-not $NoStart) { Start-Service -Name $Name }
        Get-Service -Name $Name
    }
}

function Uninstall-PSAgentService {
    <#
    .SYNOPSIS
    Stop and remove the psagentd service. Its data directory is left in place unless -RemoveData is given.
    #>
    [CmdletBinding(SupportsShouldProcess)]
    param(
        [string]$Name = 'psagentd',
        [string]$DataDirectory = (Get-PSAgentSystemDirectory),
        [switch]$RemoveData
    )
    if (-not (Test-Elevated)) { throw 'Removing the service needs an elevated session.' }
    if ($PSCmdlet.ShouldProcess($Name, 'Remove service')) {
        $service = Get-Service -Name $Name -ErrorAction SilentlyContinue
        if ($service) {
            if ($service.Status -ne 'Stopped') { Stop-Service -Name $Name -Force -ErrorAction SilentlyContinue }
            Remove-Service -Name $Name
        }
        if ($RemoveData -and (Test-Path -LiteralPath $DataDirectory)) { Remove-Item -LiteralPath $DataDirectory -Recurse -Force }
    }
}

. (Join-Path $PSScriptRoot 'Invoker.ps1')
Export-ModuleMember -Function Register-PSAgentEndpoint, Unregister-PSAgentEndpoint, Get-PSAgentEndpoint, Test-PSAgentEndpoint, Get-PSAgentDataDirectory, Get-PSAgentSystemDirectory, Install-PSAgentService, Uninstall-PSAgentService, Invoke-PSA, Get-PSASession, Remove-PSASession, Get-PSAStatus
