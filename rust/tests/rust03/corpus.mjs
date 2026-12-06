import {createHash} from 'node:crypto';
import {mkdirSync,writeFileSync} from 'node:fs';
import path from 'node:path';

const digest='a'.repeat(64);
const cases={
  storage_manifest:[
    {format:'kvalah-storage-snapshot/1',generation:1,watermark:digest,logical:{},
      files:[{path:'coordinator/db/coordinator.sqlite',artifact:{bytes:8000,sha256:digest}}]},
    {format:'kvalah-storage-snapshot/1',generation:1,watermark:digest,logical:{},
      files:[{path:'manifests/../escape',artifact:{bytes:8000,sha256:digest}}]}
  ],
  storage_outbox:[{key:createHash('sha256').update(`kc2-update|task|lease|${digest}`).digest('hex'),
    state:'pending',task:{task_id:'task',lease_id:'lease'},payload_sha256:digest,bytes:11,created_at:3}],
  storage_chunk:[{artifact:{bytes:1024*1024,sha256:digest},chunk_bytes:256*1024},
    {artifact:{bytes:9007199254740991,sha256:digest},chunk_bytes:1}]
};
for(const [kind,inputs] of Object.entries(cases)){
  mkdirSync(path.join(process.argv[2],kind),{recursive:true});
  inputs.forEach((input,i)=>writeFileSync(path.join(process.argv[2],kind,`seed-${i}`),JSON.stringify(input)));
}
