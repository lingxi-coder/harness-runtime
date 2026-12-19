// Reconstruct the in-process Computer Use catalog and instruction text.
// Usage: node scripts/tests/computer_use_protocol_347_oracle.mjs /path/to/2.1.347 /path/to/2.1.337 [--check]
//
// 347 uses Bun AOT. Its standalone, unbound --computer-use-mcp returns an
// empty tools/list. Replay the last available pure JS descriptor builder for
// structure, then check its string literals against the current constant pool.
// This is a reconstruction, not a capture of the 347 authenticated host.
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import vm from 'node:vm';

const paths = process.argv.slice(2).filter(arg => arg !== '--check');
assert.equal(paths.length, 2, 'Provide the official darwin-arm64 binaries for 2.1.347 and 2.1.337');
const digest = bytes => createHash('sha256').update(bytes).digest('hex');
const binary = readFileSync(paths[0]);
const reference = readFileSync(paths[1]);
const binarySha256 = digest(binary);
const referenceSha256 = digest(reference);
assert.equal(binarySha256, '5dc9dac5dede526b8c9fc7b8cceebc3c8b731f0bf705ba59b569897412894e57');
assert.equal(referenceSha256, '75b51a9f6ec341865954479a8ea2096e4831222816712b51bb32ace1ee45657f');

function output(relative, bytes) {
  const url = new URL('../../crates/' + relative, import.meta.url);
  if (process.argv.includes('--check')) {
    assert.ok(readFileSync(url).equals(Buffer.from(bytes)), 'Fixture differs: ' + relative);
  } else {
    mkdirSync(new URL('.', url), { recursive: true });
    writeFileSync(url, bytes);
  }
}

// No host objects, imports or native executors are injected into the VM.
const context = vm.createContext({}, { codeGeneration: { strings: false, wasm: false } });
const evaluate = expression => vm.runInContext(expression, context, { timeout: 1000 });
function source(start, end, sha256) {
  const bytes = reference.subarray(start, end);
  assert.equal(digest(bytes), sha256, 'Unexpected 337 builder at ' + start);
  const js = bytes.toString('utf8');
  evaluate(js + ';');
  return js;
}
source(351865819, 351866379, 'c4994d1bd9a531b80d368ea1407db89f2f3e9098b3e19e93e672a10d3c815f26'); // scale
source(351867151, 351867169, '2a0e3e00232564af6877bae09e028a646861f336d0463a01cf49dc74ee2789aa'); // limits
const start = 351869189;
const builder = source(start, 351918269, '8d64923fd6b59a139d85739a54cdd321f1237401520890ce3ad25fc8fb3cc7d6');
source(338823835, 338823861, 'a2ff51f4631d8a519758aa94d075dcaf7210a72925baede3f852b545a39ab630'); // access marker
source(338824502, 338829663, 'c9ecc058c8fd13d4e6f4c849369ae2429784ea97a284995cd28ae6a24bf94037'); // instructions
source(326798305, 326798442, 'a0293dedae6c4c5527d607ef61791b4a16f5b0e6ea5c4608a75813ec17bcf5e7'); // terminal profile

// Reviewed offsets into 347's constant pool. Literal lengths are bytes.
const literal = (offset, size, encoding = 'latin1') =>
  binary.subarray(offset, offset + size).toString(encoding);
const pool = binary.subarray(77704736, 92730000);
function containsLiteral(text) {
  return (/^[\x00-\xff]*$/.test(text) && pool.includes(Buffer.from(text, 'latin1'))) ||
    pool.includes(Buffer.from(text, 'utf16le'));
}
const changes = new Map([
  [351869206, literal(91416228, 275)], // horizontal pixel frame
  [351869350, literal(91416837, 272)], // vertical pixel frame
  [351878806, literal(84701264, 116)], // screenshot reference
  [351886398, literal(84700260, 238)], // cursor position
  [351894450, literal(84721243, 67) + literal(84719755, 172)], // split Windows suffix
]);
const substitutions = new Map();
let checked = 0;
// The hash-pinned builder uses simple interpolation expressions. Verify
// each static fragment, including the short action and property values.
const tokens = /"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|`(?:[^`\\]|\\.)*`/g;
for (const token of builder.matchAll(tokens)) {
  const offset = start + token.index;
  const value = evaluate('(' + token[0].replace(/\$\{[^}]+\}/g, '\\x00') + ')');
  if (changes.has(offset)) {
    assert.ok(!containsLiteral(value), 'Re-review changed literal ' + offset);
    substitutions.set(value, changes.get(offset));
    continue;
  }
  for (const part of value.split('\0')) {
    if (!part) continue;
    assert.ok(containsLiteral(part), 'Missing 347 literal from 337 offset ' + offset);
    checked++;
  }
}
assert.equal(substitutions.size, changes.size);
assert.ok(containsLiteral(evaluate('Izo')), 'Scale description missing');
assert.ok(containsLiteral(evaluate('eso')), 'Overwrite description missing');
const descriptorCorpus = [];
const indices = new Map();
const cases = [];
function capture(capabilities) {
  const native = structuredClone(capabilities);
  if (native.appScoped && !native.adaptiveResolution) native.appScoped.isTerminalHost = true;
  const sourceJson = evaluate('JSON.stringify(HOn(' + JSON.stringify(native) + ',"pixels",[]))');
  const tools = JSON.parse(sourceJson, (key, value) => {
    if (key !== 'description') return value;
    for (const [old, current] of substitutions) value = value.replaceAll(old, current);
    return value;
  });
  const ids = tools.map(tool => {
    assert.equal(tool.inputSchema.type, 'object');
    assert.ok(containsLiteral(tool.name));
    const json = JSON.stringify(tool);
    if (!indices.has(json)) {
      indices.set(json, descriptorCorpus.length);
      descriptorCorpus.push(json);
    }
    return indices.get(json);
  });
  assert.equal(new Set(tools.map(tool => tool.name)).size, tools.length);
  const json = '[' + ids.map(id => descriptorCorpus[id]).join(',') + ']';
  assert.equal(json, JSON.stringify(tools));
  cases.push({ capabilities, ids, toolsJsonSha256: digest(json) });
}

// Only host-selectable profiles are embedded. The two hosts share the
// execution owner. Terminal hosts omit display scale and overlay guidance.
for (const platform of ['darwin', 'win32']) {
  for (const screenshotFiltering of ['native', 'mask', 'none']) {
    for (const adaptiveResolution of [false, true]) {
      for (const appScoped of [{ supportsRawInput: true }, { supportsRawInput: false }, false]) {
        capture({ platform, screenshotFiltering, adaptiveResolution, saveToDisk: false, appScoped });
      }
    }
  }
}
const cli = cases[0];
assert.deepEqual(cli.capabilities, JSON.parse(evaluate('JSON.stringify({...XTo,appScoped:{supportsRawInput:Vks.supportsRawInput}})')));
assert.equal(evaluate('Vks.isTerminalHost'), true);
assert.equal(cli.ids.length, 41);
assert.equal(cases[1].ids.length, 39);
assert.equal(cases[2].ids.length, 24);
assert.equal(new Set(descriptorCorpus.map(raw => JSON.parse(raw).name)).size, 41);
const fixture = JSON.stringify({
  version: '2.1.347', platform: 'darwin-arm64', binarySha256,
  structureReference: { version: '2.1.337', binarySha256: referenceSha256 },
  scope: 'Reconstructed from 347 AOT literals and 337 descriptor structure. Pixel coordinates, no installed-app enumeration, disk saving disabled. Host registration, ordering and execution require separate checks.',
  descriptorCorpus, cases,
}, null, 2) + '\n';
output('tools/computer-use/fixtures/protocol-2.1.347.json', fixture);

// 347 stores the instruction template as two UTF-16 fragments around the
// search limit, the access marker, and another UTF-16 fragment.
const prefix = literal(90045444, 3790, 'utf16le');
const suffix = literal(80893560, 390, 'utf16le') + literal(80804566, 16) + literal(90034932, 5864, 'utf16le');
const blocks = [30, 50].map(limit => {
  const block = prefix + limit + suffix;
  assert.equal(block, evaluate('lFt(' + limit + ')'));
  return { limit, utf8Sha256: digest(block), utf8Bytes: Buffer.byteLength(block), utf16Units: block.length };
});
output('orchestrator/src/prompt/computer_use_mcp_instructions_347.txt', prefix + 30 + suffix);
output('orchestrator/tests/fixtures/instructions-2.1.347/computer_use_mcp.json', JSON.stringify({
  version: '2.1.347', binarySha256, serverName: 'computer-use', blocks,
}, null, 2) + '\n');
console.log(JSON.stringify({
  binarySha256, fixtureSha256: digest(fixture), profiles: cases.length, descriptors: descriptorCorpus.length,
  unchangedFragments: checked, revisedOrSplitFragments: substitutions.size,
  cliSha256: cli.toolsJsonSha256, desktopSha256: cases[3].toolsJsonSha256, blocks,
}));
