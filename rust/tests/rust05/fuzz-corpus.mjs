import fs from 'node:fs';
import path from 'node:path';

const [base]=process.argv.slice(2);
const output=path.join(base,'worker_pairing');
fs.mkdirSync(output,{recursive:true});
const sample='kvalah-compute://pair?e=https%3A%2F%2F127.0.0.1%3A8765&fp='+'ab'.repeat(32)+'&c=ABCDE-FGHJK';
const seeds=[sample,sample+'&c=XXXXX-XXXXX',sample.replace('127.0.0.1','192.0.2.2'),
  sample.replace('kvalah-compute','https'),sample.replace('ABCDE-FGHJK','%00'),sample+'#fragment'];
for(const [i,seed] of seeds.entries())fs.writeFileSync(path.join(output,String(i)),seed);
