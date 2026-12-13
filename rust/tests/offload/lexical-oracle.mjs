// Test-only oracle for the two fixed strings used by semantic::tests.
// No tsconfig, real workspace, plugins, build step, or project execution.
import fs from 'node:fs';
import {createHash} from 'node:crypto';
import {createRequire} from 'node:module';
import path from 'node:path';
import assert from 'node:assert/strict';
const [compiler,log]=process.argv.slice(2);
const pin='3ae902c92cc44dace175c0e69e13a4b0899f6983c6121d76b9ab8dd5795e7675';
const js=path.resolve(compiler);
assert.equal(createHash('sha256').update(fs.readFileSync(js)).digest('hex'),pin);
const ts=createRequire(import.meta.url)(js);
assert.equal(ts.version,'5.9.3');
const sources=new Map([
 ['a.ts','export function increment(x: number): number { return x + 1; }'],
 ['b.ts',"import { increment as step } from './a.ts'; const x: number = 5; function calc(x: number) { { const x = 6; step(x); } return step(x); } calc(x); missing();"]
]);
const options={noLib:true,noEmit:true,allowImportingTsExtensions:true,types:[],module:ts.ModuleKind.ESNext};
const host={
 fileExists:p=>sources.has(p),readFile:p=>sources.get(p),
 getSourceFile:(p,lang)=>sources.has(p)?ts.createSourceFile(p,sources.get(p),lang,true):undefined,
 getDefaultLibFileName:()=>'',getCurrentDirectory:()=>'',getCanonicalFileName:p=>p,
 useCaseSensitiveFileNames:()=>true,getNewLine:()=>'\n',writeFile:()=>assert.fail(),
 resolveModuleNames:names=>names.map(n=>n==='./a.ts'?{resolvedFileName:'a.ts',extension:ts.Extension.Ts}:undefined)
};
const program=ts.createProgram([...sources.keys()],options,host);
const checker=program.getTypeChecker();
const loc=n=>({path:n.getSourceFile().fileName,byte:Buffer.byteLength(n.getSourceFile().text.slice(0,n.getStart()))});
const rows=[];
function visit(n){
 if(ts.isImportDeclaration(n))return;
 if(ts.isIdentifier(n)&&n!==n.parent.name){
  let s=checker.getSymbolAtLocation(n);
  if(s?.flags & ts.SymbolFlags.Alias)s=checker.getAliasedSymbol(s);
  const d=s?.valueDeclaration?.name;
  rows.push([loc(n),d?loc(d):null]);
 }
 ts.forEachChild(n,visit);
}
for(const src of program.getSourceFiles())visit(src);
const actual=JSON.parse(fs.readFileSync(log,'utf8').match(/^ns02 oracle=(.*)$/m)[1]);
const report={typescript:ts.version,compilerSha256:pin,oracle:rows,rust:actual,resolved:rows.filter(x=>x[1]).length,unresolved:rows.filter(x=>!x[1]).length};
console.log(JSON.stringify(report,null,2));
assert.equal(report.resolved,7);
assert.equal(report.unresolved,1);
assert.deepEqual(actual,rows);
