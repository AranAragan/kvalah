import { createReadStream } from 'node:fs';
import { stat } from 'node:fs/promises';
import { createInterface } from 'node:readline';

const TRACE_BYTES = 64 * 1024 * 1024;
const REQUEST = /\[work\] ([A-Z][A-Z_0-9]+) done in (\d+(?:\.\d+)?) ms/;
const BUFFERS = /(?<device>[A-Za-z0-9_:.[\]-]+)\s+(?<type>KV|model|compute) buffer size =\s*(?<mib>\d+(?:\.\d+)?) MiB/;

function measure(result, name, ms) {
  const entry = result[name] ??= { count: 0, total_ms: 0, peak_ms: 0 };
  entry.count++;
  entry.total_ms += ms;
  entry.peak_ms = Math.max(entry.peak_ms, ms);
}

export async function readInferenceTrace(file) {
  const result = {
    status: 'MEASURED',
    requests: {},
    buffers: [],
    serialized_graphs: 0,
    graph_destination_build: {},
    sync_barriers: 0,
    handshakes: { connected: 0, failures: 0 },
    per_layer_execution_ms: null,
    gpu_sync_ms: null,
  };
  try {
    const info = await stat(file);
    result.truncated = info.size > TRACE_BYTES;
    const input = createReadStream(file, { start: Math.max(0, info.size - TRACE_BYTES) });
    const lines = createInterface({ input, crlfDelay: Infinity });
    for await (const line of lines) {
      const request = line.match(REQUEST);
      if (request) measure(result.requests, request[1], Number(request[2]));
      const build = line.match(/\[graph_compute\] device: (\d+), graph build: (\d+(?:\.\d+)?) ms/);
      if (build) measure(result.graph_destination_build, build[1], Number(build[2]));
      const buf = line.match(BUFFERS);
      if (buf && result.buffers.length < 128) {
        result.buffers.push({ device: buf.groups.device, type: buf.groups.type, mib: Number(buf.groups.mib) });
      }
      if (line.includes('serialized graph:')) result.serialized_graphs++;
      if (line.includes('[work] sync barrier')) result.sync_barriers++;
      if (line.includes('[start] connected to ')) result.handshakes.connected++;
      if (line.includes('RPC handshake failed')) result.handshakes.failures++;
    }
  } catch (error) {
    result.status = error.code === 'ENOENT' ? 'NOT AVAILABLE' : 'READ_ERROR';
    result.error_code = error.code ?? null;
  }
  result.rpc_trace_observed = Object.keys(result.requests).length > 0;
  return result;
}
