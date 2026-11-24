#requires -Version 7.2
<#
psagent worker (phase 4).

Runs inside a real pwsh process. It connects back to the broker for its control
channel and proves who it is with the token it was started with. Callers reach it
over channels:

  direct  The broker passes two pipe handles (already duplicated into this
          process). Frames flow between caller and worker without the broker.
  relay   Frames arrive wrapped in control-channel messages from the broker.

If the control channel drops (the broker stopped or restarted) the worker keeps
serving its direct channels and tries to reconnect, so sessions survive.

One runspace per named session. Requests on a session run in arrival order;
different sessions run concurrently. The dispatcher is single-threaded: it waits
on "a line arrived somewhere" and "a script finished" together, so no locks.
See docs/protocol.md.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Socket,
    [int]$IdleTimeoutSec = 900,
    [int]$MaxSessions = 32,
    [int]$WarmRunspaces = 2,
    [int]$DefaultTimeoutMs = 120000,
    [int]$DefaultMaxRows = 50,
    [int]$KeepHandles = 10,
    # Line width used when rendering Format-* output to text.
    [int]$FormatWidth = 120,
    # A .pssc file every runspace is built from, and the SHA-256 it had when the
    # endpoint was registered. Empty for an unconstrained endpoint.
    [string]$SessionConfiguration = '',
    [string]$ConfigurationHash = '',
    [int]$ReconnectGraceSec = 120
)

$ErrorActionPreference = 'Stop'
$PSStyle.OutputRendering = 'PlainText'

# The token proves to the broker that this is the worker it started. Take it out of
# the environment so scripts and the programs they start do not inherit it.
$script:Token = $env:PSAGENT_WORKER_TOKEN
Remove-Item Env:PSAGENT_WORKER_TOKEN -ErrorAction Ignore

# The broker tunes the .NET runtime through environment variables. The runtime has
# read them by now; remove them so programs started by scripts do not inherit them.
foreach ($name in ("$env:PSAGENT_CLEAR_ENV" -split ',')) {
    if ($name) { Remove-Item "Env:$name" -ErrorAction Ignore }
}
Remove-Item Env:PSAGENT_CLEAR_ENV -ErrorAction Ignore

$script:Utf8 = [System.Text.UTF8Encoding]::new($false)

function Write-Log([string]$Message) {
    [Console]::Error.WriteLine("worker[$PID] $Message")
}

function New-Writer($Stream) {
    $writer = [System.IO.StreamWriter]::new($Stream, $script:Utf8, 65536, $true)
    $writer.NewLine = "`n"
    $writer.AutoFlush = $true
    return $writer
}

function ConvertTo-Frame($Frame) {
    return ConvertTo-Json -InputObject $Frame -Compress -Depth 6
}

# --- Output contract v0 -----------------------------------------------------------

$script:ColumnCache = @{}
$script:ScalarTypes = [type[]]@(
    [string], [decimal], [datetime], [datetimeoffset], [timespan], [guid], [version], [uri], [bigint]
)

function Test-Scalar($Object) {
    $base = $Object.PSObject.BaseObject
    $type = $base.GetType()
    return ($type.IsPrimitive -or $type.IsEnum -or $type -in $script:ScalarTypes)
}

function Test-Custom($Object) {
    return ($Object.PSObject.BaseObject -is [System.Management.Automation.PSCustomObject])
}

function Get-ShapeKey($Object) {
    $name = $Object.PSObject.TypeNames[0]
    if (Test-Custom $Object) { return $name + '|' + ($Object.PSObject.Properties.Name -join ',') }
    return $name
}

function ConvertTo-Cell($Value) {
    if ($null -eq $Value) { return '' }
    if ($Value -is [datetime]) { return $Value.ToString('s') }
    if ($Value -is [string]) { $text = $Value }
    elseif ($Value -is [System.Collections.IEnumerable]) {
        $parts = [System.Collections.Generic.List[string]]::new()
        foreach ($item in $Value) {
            if ($parts.Count -ge 10) { $parts.Add('...'); break }
            $parts.Add("$item")
        }
        $text = $parts -join ','
    }
    else { $text = "$Value" }
    $text = $text -replace "`e\[[0-9;]*[A-Za-z]", ''
    return ($text -replace '[\t\r\n]+', ' ').Trim()
}

# Columns for a type: its table view (what a person sees), then its default display
# property set, then its first properties.
#
# The answer is worked out once per shape and kept for the life of the worker: per
# type name, or for a custom object per type name and property names, since two
# custom objects share a type name without sharing properties.
function Get-Columns($Object) {
    $custom = Test-Custom $Object
    $cacheKey = Get-ShapeKey $Object
    if ($script:ColumnCache.ContainsKey($cacheKey)) { return $script:ColumnCache[$cacheKey] }

    $columns = $null
    if (-not $custom) {
        foreach ($name in $Object.PSObject.TypeNames) {
            $data = Get-FormatData -TypeName $name -PowerShellVersion $PSVersionTable.PSVersion -ErrorAction Ignore |
                Select-Object -First 1
            if (-not $data) { continue }
            $view = @($data.FormatViewDefinition).Where({ $_.Control -is [System.Management.Automation.TableControl] }, 'First')
            if ($view.Count -eq 0) { continue }
            $table = $view[0].Control
            $row = $table.Rows[0]
            $columns = for ($i = 0; $i -lt $row.Columns.Count; $i++) {
                $entry = $row.Columns[$i].DisplayEntry
                $isProperty = "$($entry.ValueType)" -eq 'Property'
                $label = if ($i -lt $table.Headers.Count -and $table.Headers[$i].Label) { $table.Headers[$i].Label }
                         elseif ($isProperty) { $entry.Value }
                         else { "col$($i + 1)" }
                @{
                    Label    = $label
                    Property = if ($isProperty) { $entry.Value } else { $null }
                    Script   = if ($isProperty) { $null } else { [scriptblock]::Create($entry.Value) }
                }
            }
            break
        }
    }
    if (-not $columns) {
        $names = $null
        if (-not $custom) {
            try { $names = $Object.PSStandardMembers.DefaultDisplayPropertySet.ReferencedPropertyNames } catch { $names = $null }
        }
        if (-not $names) { $names = @($Object.PSObject.Properties.Name) | Select-Object -First 20 }
        $columns = foreach ($n in $names) { @{ Label = $n; Property = $n; Script = $null } }
    }
    $columns = @($columns)
    # Scripts can make up shapes without end; start again rather than grow without limit.
    if ($script:ColumnCache.Count -ge 1000) { $script:ColumnCache.Clear() }
    $script:ColumnCache[$cacheKey] = $columns
    return $columns
}

# The value a column shows for an object, before it is turned into text.
function Get-CellValue($Object, $Column) {
    try {
        if ($Column.Script) {
            $vars = [System.Collections.Generic.List[psvariable]]::new()
            $vars.Add([psvariable]::new('_', $Object))
            $value = $Column.Script.InvokeWithContext($null, $vars, $null)
            if ($value.Count -eq 1) { $value = $value[0] }
        }
        else { $value = $Object.($Column.Property) }
    }
    catch { $value = $null }
    return , $value
}

function Get-Cell($Object, $Column) {
    return ConvertTo-Cell (Get-CellValue $Object $Column)
}

# --- Objects as JSON (the `objects` request field) ---------------------------------

$script:IntegerTypes = [type[]]@([byte], [sbyte], [int16], [uint16], [int], [uint32], [long], [uint64])

# The name a schema gives a value's type.
function Get-JsonTypeName($Value) {
    $base = $Value.PSObject.BaseObject
    $type = $base.GetType()
    if ($base -is [string] -or $base -is [char]) { return 'string' }
    if ($base -is [bool]) { return 'bool' }
    if ($type -in $script:IntegerTypes) { return 'int' }
    if ($base -is [double] -or $base -is [single] -or $base -is [decimal]) { return 'number' }
    if ($base -is [datetime] -or $base -is [datetimeoffset]) { return 'datetime' }
    if ($type.IsEnum) { return $type.Name }
    if ($base -is [System.Collections.IDictionary]) { return 'object' }
    if ($base -is [System.Collections.IEnumerable]) { return 'array' }
    return $type.Name
}

# A value as JSON can carry it: numbers and booleans as they are, dates in ISO 8601,
# collections as arrays of at most ten items, and everything else as its text.
function ConvertTo-JsonValue($Value, [bool]$Nested) {
    if ($null -eq $Value) { return $null }
    $base = $Value.PSObject.BaseObject
    $type = $base.GetType()
    if ($base -is [bool] -or $type -in $script:IntegerTypes -or $base -is [decimal]) { return $base }
    if ($base -is [double] -or $base -is [single]) {
        if ([double]::IsNaN($base) -or [double]::IsInfinity($base)) { return $null }
        return $base
    }
    if ($base -is [datetime]) { return $base.ToString('s') }
    if ($base -is [datetimeoffset]) { return $base.ToString('yyyy-MM-ddTHH:mm:sszzz') }
    if (-not $Nested -and $base -isnot [string]) {
        if ($base -is [System.Collections.IDictionary]) {
            $map = [ordered]@{}
            foreach ($key in $base.Keys) {
                if ($map.Count -ge 10) { $map['...'] = '...'; break }
                $map["$key"] = ConvertTo-JsonValue $base[$key] $true
            }
            return $map
        }
        if ($base -is [System.Collections.IEnumerable]) {
            $list = [System.Collections.Generic.List[object]]::new()
            foreach ($item in $base) {
                if ($list.Count -ge 10) { $list.Add('...'); break }
                $list.Add((ConvertTo-JsonValue $item $true))
            }
            return , $list.ToArray()
        }
    }
    # A new string, so nothing PowerShell attached to the original is serialized with it.
    $text = if ($base -is [string]) { $base } else { ConvertTo-Cell $base }
    return [string]::new(($text -replace "`e\[[0-9;]*[A-Za-z]", '').ToCharArray())
}

# The pipeline's output as a document for ConvertTo-Json. Text (strings, or
# formatting records already rendered to lines) is returned as lines. Objects are
# returned as sets, one per run of objects of the same shape: the columns default
# formatting would show, named and typed once in a schema, then one array per object.
function Format-ObjectDocument([object[]]$Items, [int]$MaxRows) {
    $limit = if ($MaxRows -le 0) { [int]::MaxValue } else { $MaxRows }
    $present = @($Items.Where({ $null -ne $_ }))
    if ($present.Count -eq 0) { return @{ Doc = [ordered]@{ kind = 'none' }; Shown = 0 } }

    if ($present.Where({ $_.PSObject.BaseObject -isnot [string] }, 'First').Count -eq 0) {
        $lines = [System.Collections.Generic.List[object]]::new()
        foreach ($item in $present) {
            if ($lines.Count -ge $limit) { break }
            $lines.Add((ConvertTo-JsonValue $item $true))
        }
        return @{ Doc = [ordered]@{ kind = 'text'; lines = $lines.ToArray() }; Shown = $lines.Count }
    }

    $sets = [System.Collections.Generic.List[object]]::new()
    $shown = 0
    $previousKey = $null
    $set = $null
    foreach ($item in $present) {
        if ($shown -ge $limit) { break }
        $scalar = Test-Scalar $item
        $key = if ($scalar) { 'scalar|' + $item.PSObject.BaseObject.GetType().FullName } else { Get-ShapeKey $item }
        if ($key -ne $previousKey) {
            $columns = @(if ($scalar) { @{ Label = 'value' } } else { Get-Columns $item })
            $set = @{
                Type    = if ($scalar) { $item.PSObject.BaseObject.GetType().FullName } else { $item.PSObject.TypeNames[0] }
                Columns = $columns
                Types   = [string[]]::new($columns.Count)
                Rows    = [System.Collections.Generic.List[object]]::new()
            }
            $sets.Add($set)
            $previousKey = $key
        }
        $row = [object[]]::new($set.Columns.Count)
        for ($i = 0; $i -lt $row.Length; $i++) {
            $value = if ($scalar) { $item } else { Get-CellValue $item $set.Columns[$i] }
            if ($null -eq $value) { continue }
            if (-not $set.Types[$i]) { $set.Types[$i] = Get-JsonTypeName $value }
            $row[$i] = ConvertTo-JsonValue $value $false
        }
        $set.Rows.Add($row)
        $shown++
    }

    $described = foreach ($set in $sets) {
        $schema = [ordered]@{}
        for ($i = 0; $i -lt $set.Columns.Count; $i++) {
            # Two columns with one label would be one key; number the later ones.
            $name = "$($set.Columns[$i].Label)"; $n = 1
            while ($schema.Contains($name)) { $n++; $name = "$($set.Columns[$i].Label)_$n" }
            $schema[$name] = if ($set.Types[$i]) { $set.Types[$i] } else { 'null' }
        }
        [ordered]@{ type = $set.Type; schema = $schema; rows = $set.Rows.ToArray() }
    }
    return @{ Doc = [ordered]@{ kind = 'objects'; sets = @($described) }; Shown = $shown }
}

function Format-Compact([object[]]$Items, [int]$MaxRows) {
    $text = [System.Text.StringBuilder]::new()
    $limit = if ($MaxRows -le 0) { [int]::MaxValue } else { $MaxRows }
    $single = ($Items.Count -eq 1)
    $shown = 0
    $previousKey = $null
    $columns = $null
    foreach ($item in $Items) {
        if ($shown -ge $limit) { break }
        if ($null -eq $item) { continue }
        $scalar = Test-Scalar $item
        $key = if ($scalar) { 'scalar' } else { Get-ShapeKey $item }
        if ($key -ne $previousKey) {
            if ($null -ne $previousKey) { [void]$text.Append("`n") }
            if (-not $scalar) {
                $columns = Get-Columns $item
                if (-not $single) { [void]$text.Append((@($columns.Label) -join "`t")).Append("`n") }
            }
            $previousKey = $key
        }
        if ($scalar) {
            $base = $item.PSObject.BaseObject
            $line = if ($base -is [string]) { $base -replace "`e\[[0-9;]*[A-Za-z]", '' } else { ConvertTo-Cell $base }
            [void]$text.Append($line).Append("`n")
        }
        elseif ($single) {
            foreach ($column in $columns) {
                [void]$text.Append($column.Label).Append(': ').Append((Get-Cell $item $column)).Append("`n")
            }
        }
        else {
            $cells = foreach ($column in $columns) { Get-Cell $item $column }
            [void]$text.Append((@($cells) -join "`t")).Append("`n")
        }
        $shown++
    }
    return @{ Text = $text.ToString().TrimEnd("`n"); Shown = $shown }
}

# --- Objects as CSV (the `csv` request field) --------------------------------------

# One CSV field: quoted when it holds a comma, a quote or space at either end.
# Cells are already one line each.
function ConvertTo-CsvField([string]$Text) {
    if ($Text -match '[",]|^\s|\s$') { return '"' + $Text.Replace('"', '""') + '"' }
    return $Text
}

# The pipeline's output as CSV, using the columns the text contract uses. Each run
# of objects of one shape is a header line and one line per object, a single object
# included; a change of shape starts a new block after a blank line. A simple value
# among objects is a block with the one column `value`. Output that is all strings
# (text, or formatting records already rendered to lines) is returned as it is.
function Format-Csv([object[]]$Items, [int]$MaxRows) {
    $limit = if ($MaxRows -le 0) { [int]::MaxValue } else { $MaxRows }
    $present = @($Items.Where({ $null -ne $_ }))
    $text = [System.Text.StringBuilder]::new()
    $shown = 0
    if ($present.Where({ $_.PSObject.BaseObject -isnot [string] }, 'First').Count -eq 0) {
        foreach ($item in $present) {
            if ($shown -ge $limit) { break }
            [void]$text.Append(($item.PSObject.BaseObject -replace "`e\[[0-9;]*[A-Za-z]", '')).Append("`n")
            $shown++
        }
        return @{ Text = $text.ToString().TrimEnd("`n"); Shown = $shown }
    }

    $previousKey = $null
    $columns = $null
    foreach ($item in $present) {
        if ($shown -ge $limit) { break }
        $scalar = Test-Scalar $item
        $key = if ($scalar) { 'scalar' } else { Get-ShapeKey $item }
        if ($key -ne $previousKey) {
            if ($null -ne $previousKey) { [void]$text.Append("`n") }
            $columns = @(if ($scalar) { @{ Label = 'value' } } else { Get-Columns $item })
            $labels = foreach ($column in $columns) { ConvertTo-CsvField "$($column.Label)" }
            [void]$text.Append((@($labels) -join ',')).Append("`n")
            $previousKey = $key
        }
        $cells = if ($scalar) { ConvertTo-CsvField (ConvertTo-Cell $item.PSObject.BaseObject) }
                 else { foreach ($column in $columns) { ConvertTo-CsvField (Get-Cell $item $column) } }
        [void]$text.Append((@($cells) -join ',')).Append("`n")
        $shown++
    }
    return @{ Text = $text.ToString().TrimEnd("`n"); Shown = $shown }
}

# A script that ends in Format-Table, Format-List, Format-Wide or Format-Custom
# returns formatting records, not objects. Render each run of them (start record
# to end record) to the lines a console would show, so the caller gets the layout
# it asked for. The records hold text that is already evaluated, and rendering
# happens here, so it works in sessions where Out-String is not visible.
function Convert-FormatRecords([object[]]$Items) {
    $prefix = 'Microsoft.PowerShell.Commands.Internal.Format.'
    $any = $false
    foreach ($item in $Items) {
        if ($null -ne $item -and $item.PSObject.BaseObject.GetType().FullName.StartsWith($prefix)) { $any = $true; break }
    }
    if (-not $any) { return @{ Items = $Items; Formatted = $false } }

    $result = [System.Collections.Generic.List[object]]::new()
    $run = [System.Collections.Generic.List[object]]::new()
    $flush = {
        if ($run.Count -eq 0) { return }
        try {
            $lines = @($run | Out-String -Stream -Width $FormatWidth | ForEach-Object { ($_ -replace "`e\[[0-9;]*[A-Za-z]", '').TrimEnd() })
            $first = 0; $last = $lines.Count - 1
            while ($first -le $last -and $lines[$first] -eq '') { $first++ }
            while ($last -ge $first -and $lines[$last] -eq '') { $last-- }
            $blank = $false
            for ($i = $first; $i -le $last; $i++) {
                # One blank line at most between the parts of a listing.
                if ($lines[$i] -eq '') { if ($blank) { continue }; $blank = $true } else { $blank = $false }
                $result.Add($lines[$i])
            }
        }
        catch {
            # Records out of sequence (a cut-off run, or a selection of them) cannot
            # be rendered; leave them as they are.
            $result.AddRange($run)
        }
        $run.Clear()
    }
    foreach ($item in $Items) {
        $name = if ($null -eq $item) { '' } else { $item.PSObject.BaseObject.GetType().FullName }
        if ($name.StartsWith($prefix)) {
            if ($name.EndsWith('.FormatStartData')) { & $flush }
            $run.Add($item)
            if ($name.EndsWith('.FormatEndData')) { & $flush }
        }
        else { & $flush; $result.Add($item) }
    }
    & $flush
    return @{ Items = $result.ToArray(); Formatted = $true }
}

function Format-ErrorLine($Problem) {
    if ($Problem -is [System.Management.Automation.ParseException] -and $Problem.Errors) {
        return @(foreach ($e in $Problem.Errors) {
            "ParserError: $($e.Message) (line $($e.Extent.StartLineNumber), col $($e.Extent.StartColumnNumber))"
        })
    }
    $record = $null
    if ($Problem -is [System.Management.Automation.ErrorRecord]) { $record = $Problem }
    elseif ($Problem -is [System.Management.Automation.IContainsErrorRecord]) { $record = $Problem.ErrorRecord }
    if ($record) {
        $message = ("$($record.Exception.Message)" -replace '\s*[\r\n]+\s*', ' ').Trim()
        $line = "$($record.CategoryInfo.Category): $message [$($record.FullyQualifiedErrorId)]"
        if ($record.InvocationInfo -and $record.InvocationInfo.ScriptLineNumber -gt 0) {
            $line += " (line $($record.InvocationInfo.ScriptLineNumber))"
        }
        return @($line)
    }
    return @("$($Problem.GetType().Name): " + (("$($Problem.Message)" -replace '\s*[\r\n]+\s*', ' ').Trim()))
}

# --- Control channel and caller channels ------------------------------------------

$script:Control = $null          # @{ Stream; Reader; Writer; ReadTask }
$script:ControlLostAt = [datetime]::UtcNow
$script:Rejected = $false        # the broker did not recognise our token
$script:Channels = @{}           # channel id -> @{ Id; Kind; Reader; Writer; ReadTask; Streams }
$script:Sessions = @{}           # name -> session
$script:Running = @{}            # "<channel>/<request id>" -> run entry
$script:Pool = [System.Collections.Generic.Queue[object]]::new()   # runspaces built ahead of demand
# The roles the pooled runspaces were built for. With a session configuration this
# is unknown until the first caller arrives, so nothing is pre-built before then.
$script:PoolRoles = if ($SessionConfiguration) { $null } else { @() }
$script:PoolKey = if ($SessionConfiguration) { $null } else { '' }
$script:AuditBacklog = [System.Collections.Generic.Queue[object]]::new()
$script:LastActive = [datetime]::UtcNow

function Connect-Control([int]$TimeoutMs) {
    if ($IsWindows) {
        # Ask for exactly the rights a client needs. The system broker's pipe does
        # not let ordinary identities create further instances of it, and a plain
        # read-write open asks for that right and would be refused.
        $stream = [System.IO.Pipes.NamedPipeClientStream]::new('.', $Socket,
            [System.IO.Pipes.PipeAccessRights]::ReadWrite, [System.IO.Pipes.PipeOptions]::Asynchronous,
            [System.Security.Principal.TokenImpersonationLevel]::Identification, [System.IO.HandleInheritability]::None)
        try { $stream.Connect($TimeoutMs) } catch { $stream.Dispose(); throw }
    }
    else {
        # Untested: the Unix side has not been run yet.
        $socket = [System.Net.Sockets.Socket]::new('Unix', 'Stream', 'Unspecified')
        try { $socket.Connect([System.Net.Sockets.UnixDomainSocketEndPoint]::new($Socket)) } catch { $socket.Dispose(); throw }
        $stream = [System.Net.Sockets.NetworkStream]::new($socket, $true)
    }
    $control = @{
        Stream = $stream
        Reader = [System.IO.StreamReader]::new($stream, $script:Utf8, $false, 65536, $true)
        Writer = New-Writer $stream
    }
    $control.Writer.WriteLine((ConvertTo-Frame ([ordered]@{
                    op = 'worker'; token = $script:Token; pid = $PID; ps = "$($PSVersionTable.PSVersion)"
                })))
    $control.ReadTask = $control.Reader.ReadLineAsync()
    return $control
}

function Send-Control($Frame) {
    if (-not $script:Control) { return }
    try { $script:Control.Writer.WriteLine((ConvertTo-Frame $Frame)) }
    catch { Write-Log "control write failed: $_" }
}

function Send-Result($Channel, $Frame) {
    if (-not $Channel -or -not $script:Channels.ContainsKey($Channel.Id)) { return }   # the caller left
    if ($Channel.Kind -eq 'relay') {
        Send-Control ([ordered]@{ op = 'data'; chan = $Channel.Id; frame = $Frame })
        return
    }
    try { $Channel.Writer.WriteLine((ConvertTo-Frame $Frame)) }
    catch { Close-Channel $Channel }
}

function Close-Channel($Channel) {
    if (-not $script:Channels.ContainsKey($Channel.Id)) { return }
    $script:Channels.Remove($Channel.Id)
    # The caller is gone: stop what it was running and drop what it had queued.
    foreach ($run in @($script:Running.Values)) {
        if ($run.Channel.Id -eq $Channel.Id -and $run.State -eq 'running') {
            $run.State = 'cancelled'
            $run.StopAt = [datetime]::UtcNow
            [void]$run.Shell.BeginStop($null, $null)
        }
    }
    foreach ($session in @($script:Sessions.Values)) {
        $kept = [System.Collections.Generic.Queue[object]]::new()
        while ($session.Queue.Count -gt 0) {
            $queued = $session.Queue.Dequeue()
            if ($queued.Channel.Id -ne $Channel.Id) { $kept.Enqueue($queued) }
        }
        $session.Queue = $kept
    }
    foreach ($stream in @($Channel.Streams)) { try { $stream.Dispose() } catch { } }
}

function Disconnect-Control {
    if (-not $script:Control) { return }
    try { $script:Control.Stream.Dispose() } catch { }
    $script:Control = $null
    $script:ControlLostAt = [datetime]::UtcNow
    # Relayed channels ran through that connection; they are gone with it.
    foreach ($channel in @($script:Channels.Values)) {
        if ($channel.Kind -eq 'relay') { Close-Channel $channel }
    }
}

# --- Sessions and requests --------------------------------------------------------

function New-Result($Id, [bool]$Ok, [string]$Output, $Errors) {
    return [ordered]@{
        op = 'result'; id = $Id; ok = $Ok; output = $Output
        errors = @($Errors); warnings = @(); rows = 0; shown = 0; handle = $null; ms = 0; timed_out = $false
    }
}

# A runspace that is open and has the everyday modules loaded, so the first command
# in a new session does not pay for either.
# Refuse to use a session configuration that changed after it was registered.
function Assert-Configuration {
    if (-not $SessionConfiguration) { return }
    $actual = (Get-FileHash -LiteralPath $SessionConfiguration -Algorithm SHA256 -ErrorAction Stop).Hash
    if ($actual -ne $ConfigurationHash) {
        throw "ConfigurationChanged: $SessionConfiguration no longer matches its registration; register the endpoint again"
    }
}

# Build a runspace. Without a session configuration it is an ordinary one with the
# everyday modules loaded. With one, it is exactly what the .pssc allows for a
# caller holding $Roles: the role check answers from the list the broker supplied.
function New-WarmRunspace([string[]]$Roles) {
    if ($SessionConfiguration) {
        Assert-Configuration
        $granted = @($Roles)
        $roleCheck = [Func[string, bool]] { param($role) $granted -contains $role }.GetNewClosure()
        $state = [initialsessionstate]::CreateFromSessionConfigurationFile($SessionConfiguration, $roleCheck)
    }
    else { $state = [initialsessionstate]::CreateDefault2() }
    $state.Variables.Add([System.Management.Automation.Runspaces.SessionStateVariableEntry]::new(
            'ProgressPreference', 'SilentlyContinue', ''))
    $runspace = [runspacefactory]::CreateRunspace($state)
    $runspace.Open()
    if (-not $SessionConfiguration) {
        $shell = [powershell]::Create()
        $shell.Runspace = $runspace
        try { [void]$shell.AddScript('Import-Module Microsoft.PowerShell.Management, Microsoft.PowerShell.Utility').Invoke() }
        catch { Write-Log "warm-up import failed: $_" }
        finally { $shell.Dispose() }
    }
    return @{
        Runspace   = $runspace
        Restricted = [bool]$SessionConfiguration
        # No-language sessions cannot read variables, so result handles are useless there.
        NoHandles  = ("$($state.LanguageMode)" -eq 'NoLanguage')
    }
}

function Get-RolesKey([string[]]$Roles) { return (@($Roles) | Sort-Object) -join ',' }

# Sessions built from a session configuration are kept per role set, so callers
# with different roles never share a runspace.
function Get-SessionKey([string]$Name, [string[]]$Roles) {
    if ($SessionConfiguration) { return "$Name`t$(Get-RolesKey $Roles)" }
    return $Name
}

function Get-Session([string]$Name, [string]$Cwd, [string[]]$Roles) {
    $key = Get-SessionKey $Name $Roles
    if ($script:Sessions.ContainsKey($key)) { return $script:Sessions[$key] }
    if ($script:Sessions.Count -ge $MaxSessions) { return $null }
    $warm = if ($script:Pool.Count -gt 0 -and $script:PoolKey -eq (Get-RolesKey $Roles)) { $script:Pool.Dequeue() }
            else { New-WarmRunspace $Roles }
    $runspace = $warm.Runspace
    $runspace.Name = "psa:$Name"
    if ($Cwd -and -not $warm.Restricted) {
        try { [void]$runspace.SessionStateProxy.Path.SetLocation($Cwd) } catch { Write-Log "cwd '$Cwd' not usable: $_" }
    }
    $session = @{
        Name = $Name; Key = $key; Runspace = $runspace; Busy = $false; HandleCount = 0
        NoHandles = $warm.NoHandles
        Queue = [System.Collections.Generic.Queue[object]]::new()
    }
    $script:Sessions[$key] = $session
    return $session
}

function Get-Sha256([string]$Text) {
    $bytes = [System.Security.Cryptography.SHA256]::HashData([System.Text.Encoding]::UTF8.GetBytes($Text))
    return [Convert]::ToHexString($bytes).ToLowerInvariant()
}

# Report what was run to the broker's audit log. Kept until the control channel
# is back if the broker is away.
function Send-Audit($Record) {
    if ($script:Control) { Send-Control $Record; return }
    if ($script:AuditBacklog.Count -lt 5000) { $script:AuditBacklog.Enqueue($Record) }
}

# One audit record per request, whether it ran, failed, or was turned away.
function Send-RunAudit($Channel, [string]$SessionName, $Request, [bool]$Ok, [string]$Outcome, [int]$Ms, [int]$Rows) {
    Send-Audit ([ordered]@{
            op = 'audit'; chan = $Channel.Id; endpoint = $Channel.Endpoint; caller = $Channel.Caller
            session = $SessionName; script_sha256 = (Get-Sha256 ([string]$Request.script))
            script_len = ([string]$Request.script).Length; ok = $Ok; outcome = $Outcome; ms = $Ms; rows = $Rows
        })
}

function Remove-Session($Session, [string]$Reason) {
    $script:Sessions.Remove($Session.Key)
    while ($Session.Queue.Count -gt 0) {
        $queued = $Session.Queue.Dequeue()
        Send-Result $queued.Channel (New-Result $queued.Request.id $false '' @($Reason))
    }
    try { [void]$Session.Runspace.CloseAsync() } catch { }
}

function Start-Next($Session) {
    while (-not $Session.Busy -and $Session.Queue.Count -gt 0) {
        $item = $Session.Queue.Dequeue()
        $request = $item.Request
        try {
            if ($Session.NoHandles) {
                # A no-language runspace accepts commands, not script text. Turn the
                # text into commands here, the way a remoting client does: that only
                # succeeds for one pipeline of commands with constant arguments, and
                # nothing in the text is executed by the conversion.
                try { $shell = [scriptblock]::Create([string]$request.script).GetPowerShell() }
                catch {
                    throw [System.InvalidOperationException]::new(
                        'NotAllowed: this endpoint accepts only commands with constant arguments; no variables, expressions or script blocks')
                }
                $shell.Runspace = $Session.Runspace
            }
            else {
                $shell = [powershell]::Create()
                $shell.Runspace = $Session.Runspace
                [void]$shell.AddScript([string]$request.script)
            }
            $in = [System.Management.Automation.PSDataCollection[psobject]]::new()
            $in.Complete()
            $out = [System.Management.Automation.PSDataCollection[psobject]]::new()
            $task = $shell.InvokeAsync($in, $out)
        }
        catch {
            $lines = if ("$($_.Exception.Message)" -like 'NotAllowed:*') { @("$($_.Exception.Message)") } else { Format-ErrorLine $_ }
            Send-Result $item.Channel (New-Result $request.id $false '' $lines)
            Send-RunAudit $item.Channel $Session.Name $request $false 'refused' 0 0
            continue
        }
        $timeout = if ($request.timeout_ms -gt 0) { [int]$request.timeout_ms } else { $DefaultTimeoutMs }
        $key = "$($item.Channel.Id)/$($request.id)"
        $script:Running[$key] = @{
            Key = $key; Request = $request; Channel = $item.Channel; Session = $Session
            Shell = $shell; Task = $task; Out = $out
            Timeout = $timeout; State = 'running'; StopAt = $null
            Deadline = [datetime]::UtcNow.AddMilliseconds($timeout)
            Watch = [System.Diagnostics.Stopwatch]::StartNew()
        }
        $Session.Busy = $true
    }
}

function Complete-Run($Run, [bool]$Abandon) {
    $request = $Run.Request
    $session = $Run.Session
    $shell = $Run.Shell
    $script:Running.Remove($Run.Key)

    $errors = [System.Collections.Generic.List[string]]::new()
    $converted = Convert-FormatRecords @($Run.Out.ReadAll())
    $items = @($converted.Items)
    foreach ($e in @($shell.Streams.Error)) { foreach ($l in @(Format-ErrorLine $e)) { $errors.Add($l) } }
    if ($Run.State -eq 'timeout') { $errors.Add("Timeout: the script ran longer than $($Run.Timeout) ms and was stopped") }
    elseif ($Run.State -eq 'cancelled') { $errors.Add('Cancelled: the request was cancelled') }
    elseif ($Run.Task.IsFaulted) { foreach ($l in @(Format-ErrorLine $Run.Task.Exception.InnerException)) { $errors.Add($l) } }

    $warnings = @($shell.Streams.Warning | ForEach-Object { "$($_.Message)" } | Select-Object -Unique)
    $hostLines = @($shell.Streams.Information | ForEach-Object { "$($_.MessageData)" })

    $maxRows = if ($null -ne $request.max_rows) { [int]$request.max_rows } else { $DefaultMaxRows }
    $asObjects = [bool]$request.objects
    $asCsv = [bool]$request.csv -and -not $asObjects
    $shaped = if ($asObjects) { Format-ObjectDocument $items $maxRows }
              elseif ($asCsv) { Format-Csv $items $maxRows }
              else { Format-Compact $items $maxRows }
    $output = $shaped.Text
    if (-not $asObjects -and -not $asCsv -and $hostLines.Count -gt 0) {
        $output = (@($output) + $hostLines).Where({ $_ -ne '' }) -join "`n"
    }

    $handle = $null
    if ($items.Count -gt 0 -and -not $Abandon -and -not $session.NoHandles -and "$($session.Runspace.RunspaceAvailability)" -eq 'Available') {
        $session.HandleCount++
        $handle = "r$($session.HandleCount)"
        $session.Runspace.SessionStateProxy.SetVariable($handle, $items)
        $expired = $session.HandleCount - $KeepHandles
        if ($expired -gt 0) { $session.Runspace.SessionStateProxy.PSVariable.Remove("r$expired") }
    }
    if ($asObjects) {
        # One line of JSON: what kind of output it is, how much of it is here, where
        # the rest is, then the output itself.
        $doc = [ordered]@{ kind = $shaped.Doc.kind; count = $items.Count; shown = $shaped.Shown }
        if ($handle) { $doc.handle = $handle }
        foreach ($name in $shaped.Doc.Keys) { if ($name -ne 'kind') { $doc[$name] = $shaped.Doc[$name] } }
        if ($hostLines.Count -gt 0) { $doc.host = @($hostLines) }
        $output = ConvertTo-Json -InputObject $doc -Compress -Depth 8
    }
    elseif ($asCsv) {
        # The output stays pure CSV. The caller has `rows`, `shown` and `handle` to
        # say what was cut, and Write-Host lines travel beside the output.
    }
    elseif ($shaped.Shown -lt $items.Count) {
        $footer = "# $($shaped.Shown) of $($items.Count) rows"
        if ($handle) { $footer += "; all rows in `$$handle" }
        $output = if ($output) { "$output`n$footer" } else { $footer }
    }

    $result = New-Result $request.id ($errors.Count -eq 0) $output $errors
    $result.warnings = $warnings
    if ($asCsv -and $hostLines.Count -gt 0) { $result.host = @($hostLines) }
    $result.rows = $items.Count
    $result.shown = $shaped.Shown
    $result.handle = $handle
    $result.ms = [int]$Run.Watch.ElapsedMilliseconds
    $result.timed_out = ($Run.State -eq 'timeout')
    Send-Result $Run.Channel $result
    $outcome = if ($Run.State -ne 'running') { $Run.State } elseif ($result.ok) { 'completed' } else { 'failed' }
    Send-RunAudit $Run.Channel $session.Name $request $result.ok $outcome $result.ms $result.rows

    if ($Abandon) {
        # The script ignored the stop request. Its runspace cannot be trusted again.
        Remove-Session $session "SessionLost: session '$($session.Name)' was discarded after a script would not stop"
        return
    }
    $shell.Dispose()
    $session.Busy = $false
    Start-Next $session
}

function Invoke-Request($Channel, $Request) {
    $script:LastActive = [datetime]::UtcNow
    switch ([string]$Request.op) {
        'run' {
            $name = if ($Request.session) { [string]$Request.session } else { 'default' }
            try { $session = Get-Session $name ([string]$Request.cwd) $Channel.Roles }
            catch {
                Send-Result $Channel (New-Result $Request.id $false '' (Format-ErrorLine $_))
                Send-RunAudit $Channel $name $Request $false 'refused' 0 0
                return
            }
            if (-not $session) {
                Send-Result $Channel (New-Result $Request.id $false '' @(
                        "TooManySessions: this endpoint allows $MaxSessions sessions; close one first"))
                Send-RunAudit $Channel $name $Request $false 'refused' 0 0
                return
            }
            $session.Queue.Enqueue(@{ Channel = $Channel; Request = $Request })
            Start-Next $session
        }
        'cancel' {
            $key = "$($Channel.Id)/$($Request.id)"
            if ($script:Running.ContainsKey($key)) {
                $run = $script:Running[$key]
                if ($run.State -eq 'running') {
                    $run.State = 'cancelled'
                    $run.StopAt = [datetime]::UtcNow
                    [void]$run.Shell.BeginStop($null, $null)
                }
            }
            else {
                foreach ($session in @($script:Sessions.Values)) {
                    $kept = [System.Collections.Generic.Queue[object]]::new()
                    while ($session.Queue.Count -gt 0) {
                        $queued = $session.Queue.Dequeue()
                        if ($queued.Channel.Id -eq $Channel.Id -and [string]$queued.Request.id -eq [string]$Request.id) {
                            Send-Result $Channel (New-Result $queued.Request.id $false '' @('Cancelled: the request was cancelled'))
                        }
                        else { $kept.Enqueue($queued) }
                    }
                    $session.Queue = $kept
                }
            }
        }
        'close' {
            $shown = [string]$Request.session
            $name = Get-SessionKey $shown $Channel.Roles
            if (-not $script:Sessions.ContainsKey($name)) {
                Send-Result $Channel (New-Result $Request.id $false '' @("NotFound: no session named '$shown'"))
            }
            elseif ($script:Sessions[$name].Busy) {
                Send-Result $Channel (New-Result $Request.id $false '' @("Busy: session '$shown' is running a script"))
            }
            else {
                Remove-Session $script:Sessions[$name] "SessionClosed: session '$shown' was closed"
                Send-Result $Channel (New-Result $Request.id $true "closed $shown" @())
            }
        }
        'sessions' {
            $lines = foreach ($session in ($script:Sessions.Values | Sort-Object { $_.Name })) {
                $state = if ($session.Busy) { 'busy' } else { 'idle' }
                "$($session.Name)`t$state`t$($session.Queue.Count) queued"
            }
            Send-Result $Channel (New-Result $Request.id $true (@($lines) -join "`n") @())
        }
        default {
            if ($null -ne $Request.id) {
                Send-Result $Channel (New-Result $Request.id $false '' @("BadRequest: unknown op '$($Request.op)'"))
            }
        }
    }
}

# A message from the broker. Returns $true when the worker should exit.
function Invoke-Control($Message) {
    $id = [long]$Message.chan
    switch ([string]$Message.op) {
        'worker' {
            if ($Message.ok) {
                Write-Log 'control channel established'
                while ($script:AuditBacklog.Count -gt 0) { Send-Control $script:AuditBacklog.Dequeue() }
            }
            else {
                Write-Log "the broker refused this worker: $($Message.error)"
                $script:Rejected = $true
                Disconnect-Control
            }
        }
        'attach' {
            # Two pipe handles the broker duplicated into this process.
            if ($script:Channels.ContainsKey($id)) {
                # Never let a new channel displace a live one. Leaving it unacknowledged
                # makes the broker refuse the caller.
                Write-Log "refused channel ${id}: that number is already in use"
                return $false
            }
            $inHandle = [Microsoft.Win32.SafeHandles.SafeFileHandle]::new([IntPtr]::new([long]$Message.in), $true)
            $outHandle = [Microsoft.Win32.SafeHandles.SafeFileHandle]::new([IntPtr]::new([long]$Message.out), $true)
            $inStream = [System.IO.FileStream]::new($inHandle, [System.IO.FileAccess]::Read, 1, $false)
            $outStream = [System.IO.FileStream]::new($outHandle, [System.IO.FileAccess]::Write, 1, $false)
            $channel = @{
                Id = $id; Kind = 'direct'; Streams = @($inStream, $outStream)
                Caller = [string]$Message.caller; Endpoint = [string]$Message.endpoint; Roles = [string[]]@($Message.roles)
                Reader = [System.IO.StreamReader]::new($inStream, $script:Utf8, $false, 65536, $true)
                Writer = New-Writer $outStream
            }
            $channel.ReadTask = $channel.Reader.ReadLineAsync()
            $script:Channels[$id] = $channel
            Send-Control ([ordered]@{ op = 'attached'; chan = $id })
        }
        'open' {
            if ($script:Channels.ContainsKey($id)) {
                Write-Log "refused channel ${id}: that number is already in use"
                return $false
            }
            $script:Channels[$id] = @{
                Id = $id; Kind = 'relay'; Streams = @()
                Caller = [string]$Message.caller; Endpoint = [string]$Message.endpoint; Roles = [string[]]@($Message.roles)
            }
            Send-Control ([ordered]@{ op = 'attached'; chan = $id })
        }
        'data' {
            if ($script:Channels.ContainsKey($id)) { Invoke-Request $script:Channels[$id] $Message.frame }
        }
        'close_chan' {
            if ($script:Channels.ContainsKey($id)) { Close-Channel $script:Channels[$id] }
        }
        'exit' { return $true }
    }
    return $false
}

# --- Dispatcher -------------------------------------------------------------------

Write-Log "started, PowerShell $($PSVersionTable.PSVersion)"
$lastConnectTry = [datetime]::MinValue
$exitReason = $null

while (-not $exitReason) {
    $now = [datetime]::UtcNow

    if (-not $script:Control -and -not $script:Rejected -and ($now - $lastConnectTry).TotalMilliseconds -ge 1000) {
        $lastConnectTry = $now
        try { $script:Control = Connect-Control 300 } catch { $script:Control = $null }
    }

    $waitOn = [System.Collections.Generic.List[System.Threading.Tasks.Task]]::new()
    if ($script:Control) { $waitOn.Add($script:Control.ReadTask) }
    foreach ($channel in $script:Channels.Values) { if ($channel.Kind -eq 'direct') { $waitOn.Add($channel.ReadTask) } }
    foreach ($run in $script:Running.Values) { $waitOn.Add($run.Task) }
    $pollMs = if ($script:Running.Count -gt 0) { 200 } elseif ($null -ne $script:PoolKey -and $script:Pool.Count -lt $WarmRunspaces) { 20 } else { 1000 }
    if ($waitOn.Count -gt 0) { [void][System.Threading.Tasks.Task]::WaitAny($waitOn.ToArray(), $pollMs) }
    else { Start-Sleep -Milliseconds $pollMs }

    if ($script:Control -and $script:Control.ReadTask.IsCompleted) {
        $line = $null
        try { $line = $script:Control.ReadTask.GetAwaiter().GetResult() } catch { $line = $null }
        if ($null -eq $line) {
            Write-Log 'control channel lost'
            Disconnect-Control
        }
        else {
            $script:Control.ReadTask = $script:Control.Reader.ReadLineAsync()
            if ($line.Trim()) {
                try { if (Invoke-Control ($line | ConvertFrom-Json)) { $exitReason = 'the broker asked for exit' } }
                catch { Write-Log "bad control message: $_" }
            }
        }
    }

    foreach ($channel in @($script:Channels.Values)) {
        if ($channel.Kind -ne 'direct' -or -not $channel.ReadTask.IsCompleted) { continue }
        $line = $null
        try { $line = $channel.ReadTask.GetAwaiter().GetResult() } catch { $line = $null }
        if ($null -eq $line) { Close-Channel $channel; continue }
        $channel.ReadTask = $channel.Reader.ReadLineAsync()
        if ($line.Trim()) {
            try { Invoke-Request $channel ($line | ConvertFrom-Json) }
            catch { Write-Log "bad request on channel $($channel.Id): $_" }
        }
    }

    $now = [datetime]::UtcNow
    foreach ($run in @($script:Running.Values)) {
        try {
            if ($run.Task.IsCompleted) { Complete-Run $run $false }
            elseif ($run.State -eq 'running' -and $now -gt $run.Deadline) {
                $run.State = 'timeout'
                $run.StopAt = $now
                [void]$run.Shell.BeginStop($null, $null)
            }
            elseif ($run.State -ne 'running' -and $now -gt $run.StopAt.AddSeconds(5)) { Complete-Run $run $true }
        }
        catch {
            Write-Log "completing request $($run.Key) failed: $_"
            $script:Running.Remove($run.Key)
            Send-Result $run.Channel (New-Result $run.Request.id $false '' @("WorkerError: $_"))
            $run.Session.Busy = $false
            Start-Next $run.Session
        }
    }

    # Build runspaces ahead of demand, one per pass, only while nothing is running.
    if ($null -eq $script:PoolKey -and $script:Channels.Count -gt 0) {
        # The first caller tells us which roles to build constrained runspaces for.
        $script:PoolRoles = @($script:Channels.Values)[0].Roles
        $script:PoolKey = Get-RolesKey $script:PoolRoles
    }
    if ($null -ne $script:PoolKey -and $script:Pool.Count -lt $WarmRunspaces -and $script:Running.Count -eq 0 -and -not $exitReason) {
        try { $script:Pool.Enqueue((New-WarmRunspace $script:PoolRoles)) }
        catch {
            Write-Log "could not pre-create a runspace, so none will be pre-created: $_"
            $WarmRunspaces = 0
        }
    }

    # Lifetime: leave when no request has arrived for a while (an open channel from
    # a connection holder does not count as use), or when the broker is gone for
    # good and no caller is still connected.
    $now = [datetime]::UtcNow
    $quiet = ($script:Running.Count -eq 0)
    if (-not $quiet) { $script:LastActive = $now }
    elseif (($now - $script:LastActive).TotalSeconds -ge $IdleTimeoutSec) { $exitReason = "idle for $IdleTimeoutSec seconds" }
    elseif ($script:Channels.Count -eq 0 -and -not $script:Control) {
        if ($script:Rejected) { $exitReason = 'not recognised by the broker' }
        elseif (($now - $script:ControlLostAt).TotalSeconds -ge $ReconnectGraceSec) { $exitReason = 'no broker to reconnect to' }
    }
}

Write-Log "exiting: $exitReason"
foreach ($session in @($script:Sessions.Values)) { try { $session.Runspace.Close() } catch { } }
