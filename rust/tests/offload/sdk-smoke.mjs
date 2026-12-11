import assert from 'node:assert/strict';
import path from 'node:path';
import {tmpdir} from 'node:os';
import {mkdtemp, rm, rmdir, writeFile} from 'node:fs/promises';
import {Client} from '../../../offload/node_modules/@modelcontextprotocol/sdk/dist/esm/client/index.js';
import {StdioClientTransport} from '../../../offload/node_modules/@modelcontextprotocol/sdk/dist/esm/client/stdio.js';

const binary = path.resolve(process.argv[2]);
const root = await mkdtemp(path.join(tmpdir(), 'kvalah native mcp sdk '));
const file = path.join(root, 'notes.rs');
const client = new Client({name:'kvalah-l1-sdk-fixture',version:'1.0.0'});
try {
  await writeFile(file, '// TODO SDK и Unicode\n');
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
  const result = await client.callTool({name:'kvalah_compute',arguments:{op:'todo'}});
  assert.equal(result.structuredContent.matches[0].path,'notes.rs');
  assert.deepEqual(JSON.parse(result.content[0].text),result.structuredContent);
  console.log(JSON.stringify({status:'PASS',client:'MCP SDK 1.32.2',pathWithoutNode:true}));
} finally {
  await client.close();
  await rm(file,{force:true});
  await rmdir(root);
}
