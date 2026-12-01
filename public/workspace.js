(()=>{
  const system=$('#systemView');
  let panel='storage',storage=null,storageLoading=false,storageError=false,offline=null,offlineError=false;
  const snapshotMaxAge=60000;
  const groupLabels={models:'workspace.category.models',datasets:'workspace.category.datasets',checkpoints:'workspace.category.checkpoints',
    adapters:'workspace.category.adapters',cas:'workspace.category.cas',cache:'workspace.category.cache',outbox:'workspace.category.outbox',
    temporary:'workspace.category.temporary',inflight:'workspace.category.inflight',runtime:'workspace.category.runtime',
    app:'workspace.category.app',shared:'workspace.category.shared'};
  const groups=Object.keys(groupLabels);

  function navigate(next,{focus=true}={}){
    const previous=document.body.dataset.surface;
    if(previous==='research'&&next!=='research'&&!$('#computeView').hidden)window.kvCompute.show(false,{navigate:false});
    document.body.dataset.surface=next;
    system.hidden=next!=='system';
    for(const [id,page] of [['#openCompute','research'],['#openSystem','system']]){
      if(next===page)$(id).setAttribute('aria-current','page');else $(id).removeAttribute('aria-current');
    }
    if(innerWidth<760&&!document.body.classList.contains('side-closed'))side();
    if(focus){
      const target=next==='research'?'#computeTitle':next==='system'?'#systemTitle':
        previous==='chat'?'#prompt':document.body.classList.contains('side-closed')?'#toggleSide':previous==='research'?'#openCompute':'#openSystem';
      $(target).focus({preventScroll:true});
    }
    if(next==='system')openPanel(panel);
  }

  function openPanel(next){
    panel=next;
    for(const tab of system.querySelectorAll('[data-system-tab]')){
      if(tab.dataset.systemTab===panel)tab.setAttribute('aria-current','page');else tab.removeAttribute('aria-current');
    }
    for(const area of system.querySelectorAll('[data-system-panel]'))area.hidden=area.dataset.systemPanel!==panel;
    if(panel==='storage'){
      renderStorage();
      if(!storage||Date.now()-storage.measured_at>snapshotMaxAge)void refreshStorage();
    }
    if(panel==='runtime')renderModels();
  }

  function bytes(value){
    if(!Number.isSafeInteger(value)||value<0)return t('workspace.noMeasure');
    const units=['B','KiB','MiB','GiB','TiB','PiB'];
    const power=value===0?0:Math.min(units.length-1,Math.floor(Math.log2(value)/10));
    return new Intl.NumberFormat(kvI18n.lang,{maximumFractionDigits:power?2:0}).format(value/1024**power)+' '+units[power];
  }

  function renderStorage(){
    const result=$('#storageData'),status=$('#storageStatus');
    $('#storageRefresh').disabled=storageLoading;
    $('#storageExport').disabled=!storage;
    const note=storageLoading?'workspace.measuring':storageError?'workspace.storageError':storage&&!storage.complete?'workspace.storagePartial':'workspace.storageFresh';
    const asOf=storage?new Date(storage.measured_at).toLocaleString(kvI18n.lang):null;
    const stale=storage&&Date.now()-storage.measured_at>snapshotMaxAge;
    status.textContent=[t(note,{date:asOf??''}),stale?t('workspace.storageStale',{date:asOf}):''].filter(Boolean).join(' · ');
    result.innerHTML=storage?storageMarkup(storage):'';
  }

  function storageMarkup(snapshot){
    const volume=snapshot.volume,ratio=volume?.total_bytes>0?volume.used_bytes/volume.total_bytes:null;
    const stats=[['workspace.volumeTotal',volume?.total_bytes],['workspace.volumeUsed',volume?.used_bytes],['workspace.volumeFree',volume?.available_bytes],
      ['workspace.appSpace',snapshot.app_allocated_bytes],['workspace.otherSpace',snapshot.unclassified_used_bytes]];
    return '<div class="workspace-volume">'+
      (ratio!=null&&ratio>=0&&ratio<=1?'<progress max="1" value="'+ratio+'" aria-label="'+esc(t('workspace.volumeUsed'))+'"></progress>':'')+
      '<dl class="workspace-metrics">'+stats.map(([key,value])=>'<div><dt>'+esc(t(key))+'</dt><dd>'+esc(bytes(value))+'</dd></div>').join('')+'</dl></div>'+
      '<div class="workspace-table"><table><thead><tr>'+['workspace.storageCategory','workspace.storageFiles','workspace.logicalBytes','workspace.allocatedBytes'].map(key=>'<th scope="col">'+esc(t(key))+'</th>').join('')+'</tr></thead><tbody>'+
      snapshot.groups.map(group=>'<tr><th scope="row">'+esc(t(groupLabels[group.id]))+'</th><td>'+esc(group.files==null?'—':kvI18n.number(group.files))+'</td><td>'+esc(bytes(group.logical_bytes))+'</td><td>'+esc(bytes(group.allocated_bytes))+'</td></tr>').join('')+
      '</tbody></table></div><p class="workspace-note">'+esc(t(snapshot.classifications_complete?'workspace.diskMethod':'workspace.diskClassification'))+'</p>';
  }

  async function refreshStorage(){
    if(storageLoading)return;
    storageLoading=true;storageError=false;renderStorage();
    try{storage=await api('/api/system/storage');}
    catch{storageError=true;}
    finally{storageLoading=false;renderStorage();}
  }

  function validateSnapshot(data){
    const natural=value=>Number.isSafeInteger(value)&&value>=0;
    const metric=value=>value===null||natural(value);
    if(data?.schema!==1||data.scope!=='managed_app_data_on_local_volume'||data.source!=='filesystem'||
      !natural(data.measured_at)||data.measured_at>Date.now()+300000||typeof data.complete!=='boolean'||
      typeof data.classifications_complete!=='boolean'||!natural(data.skipped_links_or_mounts)||
      !metric(data.app_allocated_bytes)||!metric(data.unclassified_used_bytes)||!Array.isArray(data.groups)||data.groups.length!==groups.length||
      new Set(data.groups.map(group=>group?.id)).size!==groups.length||
      data.groups.some(group=>!groups.includes(group?.id)||![group.files,group.logical_bytes,group.allocated_bytes].every(metric)))return false;
    const disk=data.volume;
    return disk===null||(disk&&[disk.total_bytes,disk.free_bytes,disk.available_bytes,disk.used_bytes].every(natural)&&
      disk.total_bytes>0&&disk.used_bytes===disk.total_bytes-disk.free_bytes&&disk.available_bytes<=disk.free_bytes);
  }

  function renderOffline(){
    $('#storageImportStatus').textContent=offlineError?t('workspace.invalidSnapshot'):offline?
      t('workspace.importedSnapshot',{date:new Date(offline.measured_at).toLocaleString(kvI18n.lang)}):'';
    $('#storageOffline').innerHTML=offline?storageMarkup(offline):'';
  }

  async function importOffline(event){
    const [file]=event.target.files;
    if(!file)return;
    try{
      if(file.size>65536)throw Error('snapshot too large');
      const parsed=JSON.parse(await file.text());
      if(!validateSnapshot(parsed))throw Error('invalid snapshot');
      offline=parsed;offlineError=false;
    }catch{offline=null;offlineError=true;}
    finally{event.target.value='';renderOffline();}
  }

  function exportStorage(){
    if(!storage)return;
    const link=document.createElement('a');
    link.href=URL.createObjectURL(new Blob([JSON.stringify(storage,null,2)],{type:'application/json'}));
    link.download='kvalah-storage.json';link.click();
    setTimeout(()=>URL.revokeObjectURL(link.href),5000);
  }

  function renderModels(){
    const options=[...$('#model').options].filter(option=>option.value);
    const items=options.map(option=>{
      const li=document.createElement('li');li.textContent=option.textContent;return li;
    });
    $('#systemModels').replaceChildren(...items);
    $('#systemModels').hidden=items.length===0;
  }

  const chat=options=>navigate('chat',options);
  $('#brandChat').addEventListener('click',()=>chat());
  $('#openSystem').addEventListener('click',()=>navigate('system'));
  $('#systemBack').addEventListener('click',()=>chat());
  $('#storageRefresh').addEventListener('click',refreshStorage);
  $('#storageImport').addEventListener('change',importOffline);
  $('#storageExport').addEventListener('click',exportStorage);
  $('#systemTheme').addEventListener('click',()=>$('#themeToggle').click());
  $('#systemDevices').addEventListener('click',()=>window.openDevices?.('this'));
  $('#systemOffload').addEventListener('click',()=>window.openDevices?.('compute'));
  $('#systemModelPool').addEventListener('click',()=>window.openDevices?.('pool'));
  $('#systemComputeRuntime').addEventListener('click',()=>window.kvCompute.show(true,{mode:'laboratory',tab:'data'}));
  for(const tab of system.querySelectorAll('[data-system-tab]'))tab.addEventListener('click',()=>openPanel(tab.dataset.systemTab));
  document.addEventListener('keydown',event=>{
    if(event.key==='Escape'&&!system.hidden&&!document.querySelector('dialog[open]'))chat();
  });
  new MutationObserver(()=>{if(!system.hidden&&panel==='runtime')renderModels();}).observe($('#model'),{childList:true});
  window.kvWorkspace={chat,navigate,renderLocale(){if(!system.hidden&&panel==='storage'){renderStorage();renderOffline();}}};
})();
