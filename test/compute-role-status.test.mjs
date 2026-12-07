import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';

const read = name => readFileSync(new URL('../public/'+name, import.meta.url), 'utf8');
const page = vm.createContext({
  window:{kvI18n:{lang:'ru'}},
  localStorage:{getItem:()=>null},
  document:{readyState:'loading', addEventListener(){}},
});
for(const file of ['compute-i18n.js','compute-experience-i18n.js']) vm.runInContext(read(file),page);
vm.runInContext(read('compute.js').replace(/\}\)\(\);\s*$/u,
  'window.testState=(value,old=false)=>{S=value;stale=old;return {status:participationStatus(),page:participate()};};})();'),page);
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
  assert.match(page,/Подтверждённых передач пока нет/);
  assert.doesNotMatch(page,/GPU-ч в месяц/);
  assert.doesNotMatch(page,/aria-pressed="true"/);
  state.worker.transfer_progress.phase='committed';
  assert.match(render(state).page,/Последняя завершённая передача · 512\.0 KB/);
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
