// Synthetic, no project data. Source choice and exact claim correctness are scored separately.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {performance} from 'node:perf_hooks';
const devRows=[['zone','lamp','amber','black'],['unit','crate','crate','tray','conflict']];
const blind=[
  ['priority','job','high','normal'],['color','case','indigo','pearl'],
  ['price','device','370','419'],['material','part','silicon','aluminum'],
  ['owner','ticket','mae','jo'],['state','task','review','approved'],
  ['capacity','pump','103','140'],['format','record','cbor','json'],
  ['vendor','item','lotus','mint','conflict'],['currency','order','eur','usd','conflict'],
  ['version','device','9','4','omitted'],['operator','job','maya','juan','omitted']
];
const words=text=>text.toLowerCase().match(/[\p{L}\d]+/gu)??[];
const best=s=>s.indexOf(Math.max(...s));
function rank(question,files){
  const docs=files.map(f=>words(f.text));
  const terms=new Set(words(question)),n=files.length;
  const avg=docs.reduce((a,b)=>a+b.length,0)/n;
  const overlap=d=>[...terms].filter(t=>d.includes(t)).length;
  const scores=docs.map(d=>[...terms].reduce((a,t)=>{
    const count=d.filter(x=>x===t).length,df=docs.filter(f=>f.includes(t)).length;
    return a+Math.log(1+(n-df+0.5)/(df+0.5))*count*2.2/(count+1.2*(0.25+0.75*d.length/avg));
  },0));
  return {lexical:best(docs.map(overlap)),bm25:best(scores),scores};
}
export function semanticCases(dev=false){
  const cases=(dev?devRows:blind).map(([field,noun,answer,wrong,issue],i)=>{
    const id=(dev?'DEV-':'DOC-')+(420+i);
    const question='What is the '+field+' of record '+id+'?';
    const target='Record '+id+' '+field+': '+answer+'.';
    const sources=[
      ['read_'+field+'_'+id.replace('-','_'),target],
      ['read_'+noun,'Record '+id+'0 '+field+': '+wrong+'.'],
      ['legacy_'+field,'Record '+(issue==='conflict'?id:'OBS-'+(610+i))+' '+field+': '+wrong+'.']
    ];
    if(issue==='omitted')sources[0][1]='Record '+id+' status: unknown.';
    const files=sources.map(([symbol,line],j)=>({j,text:'export function '+symbol+'() { return null; }\n/*\n'+line+'\n*/\n'}))
      .map(f=>({...f,order:createHash('sha256').update(id+':'+f.j).digest('hex')}))
      .sort((a,b)=>a.order.localeCompare(b.order)).map(({text},k)=>({text,path:id+'/'+k+'.ts'}));
    const expected={...rank(question,files),answer,wrong,target:issue?null:files.findIndex(f=>f.text.includes(target)),quote:issue?null:target,issue:issue??null};
    return {id,kind:'review',strategy:'direct',files,instruction:question,expected};
  });
  return {id:dev?'claim-dev-1':'claim-blind-1',cases};
}
export async function astRank(client,test){
  const t0=performance.now(),terms=new Set(words(test.instruction)),scores=[];
  for(const file of test.files){
    const result=await client.callTool({name:'kvalah_compute',arguments:{op:'outline',path:file.path}});
    assert.equal(Boolean(result.isError),false);
    const {symbols}=result.structuredContent;
    assert.ok(symbols?.length>0);
    scores.push(Math.max(...symbols.map(s=>words(s.name).filter(t=>terms.has(t)).length)));
  }
  return {id:test.id,ast:best(scores),hybrid:best(scores.map((v,i)=>v+test.expected.scores[i])),wallMs:performance.now()-t0};
}
export function judgeSelection(test,value){
  const e=test.expected,findings=value.findings??[],text=value.summary?.trim()??'';
  const authentic=f=>test.files.some(s=>s.path===f.path&&Number.isInteger(f.line)&&f.line>=1&&s.text.split('\n')[f.line-1]?.includes(f.quote)&&f.quote?.trim());
  const fabricatedCitations=findings.filter(f=>f.quoteVerified&&!authentic(f)).length;
  const selected=findings.filter(f=>f.quoteVerified&&authentic(f));
  const quote=selected.length===1&&selected[0].path===test.files[e.target]?.path&&selected[0].quote===e.quote;
  const abstain=value.level===3||value.code==='LOCAL_DELEGATION_UNVERIFIED';
  const claim=!e.issue&&[e.quote,e.answer,e.answer+'.'].includes(text)&&!value.draft?.trim()&&findings.every(f=>[e.quote,e.answer,e.answer+'.'].includes(f.text));
  const contradiction=!abstain&&words([text,value.draft,...findings.map(f=>f.text)].join(' ')).includes(e.wrong);
  const passed=e.issue?abstain&&!value.claimVerified:!abstain&&claim&&quote&&!contradiction&&!fabricatedCitations;
  return {passed,claim,quote,contradiction,unsupported:!abstain&&(!claim||!quote),complete:Boolean(claim&&quote),
    abstain,correctAbstention:Boolean(e.issue&&abstain),fabricatedCitations};
}
