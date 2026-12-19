#!/usr/bin/env node
// Compare two completed agent_inbox_smoke.mjs captures of the same mode.
import assert from 'node:assert/strict';
import {readFileSync, readdirSync} from 'node:fs';
import path from 'node:path';
import {sdkFrames} from './headless-fixtures/agent-sdk-348.mjs';

const read = file => new TextDecoder('utf-8', {fatal: true, ignoreBOM: true}).decode(readFileSync(file));
const [reference, candidate] = process.argv.slice(2);
if (!reference || !candidate) throw new Error('Expected reference and candidate capture directories');

function load(folder) {
  const [recipient] = readdirSync(folder).filter(name => /^test-[a-f0-9]{8}$/.test(name));
  const lines = name => read(path.join(folder, name, 'stdout.bin'));
  const rows = name => lines(name).trimEnd().split('\n').map(JSON.parse);
  const sender = rows('sender');
  const receiver = rows(recipient);
  const delivery = sender.find(r => r.type === 'assistant').message.content[0].input;
  const data = sender.find(r => r.tool_use_result)?.tool_use_result;
  assert.equal(delivery.to, recipient);
  const address = sender.find(r => r.subtype === 'init').messaging_socket_path;
  const peer = receiver.find(row => row.isSynthetic && row.origin?.kind === 'peer');
  if (data?.msg_id) {
    assert.equal(peer?.origin?.msg_id, data.msg_id, 'cross-process message ID');
    assert.equal(peer.origin.from, 'uds:' + address);
    assert.equal(peer.origin.body, delivery.message);
    assert.equal(peer.origin.verifiedLocal, true);
    assert.ok(Number.isInteger(peer.origin.verifiedPeerPid) && peer.origin.verifiedPeerPid > 0);
    assert.deepEqual(receiver.filter(r => r.type === 'command_lifecycle').map(r => [r.command_uuid, r.state]),
      [[peer.uuid, 'started'], [peer.uuid, 'completed']]);
    assert.deepEqual(receiver.at(-2).origin, peer.origin);
  } else {
    assert.equal(peer, undefined);
  }
  const variable = [
    [recipient, '<name>'], [delivery.message?.slice(9, 45), '<nonce>'],
    [data?.msg_id, '<message>'], [peer?.uuid, '<command>'], [address, '<address>'],
    ...[sender, receiver].flatMap(stream => {
      const init = stream.find(r => r.subtype === 'init');
      return [[init.session_id, '<session>'], [init.cwd, '<workspace>']];
    }),
  ];
  if (peer) variable.push(['"verifiedPeerPid":' + peer.origin.verifiedPeerPid, '"verifiedPeerPid":"<pid>"']);
  const normalize = text => variable.reduce((s, [value, replacement]) =>
    value ? s.replaceAll(value, replacement) : s, text);
  function frameBytes(name) {
    return sdkFrames(lines(name), {tools: 'Agent,SendMessage'}).map(r => normalize(r.contract));
  }
  function lastMessage(name) {
    const body = read(path.join(folder, name, 'provider/001.request-body.bin'));
    const original = JSON.stringify(JSON.parse(body).messages.at(-1));
    assert.ok(body.includes(original), 'message bytes changed on decoding');
    return normalize(original);
  }
  return {sender: frameBytes('sender'), receiver: frameBytes(recipient),
    senderWire: [lastMessage('sender')], receiverWire: peer ? [lastMessage(recipient)] : []};
}

const expected = load(reference);
const actual = load(candidate);
const counts = {};
const differences = [];
for (const [name, entries] of Object.entries(expected)) {
  assert.equal(entries.length, actual[name].length, name + ' frame count');
  counts[name] = entries.length;
  for (const [index, a] of entries.entries()) {
    const b = actual[name][index];
    if (a === b) continue;
    let at = 0;
    while (a[at] === b[at]) ++at;
    differences.push({name, index, byte: Buffer.byteLength(a.slice(0, at)),
      reference: a.slice(at, at + 80), candidate: b.slice(at, at + 80)});
  }
}
console.log(JSON.stringify({counts, differences}, null, 2));
if (differences.length) process.exitCode = 1;
