
param(
    [Parameter(Mandatory)][string]$Scope,
    [Parameter(Mandatory)][ValidateSet('MSI','ROG')][string]$Device
)
$ErrorActionPreference='Stop'
$root=(Get-Item -LiteralPath $Scope).FullName
$temp=(Get-Item -LiteralPath $env:TEMP).FullName
if ([IO.Path]::GetDirectoryName($root) -ine $temp -or (Split-Path $root -Leaf) -cnotmatch '^kvalah-rc22-(msi|rog)-[0-9a-f]{12}$') {
    throw 'Unexpected laboratory directory'
}
$proof=Get-Content -LiteralPath (Join-Path $root 'approved.json') -Raw | ConvertFrom-Json
$appPath=Join-Path $root 'app/Kvalah.exe'
$svcPath=Join-Path $root 'app/kvalah-desktop.exe'
$profile=Join-Path $root 'profile'
$proofResult=[ordered]@{
    device=$Device; source=$proof.candidate_commit; zip_sha256=$proof.zip_sha256
    session=(Get-Process -Id $PID).SessionId; status='FAIL'
    sha256=[ordered]@{}
    faults=[ordered]@{}
}
$app=$null
$service=$null
function Window-Button([int]$Seconds) {
    $until=[DateTime]::UtcNow.AddSeconds($Seconds)
    while ([DateTime]::UtcNow -lt $until) {
        $app.Refresh()
        if ($app.HasExited) { throw 'Candidate exited before exposing an accessible window' }
        if ($app.MainWindowHandle -ne 0) {
            $view=[Windows.Automation.AutomationElement]::FromHandle($app.MainWindowHandle)
            foreach ($label in @('Новый диалог','New chat')) {
                $condition=New-Object Windows.Automation.PropertyCondition -ArgumentList ([Windows.Automation.AutomationElement]::NameProperty),$label
                try {
                    $button=$view.FindFirst([Windows.Automation.TreeScope]::Descendants,$condition)
                    if ($button) { return $button }
                } catch [Windows.Automation.ElementNotAvailableException] {}
            }
        }
        Start-Sleep -Milliseconds 250
    }
    throw 'New chat element was not accessible in the real WebView'
}
function Matching-Service {
    @(Get-CimInstance Win32_Process -Filter "Name='kvalah-desktop.exe'" |
        Where-Object { $_.ExecutablePath -ieq $svcPath -and $_.CommandLine -like "*$profile*" })
}
try {
    if ($proofResult.session -eq 0) { throw 'Interactive Windows session is unavailable' }
    if (Test-Path -LiteralPath $profile) { throw 'Expected a fresh profile' }
    foreach ($file in @($appPath,$svcPath)) {
        $name=Split-Path -Leaf $file
        $actual=(Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($actual -ne $proof.executable_sha256.$name) { throw "Candidate hash mismatch for $name" }
        $proofResult.sha256[$name]=$actual
    }
    Add-Type -AssemblyName UIAutomationClient,UIAutomationTypes
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class KvalahRc22Dpi {
    [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr window);
}
'@
    function Test-Composer {
        $window=[Windows.Automation.AutomationElement]::FromHandle($app.MainWindowHandle)
        $condition=New-Object Windows.Automation.PropertyCondition -ArgumentList ([Windows.Automation.AutomationElement]::NameProperty),'Сообщение'
        $control=$window.FindFirst([Windows.Automation.TreeScope]::Descendants,$condition)
        if (-not $control) { throw 'Composer is absent' }
        return $control.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern)
    }

    $withheld=Join-Path $root 'app/kvalah-desktop.withheld'
    if (Test-Path -LiteralPath $withheld) { throw 'Fixture was previously modified' }
    Move-Item -LiteralPath $svcPath -Destination $withheld
    try {
        $app=Start-Process -FilePath $appPath -ArgumentList @('--profile-base',('"{0}"' -f $profile)) -WindowStyle Hidden -PassThru
        [void](Window-Button 30)
        $proofResult.helper_unavailable=(-not (Test-Path -LiteralPath $svcPath)) -and @(Matching-Service).Count -eq 0
        if (-not $proofResult.helper_unavailable) { throw 'Isolated helper was not withheld' }
        $testText='RC24 · черновик без сервиса Ω · 日本語'
        $element=Test-Composer
        $element.SetValue($testText)
        $inputDeadline=[DateTime]::UtcNow.AddSeconds(6)
        do {
            Start-Sleep -Milliseconds 200
            $observed=(Test-Composer).Current.Value
        } while ($observed -cne $testText -and [DateTime]::UtcNow -lt $inputDeadline)
        if ($observed -cne $testText) { throw 'ValuePattern did not observe exact input within six seconds' }
        $proofResult.draft_written_to_composer=$true
        Start-Sleep -Milliseconds 400
        if (-not $app.CloseMainWindow()) { throw 'WM_CLOSE was not delivered' }
        $closed=$app.WaitForExit(3500)
        $proofResult.closed_with_no_service=$closed
        if ($closed) { $proofResult.first_gui_exit=$app.ExitCode }
        else { $proofResult.text_retained_in_open_window=((Test-Composer).Current.Value -ceq $testText) }
        $draft=Join-Path $profile 'profile/rust-storage/composer-draft.txt'
        $proofResult.persisted_draft= (Test-Path -LiteralPath $draft -PathType Leaf)
        $proofResult.status=if ($closed -and -not $proofResult.persisted_draft) {'PRODUCT_DEFECT'}
            elseif (-not $closed -and $proofResult.text_retained_in_open_window) {'PASS'} else {'INCONCLUSIVE'}
    } finally {
        if (Test-Path -LiteralPath $withheld -PathType Leaf) { Move-Item -LiteralPath $withheld -Destination $svcPath }
    }
} catch {
    $proofResult.reason=$_.Exception.Message
} finally {
    if ($app -and -not $app.HasExited -and $app.Path -ieq $appPath) { $app.Kill(); [void]$app.WaitForExit(5000) }
    $proofResult.remaining_owned_service=@(Matching-Service).Count
    $proofResult | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath (Join-Path $root 'desktop.json') -Encoding UTF8
}
if ($proofResult.status -notin @('PRODUCT_DEFECT','PASS')) { exit 1 }
