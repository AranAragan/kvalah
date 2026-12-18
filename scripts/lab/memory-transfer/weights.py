import sys, json, hashlib,time,math,struct
from pathlib import Path as P
root,target=map(P,sys.argv[1:])
def digest(f):
 with f.open("rb")as r:return hashlib.file_digest(r,"sha256").hexdigest()
def require(b):
 if not b:raise ValueError("model identity")
def read(p,h):
 require(digest(p)==h)
 return json.loads(p.read_bytes())
plan=read(root/'evidence/protocol.json','728f86cbf821a1379c5ed20cd7b5bf1a34f4d4732ed5d32b1a57ed9de81efc51')
rep={'verified_at':time.time_ns(),'models':{}}
for role,path,layers in [('donor',root/'vault/deepseek',28),('recipient',target,24)]:
 item=plan[role]
 files={}
 if role=='recipient':
  m=read(path/'manifest039.json','03213cf8baf76a3e6fb4acf49e40b4ddd899cebb84d0b699a536317b46908a6f')
  require(m['repo']==item['id'] and m['revision']==item['revision'])
  for f in m['files']:
   p=path/f['name'];h=digest(p);require(p.stat().st_size==f['bytes'] and h==f['sha256']);files[f['name']]=h
 else:
  m=read(root/'evidence/deepseek-metadata.json','207a24c31cfc7f619fc67c301994d17a12433ea07fe2f0dc5745219105863ffb')
  require(m['revision']==item['revision'])
  for f in m['files']:
   if f['name'] not in ['LICENSE','config.json','tokenizer.json','tokenizer_config.json','model.safetensors','generation_config.json','README.md']:continue
   p=path/f['name'];h=digest(p)
   require(p.stat().st_size==f['size'])
   if f['lfs']:require(h==f['lfs'])
   else:require(hashlib.sha1(b'blob %d\0'%f['size']+p.read_bytes()).hexdigest()==f['git'])
   files[f['name']]=h
 require(files['model.safetensors']==item['sha'] and files['tokenizer.json']==item['tokenizer'])
 p=path/'model.safetensors'
 with p.open('rb')as f:
  n,=struct.unpack("<Q",f.read(8));require(0<n<=2**20);meta=json.loads(f.read(n))
 meta.pop('__metadata__',None); intervals=[]
 config=json.loads((path/'config.json').read_bytes());width=item['width']
 require(config['num_hidden_layers']==layers and config['hidden_size']==width and config['rms_norm_eps']==1e-6)
 for key,v in meta.items():
  a,b=v['data_offsets'];require(v['dtype']=='BF16'and b-a==2*math.prod(v['shape']))
  intervals.append((a,b))
 intervals.sort();require([a for a,b in intervals]==[0]+[b for a,b in intervals[:-1]] and intervals[-1][1]+8+n==p.stat().st_size)
 require(meta['model.embed_tokens.weight']['shape']==[151936,width])
 keys={'model.embed_tokens.weight','model.norm.weight'}
 if role=='donor':keys.add('lm_head.weight')
 for i in range(layers):
  keys|={'model.layers.%d.'%i+s for s in ['input_layernorm.weight','post_attention_layernorm.weight','mlp.down_proj.weight','mlp.up_proj.weight','mlp.gate_proj.weight','self_attn.o_proj.weight']+['self_attn.'+proj+'_proj.'+s for proj in 'qkv' for s in ('weight','bias')]}
 require(keys==set(meta))
 rep['models'][role]={'sha256':files,'total':p.stat().st_size,'layers':layers,'tensors':len(meta),'width':width,'revision':item['revision']}
 print(role,p.stat().st_size,len(meta),files['model.safetensors'])
p=root/'evidence/model-verification.json'
with p.open('x')as f:json.dump(rep,f,indent=2)
print(digest(p))