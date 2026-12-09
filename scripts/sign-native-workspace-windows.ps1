#Requires -Version 7.2
[CmdletBinding()]
param(
    [ValidateSet('Preflight','Stage','SignUninstaller')]
    [string]$Action = 'Preflight',
    [string]$CandidateZip,
    [string]$CandidateSha256,
    [string]$OutputDirectory,
    [string]$Uninstaller
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not $IsWindows) { throw 'Windows signing host required' }

function Get-SignTool {
    $provided = $env:KVALAH_WINDOWS_SIGNTOOL_PATH
    if ($provided) { return (Get-Item -LiteralPath $provided).FullName }
    $path = Join-Path ([Environment]::GetFolderPath('ProgramFilesX86')) 'Windows Kits/10/bin'
    $sdk = Get-ChildItem -LiteralPath $path -Directory -ErrorAction SilentlyContinue |
        Where-Object Name -Match '^\d+(?:\.\d+){1,3}$' | Sort-Object { [version]$_.Name } -Descending
    foreach ($version in $sdk) {
        $tool = Join-Path $version.FullName 'x64/signtool.exe'
        if (Test-Path -LiteralPath $tool -PathType Leaf) { return $tool }
    }
    throw 'Windows SDK x64 SignTool is required'
}

function Get-Sha256([string]$Path) {
    (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Get-ApprovedCertificate {
    $scope = $env:KVALAH_WINDOWS_CERTIFICATE_SCOPE
    if (-not $scope) { $scope = 'CurrentUser' }
    if ($scope -notin 'CurrentUser','LocalMachine') { throw 'Invalid certificate store scope' }
    $available = @(Get-ChildItem -LiteralPath "Cert:\$scope\My" -CodeSigningCert |
        Where-Object HasPrivateKey)
    if ($available.Count -eq 0) { throw 'No code-signing certificate with a private key in the selected store' }
    if ([string]::IsNullOrWhiteSpace($env:KVALAH_WINDOWS_PUBLISHER) -or
        $env:KVALAH_WINDOWS_CERT_SHA256 -notmatch '^[A-Fa-f0-9]{64}$' -or
        $env:KVALAH_WINDOWS_TRUST_ROOT_SHA256 -notmatch '^[A-Fa-f0-9]{64}$') {
        throw 'Owner-approved publisher, certificate and trust-root SHA-256 are required'
    }
    $matched = @($available | Where-Object {
        $_.Subject -ceq $env:KVALAH_WINDOWS_PUBLISHER -and
        $_.GetCertHashString([Security.Cryptography.HashAlgorithmName]::SHA256) -eq $env:KVALAH_WINDOWS_CERT_SHA256
    })
    if ($matched.Count -ne 1 -or $matched[0].Subject -ceq $matched[0].Issuer) {
        throw 'Expected one approved CA-issued publisher identity'
    }
    $certificate = $matched[0]
    $chain = [Security.Cryptography.X509Certificates.X509Chain]::new()
    try {
        $chain.ChainPolicy.ApplicationPolicy.Add([Security.Cryptography.Oid]::new('1.3.6.1.5.5.7.3.3')) | Out-Null
        $chain.ChainPolicy.RevocationMode = 'Online'
        $chain.ChainPolicy.UrlRetrievalTimeout = [TimeSpan]::FromSeconds(15)
        if (-not $chain.Build($certificate) -or $chain.ChainElements.Count -lt 2) {
            throw 'Certificate chain or revocation validation failed'
        }
        $root = $chain.ChainElements[$chain.ChainElements.Count - 1].Certificate
        if ($root.GetCertHashString([Security.Cryptography.HashAlgorithmName]::SHA256) -ne $env:KVALAH_WINDOWS_TRUST_ROOT_SHA256) {
            throw 'Unexpected certificate trust root'
        }
    } finally { $chain.Dispose() }

    $timestamp = $null
    if (-not [Uri]::TryCreate($env:KVALAH_WINDOWS_TIMESTAMP_URL, [UriKind]::Absolute, [ref]$timestamp) -or
        $timestamp.Scheme -cne 'https' -or $timestamp.UserInfo -or $timestamp.Query -or $timestamp.Fragment) {
        throw 'An approved HTTPS RFC 3161 endpoint without credentials is required'
    }
    @{ Certificate = $certificate; Scope = $scope; Timestamp = $timestamp.AbsoluteUri }
}

function Confirm-Signature([string]$File) {
    & $signTool verify /pa /v /all /tw $File | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "SignTool trust or timestamp check failed: $File" }
    $signature = Get-AuthenticodeSignature -LiteralPath $File
    if ($signature.Status -ne 'Valid' -or $signature.SignatureType -ne 'Authenticode' -or
        -not $signature.TimeStamperCertificate -or
        $signature.SignerCertificate.Subject -cne $identity.Certificate.Subject -or
        $signature.SignerCertificate.GetCertHashString([Security.Cryptography.HashAlgorithmName]::SHA256) -ne $env:KVALAH_WINDOWS_CERT_SHA256) {
        throw "Unexpected publisher, embedded signature or RFC 3161 timestamp: $File"
    }
    [ordered]@{
        sha256 = Get-Sha256 $File
        signature = 'Authenticode'
        status = 'Valid'
        publisher = $signature.SignerCertificate.Subject
        issuer = $signature.SignerCertificate.Issuer
        certificate_sha256 = $signature.SignerCertificate.GetCertHashString([Security.Cryptography.HashAlgorithmName]::SHA256).ToLowerInvariant()
        timestamper = $signature.TimeStamperCertificate.Subject
    }
}

function Set-PublisherSignature([string]$File) {
    $store = @('/s','My')
    if ($identity.Scope -eq 'LocalMachine') { $store += '/sm' }
    & $signTool sign @store /sha1 $identity.Certificate.Thumbprint /fd SHA256 /tr $identity.Timestamp /td SHA256 $File | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "Authenticode signing failed: $File" }
    Confirm-Signature $File
}

function Save-Json($Value, [string]$Path) {
    $Value | ConvertTo-Json -Depth 40 | Set-Content -LiteralPath $Path -Encoding utf8NoBOM
}

function Assert-InstallerPath([string]$Path) {
    if ($Path -match '[$"\x00-\x1f]') { throw 'Path cannot be safely embedded in an NSIS build' }
}

try {
    $signTool = Get-SignTool
    $identity = Get-ApprovedCertificate
} catch {
    [Console]::Error.WriteLine("BLOCKED_EXTERNAL_SIGNING: $($_.Exception.Message)")
    exit 3
}

if ($Action -eq 'Preflight') {
    [pscustomobject]@{
        status = 'LOCAL_SIGNING_CONFIGURATION_PASS'
        signTool = (Get-Item -LiteralPath $signTool).VersionInfo.FileVersion
        certificateStore = $identity.Scope
    } | ConvertTo-Json
    exit 0
}

if ($Action -eq 'SignUninstaller') {
    $proof = $env:KVALAH_NSIS_UNINSTALLER_PROOF
    if (-not $proof -or -not $Uninstaller -or (Test-Path -LiteralPath $proof)) {
        throw 'Uninstaller signing must be invoked once by the reviewed installer staging process'
    }
    $result = Set-PublisherSignature $Uninstaller
    Save-Json $result $proof
    exit 0
}

if ($CandidateSha256 -notmatch '^[a-fA-F0-9]{64}$' -or -not $CandidateZip -or -not $OutputDirectory) {
    throw 'Stage requires a reviewed candidate ZIP, its SHA-256, and a new output directory'
}
$manifestAudit = Join-Path $PSScriptRoot 'audit-native-workspace-package.py'
$python = (Get-Command python -CommandType Application).Source
$nsisPath = $env:KVALAH_MAKENSIS_PATH
if (-not $nsisPath) { $nsisPath = (Get-Command makensis -CommandType Application).Source }
$nsisVersion = (& $nsisPath /VERSION) -join ''
if ($LASTEXITCODE -ne 0 -or $nsisVersion -notmatch '^v?(\d+\.\d+)' -or [version]$Matches[1] -lt [version]'3.08') {
    throw 'NSIS 3.08 or later is required for uninstaller signing'
}

$output = [IO.Path]::GetFullPath($OutputDirectory)
if (Test-Path -LiteralPath $output) { throw 'Signing requires a new output directory' }
Assert-InstallerPath $output
New-Item -ItemType Directory -Path $output | Out-Null
$approved = Join-Path $output 'approved-candidate.zip'
Copy-Item -LiteralPath $CandidateZip -Destination $approved
$unsigned = Join-Path $output 'unsigned-input.json'
& $python $manifestAudit $approved --target win-x64 --expected-sha256 $CandidateSha256 --require-complete --report $unsigned
if ($LASTEXITCODE -ne 0) { throw 'Candidate integrity or mandatory notice verification failed' }
$record = Get-Content -LiteralPath $unsigned -Raw | ConvertFrom-Json -AsHashtable
$payload = Join-Path $output 'payload'
Expand-Archive -LiteralPath $approved -DestinationPath $payload
$manifest = Join-Path $payload 'BUILD-MANIFEST.json'
$inner = Get-Content -LiteralPath $manifest -Raw | ConvertFrom-Json -AsHashtable
$signed = [ordered]@{}
$installed = [System.Collections.Generic.List[string]]::new()
$removed = [System.Collections.Generic.List[string]]::new()
$directories = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
foreach ($relative in ($record.files.Keys | Sort-Object)) {
    $member = $relative.Replace('/','\')
    Assert-InstallerPath $member
    $path = Join-Path $payload $member
    if ((Get-Sha256 $path) -ne $record.files[$relative]) { throw "Extracted payload differs: $relative" }
    $stream = [IO.File]::OpenRead($path)
    try { $header = $stream.ReadByte() -eq 0x4D -and $stream.ReadByte() -eq 0x5A } finally { $stream.Dispose() }
    if ($header -or $relative -match '\.(exe|dll|ocx|sys|cpl|scr|msi)$') {
        $signed[$relative] = Set-PublisherSignature $path
    }
    $directory = Split-Path -Parent $member
    $installed.Add(('SetOutPath "$INSTDIR\{0}"' -f $directory))
    $installed.Add(('File "{0}"' -f $path))
    $removed.Add(('Delete "$INSTDIR\{0}"' -f $member))
    while ($directory) {
        [void]$directories.Add($directory)
        $directory = Split-Path -Parent $directory
    }
}
foreach ($binary in 'Kvalah.exe','kvalah-desktop.exe') {
    if (-not $signed.Contains($binary)) { throw "Missing signed executable: $binary" }
    if ((Get-Item -LiteralPath (Join-Path $payload $binary)).VersionInfo.ProductVersion -ne '0.10.0') {
        throw "Unexpected native product version: $binary"
    }
}
foreach ($directory in ($directories | Sort-Object Length -Descending)) {
    $removed.Add(('RMDir "$INSTDIR\{0}"' -f $directory))
}
foreach ($binary in $signed.Keys) { $inner.files[$binary] = $signed[$binary].sha256 }
$inner.signature = 'authenticode_signed_candidate'
$inner.publisher = $identity.Certificate.Subject
Save-Json $inner $manifest

$install = Join-Path $output 'install.nsh'
$remove = Join-Path $output 'remove.nsh'
$installed | Set-Content -LiteralPath $install -Encoding utf8BOM
$removed | Set-Content -LiteralPath $remove -Encoding utf8BOM
$installer = Join-Path $output 'kvalah-0.10.0-signed-candidate-win-x64-setup.exe'
$installerSource = Join-Path $PSScriptRoot '../packaging/native-workspace-installer.nsi'
$pwsh = Join-Path $PSHOME 'pwsh.exe'
foreach ($path in $PSScriptRoot, $PSCommandPath, $pwsh) { Assert-InstallerPath $path }
$previousProof = $env:KVALAH_NSIS_UNINSTALLER_PROOF
$proofPath = Join-Path $output 'signed-uninstaller.json'
$env:KVALAH_NSIS_UNINSTALLER_PROOF = $proofPath
try {
    $options = @(
        "/DKVALAH_OUTPUT=$installer", "/DKVALAH_LICENSE=$(Join-Path $payload 'LICENSE')",
        "/DKVALAH_INSTALL=$install", "/DKVALAH_REMOVE=$remove",
        "/DKVALAH_SIGNER=$PSCommandPath", "/DKVALAH_PWSH=$pwsh", $installerSource
    )
    & $nsisPath @options | Out-Host
    if ($LASTEXITCODE -ne 0 -or -not (Test-Path -LiteralPath $proofPath)) {
        throw 'Installer compilation or uninstaller signing failed'
    }
} finally { $env:KVALAH_NSIS_UNINSTALLER_PROOF = $previousProof }
$installerProof = Set-PublisherSignature $installer
$record.files['BUILD-MANIFEST.json'] = Get-Sha256 $manifest
foreach ($binary in $signed.Keys) { $record.files[$binary] = $signed[$binary].sha256 }
foreach ($key in 'archive_sha256','archive_bytes','archive') { $record.Remove($key) }
$record['input_candidate_sha256'] = $CandidateSha256.ToLowerInvariant()
$record['sign_tool_version'] = (Get-Item -LiteralPath $signTool).VersionInfo.FileVersion
$record['nsis_version'] = $nsisVersion
$record['binaries'] = $signed
$record['uninstaller'] = Get-Content -LiteralPath $proofPath -Raw | ConvertFrom-Json -AsHashtable
$record['installer'] = @{ name = (Split-Path -Leaf $installer); signature = $installerProof }
$record['status'] = 'SIGNED_CANDIDATE_STAGED'
Save-Json $record (Join-Path $output 'BUILD-MANIFEST.win-x64.json')
