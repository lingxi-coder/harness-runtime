import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { readFile } from 'node:fs/promises';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import { decodeModsIpcFrame, encodeModsIpcFrame } from './mods_ipc_codec.mjs';

export async function loadPrepared(request, id, message) {
  const prepared = await request(id, {
    kind: 'prepare', root: message.root, module: message.module,
    sourceGraph: {
      entry: message.module,
      compilerVersion: 'worker-test sourceGraph (plain JavaScript passthrough)',
      files: [{ file: message.module, source: await readFile(message.module, 'utf8') }],
      links: [],
    },
  });
  assert.equal(prepared.kind, 'prepared', JSON.stringify(prepared));
  return request(id, { ...message, kind: 'load', preparedToken: prepared.token });
}

// Each test owns a fresh process, request table and deadline per request.
export function startModsWorker(t, { api, next, acceptZeroId = false } = {}) {
  const workerPath = fileURLToPath(new URL('./mods_worker.mjs', import.meta.url));
  const worker = spawn(process.execPath, ['--experimental-vm-modules', workerPath], {
    stdio: ['pipe', 'pipe', 'pipe'],
  });
  t.after(() => { if (!worker.killed) worker.kill(); });
  const pending = new Map();
  const lines = createInterface({ input: worker.stdout, crlfDelay: Infinity });
  lines.on('line', line => {
    const frame = decodeModsIpcFrame(line);
    if (frame.kind === 'api.callers') {
      worker.stdin.write(`${encodeModsIpcFrame({ id: frame.id, kind: 'api.callers.result', callId: frame.callId })}\n`);
      return;
    }
    const handle = frame.kind === 'api' ? api : frame.kind === 'next' ? next : undefined;
    if (handle) {
      const result = handle(frame);
      worker.stdin.write(`${encodeModsIpcFrame({
        id: frame.id, kind: `${frame.kind}.result`, callId: frame.callId, result,
      })}\n`);
      return;
    }
    if (frame.kind !== 'progress' && (acceptZeroId || frame.id !== 0)) {
      pending.get(frame.id)?.(frame);
      pending.delete(frame.id);
    }
  });
  worker.once('exit', () => {
    for (const resolve of pending.values()) resolve({ kind: 'worker.exit' });
    pending.clear();
  });
  const request = (id, message) => new Promise((resolve, reject) => {
    const timeout = setTimeout(() => {
      pending.delete(id);
      reject(new Error(`worker request ${id} timed out`));
    }, 3_000);
    pending.set(id, frame => { clearTimeout(timeout); resolve(frame); });
    worker.stdin.write(`${encodeModsIpcFrame({ id, ...message })}\n`);
  });
  return { request, worker };
}

export async function closeModsWorker(worker) {
  worker.stdin.end();
  const [exitCode] = await once(worker, 'exit');
  assert.equal(exitCode, 0);
}
