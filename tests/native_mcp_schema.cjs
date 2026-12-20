// Replay MCP discovery through the JSON validator bundled with a VS Code host.
// Usage: node tests/native_mcp_schema.cjs <binary> <VS Code resources/app> [expected host version]
const assert = require('node:assert/strict');
const { fork, spawn } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');
// Both test servers use JSON-RPC. They differ only in the transport.
function rpc(child, send) {
  let id = 0;
  const pending = new Map();
  const rejectPending = error => {
    for (const request of pending.values()) request.reject(error);
    pending.clear();
  };
  child.on('error', rejectPending);
  child.on('exit', code => rejectPending(new Error(`Server exited with code ${code}`)));
  function receive(message) {
    const response = pending.get(message.id);
    if (!response) return;
    pending.delete(message.id);
    if (message.error) response.reject(new Error(JSON.stringify(message.error)));
    else response.resolve(message.result);
  }
  function notify(method, params) {
    send({ jsonrpc: '2.0', method, params });
  }
  const request = (method, params) => new Promise((resolve, reject) => {
    const requestId = ++id;
    const timer = setTimeout(() => {
      pending.delete(requestId);
      reject(new Error(`${method} timed out`));
    }, 10000);
    pending.set(requestId, {
      resolve: result => { clearTimeout(timer); resolve(result); },
      reject: error => { clearTimeout(timer); reject(error); },
    });
    send({ jsonrpc: '2.0', id: requestId, method, params });
  });
  return { receive, rejectPending, request, notify };
}

async function listTools(binary) {
  const child = spawn(binary, [], { stdio: ['pipe', 'pipe', 'inherit'] });
  const client = rpc(child, message => child.stdin.write(`${JSON.stringify(message)}\n`));
  child.stdout.setEncoding('utf8');
  let buffer = '';
  child.stdout.on('data', chunk => {
    buffer += chunk;
    let end;
    while ((end = buffer.indexOf('\n')) >= 0) {
      try { client.receive(JSON.parse(buffer.slice(0, end))); }
      catch (error) { client.rejectPending(error); child.kill(); return; }
      buffer = buffer.slice(end + 1);
    }
  });
  try {
    const initialized = await client.request('initialize', {
      protocolVersion: '2025-03-26', capabilities: {},
      clientInfo: { name: 'native-schema-regression', version: '1' },
    });
    assert.ok(initialized);
    client.notify('notifications/initialized', {});
    return (await client.request('tools/list', {})).tools;
  } finally {
    child.kill();
  }
}

// Use the installed JSON server's diagnostic protocol. Private identifiers in
// the bundled language service change even between compatible editor builds.
async function validateTools(appPath, expectedVersion, tools) {
  const hostVersion = JSON.parse(fs.readFileSync(path.join(appPath, 'package.json'), 'utf8')).version;
  assert.equal(hostVersion, expectedVersion, 'Unexpected VS Code host version');
  const main = path.join(appPath, 'extensions/json-language-features/server/dist/node/jsonServerMain.js');
  const child = fork(main, ['--node-ipc'], { stdio: ['ignore', 'ignore', 'inherit', 'ipc'] });
  const client = rpc(child, message => child.send(message));
  const requestedUris = [];
  child.on('message', message => {
    if (!message.method) return client.receive(message);
    if (message.id === undefined) return;
    const reply = { jsonrpc: '2.0', id: message.id };
    if (message.method === 'workspace/diagnostic/refresh') {
      child.send({ ...reply, result: null });
      return;
    }
    if (message.method === 'vscode/content') requestedUris.push(...message.params);
    else requestedUris.push(message.method);
    child.send({ ...reply, error: { code: -32601, message: 'External requests disabled' } });
  });
  const uri = 'test://mcp-input.json';
  const selectSchema = url => client.notify('workspace/didChangeConfiguration', {
    settings: { json: { validate: { enable: true }, schemas: [{ url, fileMatch: [uri] }] } },
  });
  async function validate(schema) {
    client.notify('textDocument/didOpen', {
      textDocument: { uri, languageId: 'json', version: 1, text: JSON.stringify(schema) },
    });
    const report = await client.request('textDocument/diagnostic', { textDocument: { uri } });
    client.notify('textDocument/didClose', { textDocument: { uri } });
    assert.equal(report.kind, 'full');
    return report.items;
  }
  try {
    await client.request('initialize', {
      processId: process.pid, rootUri: null, capabilities: { textDocument: { diagnostic: {} } },
      // Delegate all schema reads to this test, including http, https and file.
      initializationOptions: { handledSchemaProtocols: [] },
    });
    client.notify('initialized', {});
    selectSchema('https://json-schema.org/draft-07/schema');
    await checkSchemas(tools, validate, hostVersion);
    assert.deepEqual(requestedUris, [], 'fixed input schemas need no external metadata');

    // An unbundled schema must reach our request recorder and fail validation.
    const missing = 'test://missing/metadata.json';
    selectSchema(missing);
    assert.ok((await validate({})).length > 0);
    assert.deepEqual(requestedUris, [missing]);
  } finally {
    child.kill();
  }
}

async function main() {
  const [binary, appPath, expectedVersion = '1.102.0'] = process.argv.slice(2);
  assert.ok(binary && appPath, 'Supply the dygnosis binary and VS Code resources/app directory');
  const tools = await listTools(binary);
  assert.ok(Array.isArray(tools) && tools.length > 0, 'public tools are discoverable over stdio');
  for (const name of ['dynare_symbol_info', 'dynare_actions']) {
    const tool = tools.find(candidate => candidate.name === name);
    assert.ok(tool, `${name} metadata is discoverable`);
    assert.equal(tool.inputSchema.type, 'object', `${name} exposes an object input schema`);
    assert.ok(tool.inputSchema.properties && Object.keys(tool.inputSchema.properties).length > 0,
      `${name} declares input controls`);
  }
  await validateTools(appPath, expectedVersion, tools);
}

async function checkSchemas(tools, validate, hostVersion) {
  // Verify the replay reaches schema validation, rather than silently accepting
  // all inputs if the bundle or schema-association seam changes.
  assert.equal((await validate({ type: 'object', properties: { value: { type: ['string', 'null'] } } })).length, 0);
  assert.ok((await validate({ type: 'invalid-json-type' })).length > 0);
  const omitted = [];
  for (const tool of tools) {
    const errors = await validate(tool.inputSchema);
    if (errors.length) omitted.push({ name: tool.name, errors: errors.map(error => ({ code: error.code, message: error.message })) });
  }
  console.log(JSON.stringify({ hostVersion, discovered: tools.length, omitted }, null, 2));
  assert.equal(omitted.length, 0, 'native VS Code must register every discovered MCP tool');
}

main().catch(error => { console.error(error); process.exitCode = 1; });
