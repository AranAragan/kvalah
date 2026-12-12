import assert from 'node:assert/strict';

export const queryFields='index,uuid,pci.bus_id,name,driver_version,memory.total,memory.free,temperature.gpu,utilization.gpu';
const uuidPattern=/^GPU-[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/i;

export function selectCuda(csv,approved) {
  assert.ok(uuidPattern.test(approved),'Select an approved GPU by its full UUID in KVALAH_QA_CUDA_UUID');
  const rows=csv.trim().split(/\r?\n/).map(line=>line.split(',').map(s=>s.trim()));
  const matches=rows.filter(row=>row[1]===approved);
  assert.equal(matches.length,1,'Approved adapter missing or ambiguous');
  const columns=matches[0];
  assert.equal(columns.length,9);
  const [index,uuid,pci,name,driver,total,free,temperature,load]=columns;
  assert.match(pci,/^[\da-f]{4,8}:[\da-f]{2}:[\da-f]{2}\.\d$/i);
  assert.match(driver,/^\d+(?:\.\d+)+$/);
  assert.ok(name && name!=='N/A');
  for(const key of [0,2])assert.equal(rows.filter(row=>row[key]===columns[key]).length,1);
  assert.ok([index,total,free,temperature,load].every(s=>/^\d+$/.test(s)&&Number.isSafeInteger(Number(s))));
  assert.ok(+total>0&&+free<=+total&&+load<=100&&+temperature<=150);
  return {index:+index,uuid,pci,name,driver,totalVramMiB:+total,freeVramMiB:+free,temperatureC:+temperature,utilPct:+load};
}

// CUDA remaps the single visible UUID to ordinal zero. Require independent
// provider enumeration and positive runtime placement, even on a one-GPU host.
export function checkDeviceList(output,selected){
  const found=output.split(/\r?\n/).map(s=>s.trim()).filter(s=>/^CUDA\d+:/.test(s));
  assert.equal(found.length,1,'Unexpected visible CUDA devices');
  assert.ok(found[0].startsWith('CUDA0: '+selected.name+' '),'Provider selected a different GPU');
  return found[0];
}

// The pinned b12651 server can answer /health at the default verbosity
// without emitting the per-device buffers. Require the same diagnostic
// level in both physical harnesses. The log lives in a disposable QA root.
export function placementArgs(device,logFile) {
  assert.match(device,/^(?:CUDA|MTL)0$/);
  assert.ok(logFile);
  return ['--device',device,'--verbose','--log-file',logFile];
}

export function inspectPlacement(log,device) {
  assert.match(device,/^(?:CUDA|MTL)0$/);
  const placement=log.match(/offloaded ([1-9]\d*)\/([1-9]\d*) layers to GPU/i);
  const residency=new RegExp('\\b'+device+'(?:_Mapped)?\\s+model buffer size\\s*=\\s*(\\d+(?:\\.\\d+)?)\\s+MiB','g');
  const allocations=[...log.matchAll(residency)].map(match=>Number(match[1])).filter(value=>value>0);
  return placement&&Number(placement[1])<=Number(placement[2])&&allocations.length
    ? {allocations,layers:Number(placement[1]),totalLayers:Number(placement[2])}:null;
}
