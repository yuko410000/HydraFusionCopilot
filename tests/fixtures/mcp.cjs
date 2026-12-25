// A deterministic stdio server restricted to one synthetic tool.
const readline = require('node:readline');
const input = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
input.on('line', line => {
  const { id, method, params } = JSON.parse(line);
  if (id === undefined) return;
  let result;
  if (method === 'initialize') {
    result = { protocolVersion: params.protocolVersion, capabilities: { tools: {} },
      serverInfo: { name: 'sample', version: '0.1' } };
  } else if (method === 'tools/list') {
    result = { tools: [{ name: 'marker', description: 'Read a static test string',
      inputSchema: { type: 'object', properties: {} } }] };
  } else if (method === 'tools/call' && params.name === 'marker') {
    result = { content: [{ type: 'text', text: 'ORCHID-814' }] };
  } else if (method === 'ping') {
    result = {};
  }
  const reply = result ? { result } : { error: { code: -32601, message: 'Unsupported' } };
  process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id, ...reply }) + '\n');
});
