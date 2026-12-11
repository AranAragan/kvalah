import assert from 'node:assert/strict';
import path from 'node:path';
import {tmpdir} from 'node:os';
import {mkdtemp, rm, rmdir, writeFile} from 'node:fs/promises';
import {Client} from '../../../offload/node_modules/@modelcontextprotocol/sdk/dist/esm/client/index.js';
import {StdioClientTransport} from '../../../offload/node_modules/@modelcontextprotocol/sdk/dist/esm/client/stdio.js';

const binary = path.resolve(process.argv[2]);
const root = await mkdtemp(path.join(tmpdir(), 'kvalah native mcp sdk '));
const notes = path.join(root, 'notes.rs');
const modulePath = path.join(root, 'fixture.ts');
const operations = ['search','outline','symbols','references','deps','hash','stats','todo'];
const client = new Client({name:'kvalah-offload-sdk-fixture',version:'1.0.0'});
try {
  await writeFile(notes, '// TODO SDK и Unicode\n');
  await writeFile(modulePath, 'export function Привет() { return 7; }\n');
  const transport = new StdioClientTransport({
    command:binary,
    args:['--workspace',root],
    env:{PATH:'',KVALAH_MCP_PAYLOAD:'both'},
    stderr:'pipe',
  });
  await client.connect(transport);
  assert.equal(client.getServerVersion().name, 'kvalah-offload-mcp');
  const {tools} = await client.listTools();
  assert.deepEqual(tools.map(tool=>tool.name).sort(), ['kvalah_compute','kvalah_status']);
  assert(tools.every(tool=>tool.annotations.readOnlyHint));
  assert.deepEqual(tools.find(tool=>tool.name==='kvalah_compute').inputSchema.properties.op.enum,operations);
  const status=await client.callTool({name:'kvalah_status',arguments:{}});
  assert.deepEqual(status.structuredContent.deterministic.ops,operations);
  assert.equal(status.structuredContent.analyzers.syntactic.engine,'tree-sitter');
  assert.equal(status.structuredContent.analyzers.typeResolved,false);
  const checks=[
    [{op:'search',pattern:'Unicode'}, value=>value.matches[0].path==='notes.rs'],
    [{op:'outline',path:'fixture.ts'}, value=>value.symbols[0].name==='Привет'&&value.complete],
    [{op:'symbols',name:'Привет'}, value=>value.symbols[0].precision==='syntactic'],
    [{op:'references',name:'Привет'}, value=>value.totalMatches===1&&value.precision==='textual'],
    [{op:'deps'}, value=>value.files===1&&value.filesParsed===1&&value.complete],
    [{op:'hash',paths:['fixture.ts']}, value=>/^[a-f0-9]{64}$/.test(value.files[0].sha256)],
    [{op:'stats'}, value=>value.files===2],
    [{op:'todo'}, value=>value.matches[0].path==='notes.rs'],
  ];
  for (const [args,check] of checks) {
    const result=await client.callTool({name:'kvalah_compute',arguments:args});
    assert(!result.isError,JSON.stringify(result));
    assert(check(result.structuredContent),JSON.stringify({args,result}));
    assert.deepEqual(JSON.parse(result.content[0].text),result.structuredContent);
  }
  console.log(JSON.stringify({status:'PASS',client:'MCP SDK 1.32.2',pathWithoutNode:true,operations}));
} finally {
  await client.close();
  await rm(notes,{force:true});
  await rm(modulePath,{force:true});
  await rmdir(root);
}
