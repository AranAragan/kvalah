#Requires -Version 7.4
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('Inspect', 'Prepare', 'Build', 'Test', 'Msrv', 'Bench', 'Metal', 'Mlx', 'MlxTrainingPreflight', 'Lan', 'Collect')][string]$Action,
    [Parameter(Mandatory)][ValidatePattern('^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$')][string]$Run,
    [string]$SshTarget = $env:KVALAH_LAB_SSH_TARGET,
    [string]$RemoteWorkspace = $env:KVALAH_LAB_WORKSPACE,
    [string]$RustBin = $env:KVALAH_LAB_RUST_BIN,
    [string]$NodeBin = $env:KVALAH_LAB_NODE_BIN,
    [string]$Python = $env:KVALAH_LAB_PYTHON,
    [string]$HostName = $env:KVALAH_LAB_SSH_HOSTNAME,
    [string]$HostKeyAlias = $env:KVALAH_LAB_SSH_HOST_KEY_ALIAS,
    [string]$Toolchain = '1.100.1',
    [ValidatePattern('^[0-9a-f]{40}$')][string]$Revision,
    [string]$SourceBundle,
    [string]$EngineArchive,
    [string]$GgufFixture,
    [string]$MlxFixtureDirectory,
    [string]$LocalDesktop,
    [string]$LocalEngine,
    [string]$LocalLanIp,
    [string]$MacLanIp,
    [ValidateRange(1024, 65535)][int]$DiscoveryPort = 48473,
    [ValidateSet('broadcast', 'unicast')][string]$DiscoveryMode = 'broadcast',
    [string]$OutputDirectory
)

$ErrorActionPreference = 'Stop'
$OutputEncoding = [System.Text.UTF8Encoding]::new($false)
if ($SshTarget -notmatch '^[a-zA-Z0-9][a-zA-Z0-9._-]*(@[a-zA-Z0-9][a-zA-Z0-9._-]*)?$') {
    throw 'Set the SSH target to an existing OpenSSH host alias or user@host.'
}
foreach ($value in @($RemoteWorkspace, $RustBin, $NodeBin, $Python)) {
    if ($value -notmatch '^(~/|/)[^\r\n]+$') { throw 'Provide the four remote lab paths as absolute or home-relative paths.' }
}
if ($Toolchain -notmatch '^[a-zA-Z0-9][a-zA-Z0-9._-]*$') { throw 'Invalid Rust toolchain.' }
$connection = @('-o', 'BatchMode=yes', '-o', 'StrictHostKeyChecking=yes', '-o', 'IPQoS=none', '-o', 'ConnectTimeout=8',
    '-o', 'ServerAliveInterval=15', '-o', 'ServerAliveCountMax=3')
foreach ($pair in @(@('HostName', $HostName), @('HostKeyAlias', $HostKeyAlias))) {
    if ($pair[1]) {
        if ($pair[1] -notmatch '^[a-zA-Z0-9][a-zA-Z0-9.:-]*$') { throw "Invalid $($pair[0])." }
        $connection += @('-o', "$($pair[0])=$($pair[1])")
    }
}

function Quote-ShellArgument([string]$Value) {
    $escaped = $Value.Replace("'", "'" + '"' + "'" + '"' + "'")
    return "'$escaped'"
}

function Invoke-Remote([string]$Step, [string]$BundleSha = '') {
    $remoteArgs = @($Step, $RemoteWorkspace, $Run, $RustBin, $NodeBin, $Python, $Toolchain, $Revision, $BundleSha)
    $quoted = ($remoteArgs | ForEach-Object { Quote-ShellArgument $_ }) -join ' '
    $scriptBody = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'mac-lab.sh')).Replace("`r`n", "`n")
    $scriptBody | & ssh @connection $SshTarget "bash -s -- $quoted"
    if ($LASTEXITCODE -ne 0) { throw "Mac lab action $Step exited with code $LASTEXITCODE." }
}

$remoteStage = $RemoteWorkspace.TrimEnd('/') + "/rust/target/kvalah-mac-lab/$Run"
$remoteStage = $remoteStage -replace '^~/', ''
function Send-LabFile([string]$File, [string]$Name) {
    $resolved = (Resolve-Path -LiteralPath $File).Path
    & scp @connection $resolved "${SshTarget}:$remoteStage/$Name"
    if ($LASTEXITCODE -ne 0) { throw "SCP upload failed for $Name." }
}

switch ($Action) {
    'Prepare' {
        if (!$Revision) { throw 'Prepare requires a full commit SHA in Revision.' }
        Invoke-Remote 'init'
        $bundleSha = ''
        if ($SourceBundle) {
            $bundleSha = (Get-FileHash -LiteralPath $SourceBundle -Algorithm SHA256).Hash.ToLowerInvariant()
            Send-LabFile $SourceBundle 'source.bundle'
        }
        if ($EngineArchive) { Send-LabFile $EngineArchive 'engine.tar.gz' }
        if ($GgufFixture) { Send-LabFile $GgufFixture 'stories260K.gguf' }
        Invoke-Remote 'prepare' $bundleSha
    }
    'Collect' {
        if (!$OutputDirectory) { throw 'Provide an output directory for evidence.' }
        Invoke-Remote 'collect'
        $folder = (New-Item -ItemType Directory -Path $OutputDirectory -Force).FullName
        foreach ($name in @('results.tar.gz', 'results.tar.gz.sha256')) {
            & scp @connection "${SshTarget}:$remoteStage/$name" (Join-Path $folder $name)
            if ($LASTEXITCODE -ne 0) { throw "SCP download failed for $name." }
        }
        $recorded = ((Get-Content -LiteralPath (Join-Path $folder 'results.tar.gz.sha256') -Raw).Trim() -split '\s+')[0]
        $actual = (Get-FileHash -LiteralPath (Join-Path $folder 'results.tar.gz') -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($recorded -cne $actual) { throw 'Downloaded evidence checksum mismatch.' }
        Write-Output "Verified SHA-256 $actual"
    }
    'MlxTrainingPreflight' {
        if ($MlxFixtureDirectory -notmatch '^(~/|/)[^\r\n]+$') {
            throw 'Provide the independent remote MLX fixture directory under the lab target directory.'
        }
        Invoke-Remote 'mlx-training-preflight' $MlxFixtureDirectory
    }
    'Lan' {
        foreach ($value in @($LocalDesktop, $LocalEngine, $LocalLanIp, $MacLanIp, $GgufFixture, $OutputDirectory)) {
            if (!$value) { throw 'Lan requires the local desktop, CPU engine, both LAN addresses, GGUF fixture, and output directory.' }
        }
        $folder = (New-Item -ItemType Directory -Path $OutputDirectory -Force).FullName
        $output = Join-Path $folder "physical-lan-$DiscoveryMode.json"
        if (Test-Path -LiteralPath $output) { throw 'Choose a fresh output directory for each LAN observation.' }
        $entry = '"$HOME"/' + (Quote-ShellArgument $remoteStage) + '/source/scripts/lab/mac-lab.sh'
        if ($remoteStage.StartsWith('/')) {
            $entry = Quote-ShellArgument "$remoteStage/source/scripts/lab/mac-lab.sh"
        }
        $remoteArgs = @('worker', $RemoteWorkspace, $Run, $RustBin, $NodeBin, $Python, $Toolchain,
            $MacLanIp, $LocalLanIp, "$DiscoveryPort", $DiscoveryMode)
        $quoted = ($remoteArgs | ForEach-Object { Quote-ShellArgument $_ }) -join ' '
        $lanTest = Join-Path $PSScriptRoot '../../rust/tests/rust07final/physical-lan.mjs'
        & node $lanTest host $LocalDesktop $LocalEngine cpu $GgufFixture $LocalLanIp $MacLanIp "$DiscoveryPort" $DiscoveryMode $output ssh @connection $SshTarget "bash $entry $quoted"
        if ($LASTEXITCODE -ne 0) { throw "Physical LAN validation exited with code $LASTEXITCODE." }
    }
    default { Invoke-Remote $Action.ToLowerInvariant() }
}
