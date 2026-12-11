param(
    [Parameter(Mandatory)][string]$Archive,
    [Parameter(Mandatory)][string]$Smoke,
    [Parameter(Mandatory)][ValidateSet('MSI','ROG')][string]$Device,
    [Parameter(Mandatory)][string]$Receipt,
    [Parameter(Mandatory)][string]$Candidate,
    [Parameter(Mandatory)][string]$ArchiveSha256,
    [ValidateSet('PASS','PRODUCT_DEFECT')][string]$ExpectedOutcome='PASS'
)
$ErrorActionPreference='Stop'
$ProgressPreference='SilentlyContinue'
$Archive=(Get-Item -LiteralPath $Archive).FullName
$Smoke=(Get-Item -LiteralPath $Smoke).FullName
$expectedCommit=$Candidate
$expectedSha=$ArchiveSha256
$actualSha=(Get-FileHash -LiteralPath $Archive -Algorithm SHA256).Hash.ToLowerInvariant()
if ($actualSha -cne $expectedSha) { throw 'Final Windows archive SHA-256 mismatch' }
$tag=[guid]::NewGuid().ToString('N').Substring(0,12)
$root=(New-Item -ItemType Directory -Path (Join-Path $env:TEMP ("kvalah-rc22-{0}-{1}" -f $Device.ToLowerInvariant(),$tag))).FullName
Expand-Archive -LiteralPath $Archive -DestinationPath (Join-Path $root 'app')
$manifest=Get-Content -LiteralPath (Join-Path $root 'app/BUILD-MANIFEST.json') -Raw | ConvertFrom-Json
if ($manifest.candidate_commit -cne $expectedCommit -or $manifest.binary_source_commit -cne $expectedCommit) { throw 'Final package source revision mismatch' }
@{candidate_commit=$manifest.candidate_commit;zip_sha256=$actualSha;
    executable_sha256=@{'Kvalah.exe'=$manifest.files.'Kvalah.exe';'kvalah-desktop.exe'=$manifest.files.'kvalah-desktop.exe'}
} | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $root 'approved.json') -Encoding UTF8

$taskName="Kvalah-RC22-Final-WebView-$Device-$tag"
$psPath=Join-Path $env:SystemRoot 'System32/WindowsPowerShell/v1.0/powershell.exe'
$arguments='-NoLogo -NoProfile -NonInteractive -File "{0}" -Scope "{1}" -Device {2}' -f $Smoke,$root,$Device
$action=New-ScheduledTaskAction -Execute $psPath -Argument $arguments
$principal=New-ScheduledTaskPrincipal -UserId ([Security.Principal.WindowsIdentity]::GetCurrent().Name) -LogonType Interactive -RunLevel Limited
$settings=New-ScheduledTaskSettingsSet -ExecutionTimeLimit (New-TimeSpan -Minutes 4)
$registered=$false
try {
    Register-ScheduledTask -TaskName $taskName -Action $action -Principal $principal -Settings $settings | Out-Null
    $registered=$true
    Start-ScheduledTask -TaskName $taskName
    $result=Join-Path $root 'desktop.json'
    $deadline=[DateTime]::UtcNow.AddSeconds(150)
    $data=$null
    while (-not $data -and [DateTime]::UtcNow -lt $deadline) {
        Start-Sleep -Milliseconds 400
        if (Test-Path -LiteralPath $result) {
            try { $data=Get-Content -LiteralPath $result -Raw | ConvertFrom-Json } catch {}
        }
    }
    if (-not $data) { throw 'No physical GUI receipt before the deadline' }
} finally {
    if ($registered) {
        $task=Get-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue
        if ($task -and $task.State -eq 'Running') { Stop-ScheduledTask -TaskName $taskName }
        Unregister-ScheduledTask -TaskName $taskName -Confirm:$false
    }
}
$data | Add-Member -NotePropertyName task_removed -NotePropertyValue (-not [bool](Get-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue))
$data | ConvertTo-Json -Depth 7 | Set-Content -LiteralPath $Receipt -Encoding UTF8
$data | ConvertTo-Json -Depth 7
if ($data.status -ne $ExpectedOutcome -or -not $data.task_removed) { exit 1 }
