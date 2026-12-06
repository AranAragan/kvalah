const MiB=1024**2;
export const FUSION_SAMPLE_MAX_AGE_MS=20000;
export const validSampleAge=age=>Number.isFinite(age)&&age>=0&&age<=FUSION_SAMPLE_MAX_AGE_MS;

// Estimate a full step at the admitted context. Accumulation backpropagates one row at
// a time, so grad_accum does not multiply the live activation estimate.
export function fusionFootprint(expert,{backend,context,modelLayout}){
  const {width,layers,parameters}=expert.base;
  const inner=expert.tensors.find(t=>t.name.endsWith('.gate.weight'))?.shape[0]??expert.rank;
  const text=modelLayout?.textParameters??parameters;
  const vocab=modelLayout?.vocab??131072;
  const baseInner=modelLayout?.intermediate??width*4;
  const dense=Math.min(text,2*vocab*width);
  const quantized=backend==='cuda'||backend==='mlx';
  const baseline=quantized?(text-dense)*.65+(parameters-text+dense)*2:parameters*4;
  const backbone=Math.ceil(baseline);
  const weights=expert.bytes;
  const gradients=expert.tensors.filter(t=>t.trainable).reduce((n,t)=>n+4*t.shape.reduce((a,b)=>a*b,1),0);
  const adam=expert.training.optimizer==='adamw';
  const optimizer=adam?2*gradients:0;
  const trainLayers=expert.tensors.filter(t=>t.trainable).map(t=>Number(t.name.split('.')[1])).filter(Number.isSafeInteger);
  const depth=layers-Math.min(...(trainLayers.length?trainLayers:expert.layers));
  const activations=4*context*(depth*(10*width+6*baseInner)+expert.layers.length*(4*inner+2*width)+3*vocab);
  const temporary=256*MiB+Math.max(quantized?2*baseInner*width:0,4*inner*width)+(adam?gradients:0);
  const training=weights+gradients+optimizer+activations+temporary;
  const staging=2*1024*MiB+2*weights+gradients;
  return {backbone,weights,gradients,optimizer,activations,temporary,
    ram:backend==='cuda'?staging:staging+backbone+training,vram:backend==='cuda'?backbone+training:0};
}

export function spendableMemory(free,reserve=0){
  if(!Number.isFinite(free)||free<0||!Number.isSafeInteger(reserve)||reserve<0)return null;
  return Math.max(0,free-reserve);
}

export function assessTrainingMemory(requirements,{ram,vram,ramReserve,vramReserve,workerLimit,resident=0,backend}){
  const {ram_bytes,vram_bytes}=fusionMemoryMinimum(requirements,resident,backend);
  const ramBudget=spendableMemory(ram,ramReserve);
  const vramBudget=spendableMemory(vram,vramReserve);
  let code=null;
  if(ramBudget===null||(backend==='cuda'&&vramBudget===null))code='TELEMETRY_STALE';
  else if(backend==='cuda'&&vramBudget<vram_bytes)code='INSUFFICIENT_VRAM';
  else if(ramBudget<ram_bytes)code='INSUFFICIENT_RAM';
  else if(Number.isFinite(workerLimit)&&(backend==='cuda'?requirements.vram:requirements.ram)>workerLimit)code='RESOURCE_POLICY_BLOCKED';
  return {code,ramBudget,vramBudget};
}

export function fusionMemoryMinimum(requirements,resident,backend){
  const credit=requirements.measured_total?0:Math.min(requirements.backbone,Math.max(0,resident));
  return {ram_bytes:requirements.ram-(backend==='cuda'?0:credit),vram_bytes:Math.max(0,requirements.vram-credit)};
}

export function applyFusionCalibration(footprint,backend,calibration){
  const field=backend==='cuda'?'vram':backend==='mlx'?'ram':null;
  if(!field||!calibration)return footprint;
  const {verified,peak_bytes}=calibration;
  const observed=Number.isSafeInteger(peak_bytes)&&peak_bytes>0?Math.ceil(peak_bytes*1.10):0;
  if(backend==='mlx')return {...footprint,ram:Math.max(footprint.ram,observed)};
  const samples=verified?.samples;
  if(verified?.source!=='local_fusion_preflight'||!Array.isArray(samples)||samples.length!==2||
    samples[0].residency!=='cold'||samples[1].residency!=='warm'||samples.some(s=>!Number.isSafeInteger(s.total_peak_bytes)||s.total_peak_bytes<=0))
    return {...footprint,[field]:Math.max(footprint[field],observed)};
  const peak=Math.max(...samples.map(s=>s.total_peak_bytes));
  const reserve=Math.max(512*MiB,Math.ceil(.20*peak));
  const minimum=footprint.weights+footprint.gradients+footprint.optimizer+512*MiB;
  return {...footprint,[field]:Math.max(peak+reserve,minimum,observed),measured_total:true};
}

export function availableVram({free,used,total}){
  if(Number.isFinite(free)&&free>=0&&(!Number.isFinite(total)||free<=total))return {bytes:free,source:'nvidia-smi:memory.free'};
  if(Number.isFinite(used)&&used>0&&Number.isFinite(total)&&used<=total)return {bytes:total-used,source:'total-minus-used'};
  return {bytes:null,source:null};
}
