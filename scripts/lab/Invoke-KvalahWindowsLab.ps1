#Requires -Version 7.4
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('Prepare','Probe','WorkerCommand','Collect')][string]$Action,
    [Parameter(Mandatory)][ValidatePattern('^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$')][string]$Run,
    [Parameter(Mandatory)][ValidatePattern('^[A-Za-z0-9][A-Za-z0-9._-]*(@[A-Za-z0-9][A-Za-z0-9._-]*)?$')][string]$SshTarget,
    [ValidatePattern('^[a-f0-9]{40}$')][string]$Revision,
    [string]$Bundle,
    [ValidateSet('cpu','cuda')][string]$Backend = 'cuda',
    [ValidateSet('broadcast','unicast')][string]$DiscoveryMode = 'broadcast',
    [ValidateRange(1024,65535)][int]$DiscoveryPort = 48473,
    [ValidateCount(2,2)][ValidateRange(1024,65535)][int[]]$PeerPorts,
    [string]$WorkerAddress,
    [string]$CoordinatorAddress,
    [string]$OutputDirectory,
    [ValidatePattern('^[A-Za-z0-9][A-Za-z0-9_.-]*\.json$')][string]$Report = 'worker.json'
)

$ErrorActionPreference = 'Stop'
$relative = "Developer/kvalah-rust-lab/$Run"
$options = @('-o','BatchMode=yes','-o','StrictHostKeyChecking=yes','-o','IPQoS=none','-o','ConnectTimeout=8','-o','ConnectionAttempts=2',
    '-o','ServerAliveInterval=10','-o','ServerAliveCountMax=3')
$header = @'
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$developer = Join-Path $env:USERPROFILE 'Developer'
$root = Join-Path $developer 'kvalah-rust-lab'
$stage = Join-Path $root 'LAB_RUN'
foreach ($path in @($developer, $root, $stage)) {
    if ((Test-Path -LiteralPath $path) -and ((Get-Item -LiteralPath $path).Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw 'Lab path uses a reparse point'
    }
}
'@

function New-RemoteCommand([string]$Body) {
    $script = $header.Replace('LAB_RUN', $Run) + "`n" + $Body
    $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($script))
    return "powershell.exe -NoLogo -NoProfile -NonInteractive -EncodedCommand $encoded"
}

function Invoke-Remote([string]$Body) {
    & ssh @options $SshTarget (New-RemoteCommand $Body)
    if ($LASTEXITCODE -ne 0) { throw "Windows lab operation failed with exit code $LASTEXITCODE." }
}

function Assert-LabIpv4([string]$Address) {
    $parsed = [Net.IPAddress]::Parse($Address)
    $octets = $parsed.GetAddressBytes()
    if ($octets.Length -ne 4 -or -not ($octets[0] -eq 10 -or ($octets[0] -eq 172 -and $octets[1] -in (16..31)) -or
            ($octets[0] -eq 192 -and $octets[1] -eq 168))) { throw 'Expected a private IPv4 lab address' }
    return $parsed.ToString()
}

switch ($Action) {
    'Prepare' {
        if (!$Bundle -or !$Revision) { throw 'Prepare requires Bundle and Revision' }
        $file = (Resolve-Path -LiteralPath $Bundle).Path
        $sha = (Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash.ToLowerInvariant()
        Invoke-Remote @'
if (Test-Path -LiteralPath $stage) { throw 'Choose a fresh lab run' }
New-Item -Path $stage -ItemType Directory -Force | Out-Null
'@
        & scp @options $file "${SshTarget}:$relative/lab.zip"
        if ($LASTEXITCODE -ne 0) { throw 'Verified lab bundle transfer failed' }
        $verify = @'
$archive = Join-Path $stage 'lab.zip'
if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant() -ne 'BUNDLE_SHA') { throw 'Lab bundle SHA-256 mismatch' }
Add-Type -AssemblyName System.IO.Compression.FileSystem
$zip = [IO.Compression.ZipFile]::OpenRead($archive)
try {
    $seen = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    foreach ($item in $zip.Entries) {
        $name = $item.FullName.Replace('\','/').TrimEnd('/')
        if (!$name -or !$seen.Add($name) -or $name.StartsWith('/') -or $name.Contains(':') -or
            ($name.Split('/') -contains '..') -or ($name.Split('/') -contains '.') -or
            (($item.ExternalAttributes -shr 16) -band 0xf000) -eq 0xa000) { throw 'Unsafe lab ZIP entry' }
    }
} finally { $zip.Dispose() }
$payload = Join-Path $stage 'payload'
[IO.Compression.ZipFile]::ExtractToDirectory($archive, $payload)
if ((Get-Content -LiteralPath (Join-Path $payload 'source-revision.txt') -Raw).Trim() -ne 'SOURCE_SHA') { throw 'Unexpected source revision' }
New-Item -Path (Join-Path $stage 'report') -ItemType Directory | Out-Null
'Verified bundle BUNDLE_SHA from SOURCE_SHA'
'@
        Invoke-Remote $verify.Replace('BUNDLE_SHA', $sha).Replace('SOURCE_SHA', $Revision)
    }
    'Probe' {
        $probe = @'
$engine = Join-Path $stage 'payload/engines/ENGINE'
& (Join-Path $engine 'llama-server.exe') --list-devices
exit $LASTEXITCODE
'@
        Invoke-Remote $probe.Replace('ENGINE', $Backend)
    }
    'WorkerCommand' {
        $mine = Assert-LabIpv4 $WorkerAddress
        $peer = Assert-LabIpv4 $CoordinatorAddress
        if ($mine -eq $peer) { throw 'Worker and Coordinator must use distinct physical addresses' }
        if ($PeerPorts -and $PeerPorts[0] -eq $PeerPorts[1]) { throw 'Lab peer ports must differ' }
        $worker = @'
$payload = Join-Path $stage 'payload'
& node.exe (Join-Path $payload 'source/rust/tests/rust07final/physical-lan.mjs') worker (Join-Path $payload 'bin/kvalah-desktop.exe') (Join-Path $payload 'engines/ENGINE') 'ENGINE' 'WORKER_IP' 'COORDINATOR_IP' 'DISCOVERY_PORT' 'DISCOVERY_MODE' (Join-Path $stage 'report/REPORT_NAME') PEER_PORTS
exit $LASTEXITCODE
'@
        $worker = $worker.Replace('ENGINE',$Backend).Replace('WORKER_IP',$mine).Replace('COORDINATOR_IP',$peer).
            Replace('DISCOVERY_PORT',[string]$DiscoveryPort).Replace('DISCOVERY_MODE',$DiscoveryMode).
            Replace('REPORT_NAME',$Report).Replace('PEER_PORTS',($PeerPorts -join ' '))
        New-RemoteCommand $worker
    }
    'Collect' {
        if (!$OutputDirectory) { throw 'Collect requires OutputDirectory' }
        $sha = (Invoke-Remote "(Get-FileHash -LiteralPath (Join-Path `$stage 'report/$Report') -Algorithm SHA256).Hash.ToLowerInvariant()").Trim()
        if ($sha -notmatch '^[0-9a-f]{64}$') { throw 'Remote report SHA-256 missing' }
        $folder = (New-Item -Path $OutputDirectory -ItemType Directory -Force).FullName
        $local = Join-Path $folder $Report
        & scp @options "${SshTarget}:$relative/report/$Report" $local
        if ($LASTEXITCODE -ne 0 -or (Get-FileHash -LiteralPath $local -Algorithm SHA256).Hash.ToLowerInvariant() -ne $sha) {
            throw 'Report transfer checksum mismatch'
        }
        "Verified $Report $sha"
    }
}
