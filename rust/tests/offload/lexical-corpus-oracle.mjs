// Accept only the manifest of the immutable public compiler sample.
// Run separately from Kvalah with no TS project config, no project build and no emit.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {createRequire} from 'node:module';
import fs from 'node:fs';
import path from 'node:path';
const [compiler,dir,report]=process.argv.slice(2);
const sha=s=>createHash('sha256').update(s).digest('hex');
const pin='3ae902c92cc44dace175c0e69e13a4b0899f6983c6121d76b9ab8dd5795e7675';
const manifest='708ab34f80dfa6dfc97b840c60be4429890739a1080c311817c08483b840cbcb';
assert.equal(sha(fs.readFileSync(compiler)),pin);
const ts=createRequire(import.meta.url)(path.resolve(compiler));
assert.equal(ts.version,'5.9.3');
const {rows,names}=JSON.parse(fs.readFileSync(report,'utf8')).typescript;
assert.equal(rows.length,77);
assert.equal(names.length,77);
const root=fs.realpathSync(dir);
const entries=names.map(n=>{
 assert(/^src\/compiler\/(?:(?:_namespaces|factory|transformers(?:\/(?:declarations|module))?)\/)?[\w.-]+\.ts$/.test(n));
 const p=path.join(root,n);
 assert.equal(fs.realpathSync(p),p);
 const meta=fs.lstatSync(p);
 assert(meta.isFile()&&meta.nlink===1&&meta.size<=8*1024*1024);
 const buf=fs.readFileSync(p);
 return [n,sha(buf),buf];
});
assert.equal(sha('['+entries.map(([n,h])=>'['+JSON.stringify(n)+', '+JSON.stringify(h)+']').join(', ')+']'),manifest);
// Fixed reference extracted independently from the historical TypeScript
// compiler oracle. New verified links are welcome, lost links are not.
const baseline=JSON.parse(fs.readFileSync(new URL('./ns02-required-links.json',import.meta.url),'utf8'));
assert.equal(sha(JSON.stringify(baseline)),"f0514773edb35520be20b8e864bc6fbcdbedeba797f864d11aaad14b981144d9");
assert.equal(baseline.length,names.length);
const out={manifest,typescript:ts.version,compilerSha256:pin,verified:0,incorrect:0,filesWithLinks:0,admittedFiles:0,parameterReferenceSites:0,parameterSitesFound:0,links:[]};
for(const [i,row] of rows.entries()){
 if(!row.links)continue;
 out.admittedFiles++;
 if(row.links.length)out.filesWithLinks++;
 const src=entries[i][2].toString('utf8');
 const name='unit.ts';
 const file=ts.createSourceFile(name,src,ts.ScriptTarget.Latest,true);
 const options={noLib:true,noEmit:true,noResolve:true,types:[],module:ts.ModuleKind.ESNext};
 const host={
  fileExists:p=>p===name,readFile:p=>p===name?src:undefined,getSourceFile:p=>p===name?file:undefined,
  getDefaultLibFileName:()=>'',getCurrentDirectory:()=>'',getCanonicalFileName:p=>p,
  useCaseSensitiveFileNames:()=>true,getNewLine:()=>'\n',writeFile:()=>assert.fail(),
  resolveModuleNames:list=>list.map(()=>undefined)
 };
 const prog=ts.createProgram([name],options,host),checker=prog.getTypeChecker();
 const bytes=new Map();
 let offset=0;
 for(let j=0;j<src.length;){
   bytes.set(j,offset);
   const cp=src.codePointAt(j);
   offset+=cp<128?1:cp<2048?2:cp<65536?3:4;
   j+=cp<65536?1:2;
 }
 const expected=new Map(row.links);
 assert.equal(expected.size,row.resolved);
 const oracle=new Map();
 function visit(n){
  if(ts.isIdentifier(n)){
   const pos=bytes.get(n.getStart());
   const decl=checker.getSymbolAtLocation(n)?.valueDeclaration;
   if(decl?.name&&decl.getSourceFile()===file){
    const offset=bytes.get(decl.name.getStart());
    if(expected.has(pos))oracle.set(pos,offset);
    // Broad recall denominator includes parameter uses in complex functions.
    // Exclude declaration names, property names and type-only nodes.
    if(n!==decl.name && ts.isParameter(decl) && ts.isIdentifier(decl.name)
     && !ts.isPartOfTypeNode(n) && !ts.isDeclarationName(n)
     && !(ts.isPropertyAccessExpression(n.parent)&&n.parent.name===n)){
      out.parameterReferenceSites++;
      if(expected.get(pos)===offset)out.parameterSitesFound++;
    }
   }
  }
  ts.forEachChild(n,visit);
 }
 visit(file);
 for(const [use,to] of expected){
   const want=oracle.get(use)??null;
   out.links.push({fileIndex:i,use,actual:to,oracle:want});
   if(want===to) out.verified++;else out.incorrect++;
 }
}
const verified=new Set(out.links.filter(x=>x.actual===x.oracle)
 .map(x=>[x.fileIndex,x.use,x.actual].join('/')));
const required=baseline.flatMap((links,index)=>links.map(([use,to])=>[index,use,to].join('/')));
assert.equal(new Set(required).size,14573);
out.missingRequired=required.filter(key=>!verified.has(key)).length;
out.abstainedFiles=rows.length-out.admittedFiles;
out.precision=out.verified/(out.verified+out.incorrect||1);
out.parameterRecall=out.parameterSitesFound/(out.parameterReferenceSites||1);
console.log(JSON.stringify(out,null,2));
assert.equal(out.missingRequired,0,'previously verified links disappeared');
assert(out.verified>0);
assert.equal(out.incorrect,0);
