// Recheck the native command-only SDK fixture with an isolated CLI and the
// local /agents response. No login, model request or project files required.
// node scripts/tests/headless-fixtures/commands-358.mjs [path-to-claude]
import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {mkdirSync, mkdtempSync, readFileSync, rmSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';

const binary = process.argv[2] ?? 'claude';
const fixture = new URL('../../../crates/runtime/tests/fixtures/native_commands_358/initialize.jsonl', import.meta.url);
const root = mkdtempSync(join(tmpdir(), 'commands-358-'));
try {
  const cwd = join(root, 'workspace');
  const home = join(root, 'home');
  mkdirSync(cwd);
  mkdirSync(home);
  const options = {
    cwd, encoding: 'utf8', timeout: 30000,
    env: {
      PATH: process.env.PATH, HOME: home, LANG: 'en_US.UTF-8',
      CLAUDE_CONFIG_DIR: join(home, 'config'),
      ANTHROPIC_API_KEY: 'sk-ant-local-fixture', ANTHROPIC_BASE_URL: 'http://127.0.0.1:9',
      CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: '1', DISABLE_AUTOUPDATER: '1',
      DISABLE_ERROR_REPORTING: '1', DISABLE_TELEMETRY: '1', CLAUDE_CODE_MAX_RETRIES: '0',
    },
  };
  assert.equal(execFileSync(binary, ['--version'], options).trim(), '2.1.358 (Claude Code)');
  const input = [
    {type: 'control_request', request_id: 'a', request: {subtype: 'initialize'}},
    {type: 'user', message: {role: 'user', content: '/agents'}, parent_tool_use_id: null, session_id: ''},
  ].map(row => JSON.stringify(row)).join('\n') + '\n';
  const raw = execFileSync(binary, [
    '-p', '--input-format', 'stream-json', '--output-format', 'stream-json', '--verbose',
    '--no-session-persistence', '--strict-mcp-config', '--tools', 'default',
  ], {...options, input});
  const rows = raw.trimEnd().split('\n').map(line => JSON.parse(line));
  const {commands} = rows.find(row => row.response?.request_id === 'a').response.response;
  const {slash_commands, terminal_slash_commands, skills} = rows.find(row => row.subtype === 'init');
  const lines = [...commands, slash_commands, terminal_slash_commands, skills].map(row => JSON.stringify(row));
  for (const line of lines) assert.ok(raw.includes(line), 'fixture must preserve exact serialized bytes');
  assert.equal(lines.join('\n') + '\n', readFileSync(fixture, 'utf8'));
  console.log(`Claude Code 2.1.358 matched ${commands.length} descriptors and 3 ordered name arrays`);
} finally {
  rmSync(root, {recursive: true, force: true});
}
