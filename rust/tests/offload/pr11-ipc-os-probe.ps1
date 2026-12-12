param(
    [Parameter(Mandatory)] [string] $NodePath,
    [Parameter(Mandatory)] [string] $ProbePath,
    [Parameter(Mandatory)] [string] $Endpoint
)
$ErrorActionPreference = 'Stop'
if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or $env:GITHUB_ACTIONS -ne 'true') {
    throw 'An isolated GitHub-hosted Windows machine is required'
}
if ($Endpoint -cnotmatch '^\\\\\.\\pipe\\kvalah-rust-[a-f0-9]+$') {
    throw 'Expected a private Kvalah QA pipe'
}
$localName = 'KvalahQA-' + [Guid]::NewGuid().ToString('N').Substring(0, 8)
$password = ConvertTo-SecureString ("Qz0!" + [Guid]::NewGuid().ToString('N')) -AsPlainText -Force
$localUser = $null
try {
    try {
        $localUser = New-LocalUser -Name $localName -Password $password -Description 'Temporary Offload QA principal'
        if (Get-LocalGroupMember -SID 'S-1-5-32-544' | Where-Object SID -eq $localUser.SID) {
            throw 'Unexpected elevated group membership'
        }
        $start = [Diagnostics.ProcessStartInfo]::new()
        $start.FileName = $NodePath
        $start.Arguments = '"{0}" "{1}"' -f $ProbePath, $Endpoint
        $start.WorkingDirectory = $env:GITHUB_WORKSPACE
        $start.UseShellExecute = $false
        $start.RedirectStandardOutput = $true
        $start.RedirectStandardError = $true
        $start.CreateNoWindow = $true
        $start.UserName = $localUser.Name
        $start.Domain = $env:COMPUTERNAME
        $start.Password = $password
        $process = [Diagnostics.Process]::Start($start)
    } catch {
        @{status='NOT_RUN'; stage='isolated-principal-bootstrap'; reason=$_.Exception.GetType().Name} | ConvertTo-Json -Compress
        return
    }
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        if (!$process.WaitForExit(8000)) {
            $process.Kill()
            $process.WaitForExit()
            throw 'Cross-user probe exceeded its process deadline'
        }
        if ($process.ExitCode -ne 0) {
            @{status='NOT_RUN'; stage='isolated-principal-execution'; exit=$process.ExitCode} | ConvertTo-Json -Compress
            return
        }
        $result = $stdout.GetAwaiter().GetResult() | ConvertFrom-Json
        if ($result.identity -ine $localName) {
            throw 'Wrong principal for cross-user IPC test'
        }
        @{status='OBSERVED'; code=$result.code; distinctPrincipal=$true} | ConvertTo-Json -Compress
    } finally {
        $process.Dispose()
    }
} finally {
    if ($localUser) {
        Remove-LocalUser -SID $localUser.SID
    }
    $password.Dispose()
}
