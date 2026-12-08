import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';

const read = name => readFileSync(new URL('../public/'+name, import.meta.url), 'utf8');
const controls=new Map(),requests=[];
let keepReserve=false;
const page = vm.createContext({
  window:{kvI18n:{lang:'ru'},confirm:()=>keepReserve},
  localStorage:{getItem:()=>null},
  api:async(route,body)=>{requests.push({route,body:JSON.parse(JSON.stringify(body))});},
  document:{readyState:'loading', addEventListener(){},getElementById(id){
    if(!controls.has(id)){
      const handlers={};
      controls.set(id,{dataset:{},handlers,addEventListener:(name,handler)=>{handlers[name]=handler;},
        querySelectorAll:()=>[]});
    }
    return controls.get(id);
  }},
});
for(const file of ['compute-i18n.js','compute-experience-i18n.js']) vm.runInContext(read(file),page);
vm.runInContext(read('compute.js').replace(/\}\)\(\);\s*$/u,
  'window.testState=(value,old=false)=>{S=value;stale=old;return {status:participationStatus(),page:participate()};};'+
  'window.testPolicy=value=>{S=value;refresh=async()=>{};render=()=>{};init();};})();'),page);
const render=(state,stale)=>page.window.testState(state,stale);
const ready = () => ({
  backend:'rust', link:{device_state:'active'}, consent:{required:false},
  capabilities:{storage_only:true}, participation:true, manual_pause:false,
  worker:{connection_ready:true,transfer_ready:true},
  roles:{
    storage:{supported:true,consented:true,ready:true,reason:null},
    compute:{supported:false,consented:false,ready:false,missing:['runtime','model','preflight']},
  },
  state:'IDLE', missing:['runtime','model','preflight'],
  policy:{profile:'custom',gpu_target_pct:10,cpu_target_pct:10,daily_hours:4,only_idle:false,
    pause_on_games:false,quiet_hours:{enabled:false,from:'23:00',to:'07:00'}}, active_preset:null,
});

test('Storage-only ignores Compute setup and renders durable transfer progress',()=>{
  const state=ready();
  state.worker.transfer_progress={phase:'downloading',durable_bytes:524288,total_bytes:4194304};
  const {status,page}=render(state);
  assert.match(status,/Принимаем файлы/);
  assert.match(status,/Подтверждено 512\.0 KB из 4\.0 MB/);
  assert.match(status,/Вычисления · Недоступно в этом режиме/);
  assert.doesNotMatch(status,/data-act="(?:review-consent|setup-retry)"/);
  assert.match(page,/Пользовательский профиль/);
  assert.match(page,/История подтверждённых передач сейчас недоступна/);
  assert.doesNotMatch(page,/\d+% GPU/);
  assert.doesNotMatch(page,/GPU-ч в месяц/);
  assert.doesNotMatch(page,/aria-pressed="true"/);
  state.worker.transfer_progress.phase='committed';
  assert.match(render(state).page,/Последняя завершённая передача · 512\.0 KB/);
  state.worker.transfer_progress.phase='downloading';
  assert.match(render(state).page,/История подтверждённых передач сейчас недоступна/);
  state.manual_pause=true;
  state.worker=null;
  assert.match(render(state).page,/История подтверждённых передач сейчас недоступна/);
  state.link=null;
  assert.match(render(state).page,/Подтверждённых передач пока нет/);
});

test('Advanced policy change posts an allowlisted patch with top-level revision',async()=>{
  const state=ready();
  state.policy={...state.policy,revision:7,policy_version:1,fusion_training:false,
    idle_minutes:5,daily_traffic_mb:1024,min_free_ram_gib:2,storage_free_ram_mib:1408};
  state.storage_memory={reserve_bytes:1408*1048576,source:'explicit_role_reserve'};
  assert.match(render(state).page,/отдельный резерв [\d\s]+ МиБ/);
  page.window.testPolicy(state);
  const change=(key,value,fields={})=>controls.get('computeView').handlers.change({
    target:{dataset:{pol:key},type:'number',value,...fields},
  });
  await change('idle_minutes','7');
  await change('daily_traffic_mb','240');
  await change('min_free_ram_gib','2.5');
  keepReserve=true;
  await change('min_free_ram_gib','3');
  await change('storage_free_ram_mib','');
  await change('revision','123');
  await change('runtime_idle_s','120');
  await change('idle_minutes','5');
  await change('storage_free_ram_mib','',{validity:{badInput:true}});
  assert.deepEqual(requests.map(req=>req.body),[
    {revision:7,policy:{idle_minutes:7}},
    {revision:7,policy:{daily_traffic_mb:240}},
    {revision:7,policy:{min_free_ram_gib:2.5}},
    {revision:7,policy:{min_free_ram_gib:3,storage_free_ram_mib:1408}},
    {revision:7,policy:{storage_free_ram_mib:null}},
  ]);
  assert.ok(requests.every(req=>req.route==='/api/compute/v2/policy'));
  state.backend='node';
  await change('runtime_idle_s','120');
  await change('storage_free_ram_mib','1500');
  assert.deepEqual(requests.at(-1).body,{revision:7,policy:{runtime_idle_s:120}});
  assert.equal(requests.length,6);
});

test('Storage shows the actual hold, manual pause, stale state or connection cause',()=>{
  for(const [reason,text] of [
    ['low_memory',/Не хватает доступной памяти/],
    ['sensor_unavailable_memory',/Датчик памяти пока недоступен/],
    ['TRAFFIC_CAP',/Сетевой лимит исчерпан/i],
  ]){
    const state=ready();
    state.roles.storage={...state.roles.storage,ready:false,reason};
    assert.match(render(state).status,text);
    assert.doesNotMatch(render(state).status,/Подготовка требует внимания/);
  }
  const state=ready();
  state.manual_pause=true;
  state.link.device_state='pending';
  state.worker=null;
  assert.match(render(state).status,/data-act="resume"/);
  assert.doesNotMatch(render(state).page,/Ожидает одобрения/);
  state.manual_pause=false;
  state.link.device_state='active';
  state.worker={registration:'active',connection_ready:true};
  state.worker.connection_ready=false;
  assert.match(render(state).status,/Восстанавливаем связь/);
  assert.doesNotMatch(render(state).status,/Готовы принимать файлы/);
  assert.match(render(state,true).status,/Данные устарели/);
  state.link.device_state='revoked';
  assert.match(render(state).status,/Доступ отозван/);
  state.link.device_state='active';
  state.consent.required=true;
  assert.match(render(state).status,/data-act="review-consent"/);
});

test('Compute-only, both roles and canonical Gentle remain distinct',()=>{
  const state=ready();
  state.roles.storage.consented=false;
  state.capabilities.storage_only=false;
  state.roles.compute={supported:true,consented:true,ready:false,missing:['model']};
  assert.match(render(state).status,/data-act="setup-retry"/);
  state.roles.storage.consented=true;
  let markup=render(state).status;
  assert.match(markup,/Готовы принимать файлы/);
  assert.match(markup,/Вычисления · Подготовка не завершена/);
  state.missing=[];
  state.roles.compute={...state.roles.compute,ready:true,missing:[]};
  state.policy={...state.policy,profile:'gentle',only_idle:true,pause_on_games:true};
  state.active_preset='gentle';
  markup=render(state).page;
  assert.match(markup,/data-arg="gentle" aria-pressed="true"/);
  assert.doesNotMatch(markup,/Пользовательский профиль/);
});


test('Native preview renders three activities without inheriting training consent', ()=>{
  const state=ready();
  state.platform='win32';
  state.capabilities={worker:'native_preview'};
  state.roles.storage.activity={phase:'STORAGE_DOWNLOADING',progress:{bytes:4096,total:8192}};
  state.roles.evaluation={supported:true,consented:true,ready:false,reason:'EVALUATION_PREFLIGHT_REQUIRED'};
  state.roles.delivery={supported:true,consented:true,ready:false,reason:'UNAVAILABLE',
    activity:{phase:'UPLOADING',last_error:'UNAVAILABLE'}};
  const {status,page}=render(state);
  assert.match(status,/Подтверждено 4\.0 KB из 8\.0 KB/);
  assert.match(status,/Нужен одобренный Evaluation Preflight/);
  assert.match(status,/Доставка результатов/);
  assert.match(page,/data-act="preview-context"/);
  assert.doesNotMatch(status,/data-act="setup-retry"/);
  state.roles.evaluation={supported:true,consented:false,ready:false};
  assert.match(render(state).status,/Оценка модели/);
  assert.match(render(state).status,/Подтверждено 4\.0 KB из 8\.0 KB/);
  state.roles.evaluation={supported:true,consented:true,ready:false,reason:'EVALUATION_PREFLIGHT_REQUIRED',
    activity:{phase:'EVALUATING',progress:{phase:'EVALUATING',residency:'warm',rows:2,wait_reason:'GPU_DUTY_CYCLE'}}};
  assert.match(render(state).status,/Ожидаем по лимиту GPU/);
  assert.match(render(state).status,/Проверено записей 2/);
  assert.match(render(state).status,/Подтверждено 4\.0 KB из 8\.0 KB/);
});
