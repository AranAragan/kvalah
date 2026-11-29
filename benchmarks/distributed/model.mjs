import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {createHash} from 'node:crypto';

export function modelFile(options){
  const explicit=options['model-file']||options.model;
  if(explicit)return {file:path.resolve(String(explicit)),model:options.label||path.basename(String(explicit)),digest_hint:null};
  const model=String(options['ollama-model']||'ministral-3:3b');
  const match=model.match(/^([a-z0-9_.-]+):([a-zA-Z0-9_.-]+)$/);
  if(!match)throw Error('Expected an existing Ollama library name:tag or explicit --model-file GGUF');
  const root=process.env.OLLAMA_MODELS||path.join(os.homedir(),'.ollama','models');
  const manifest=JSON.parse(fs.readFileSync(path.join(root,'manifests','registry.ollama.ai','library',match[1],match[2]),'utf8'));
  const layer=manifest.layers.find(l=>l.mediaType==='application/vnd.ollama.image.model');
  if(!/^sha256:[0-9a-f]{64}$/.test(layer?.digest))throw Error('Could not identify GGUF digest in the existing manifest');
  const file=path.join(root,'blobs',layer.digest.replace(':','-'));
  if(fs.statSync(file).size!==layer.size)throw Error('Local blob size differs from manifest');
  return {file,model,digest_hint:layer.digest.slice(7)};
}
export async function modelHash(file){
  const h=createHash('sha256');
  for await(const data of fs.createReadStream(file))h.update(data);
  return h.digest('hex');
}
export const installedBinary=(name,variant='vulkan')=>{
  const app=process.platform==='win32'?path.join(process.env.APPDATA, 'kvalah'):
    path.join(os.homedir(),'Library','Application Support','kvalah');
  return path.join(app,'data','llama.cpp','b12651-'+variant,name+(process.platform==='win32'?'.exe':''));
};
