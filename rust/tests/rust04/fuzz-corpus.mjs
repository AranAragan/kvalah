import fs from 'node:fs';
import path from 'node:path';

const destination=process.argv[2];
if(!destination)throw Error('pass corpus directory');
const routes=['/v2/tasks/task-f/renew','/v2/updates/upd-f/parts/0?session_id=ses-f',
  '/v2/fusion/work/claim','/v2/devices/heartbeat','/v2/updates/upd-f/transfer/complete'];
const assignment='01234567-89ab-cdef-abcd-0123456789ab';
const digest='b'.repeat(64);
for(const suffix of ['assignment','work/calibration','evaluation/claim',
  'parts/'+assignment+'/'+digest,'results/'+assignment,
  ...['work','evaluation'].flatMap(lane=>['renew','status','release','parts/'+digest].map(action=>lane+'/'+assignment+'/'+action)),
  ...['upload/begin','upload/parts/0','upload/complete'].map(action=>'work/'+assignment+'/'+action),
  'evaluation/'+assignment+'/receipt','work/'+assignment+'/upload/parts/0/extra',
  'evaluation/'+assignment.toUpperCase()+'/status','evaluation/'+assignment+'/parts/'+digest.toUpperCase()]){
  routes.push('/v2/fusion/'+suffix);
}
const files={coordinator_target:routes,round_contract:[JSON.stringify({
  id:'synthetic-round',parent:'a'.repeat(64),dataset_id:'synthetic@1',dataset_sha256:'b'.repeat(64),
  context:256,cursor:{epoch:0,index:0},next_cursor:{epoch:0,index:1},
  quorum:{mode:'all',min:1,target:1,min_tokens:1},slots:[{slot:0,worker:'dev-'+'1'.repeat(32),
    shard:'c'.repeat(64),mask_checksum:'d'.repeat(64),row_ids:['first'],train_indices:[0],tokens:1,steps:1}]
})]};
for(const [name,inputs] of Object.entries(files)){
  const dir=path.join(destination,name);
  fs.mkdirSync(dir,{recursive:true});
  for(const [i,text] of inputs.entries())fs.writeFileSync(path.join(dir,'seed-'+i),text);
}
