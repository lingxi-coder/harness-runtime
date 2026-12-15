import assert from 'node:assert/strict';
import {spawnSync} from 'node:child_process';
import {mkdtemp, readFile, rm} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {test} from 'node:test';
import {fileURLToPath} from 'node:url';

test('stdio fallback preserves the original discovery bytes across process restarts', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'mcp-trace-'));
  const trace = join(dir, 'peer.jsonl');
  const script = fileURLToPath(new URL('./mcp-347-server.mjs', import.meta.url));
  const frames = [
    '{"jsonrpc":"2.0","id":"probe","method":"server/discover"}\n',
    '{"method":"initialize","params":{"protocolVersion":"2025-11-25"},"jsonrpc":"2.0","id":0}\n',
  ];
  try {
    for (const input of frames) {
      const result = spawnSync(process.execPath, [script, trace, 'plain'], {input, encoding: 'utf8', timeout: 5000});
      assert.equal(result.status, 0, result.stderr);
      assert.equal(JSON.parse(result.stdout).id, JSON.parse(input).id);
    }
    assert.equal(await readFile(trace, 'utf8'), frames.join(''));
  } finally {
    await rm(dir, {recursive: true, force: true});
  }
});
