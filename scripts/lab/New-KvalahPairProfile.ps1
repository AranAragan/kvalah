#Requires -Version 5.1
# Explicit single-user Windows preview. This script never starts a listener or transfers a key.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Profile,
    [Parameter(Mandatory)][ValidateSet('Identity','Enroll','Revoke')][string]$Action,
    [ValidateSet('Coordinator','Worker')][string]$Role,
    [ValidateSet('train','parallel','single','quality','local-quality','generate','diagnostic','diagnostic-3b','sample-3b','isolate-3b','reason','bulk','cohort-1','cohort-2','cohort-3')][string]$Task,
    [switch]$AppleSuffix,
    [string[]]$Members, [string]$ThirdEndpoint,
    [string]$PeerPin, [string]$Endpoint, [string]$WorkerIPv4, [switch]$Rendezvous,
    [string]$Python, [string]$Model, [string]$GpuUuid, [string]$Experiment,
    [ValidateRange(39017,39019)][int]$Seed=39017,
    [ValidateRange(1,64)][int]$Limit=32,
    [ValidateRange(1,1000000)][int]$LayerUs=500,
    [string]$Prompt='List five capitals of Europe, one per line.'
)
Set-StrictMode -Version Latest
$ErrorActionPreference='Stop'
if ($Profile -notmatch '^[a-zA-Z]:[\\/]') { throw 'Choose an absolute, new local profile outside the checkout.' }
$dir=[IO.Path]::GetFullPath($Profile)
$marker=Join-Path $dir '.kvalah-desktop-lab'
$utf8=New-Object Text.UTF8Encoding($false)
$leaf=Join-Path $dir 'leaf.der'
$key=Join-Path $dir 'key.der'
if ($Action -eq 'Identity') {
    if (Test-Path -LiteralPath $dir) { throw 'Existing profile. Refusing to overwrite.' }
    New-Item -ItemType Directory -Path $dir | Out-Null
    $me=[Security.Principal.WindowsIdentity]::GetCurrent().Name
    & icacls.exe $dir /inheritance:r /grant:r ("{0}:(OI)(CI)F" -f $me) | Out-Null
    if ($LASTEXITCODE) { throw 'Private ACL required.' }
    $params=[Security.Cryptography.CngKeyCreationParameters]::new()
    $params.ExportPolicy=[Security.Cryptography.CngExportPolicies]::AllowPlaintextExport
    $kp=[Security.Cryptography.CngKey]::Create([Security.Cryptography.CngAlgorithm]::ECDsaP256,$null,$params)
    $signer=[Security.Cryptography.ECDsaCng]::new($kp)
    try {
        $request=[Security.Cryptography.X509Certificates.CertificateRequest]::new(
            'CN=Kvalah-isolated-preview',$signer,[Security.Cryptography.HashAlgorithmName]::SHA256)
        $cert=$request.CreateSelfSigned([DateTimeOffset]::UtcNow.AddMinutes(-5),[DateTimeOffset]::UtcNow.AddDays(7))
        try {
            [IO.File]::WriteAllBytes($key,$kp.Export([Security.Cryptography.CngKeyBlobFormat]::Pkcs8PrivateBlob))
            [IO.File]::WriteAllBytes($leaf,$cert.RawData)
            [IO.File]::WriteAllText($marker,'kvalah-desktop-lab/1',$utf8)
        } finally { $cert.Dispose() }
    } finally { $signer.Dispose(); $kp.Dispose() }
    (Get-FileHash -LiteralPath $leaf).Hash.ToLowerInvariant()
    return
}
if ([IO.File]::ReadAllText($marker) -cne 'kvalah-desktop-lab/1') { throw 'Missing private profile marker.' }
if ($Action -eq 'Revoke') {
    [IO.File]::Open((Join-Path $dir 'revoked'),[IO.FileMode]::CreateNew).Dispose()
    return
}
$config=Join-Path $dir 'pair.json'
if ((Test-Path -LiteralPath $config) -or (Test-Path -LiteralPath (Join-Path $dir 'revoked'))) { throw 'Use a fresh identity.' }
$cohort = $Task -like 'cohort-*'
if ($cohort) {
    $count = [int]$Task.Substring(7)
    if (!$PSBoundParameters.ContainsKey('Limit')) { $Limit=3 }
    if ($Seed+$Limit -gt 39020 -or !$Members -or $Members.Count -ne $count -or
        ($Members | Sort-Object -Unique | Measure-Object).Count -ne $count) {
        throw 'Choose one to three seeds and provide one unique identity per enrolled device.'
    }
    foreach ($member in $Members) {
        if ($member -cnotmatch '^[a-f0-9]{64}$') { throw 'Expected lowercase SHA-256 fingerprints.' }
    }
    $index=if ($Role -eq 'Coordinator') { 0 } else { 1 }
    if ($index -ge $count -or $Members[$index] -cne (Get-FileHash -LiteralPath $leaf).Hash.ToLowerInvariant()) {
        throw 'This identity does not own the selected Windows slot.'
    }
    if ($index -eq 0 -and $count -eq 3) {
        if ($ThirdEndpoint -notmatch '^[.0-9]+:\d{4,5}$') { throw 'Apple Worker endpoint required.' }
    } elseif ($ThirdEndpoint) { throw 'Only the three-device coordinator dials the second Worker.' }
    if ($count -eq 1) {
        if ($Rendezvous -or $PeerPin -or $Endpoint -or $WorkerIPv4) { throw 'Local training has no peer.' }
        $PeerPin=''
        $Endpoint='127.0.0.1:0'
        $WorkerIPv4='127.0.0.1'
    } elseif ($PeerPin -cne $Members[1-$index]) { throw 'Peer must match the enrolled counterpart.' }
} elseif ($Members -or $ThirdEndpoint) { throw 'Roster supplied for a non-cohort task.' }
if (!$Role -or !$Task -or ($Task -ne 'cohort-1' -and $PeerPin -cnotmatch '^[a-f0-9]{64}$') -or $GpuUuid -notmatch '^GPU-[a-f0-9-]{36}$' -or
    $Experiment -notmatch '^[a-z0-9-]{1,48}$' -or ($Task -ne 'cohort-1' -and $Endpoint -notmatch '^[.0-9]+:\d{4,5}$') -or
    !$WorkerIPv4 -or !$Model -or !$Python -or $PeerPin -eq (Get-FileHash -LiteralPath $leaf).Hash) {
    throw 'Explicit pair, device and workload parameters required.'
}
if (!$cohort -and $Seed -ne 39017 -and $Task -notin @('quality','local-quality')) { throw 'Non-default seeds are reserved for the routing trial.' }
if ($AppleSuffix -and ($Rendezvous -or $Role -ne "Coordinator" -or $Task -notin @("diagnostic","diagnostic-3b","sample-3b","generate","isolate-3b"))) {
    throw "Require a direct, explicitly enrolled Apple decoder."
}
$job=@{task=$Task; experiment=$Experiment; seed=$Seed; generation=1; prompt=$Prompt; limit=$Limit}
$enrollment=@{job=$job;apple_suffix=$AppleSuffix.IsPresent;python=(Resolve-Path -LiteralPath $Python).Path;model=(Resolve-Path -LiteralPath $Model).Path;
    coordinator=($Role -eq 'Coordinator');pin=$PeerPin;uuid=$GpuUuid;worker=$WorkerIPv4;endpoint=$Endpoint;
    rendezvous=$Rendezvous.IsPresent;layer_us=$LayerUs}
if ($cohort) {
    $enrollment.members=$Members
    if ($ThirdEndpoint) { $enrollment.third=$ThirdEndpoint }
}
[IO.File]::WriteAllText((Join-Path $dir 'public-job.json'),($job|ConvertTo-Json -Compress),$utf8)
[IO.File]::WriteAllText($config,($enrollment|ConvertTo-Json -Depth 6 -Compress),$utf8)
