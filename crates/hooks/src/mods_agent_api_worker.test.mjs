import assert from 'node:assert/strict';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { tmpdir } from 'node:os';
import { test } from 'node:test';
import { closeModsWorker, loadPrepared, startModsWorker } from './test_mods_worker.mjs';

test('direct agent list and spawn use the Native wrapper and current host API context', async t => {
  const root = await mkdtemp(join(tmpdir(), 'mods-agent-api-'));
  const modulePath = join(root, 'hooks.mjs');
  await writeFile(modulePath, `
    export function register(on) {
      on('agent.offer', async $ => {
        const rows = await $.agent.list({ ignored: true });
        if (rows.length !== 1 || rows[0].id !== 'listed-agent'
            || rows[0].status !== 'running' || rows[0].sentinel.preserved !== true) {
          throw new Error('agent.list did not return the host value unchanged');
        }
        const numbers = rows[0].numbers;
        if (!Number.isNaN(numbers.nan) || numbers.positiveInfinity !== Infinity
            || numbers.negativeInfinity !== -Infinity || !Object.is(numbers.negativeZero, -0)) {
          throw new Error('agent.list exceptional numbers changed across the host boundary');
        }

        const success = await $.agent.spawn({
          prompt: 'do it', model: 'requested-model', name: 'worker', subagentType: 'Explore',
        });
        if (JSON.stringify(success) !== JSON.stringify({
          model: 'resolved-model', agentId: 'loop-id', teammateId: 'worker@team',
        }) || Object.keys(success).join(',') !== 'model,agentId,teammateId') {
          throw new Error('agent.spawn success projection changed');
        }

        const fallback = await $.agent.spawn({
          prompt: 'alpha beta gamma delta epsilon zeta', model: 'fallback-model', effort: 'ignored',
        });
        if (JSON.stringify(fallback) !== JSON.stringify({ model: 'fallback-model' })
            || Object.keys(fallback).join(',') !== 'model') {
          throw new Error('agent.spawn fallback projection changed');
        }

        const emptyStrings = await $.agent.spawn({
          prompt: 'open a panel', description: '', model: null,
          subagentType: null, name: null, cwd: null,
        });
        if (JSON.stringify(emptyStrings) !== JSON.stringify({
          model: '', agentId: 'stable', teammateId: '',
        })) {
          throw new Error('agent.spawn must preserve empty string results');
        }

        const denied = await $.agent.spawn({ prompt: 'deny me' });
        const hostError = await $.agent.spawn({ prompt: 'error me' });
        if (JSON.stringify(denied) !== JSON.stringify({ deny: 'denied' })
            || JSON.stringify(hostError) !== JSON.stringify({ deny: 'host error' })) {
          throw new Error('agent.spawn denial projection changed');
        }

        let promptError;
        try { await $.agent.spawn({ prompt: '  ' }); }
        catch (error) { promptError = error.message; }
        if (promptError !== 'agent-plugin: $.agent.spawn takes { prompt, ... } (a non-empty prompt)') {
          throw new Error('agent.spawn prompt validation changed');
        }
        return { isOffered: true };
      });
      on('tool.call', async $ => {
        const rows = await $.agent.list();
        return { result: rows[0].numbers };
      });
    }
  `);
  t.after(() => rm(root, { recursive: true, force: true }));

  const requests = [];
  const { worker, request } = startModsWorker(t, {
    api(frame) {
      requests.push(frame);
      const spawnIndex = requests.filter(request => request.method === 'agent.spawn').length;
      return frame.method === 'agent.list'
        ? [{
          id: 'listed-agent', status: 'running', sentinel: { preserved: true },
          numbers: { nan: NaN, positiveInfinity: Infinity, negativeInfinity: -Infinity, negativeZero: -0 },
        }]
        : [
          { result: { resolvedModel: 'resolved-model', agentId: 'loop-id', teammate_id: 'worker@team' } },
          { result: { resolvedModel: null, agentId: 9, teammate_id: null } },
          { result: { resolvedModel: '', agentId: 'stable', teammate_id: '' } },
          { deny: 'denied' },
          { isError: true, text: 'host error' },
        ][spawnIndex - 1];
    },
  });

  const loaded = await loadPrepared(request, 1, {
    plugin: 'agent-plugin', storageId: 'agent-plugin@user', tier: 'user',
    root, module: modulePath,
  });
  assert.equal(loaded.kind, 'loaded');

  const dispatched = await request(2, {
    kind: 'dispatch', event: 'agent.offer', input: {
      agent: 'worker', description: 'offer a task', source: 'test',
    }, apiContextTicket: 'host-opaque-origin-ticket',
  });
  assert.equal(dispatched.kind, 'result', JSON.stringify(dispatched));
  assert.equal(dispatched.result.isOffered, true);

  const toolCall = await request(3, {
    kind: 'dispatch', event: 'tool.call', input: { tool: 'ExceptionalNumbers', input: {} },
    apiContextTicket: 'host-opaque-origin-ticket',
  });
  assert.equal(toolCall.kind, 'result', JSON.stringify(toolCall));
  assert(Number.isNaN(toolCall.result.result.nan));
  assert.equal(toolCall.result.result.positiveInfinity, Infinity);
  assert.equal(toolCall.result.result.negativeInfinity, -Infinity);
  assert(Object.is(toolCall.result.result.negativeZero, -0));

  assert.deepEqual(requests.map(({ method, input }) => [method, input]), [
    ['agent.list', {}],
    ['agent.spawn', {
      tool: 'Agent', prompt: 'do it', description: 'do it', run_in_background: true,
      model: 'requested-model', subagent_type: 'Explore', name: 'worker',
    }],
    ['agent.spawn', {
      tool: 'Agent', prompt: 'alpha beta gamma delta epsilon zeta',
      description: 'alpha beta gamma delta epsilon', run_in_background: true,
      model: 'fallback-model',
    }],
    ['agent.spawn', {
      tool: 'Agent', prompt: 'open a panel', description: '', run_in_background: true,
      model: null, subagent_type: null, name: null, cwd: null,
    }],
    ['agent.spawn', {
      tool: 'Agent', prompt: 'deny me', description: 'deny me', run_in_background: true,
    }],
    ['agent.spawn', {
      tool: 'Agent', prompt: 'error me', description: 'error me', run_in_background: true,
    }],
    ['agent.list', {}],
  ]);
  assert(requests.every(request => typeof request.apiContextTicket === 'string'
    && request.apiContextTicket.length > 0));
  assert(requests.slice(0, 6).every(request => request.id === 2),
    'agent offer APIs retain the active dispatch ID');
  assert.equal(requests[6].id, 3, 'tool-call API retains its dispatch ID');
  assert.equal(new Set(requests.map(request => request.apiContextTicket)).size, 1,
    'all direct API calls inherit the dispatch origin ticket');
  assert(requests.every(request => request.plugin === 'agent-plugin'
    && request.storageId === 'agent-plugin@user' && Number.isSafeInteger(request.hookId)));
  assert(requests.every(request => !Object.hasOwn(request, 'hookOrigin')),
    'origin remains host-resolved from the opaque ticket');

  await closeModsWorker(worker);
});

test('agent.spawn hooks can clear the model and profile before reaching host core', async t => {
  const root = await mkdtemp(join(tmpdir(), 'mods-agent-clear-route-'));
  const modulePath = join(root, 'hooks.mjs');
  await writeFile(modulePath, `
    export function register(on) {
      on('agent.spawn', ($, e, next) => {
        const cleared = { ...e, model: null, model_profile: null };
        return e.name === 'with-tier' ? next.to(cleared, 'core') : next(cleared);
      });
    }
  `);
  t.after(() => rm(root, { recursive: true, force: true }));

  const coreInputs = [];
  const { worker, request } = startModsWorker(t, {
    acceptZeroId: true,
    next(frame) {
      coreInputs.push(frame.input);
      return { model: 'inherited-model', agentId: 'child-id' };
    },
  });

  const loaded = await loadPrepared(request, 1, {
    plugin: 'clear-route-plugin', storageId: 'clear-route-plugin@prepend', tier: 'prepend',
    root, module: modulePath,
  });
  assert.equal(loaded.kind, 'loaded', JSON.stringify(loaded));

  for (const [index, name] of ['plain', 'with-tier'].entries()) {
    const input = {
      tool_use_id: `tool-${index}`, prompt: 'inspect', description: 'inspect',
      subagentType: 'general-purpose', provider: { plugin: 'engine', tier: 'core' },
      parentModel: 'parent-model', permissionMode: 'default', background: true, fork: false,
      name, model: 'explicit-model', model_profile: 'explicit-profile',
    };
    const dispatched = await request(index + 2, { kind: 'dispatch', event: 'agent.spawn', input });
    assert.equal(dispatched.kind, 'result', JSON.stringify(dispatched));
    assert.deepEqual(dispatched.result, { model: 'inherited-model', agentId: 'child-id' });
    assert.equal(coreInputs.length, index + 1, 'the host core runs once per dispatch');
    assert.deepEqual(coreInputs[index], { ...input, model: null, model_profile: null },
      'the worker must forward the cleared route instead of falling back to the original route');
  }

  await closeModsWorker(worker);
});

test('$.mcp.connect resolves the raw plugin server through the host API and returns its result', async t => {
  const root = await mkdtemp(join(tmpdir(), 'mods-mcp-connect-'));
  const modulePath = join(root, 'mcp-connect.mjs');
  await writeFile(modulePath, `
    export function register(on) {
      on('tool.call', async $ => {
        const result = await $.mcp.connect({ server: 'jira' });
        if (JSON.stringify(result) !== JSON.stringify({
          isConnected: true, server: 'plugin:demo:jira',
        })) throw new Error('mcp.connect result projection changed');
        return { result };
      });
    }
  `);
  t.after(() => rm(root, { recursive: true, force: true }));

  const apiRequests = [];
  const { worker, request } = startModsWorker(t, {
    api(frame) {
      apiRequests.push(frame);
      return { isConnected: true, server: 'plugin:demo:jira' };
    },
  });

  const loaded = await loadPrepared(request, 1, {
    plugin: 'demo', storageId: 'demo@marketplace', tier: 'user', root, module: modulePath,
  });
  assert.equal(loaded.kind, 'loaded', JSON.stringify(loaded));
  const dispatched = await request(2, {
    kind: 'dispatch', event: 'tool.call', input: { tool: 'ConnectMcp', input: {} },
    apiContextTicket: 'host-opaque-origin-ticket',
  });
  assert.equal(dispatched.kind, 'result', JSON.stringify(dispatched));
  assert.deepEqual(dispatched.result, {
    result: { isConnected: true, server: 'plugin:demo:jira' },
  });
  assert.equal(apiRequests.length, 1);
  assert.equal(apiRequests[0].method, 'mcp.connect');
  assert.deepEqual(apiRequests[0].input, { server: 'jira' });
  assert.equal(apiRequests[0].plugin, 'demo');
  assert.equal(apiRequests[0].storageId, 'demo@marketplace');
  assert.equal(apiRequests[0].apiContextTicket, 'host-opaque-origin-ticket');

  await closeModsWorker(worker);
});
