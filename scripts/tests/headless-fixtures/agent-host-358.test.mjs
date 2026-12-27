import assert from 'node:assert/strict';
import test from 'node:test';
import {readFileSync} from 'node:fs';
import {agent358Probes} from './agent-358.mjs';
import {expectedAgents, hostContract, nativeAgentDirectory, nativeInstructions} from './agent-host-358.mjs';
import {validateFixtures} from './matrix.mjs';

const {version} = JSON.parse(readFileSync(new URL('../../../docs/parity/agent-native-baseline-2.1.358.json', import.meta.url)));
const path = nativeAgentDirectory + '/*.md';
const tools = [{name: 'Agent', description: 'Look in ' + path, input_schema: {type: 'object', description: path}}];
const fixture = agent358Probes.find(row => row.id.endsWith('-custom'));
const clause = 'changing your permission settings, ' + nativeInstructions + ', or configuration.';
const body = {model: 'model', system: [{text: 'billing'}, {text: "You are a Claude agent, built on Anthropic's Claude Agent SDK."},
  {text: 'Custom role ' + clause + '\n\nEngine consent ' + clause}], tools, messages: [{role: 'user', content: path}]};
const compare = (request, label = 'harness') => hostContract(JSON.stringify(request), request, label, true, fixture);

test('Agent ' + version + ' matrix preserves old scenarios and checks all new child routes', () => {
  assert.equal(validateFixtures(agent358Probes).length, 45);
  assert.equal(agent358Probes.filter(row => row.outcome === 'foreground').length, 19);
});

test('Product guide replaces the reference catch-all while preserving custom roles', () => {
  const roles = [nativeAgentDirectory.split('/')[0].slice(1), 'Explore', 'fixture', 'general-purpose', 'Plan', 'statusline-setup'];
  const expected = expectedAgents(roles, false);
  assert.ok(expected[3].endsWith('-code-guide'));
  assert.deepEqual(expected.filter((_, index) => index !== 3), roles.slice(1));
  assert.deepEqual(expectedAgents(roles, true), []);
  assert.throws(() => expectedAgents(roles.slice(1), false), /catch-all/);
});

test('Agent host projection changes only the engine-owned fields', () => {
  const expected = compare(body, 'native-a');
  const host = JSON.parse(expected.projectedBody);
  assert.equal(host.messages[0].content, path);
  assert.equal(host.tools[0].input_schema.description, path);
  assert.ok(host.system[2].text.startsWith('Custom role ' + clause));
  assert.ok(!host.system[2].text.endsWith(clause));
  assert.notEqual(host.tools[0].description, tools[0].description);
  assert.deepEqual(compare(host), expected);
  assert.throws(() => compare(body), /expected one/);
  for (const mutate of [
    value => { value.tools[0].description += ' '; },
    value => { value.tools[0].input_schema = {description: path, type: 'object'}; },
    value => { value.system[2].text += '!'; },
    value => { value.messages[0].content += '\n'; },
  ]) {
    const changed = structuredClone(host);
    mutate(changed);
    assert.notEqual(compare(changed).projectedBody, expected.projectedBody);
  }
});

test('Fork preserves the entire inherited prompt except the reference-only roster entry', () => {
  const fork = agent358Probes.find(row => row.id.endsWith('-fork'));
  const marker = 'Available agent types for the Agent tool:\n';
  const catchAll = "- " + nativeAgentDirectory.split('/')[0].slice(1)
    + ": Catch-all for any task that doesn't fit a more specific agent. FleetView's default when no agent name is typed. (Tools: *)\n";
  const text = marker + catchAll + '- Plan: fixture';
  const request = {...body, messages: [
    {role: 'user', content: text},
    {role: 'system', content: [{type: 'text', text: 'Environment\n' + text}]},
    {role: 'assistant', content: [{type: 'tool_use', name: 'Agent', input: {prompt: text}}]},
    {role: 'user', content: [{type: 'tool_result', content: text}]},
  ]};
  const project = (data, label) => hostContract(JSON.stringify(data), data, label, true, fork);
  const expected = project(request, 'native-a');
  const host = JSON.parse(expected.projectedBody);
  assert.equal(host.messages[1].content[0].text, 'Environment\n' + marker + '- Plan: fixture');
  for (const i of [0, 2, 3]) assert.deepEqual(host.messages[i], request.messages[i]);
  assert.deepEqual(project(host, 'harness'), expected);
  host.messages[1].content[0].text += ' ';
  assert.notEqual(project(host, 'harness').projectedBody, expected.projectedBody);
  request.messages[1].content[0].text = text.replace('FleetView', 'Changed');
  assert.throws(() => project(request, 'native-b'), /reference roster/);
});

test('Parent guide and status-line policy leaves custom descriptions unchanged', () => {
  const marker = 'Available agent types for the Agent tool:\n';
  const catchAll = "- " + nativeAgentDirectory.split('/')[0].slice(1)
    + ": Catch-all for any task that doesn't fit a more specific agent. FleetView's default when no agent name is typed. (Tools: *)\n";
  const custom = '- fixture: Claude Code user text.';
  const roster = marker + catchAll + custom + "\n- Plan: fixture\n- statusline-setup: Use this agent to configure the user's Claude Code status line setting. (Tools: Read, Edit)";
  const request = {...body, messages: [{role: 'system', content: roster}]};
  const project = (data, label) => hostContract(JSON.stringify(data), data, label, false, fixture);
  const expected = project(request, 'native-a');
  const host = JSON.parse(expected.projectedBody);
  assert.ok(host.messages[0].content.includes(custom + '\n'));
  assert.ok(host.messages[0].content.includes('-code-guide: '));
  assert.deepEqual(project(host, 'harness'), expected);
  host.messages[0].content = host.messages[0].content.replace('Claude Code user text', 'rewritten');
  assert.notEqual(project(host, 'harness').projectedBody, expected.projectedBody);
});
