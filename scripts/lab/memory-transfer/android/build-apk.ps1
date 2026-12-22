param([string]$Root,[string]$Project,[string]$Sdk,[string]$Msi,[string]$Name,[string]$ArmSha,
      [string]$CampaignCold,[string]$CampaignVerified)
$ErrorActionPreference='Stop'
if($Name -notmatch '^apk-[a-z]{1,6}$' -or $Msi -notmatch '^(10\.|192\.168\.|172\.(1[6-9]|2[0-9]|3[01])\.)' -or [IPAddress]::Parse($Msi).ToString() -ne $Msi){throw 'invalid build data'}
$buildTools="$Sdk/build-tools/35.0.0"
$android="$Sdk/platforms/android-35/android.jar"
$private="$Root/vault/private-msi"
$app="$Project/scripts/lab/memory-transfer/android"
$work="$private/$Name"
$arm="$Root/target/aarch64-linux-android/release/kvalah-memory-lab"
$context=(Get-FileHash "$Root/evidence/protocol.json").Hash.ToLowerInvariant()
$pin=(Get-FileHash "$private/identity.der").Hash.ToLowerInvariant()
if((Get-FileHash $arm).Hash -ne $ArmSha -or (Test-Path $work) -or @((Get-Acl $private).Access).Count -ne 1 -or $context -ne '728f86cbf821a1379c5ed20cd7b5bf1a34f4d4732ed5d32b1a57ed9de81efc51'){throw 'build pin'}
function Invoke-LabTool {
 param([string]$Exe,[string[]]$List)
 & $Exe @List
 if($LASTEXITCODE){throw ([IO.Path]::GetFileName($Exe)+' failed, exit '+$LASTEXITCODE)}
}
New-Item -ItemType Directory "$work/classes","$work/lib/arm64-v8a","$work/dex"|Out-Null
Push-Location $work
try {
 if([bool]$CampaignCold -ne [bool]$CampaignVerified){throw 'Both frozen campaign assets are required'}
 if($CampaignCold){
  New-Item -ItemType Directory -Path "$work/assets" | Out-Null
  foreach($asset in @(@($CampaignCold,'0'),@($CampaignVerified,'512'))){
   if((Get-Item -LiteralPath $asset[0]).Length -gt 48KB){throw 'Campaign asset exceeds its bound'}
   Copy-Item -LiteralPath $asset[0] -Destination "$work/assets/mt013-reads-$($asset[1]).json"
  }
 }
 $text='package lab.kvalah.mt01; final class Enrollment {static final String PEER="'+$Msi+'", PIN="'+$pin+'", CONTEXT="'+$context+'";}'
 [IO.File]::WriteAllText("$work/Enrollment.java",$text)
 Copy-Item -LiteralPath "$app/Lab.java" -Destination "$work/Lab.java"
 Copy-Item -LiteralPath $arm -Destination "$work/lib/arm64-v8a/libkvmt.so"
 Invoke-LabTool "javac" @('-encoding','UTF-8','--release','8','-classpath',$android,'-d','classes','Enrollment.java','Lab.java')
 Invoke-LabTool 'jar' @('--create','--file','lab.jar','-C','classes','.')
 Invoke-LabTool 'java' @('-cp',"$buildTools/lib/d8.jar",'com.android.tools.r8.D8','--release','--min-api','29','--lib',$android,'--output','dex','lab.jar')
 Invoke-LabTool "$buildTools/aapt2.exe" @('link','-I',$android,'--manifest',"$app/AndroidManifest.xml",'-o','base.apk')
 @'
import zipfile
from pathlib import Path
with zipfile.ZipFile('base.apk','a')as f:
 f.write('dex/classes.dex','classes.dex',zipfile.ZIP_STORED)
 name='lib/arm64-v8a/libkvmt.so'
 f.write(name,name,zipfile.ZIP_STORED)
 for asset in ('assets/mt013-reads-0.json','assets/mt013-reads-512.json'):
  if Path(asset).is_file():
   f.write(asset,asset,zipfile.ZIP_STORED)
'@ | python -I -B -
 if($LASTEXITCODE){throw 'apk assembly'}
 Invoke-LabTool "$buildTools/zipalign.exe" @('-P','16','4','base.apk','aligned.apk')
 $store="$private/local-lab.p12"
 if(!(Test-Path $store)){
  $pwdBytes=[Security.Cryptography.RandomNumberGenerator]::GetBytes(32)
  [IO.File]::WriteAllText("$private/signing-local", [Convert]::ToHexString($pwdBytes))
  Invoke-LabTool 'keytool' @('-genkeypair','-alias','mt-lab','-keystore',$store,'-storetype','PKCS12','-storepass:file',"$private/signing-local",'-dname','CN=Kvalah local temporary QA','-keyalg','EC','-groupname','secp256r1','-validity','30','-noprompt')
 }
 Invoke-LabTool 'java' @('-jar',"$buildTools/lib/apksigner.jar",'sign','--ks',$store,'--ks-key-alias','mt-lab','--ks-pass',"file:$private/signing-local",'--out','MT01.apk','aligned.apk')
 Invoke-LabTool 'java' @('-jar',"$buildTools/lib/apksigner.jar",'verify','--verbose','--print-certs','MT01.apk')
 Invoke-LabTool "$buildTools/zipalign.exe" @('-c','-P','16','4','MT01.apk')
 Invoke-LabTool "$buildTools/aapt.exe" @('dump','permissions','MT01.apk')
 @'
import zipfile,hashlib,json
from pathlib import Path
p=Path("MT01.apk")
with zipfile.ZipFile(p)as z:
 expected={'classes.dex','lib/arm64-v8a/libkvmt.so','AndroidManifest.xml','resources.arsc','META-INF/MT-LAB.SF','META-INF/MT-LAB.EC','META-INF/MANIFEST.MF'}
 expected.update(asset for asset in ('assets/mt013-reads-0.json','assets/mt013-reads-512.json') if Path(asset).is_file())
 assert set(z.namelist())==expected and len(z.namelist())==len(expected)
 assert not z.testzip() and len(z.read('resources.arsc'))==40
 out=dict(size=p.stat().st_size,sha256=hashlib.sha256(p.read_bytes()).hexdigest(),entries={n:hashlib.sha256(z.read(n)).hexdigest()for n in z.namelist()})
 assert out['entries']['lib/arm64-v8a/libkvmt.so']==hashlib.sha256(Path('lib/arm64-v8a/libkvmt.so').read_bytes()).hexdigest()
 print(json.dumps(out))
'@|python -I -B -
 if($LASTEXITCODE){throw 'verification'}
}finally{Pop-Location}
