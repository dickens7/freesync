#Requires -Version 5.1
<#
.SYNOPSIS
Checks an isolated Windows daemon through authenticated loopback IPC.
.DESCRIPTION
Sharing remains paused throughout. This script never requests clipboard content,
pairs a device, injects input, or touches an existing FreeSync installation. The
daemon can advertise itself through normal LAN discovery. Its native paste hook
starts disabled because the isolated trust store and session list are empty.

Only Process objects created here may be terminated. Process.Kill exercises crash
recovery. It does not test graceful shutdown or normal endpoint removal. Evidence
contains a fresh test identity and an IPC token and must remain private.
.EXAMPLE
.\scripts\check-daemon-lifecycle-windows.ps1 -Daemon .\target\release\freesyncd.exe -Evidence .\dist\lifecycle-windows-check
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidateNotNullOrEmpty()]
    [string]$Daemon,

    [Parameter(Mandatory = $true)]
    [ValidateNotNullOrEmpty()]
    [string]$Evidence
)

Set-StrictMode -Version 2.0
$ErrorActionPreference = 'Stop'

if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
    throw 'This lifecycle check requires Windows.'
}
if (-not (Test-Path -LiteralPath $Daemon -PathType Leaf)) {
    throw 'The specified daemon executable does not exist.'
}
$DaemonPath = (Resolve-Path -LiteralPath $Daemon).ProviderPath
$EvidencePath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Evidence)
if (Test-Path -LiteralPath $EvidencePath) {
    throw 'The evidence path already exists. Choose a new directory.'
}
New-Item -ItemType Directory -Path $EvidencePath -ErrorAction Stop | Out-Null
$ConfigDirectory = Join-Path $EvidencePath 'config'
$RuntimeDirectory = Join-Path $EvidencePath 'runtime'
$LogDirectory = Join-Path $EvidencePath 'logs'
foreach ($directory in @($ConfigDirectory, $RuntimeDirectory, $LogDirectory)) {
    [IO.Directory]::CreateDirectory($directory) | Out-Null
}
$ConfigPath = Join-Path $ConfigDirectory 'config.json'
$EndpointPath = Join-Path $RuntimeDirectory 'freesyncd.endpoint.json'
$LayoutPath = Join-Path $ConfigDirectory 'screen-layout.json'
$Utf8 = [Text.UTF8Encoding]::new($false, $true)
$OwnedProcesses = [Collections.Generic.List[object]]::new()
$Checks = [Collections.Generic.List[object]]::new()

function Assert-LifecycleCondition {
    param([bool]$Condition, [string]$Message)
    if (-not $Condition) { throw $Message }
}

function Write-LifecycleJson {
    param([string]$Path, [object]$Value)
    $json = ConvertTo-Json -InputObject $Value -Depth 20
    [IO.File]::WriteAllText($Path, $json + [Environment]::NewLine, $Utf8)
}

function Get-LifecycleFreePort {
    # The daemon binds all IPv4 interfaces, so reserve against that same address.
    # Another process can win the port after release. Startup must then fail.
    $listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Any, 0)
    try {
        $listener.Start()
        return ([Net.IPEndPoint]$listener.LocalEndpoint).Port
    } finally {
        $listener.Stop()
    }
}

function Start-LifecycleDaemon {
    param([string]$Name)
    $start = [Diagnostics.ProcessStartInfo]::new()
    $start.FileName = $DaemonPath
    $start.WorkingDirectory = $EvidencePath
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    # Set only the child's environment. Never change the calling shell's paths.
    $start.EnvironmentVariables['FREESYNC_CONFIG_DIR'] = $ConfigDirectory
    $start.EnvironmentVariables['FREESYNC_RUNTIME_DIR'] = $RuntimeDirectory
    $start.EnvironmentVariables['FREESYNC_LOG_DIR'] = $LogDirectory
    $process = [Diagnostics.Process]::new()
    $process.StartInfo = $start
    try {
        if (-not $process.Start()) { throw 'The daemon process did not start.' }
    } catch {
        $process.Dispose()
        throw
    }
    $record = [pscustomobject]@{
        Name = $Name
        Process = $process
        ProcessId = $process.Id
        Output = $null
        ErrorOutput = $null
    }
    $OwnedProcesses.Add($record)
    # Drain both pipes immediately to prevent logging from blocking the child.
    $record.Output = $process.StandardOutput.ReadToEndAsync()
    $record.ErrorOutput = $process.StandardError.ReadToEndAsync()
    return $record
}

function Close-LifecycleClient {
    param([object]$Client)
    if ($null -ne $Client) {
        try { $Client.Reader.Dispose() } finally {
            try {
                # A failed write can leave buffered text after the intentional
                # crash. Ignore only a close-time I/O error and close the socket.
                try { $Client.Writer.Dispose() } catch [IO.IOException] { }
            } finally { $Client.Socket.Dispose() }
        }
    }
}

function Invoke-LifecycleRequest {
    param(
        [object]$Client,
        [string]$Kind,
        [object]$Payload = $null
    )
    $request = [ordered]@{ type = $Kind }
    if ($PSBoundParameters.ContainsKey('Payload')) { $request.payload = $Payload }
    $line = ConvertTo-Json -InputObject $request -Depth 12 -Compress
    $Client.Writer.WriteLine($line)
    $Client.Writer.Flush()
    $response = [Text.StringBuilder]::new()
    $deadline = [Diagnostics.Stopwatch]::StartNew()
    while ($response.Length -le (16 * 1024 * 1024)) {
        if ($deadline.ElapsedMilliseconds -ge 5000) {
            throw 'The authenticated IPC response exceeded its time limit.'
        }
        $character = $Client.Reader.Read()
        if ($character -lt 0) { throw 'Authenticated IPC closed unexpectedly.' }
        if ($character -eq 10) {
            return ConvertFrom-Json -InputObject $response.ToString()
        }
        [void]$response.Append([char]$character)
    }
    throw 'The authenticated IPC response exceeded its size limit.'
}

function Open-LifecycleClient {
    $endpoint = ConvertFrom-Json -InputObject ([IO.File]::ReadAllText($EndpointPath, $Utf8))
    # Current daemon IPC binds 127.0.0.1. Never follow a non-loopback endpoint.
    if ([string]$endpoint.address -notmatch '^127\.0\.0\.1:(?<port>[0-9]{1,5})$') {
        throw 'The isolated endpoint is not an IPv4 loopback address.'
    }
    $port = [int]$Matches['port']
    if ($port -lt 1 -or $port -gt 65535 -or [string]::IsNullOrEmpty($endpoint.token)) {
        throw 'The isolated endpoint has invalid connection details.'
    }
    $socket = [Net.Sockets.TcpClient]::new()
    $client = $null
    try {
        $connection = $socket.ConnectAsync('127.0.0.1', $port)
        if (-not $connection.Wait(2000)) { throw 'The loopback IPC connection timed out.' }
        # Framework can expose VoidTaskResult through PowerShell's success stream.
        # Return only the client object from this function.
        $null = $connection.GetAwaiter().GetResult()
        $socket.ReceiveTimeout = 5000
        $socket.SendTimeout = 5000
        $stream = $socket.GetStream()
        $stream.ReadTimeout = 5000
        $stream.WriteTimeout = 5000
        $client = [pscustomobject]@{
            Socket = $socket
            Reader = [IO.StreamReader]::new($stream, $Utf8, $false, 4096, $true)
            Writer = [IO.StreamWriter]::new($stream, $Utf8, 4096, $true)
        }
        $reply = Invoke-LifecycleRequest -Client $client -Kind 'Hello' -Payload @{
            token = [string]$endpoint.token
            client = 'windows-lifecycle-check'
        }
        Assert-LifecycleCondition ($reply.type -ceq 'HelloAck') 'The IPC authentication handshake failed.'
        return $client
    } catch {
        if ($null -ne $client) { Close-LifecycleClient $client } else { $socket.Dispose() }
        throw
    }
}

function Wait-LifecycleDaemon {
    param([object]$Record)
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $lastFailure = 'No isolated endpoint has been published.'
    while ($clock.ElapsedMilliseconds -lt 20000) {
        if ($Record.Process.HasExited) {
            throw ('Daemon exited during startup with code ' + $Record.Process.ExitCode + '.')
        }
        $candidate = $null
        try {
            $candidate = Open-LifecycleClient
            $status = Invoke-LifecycleRequest -Client $candidate -Kind 'GetStatus'
            Assert-LifecycleCondition ($status.type -ceq 'Status') 'GetStatus did not return Status.'
            return $candidate
        } catch {
            $lastFailure = $_.Exception.Message
            if ($null -ne $candidate) { Close-LifecycleClient $candidate }
            Start-Sleep -Milliseconds 100
        }
    }
    throw ('The daemon did not expose authenticated IPC within the startup budget. ' + $lastFailure)
}

function Assert-LifecycleLayout {
    param([object]$Layout, [string]$DeviceId)
    Assert-LifecycleCondition (@($Layout.devices).Count -eq 1) 'The layout must contain exactly the isolated device.'
    $display = $Layout.devices[0]
    Assert-LifecycleCondition (
        $display.device_id -ceq $DeviceId -and $display.x -eq 0 -and $display.y -eq 0 -and
        $display.width -eq 1920 -and $display.height -eq 1080 -and $display.enabled -eq $true
    ) 'The persisted primary-screen layout differs from the accepted layout.'
}

$PairingPort = Get-LifecycleFreePort
do { $SessionPort = Get-LifecycleFreePort } while ($SessionPort -eq $PairingPort)
Write-LifecycleJson -Path $ConfigPath -Value ([ordered]@{
    device_name = 'FreeSync Windows Lifecycle Check'
    pairing_port = $PairingPort
    session_port = $SessionPort
    sharing_paused = $true
})

$Result = [ordered]@{
    passed = $false
    started_utc = [DateTime]::UtcNow.ToString('o')
    daemon = $DaemonPath
    daemon_sha256 = (Get-FileHash -LiteralPath $DaemonPath -Algorithm SHA256).Hash.ToLowerInvariant()
    evidence_directory = $EvidencePath
    scope = 'Isolated native Windows daemon and authenticated loopback IPC, with sharing continuously paused.'
    restrictions = @('no pairing', 'no input injection', 'no clipboard content requests', 'no existing process or configuration changes')
    shutdown = [ordered]@{ mode = 'Process.Kill'; graceful_shutdown_tested = $false; endpoint_cleanup_tested = $false }
    checks = @()
    processes = @()
    failure = $null
}
$Client = $null
$Phase = 'start isolated daemon'
$FailureMessage = $null
$CleanupFailures = [Collections.Generic.List[string]]::new()

try {
    $first = Start-LifecycleDaemon -Name 'first'
    $Client = Wait-LifecycleDaemon -Record $first
    $runtimeReply = Invoke-LifecycleRequest -Client $Client -Kind 'GetRuntimeInfo'
    Assert-LifecycleCondition ($runtimeReply.type -ceq 'RuntimeInfo') 'GetRuntimeInfo did not return RuntimeInfo.'
    $runtime = $runtimeReply.payload.info
    Assert-LifecycleCondition ($runtime.platform -ceq 'windows') 'The daemon did not report Windows.'
    Assert-LifecycleCondition ($runtime.sharing_paused -eq $true) 'Sharing was not restored as paused.'
    Assert-LifecycleCondition (
        $runtime.pairing_port -eq $PairingPort -and $runtime.session_port -eq $SessionPort
    ) 'The runtime ports differ from the isolated configuration.'
    Assert-LifecycleCondition (
        [string]::Equals([IO.Path]::GetFullPath($runtime.log_directory), $LogDirectory, [StringComparison]::OrdinalIgnoreCase)
    ) 'The daemon did not use the isolated log directory.'
    $statusReply = Invoke-LifecycleRequest -Client $Client -Kind 'GetStatus'
    $Identity = [string]$statusReply.payload.device_id
    Assert-LifecycleCondition (-not [string]::IsNullOrEmpty($Identity)) 'The daemon returned an empty device identity.'
    $sessions = Invoke-LifecycleRequest -Client $Client -Kind 'ListSessions'
    Assert-LifecycleCondition (
        $sessions.type -ceq 'Sessions' -and @($sessions.payload.sessions).Count -eq 0
    ) 'The isolated daemon unexpectedly has a data session.'
    $Checks.Add([ordered]@{
        name = 'authenticated IPC reports actual ports, isolated logs, paused sharing and no sessions'
        passed = $true
        pairing_port = $PairingPort
        session_port = $SessionPort
        device_id = $Identity
    })

    $Phase = 'reject duplicate daemon'
    $ownedEndpoint = [Convert]::ToBase64String([IO.File]::ReadAllBytes($EndpointPath))
    $duplicate = Start-LifecycleDaemon -Name 'duplicate'
    Assert-LifecycleCondition ($duplicate.Process.WaitForExit(10000)) 'The duplicate daemon did not exit within ten seconds.'
    Assert-LifecycleCondition ($duplicate.Process.ExitCode -ne 0) 'The duplicate daemon unexpectedly succeeded.'
    Assert-LifecycleCondition (
        [Convert]::ToBase64String([IO.File]::ReadAllBytes($EndpointPath)) -ceq $ownedEndpoint
    ) 'The duplicate daemon changed the active endpoint.'
    $reply = Invoke-LifecycleRequest -Client $Client -Kind 'GetStatus'
    Assert-LifecycleCondition ($reply.type -ceq 'Status') 'The first daemon stopped responding after duplicate startup.'
    $Checks.Add([ordered]@{ name = 'duplicate daemon rejected without replacing the active endpoint'; passed = $true })

    $Phase = 'validate layout persistence and invalid-update protection'
    $display = [ordered]@{ device_id = $Identity; x = 0; y = 0; width = 1920; height = 1080; enabled = $true }
    $layout = @{ devices = @($display) }
    $reply = Invoke-LifecycleRequest -Client $Client -Kind 'SetLayout' -Payload @{ layout = $layout }
    Assert-LifecycleCondition ($reply.type -ceq 'Layout') 'The valid primary-screen layout was rejected.'
    Assert-LifecycleLayout -Layout $reply.payload.layout -DeviceId $Identity
    $savedLayout = [Convert]::ToBase64String([IO.File]::ReadAllBytes($LayoutPath))
    $reply = Invoke-LifecycleRequest -Client $Client -Kind 'SetLayout' -Payload @{ layout = @{ devices = @($display, $display) } }
    Assert-LifecycleCondition ($reply.type -ceq 'Error') 'The duplicate-device layout was accepted.'
    $reply = Invoke-LifecycleRequest -Client $Client -Kind 'GetLayout'
    Assert-LifecycleCondition ($reply.type -ceq 'Layout') 'GetLayout did not return Layout.'
    Assert-LifecycleLayout -Layout $reply.payload.layout -DeviceId $Identity
    Assert-LifecycleCondition (
        [Convert]::ToBase64String([IO.File]::ReadAllBytes($LayoutPath)) -ceq $savedLayout
    ) 'The rejected layout changed the saved layout file.'
    $Checks.Add([ordered]@{ name = 'valid layout saved and invalid update preserves memory and disk'; passed = $true })

    $Phase = 'confirm persistent pause and reject manual connection'
    # Never resume sharing during this check, so polling cannot read clipboard content.
    $reply = Invoke-LifecycleRequest -Client $Client -Kind 'SetSharingPaused' -Payload @{ paused = $true }
    Assert-LifecycleCondition ($reply.type -ceq 'SharingUpdated') 'The explicit paused-state save failed.'
    $savedConfig = ConvertFrom-Json -InputObject ([IO.File]::ReadAllText($ConfigPath, $Utf8))
    Assert-LifecycleCondition ($savedConfig.sharing_paused -eq $true) 'The paused state was not persisted.'
    $reply = Invoke-LifecycleRequest -Client $Client -Kind 'ConnectDevice' -Payload @{ device_id = 'lifecycle-no-peer' }
    $pausedMessage = ConvertFrom-Json -InputObject '"\u5171\u4eab\u5df2\u6682\u505c\uff0c\u8bf7\u5148\u6062\u590d\u5171\u4eab\u518d\u8fde\u63a5\u8bbe\u5907"'
    Assert-LifecycleCondition (
        $reply.type -ceq 'Error' -and $reply.payload.message -ceq $pausedMessage
    ) 'ConnectDevice did not explicitly reject connection while sharing was paused.'
    $Checks.Add([ordered]@{ name = 'paused state saved and ConnectDevice explicitly rejected'; passed = $true })

    $Phase = 'force crash of the owned daemon'
    $crashedEndpoint = ConvertFrom-Json -InputObject ([IO.File]::ReadAllText($EndpointPath, $Utf8))
    $first.Process.Kill()
    Assert-LifecycleCondition ($first.Process.WaitForExit(10000)) 'The owned daemon did not terminate after Process.Kill.'
    $closed = $false
    try { $null = Invoke-LifecycleRequest -Client $Client -Kind 'GetStatus' } catch { $closed = $true }
    Assert-LifecycleCondition $closed 'The killed daemon still responded over IPC.'
    Close-LifecycleClient $Client
    $Client = $null
    Assert-LifecycleCondition ([IO.File]::Exists($EndpointPath)) 'The forced crash did not leave the expected stale endpoint.'
    $Checks.Add([ordered]@{
        name = 'Process.Kill closes IPC and leaves a stale endpoint for crash recovery'
        passed = $true
        graceful_shutdown = $false
    })

    $Phase = 'restart after forced crash'
    $restarted = Start-LifecycleDaemon -Name 'restarted'
    $Client = Wait-LifecycleDaemon -Record $restarted
    $reply = Invoke-LifecycleRequest -Client $Client -Kind 'GetStatus'
    Assert-LifecycleCondition (
        $reply.type -ceq 'Status' -and $reply.payload.device_id -ceq $Identity
    ) 'The device identity did not survive the crash and restart.'
    $reply = Invoke-LifecycleRequest -Client $Client -Kind 'GetLayout'
    Assert-LifecycleCondition ($reply.type -ceq 'Layout') 'The restarted daemon did not return its saved layout.'
    Assert-LifecycleLayout -Layout $reply.payload.layout -DeviceId $Identity
    $reply = Invoke-LifecycleRequest -Client $Client -Kind 'GetRuntimeInfo'
    Assert-LifecycleCondition (
        $reply.type -ceq 'RuntimeInfo' -and $reply.payload.info.sharing_paused -eq $true -and
        $reply.payload.info.pairing_port -eq $PairingPort -and $reply.payload.info.session_port -eq $SessionPort
    ) 'The restarted daemon did not restore paused sharing and configured ports.'
    $reply = Invoke-LifecycleRequest -Client $Client -Kind 'ListSessions'
    Assert-LifecycleCondition (
        $reply.type -ceq 'Sessions' -and @($reply.payload.sessions).Count -eq 0
    ) 'The restarted isolated daemon unexpectedly has a data session.'
    $newEndpoint = ConvertFrom-Json -InputObject ([IO.File]::ReadAllText($EndpointPath, $Utf8))
    Assert-LifecycleCondition (
        $newEndpoint.token -cne $crashedEndpoint.token
    ) 'The restarted daemon reused the stale endpoint token.'
    $Checks.Add([ordered]@{ name = 'restart replaces stale endpoint and restores identity, layout and paused sharing'; passed = $true })
    $Result.passed = $true
} catch {
    $FailureMessage = $_.Exception.Message
    $Result.failure = [ordered]@{ step = $Phase; message = $FailureMessage }
} finally {
    try { Close-LifecycleClient $Client } catch { $CleanupFailures.Add($_.Exception.Message) }
    foreach ($record in $OwnedProcesses) {
        try {
            # Retain and act on the original Process object, never a name or PID search.
            if (-not $record.Process.HasExited) {
                $record.Process.Kill()
                if (-not $record.Process.WaitForExit(10000)) {
                    throw ('Could not terminate owned process ' + $record.Name + '.')
                }
            }
            # Preserve process evidence even if an inherited output handle stays
            # open while a native helper finishes its initial C# compilation.
            $processEvidence = [ordered]@{
                name = $record.Name
                process_id = $record.ProcessId
                exit_code = $record.Process.ExitCode
                output_collected = $false
            }
            $Result.processes += $processEvidence
            # The native worker allows ten seconds to initialize. Give its
            # inherited pipes a bounded fifteen-second total exit/drain budget.
            $pipeClock = [Diagnostics.Stopwatch]::StartNew()
            foreach ($pipe in @(@{ Task = $record.Output; Suffix = 'stdout' }, @{ Task = $record.ErrorOutput; Suffix = 'stderr' })) {
                if ($null -ne $pipe.Task) {
                    $remaining = [Math]::Max(0, 15000 - [int]$pipeClock.ElapsedMilliseconds)
                    if (-not $pipe.Task.Wait($remaining)) {
                        throw ('An owned process ' + $pipe.Suffix + ' pipe did not close within the fifteen-second drain budget.')
                    }
                    [IO.File]::WriteAllText((Join-Path $EvidencePath ($record.Name + '.' + $pipe.Suffix + '.log')), $pipe.Task.GetAwaiter().GetResult(), $Utf8)
                }
            }
            $processEvidence.output_collected = $true
        } catch {
            $CleanupFailures.Add($record.Name + ': ' + $_.Exception.Message)
        } finally {
            $record.Process.Dispose()
        }
    }
    $Result.checks = @($Checks.ToArray())
    $Result.cleanup_failures = @($CleanupFailures.ToArray())
    $Result.completed_utc = [DateTime]::UtcNow.ToString('o')
    if ($CleanupFailures.Count -gt 0) { $Result.passed = $false }
    Write-LifecycleJson -Path (Join-Path $EvidencePath 'summary.json') -Value $Result
}

ConvertTo-Json -InputObject $Result -Depth 20
if (-not $Result.passed) {
    if ($null -ne $FailureMessage) { throw ('Lifecycle check failed. ' + $FailureMessage) }
    throw 'Lifecycle check cleanup failed. See summary.json in the evidence directory.'
}
