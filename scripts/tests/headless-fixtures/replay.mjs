import {isDeepStrictEqual} from 'node:util';
import {readFile} from 'node:fs/promises';
import path from 'node:path';
import {sha256} from './capture.mjs';

// Only reports with a complete pair of native controls can establish parity.
// Never let a missing candidate directory turn a candidate run into native-only.
export function hasCandidate(report) {
  return Boolean(report.harnessBinary || report.verdict?.harnessInvoked ||
    report.nativeHarness?.length || Object.keys(report.captures).some(key => key.endsWith('/harness')));
}

export async function verifyCapture(root, report, fixture, label, files) {
  const key = fixture.id + '/' + label;
  const receipt = report.captures[key];
  const disk = JSON.parse(await readFile(path.join(root, key, 'receipt.json')));
  if (!isDeepStrictEqual(receipt, disk) || receipt.label !== label || receipt.fixture !== fixture.id ||
      receipt.fixtureSha256 !== sha256(JSON.stringify(fixture)) || !receipt.observations.length) {
    throw new Error('Inconsistent capture receipt or fixture: ' + key);
  }
  function check(name, digest) {
    const bytes = files.get(name);
    if (!bytes || bytes.length !== digest.bytes || sha256(bytes) !== digest.sha256) {
      throw new Error('Missing or changed capture: ' + key + '/' + name);
    }
  }
  for (const [index, observation] of receipt.observations.entries()) {
    const prefix = 'processes/' + index + '/';
    for (const channel of ['stdin', 'stdout', 'stderr']) {
      check(prefix + channel + '.bin', observation.channels[channel]);
    }
    for (const session of observation.sessions) check(prefix + 'sessions/' + session.path, session);
    if (!isDeepStrictEqual(JSON.parse(files.get(prefix + 'exit.json')), observation.exit)) {
      throw new Error('Exit differs from receipt: ' + key);
    }
  }
  // A denied workspace write is recorded as an absent file. Matching
  // deletions or injected files on both sides must not look like parity.
  const workspace = new Set();
  for (const name of fixture.workspaceFiles ?? []) {
    const entry = receipt.workspaceFiles?.[name];
    const file = 'workspace/' + name + '.bin';
    if (entry === null) continue;
    if (entry?.artifact !== file) throw new Error('Missing workspace receipt: ' + key + '/' + file);
    check(file, entry);
    workspace.add(file);
  }
  for (const name of files.keys()) {
    if (name.startsWith('workspace/') && !workspace.has(name)) throw new Error('Unexpected workspace write: ' + name);
  }
  // Check the recorded wire captures too, including channels removed on both sides.
  const phase = label === 'harness' ? 'nativeHarness' : 'nativeNative';
  const original = report[phase].find(row => row.fixture === fixture.id);
  const side = label === 'native-a' ? 'left' : 'right';
  const names = new Set();
  for (const entry of original.entries) {
    if (!entry.artifact.startsWith('provider/')) continue;
    if (entry[side]) check(entry.artifact, entry[side]);
    if (entry[side] || entry[side + 'Present']) names.add(entry.artifact);
  }
  for (const name of files.keys()) {
    if (name.startsWith('provider/') && !names.has(name)) throw new Error('Unexpected wire capture: ' + name);
  }
  for (const name of names) if (!files.has(name)) throw new Error('Missing wire capture: ' + name);
}
