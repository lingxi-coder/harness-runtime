// Read only the consented, isolated Claude Code recordings. Never publish the
// login, account metadata, browse URL, session ID or unfiltered terminal text.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {readFile} from 'node:fs/promises';
import {join} from 'node:path';
import {pathToFileURL} from 'node:url';

const decode = bytes => new TextDecoder('utf8', {fatal: true}).decode(bytes);
const digest = bytes => createHash('sha256').update(bytes).digest('hex');
const plain = bytes => decode(bytes).replace(/\x1b\[[0-9;?]*[a-zA-Z]/g, '').replace(/\s/g, '');

function session(bytes) {
  const ids = new Set(decode(bytes).match(/session_[a-zA-Z0-9]+/g));
  assert.ok(ids.size === 1, 'expected a single cloud session');
  return [...ids][0];
}

function launched(bytes) {
  assert.ok(bytes.includes('Created cloud session:') &&
    bytes.includes('nothing from this folder is copied into it.'), 'expected empty cloud workspace');
  return session(bytes);
}

function replay(bytes, id, marker) {
  assert.ok(session(bytes) === id, 'history belongs to a different cloud session');
  // Restrict the evidence to assistant rows before the first resumed prompt.
  // The prompt itself also contains the marker and is never evidence.
  const resumed = bytes.indexOf('∷');
  assert.ok(resumed > 0 && plain(bytes.subarray(resumed)).startsWith('∷Sessionresumed'), 'missing resume receipt');
  const start = bytes.indexOf('⏺');
  const end = bytes.indexOf(marker, start);
  assert.ok(start >= 0 && end > start && end + marker.length < resumed, 'missing assistant receipt');
  const span = bytes.subarray(start, end + marker.length);
  assert.ok(plain(span).endsWith('⏺' + marker), 'expected assistant output');
  return span;
}

export function compareCloud358({launch, history, stopLaunch, first, second, attach, sdk}) {
  const id = launched(launch), job = launched(stopLaunch);
  assert.ok(job !== id, 'reused cloud session');
  replay(history, id, 'CLOUD_OK_358');
  const a = replay(first, job, 'STOP_CONFIRMED_358');
  const b = replay(second, job, 'STOP_CONFIRMED_358');
  assert.ok(!first.equals(second), 'duplicate terminal recording');
  assert.ok(a.equals(b), 'changed cloud task replay bytes');
  const text = plain(a);
  let pos = 0;
  for (const evidence of ['⏺Agent(boundedwait358)', '⎿Backgroundedagent', '⏺StopTask',
    '⎿boundedwait358·stopped', '⏺Agent"boundedwait358"wasstoppedbyClaude', '⏺STOP_CONFIRMED_358']) {
    const found = text.indexOf(evidence, pos);
    assert.ok(found >= pos, 'missing ordered cloud task evidence');
    pos = found + evidence.length;
  }
  assert.ok(attach.includes('Attaching to an existing cloud session is not enabled'), 'recheck live attachment availability');
  const rows = decode(sdk).trimEnd().split('\n').map(line => {
    try { return JSON.parse(line); }
    catch { throw new Error('malformed private SDK recording'); }
  });
  const calls = rows.filter(row => row.type === 'assistant').flatMap(r => r.message.content)
    .filter(block => block.type === 'tool_use' && block.name === 'Agent');
  assert.ok(calls.length === 1 && calls[0].input.isolation === 'remote' &&
    calls[0].input.run_in_background === true && calls[0].id, 'missing isolated background Agent call');
  const event = subtype => rows.filter(r => r.subtype === subtype && r.tool_use_id === calls[0].id);
  const starts = event('task_started'), receipts = event('task_notification');
  assert.ok(starts.length === 1 && receipts.length === 1, 'incorrect Agent task count');
  const [start] = starts, [receipt] = receipts;
  assert.ok(start.task_id && start.run_id && start.session_id && start.task_id === receipt.task_id &&
    start.run_id === receipt.run_id && start.session_id === receipt.session_id, 'broken Agent identity');
  assert.ok(start.task_type === 'local_agent' && receipt.status === 'completed' && receipt.summary === 'RC_OK_358',
    'execution location or child receipt changed');
  return {cloudExecution: true, cloudChildStopped: true, historyFetches: 2,
    replayBytes: a.length, replaySha256: digest(a), liveAttach: 'unavailable',
    authenticatedAgentLocation: start.task_type};
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const root = process.argv[2];
  assert.ok(root, 'Pass the directory containing the isolated CLI recordings');
  const read = name => readFile(join(root, name));
  console.log(JSON.stringify(compareCloud358({
    launch: await read('cloud-ref.tty'), history: await read('teleport1.tty'),
    stopLaunch: await read('child-stop.tty'), first: await read('teleport-stop1.tty'),
    second: await read('teleport-stop2.tty'), attach: await read('connect1.tty'),
    sdk: await read('agent.stdout'),
  }), null, 2));
}
