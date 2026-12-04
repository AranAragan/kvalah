// Starts the isolated fixture on ROG once. All subsequent Worker traffic uses HTTPS v2.
import assert from 'node:assert/strict';
import {spawnSync} from 'node:child_process';

export function startPhysicalManagedWorker(settings, startup) {
  const {target,run,local_ip,python,port,source,binary_sha256} = settings;
  assert.match(run,/^[a-z0-9][a-z0-9-]{0,50}$/);
  assert.match(target,/^[a-zA-Z0-9._-]+@[a-zA-Z0-9._-]+$/);
  assert.match(source,/^[a-f0-9]{40}$/);
  assert.match(binary_sha256,/^[a-f0-9]{64}$/);
  assert.ok(Number.isInteger(port)&&port>=1024&&port<=65535);
  assert.ok(typeof local_ip==='string'&&typeof python==='string');
  const launch=[
    "$ErrorActionPreference='Stop'",
    "$payload=Join-Path $env:USERPROFILE 'Developer/kvalah-rust-lab/"+run+"/payload'",
    "$boot=Join-Path $payload 'disposable-startup.json'",
    "$script=Join-Path $payload 'physical-managed-worker.mjs'",
    "$node=(Get-Command node.exe).Source",
    "& $node $script $payload $boot > (Join-Path $payload 'worker-observations.jsonl') 2> (Join-Path $payload 'worker-diagnostics.log')",
    "exit $LASTEXITCODE",
  ].join('\n');
  const launchArgs=Buffer.from(launch,'utf16le').toString('base64');
  const cmd=[
    "$ErrorActionPreference='Stop'",
    "$ProgressPreference='SilentlyContinue'",
    "$payload=Join-Path $env:USERPROFILE 'Developer/kvalah-rust-lab/"+run+"/payload'",
    "$source=(Get-Content -LiteralPath (Join-Path $payload 'source-revision.txt') -Raw).Trim()",
    "if ($source -ne '"+source+"') {throw 'Wrong staged revision'}",
    "$workerHash=(Get-FileHash -LiteralPath (Join-Path $payload 'worker_lab.exe') -Algorithm SHA256).Hash.ToLowerInvariant()",
    "if ($workerHash -ne '"+binary_sha256+"') {throw 'Wrong staged Worker'}",
    "$boot=Join-Path $payload 'disposable-startup.json'",
    "if (Test-Path -LiteralPath $boot) {throw 'Use a fresh, isolated fixture directory'}",
    "$startup=[Console]::In.ReadLine()",
    "if (!$startup -or $startup.Length -gt 32768) {throw 'Invalid fixture startup'}",
    "[IO.File]::WriteAllText($boot,$startup,[Text.UTF8Encoding]::new($false))",
    "$shell=(Get-Command powershell.exe).Source",
    "$hidden=New-CimInstance -ClassName Win32_ProcessStartup -ClientOnly -Property @{ShowWindow=[uint16]0}",
    "$command=([char]34+$shell+[char]34+' -NoProfile -NonInteractive -EncodedCommand "+launchArgs+"')",
    "$started=Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{CommandLine=$command;CurrentDirectory=$payload;ProcessStartupInformation=$hidden}",
    "if ($started.ReturnValue -ne 0) {throw ('Local Worker launch returned '+$started.ReturnValue)}",
    "[pscustomobject]@{pid=$started.ProcessId;host=$env:COMPUTERNAME;source=$source;worker_sha256=$workerHash;launch='local_cim'} | ConvertTo-Json -Compress",
  ].join('\n');
  const args=['-b',local_ip,'-o','BatchMode=yes','-o','StrictHostKeyChecking=yes','-o','ConnectTimeout=8',
    '-o','ConnectionAttempts=1',target,'powershell.exe','-NoProfile','-NonInteractive','-EncodedCommand',
    Buffer.from(cmd,'utf16le').toString('base64')];
  const result=spawnSync('ssh',args,{windowsHide:true,encoding:'utf8',timeout:18000,
    input:JSON.stringify({...startup,source,python,binary_sha256,wall_ms:510000})+'\n'});
  if(result.status!==0)throw Error('bootstrap BLOCKED: '+(result.stderr??'').slice(-800));
  const ready=JSON.parse(result.stdout.trim());
  assert.equal(ready.source,source);
  assert.equal(ready.worker_sha256,binary_sha256);
  return ready;
}
