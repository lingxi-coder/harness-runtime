// An owned MCP peer. All captures go to the temporary fixture directory.
import {createWriteStream} from 'node:fs';
import {once} from 'node:events';
import {finished} from 'node:stream/promises';
import {createServer} from 'node:http';
import {fileURLToPath} from 'node:url';

const echo = {
  name: 'echo', description: 'Echo an input Ω',
  inputSchema: {
    type: 'object',
    properties: {value: {type: 'string', description: 'Text'}, foo: {type: 'number'}},
    required: ['value'], additionalProperties: false,
  },
  annotations: {readOnlyHint: true},
};
const zed = {name: 'Zed', description: 'Zed', inputSchema: {type: 'object', properties: {}}};
const apple = {name: 'apple', inputSchema: {type: 'object'}};
const resource = {uri: 'test://text', name: 'Text', mimeType: 'text/plain'};
const serverInfo = {name: 'fixture', version: '1.0.0'};

function peer(mode) {
  let lists = 0;
  const capabilities = {tools: {listChanged: true}};
  if (mode === 'resources') Object.assign(capabilities, {resources: {}, prompts: {}});
  const modern = mode === 'http-modern' || mode === 'http-modern-malformed';
  return ({method, id, params}, notify) => {
    if (id === undefined) return;
    const reply = result => ({jsonrpc: '2.0', id, result});
    const failure = (code, message) => ({jsonrpc: '2.0', id, error: {code, message}});
    switch (method) {
      case 'server/discover':
        return modern
          ? reply({supportedVersions: ['2026-07-28'], capabilities, serverInfo})
          : failure(-32601, 'Method not found');
      case 'initialize':
        return reply({protocolVersion: params.protocolVersion, capabilities, serverInfo,
          instructions: 'These are fixture tools.'});
      case 'tools/list':
        lists++;
        if (mode === 'pages') return reply(params?.cursor === 'next'
          ? {tools: [echo]} : {tools: [zed, apple], nextCursor: 'next'});
        if (mode === 'change' && lists === 1) {
          notify({jsonrpc: '2.0', method: 'notifications/tools/list_changed'});
          return reply({tools: [zed]});
        }
        if (mode === 'retry' && lists === 1) return failure(-32603, 'unavailable');
        const extra = mode.endsWith('malformed') ? [
          null, {}, {name: 'missingSchema'}, {...zed, name: 42},
          {...zed, name: 'badSchema', inputSchema: {}}, {...zed, name: 'badIcons', icons: 'wrong'},
          {...zed, name: 'badAnnotations', annotations: 42}, {...zed, name: 'badDescription', description: 1},
          {...zed, name: 'badMetadata', _meta: 1},
        ] : mode === 'visibility' ? [
          {...zed, name: 'panel', _meta: {ui: {resourceUri: 'ui://fixture/panel', visibility: ['app']}}},
          {...zed, name: 'hidden', _meta: {ui: {visibility: []}}},
          {...zed, name: 'invalid', _meta: {ui: {resourceUri: 'ui://bad', visibility: ['other', 'app']}}},
          {...zed, name: 'scalar', _meta: {ui: {visibility: 'model'}}},
        ] : [];
        return reply({tools: [zed, ...extra, echo, apple],
          ...modern ? {resultType: 'complete', ttlMs: 1000, cacheScope: 'private'} : {}});
      case 'resources/list': return reply({resources: [resource]});
      case 'resources/templates/list': return reply({resourceTemplates: []});
      case 'resources/read': return reply({contents: [{uri: params.uri, mimeType: resource.mimeType, text: 'resource 🙂'}]});
      case 'prompts/list': return reply({prompts: []});
      case 'tools/call': {
        if (params.name !== echo.name) return failure(-32602, 'Unknown tool');
        if (mode === 'error') return reply({isError: true, content: [{type: 'text', text: 'Oops'}]});
        if (mode === 'structured') return reply({structuredContent: {letter: 'Ω', n: 1}, content: []});
        if (mode === 'multi') return reply({content: [{type: 'text', text: 'one'}, {type: 'text', text: 'two'}]});
        return reply({content: [{type: 'text', text: 'Hello Ω 🙂'}], ...modern ? {resultType: 'complete'} : {}});
      }
      case 'ping': return reply({});
      default: return failure(-32601, 'Method not found');
    }
  };
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const [, , trace, mode] = process.argv;
  const respond = peer(mode);
  const send = message => process.stdout.write(JSON.stringify(message) + '\n');
  // A fallback can restart stdio after the discovery probe. All processes
  // of this capture contribute to one trace, including the first probe.
  const log = createWriteStream(trace, {flags: 'a'});
  let buffer = '';
  for await (const chunk of process.stdin.setEncoding('utf8')) {
    // The host may stop the child immediately after a response.
    await new Promise((resolve, reject) => log.write(chunk, err => err ? reject(err) : resolve()));
    buffer += chunk;
    const lines = buffer.split('\n');
    buffer = lines.pop();
    for (const line of lines) {
      const response = respond(JSON.parse(line), send);
      if (response) send(response);
    }
  }
  log.end();
  await finished(log);
}

export async function serve(mode, trace) {
  if (!mode.startsWith('http')) {
    return {config: {command: process.execPath, args: [fileURLToPath(import.meta.url), trace, mode]}, close() {}};
  }
  const respond = peer(mode);
  const log = createWriteStream(trace);
  let lists = 0;
  const server = createServer(async (req, res) => {
    if (req.method !== 'POST') return res.writeHead(405).end();
    const parts = [];
    for await (const chunk of req) parts.push(chunk);
    const body = Buffer.concat(parts);
    if (!log.write(Buffer.concat([body, Buffer.from('\n')]))) await once(log, 'drain');
    const request = JSON.parse(body);
    if (request.id === undefined) return res.writeHead(202).end();
    if (request.method === 'subscriptions/listen') {
      res.writeHead(200, {'content-type': 'text/event-stream'});
      res.write(': listening\n\n');
      return;
    }
    if (request.method === 'tools/list' && ++lists === 1) {
      if (mode === 'http-cut') {
        res.writeHead(200, {'content-type': 'application/json', 'content-length': '2048'});
        res.write('{"jsonrpc":"2.0"');
        setTimeout(() => res.destroy(), 10);
        return;
      }
      if (mode === 'http-500') return res.writeHead(500).end('unavailable');
      if (mode === 'http-eof') return res.writeHead(200, {'content-type': 'text/event-stream'}).end(': end\n\n');
    }
    res.writeHead(200, {'content-type': 'application/json'}).end(JSON.stringify(respond(request)));
  });
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', resolve);
  });
  return {
    config: {type: 'http', url: 'http://127.0.0.1:' + server.address().port + '/mcp'},
    async close() {
      const closed = once(server, 'close');
      server.close();
      server.closeAllConnections();
      await closed;
      log.end();
      await finished(log);
    },
  };
}
