// Launch the existing Node MCP server with a fixture-only provider and profile.
import {buildServer} from '../../../offload/mcp/server.mjs';
import {StdioServerTransport} from '../../../offload/node_modules/@modelcontextprotocol/sdk/dist/esm/server/stdio.js';

const [workspace, scratch] = process.argv.slice(2);
if (!workspace || !scratch) throw new Error('Test workspace and scratch profile are required');

const env = {
  KVALAH_WORKSPACE: workspace,
  KVALAH_DATA_DIR: scratch,
  KVALAH_SERVICE: 'off',
  KVALAH_CACHE: 'off',
  KVALAH_LAN: '0',
  KVALAH_DASHBOARD: '0',
  KVALAH_STANDALONE: '1',
  KVALAH_MODEL: 'synthetic-fixture',
};
for (const key of ['KVALAH_MCP_PAYLOAD', 'KVALAH_MCP_MAX_CHARS', 'KVALAH_DET_TIMEOUT_MS', 'KVALAH_SECRET_DENY']) {
  if (process.env[key] !== undefined) env[key] = process.env[key];
}
const provider = {
  kind: 'fixture',
  async health() { return {online: false}; },
  async *chat() { throw new Error('This test must never invoke a model'); },
};
const {server, app, configError} = await buildServer({env, provider, log: () => {}});
if (configError || !app) throw new Error('Node oracle failed to start with the fixture profile');

await server.connect(new StdioServerTransport());
process.stdin.once('close', async () => {
  try {
    await app.close();
  } finally {
    process.exit(0);
  }
});
