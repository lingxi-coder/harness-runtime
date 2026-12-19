// node scripts/tests/computer_use_permissions_347_oracle.mjs /path/to/2.1.347 [/path/to/2.1.337] [--check]
// 347 ships these modules as AOT code. Read their actual literals without
// running the binary. Optional 337 replay is explicitly separate evidence for
// the JS control flow and test inputs, not execution of the 347 helpers.
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync, writeFileSync } from 'node:fs';
import vm from 'node:vm';

const root = new URL('../../crates/tools/computer-use/', import.meta.url);
const read = name => readFileSync(new URL(name, root), 'utf8');
const legacy = name => JSON.parse(read('fixtures/' + name + '-2.1.325.json'));
const digest = b => createHash('sha256').update(b).digest('hex');
const nativeSha256 = '5dc9dac5dede526b8c9fc7b8cceebc3c8b731f0bf705ba59b569897412894e57';
const b = readFileSync(process.argv[2]);
assert.equal(digest(b), nativeSha256, 'Expected official 2.1.347 darwin-arm64');
const pool = 77704736;
const refs = new Set();
function literal(at, wide = false) {
  // File offsets of entries in the short, medium and long literal tables.
  const word = b.readUInt32LE(at);
  const bits = at >= 93000000 ? 7 : at < 77600000 ? 8 : 0;
  const start = pool + ((word >>> bits) & 0xffffff);
  const length = bits ? word & ((1 << bits) - 1) : b.readUInt32LE(at + 4);
  const end = start + length * (wide ? 2 : 1);
  assert(start >= pool && end < 93000000 && length > 0);
  const value = b.subarray(start, end).toString(wide ? 'utf16le' : 'latin1');
  assert(!value.includes('\0'));
  refs.add(at);
  return value;
}
const wide = at => literal(at, true);
const browserHint = literal(93114716);
const confirmation = literal(93114464) + wide(77526768) + literal(77672548);
const constants = {
  browserHint,
  browserWarning: literal(77526808) + wide(77526792) + literal(93114416) + browserHint + confirmation,
  terminalWarning: literal(93114428) + wide(77526728) + literal(77526688) + confirmation,
  selfDenied: literal(77526752) + wide(77526832) + literal(93114508),
  restriction: wide(77526784) + literal(93114452),
  deniedSettings: wide(77529272),
  systemPrompt: literal(77672516),
  scheduledRetry: literal(77672644),
  background: literal(77529184),
  fullScreen: literal(93118004) + literal(93117988) + literal(93118020),
};
const tcc = legacy('tcc');
for (const row of tcc.setupTransitions) {
  const [ax, screen] = row.input.after;
  const missing = [!ax && 'Accessibility', !screen && 'Screen Recording'].filter(Boolean);
  const message = missing.length
    ? literal(93117984) + literal(93118016) + missing.join(' and ') + literal(77673892)
    : literal(93118024) + wide(77529176) + literal(93117976);
  assert.equal(row.expected.content[0].text, message);
  assert.equal(row.expectedModelTextJson, JSON.stringify(message.replace('Claude desktop app', 'LingXi desktop app')));
}
const clipboard = legacy('clipboard');
for (const row of clipboard.cases) {
  if (row.config?.roundtripFails) assert.equal(row.error, literal(93119276));
  if (row.kind === 'type') {
    assert.equal(row.output.content[0].text, row.clipboardWrite
      ? literal(93118456) : 'Typed 11' + literal(93118448));
  }
}
const chordCases = [];
for (const kind of ['key', 'hold_key', 'click']) {
  const limit = { key: 93114232, hold_key: 93114228, click: 93114236 }[kind];
  const long = 'ctrl+ctrl+ctrl+ctrl+ctrl+ctrl+ctrl+ctrl+q';
  chordCases.push([kind, long, literal(93114200) + '8' + literal(93114212) + '9' + literal(limit)]);
  for (const input of ['cmd+a+b', 'shift+left+right', 'left+delete']) {
    const expected = kind === 'click'
      ? literal(93114224) + input + '" has 2' + literal(93114216)
      : input === 'shift+left+right' ? null
      : '"' + input + literal(93114208) + literal(kind === 'key' ? 93114204 : 93114220);
    chordCases.push([kind, input, expected]);
  }
}

// Independently pin the curated policy lists and match whole 347 string atoms
// (including short names such as "st"), never a substring of an unrelated
// literal. The atom itself establishes spelling, not membership in a category.
const tables = Object.fromEntries([...read('src/app_policy.rs').matchAll(
  /const ([A-Z_]+): &\[&str\]\s*=\s*&\[([\s\S]*?)\];/g,
)].map(([, name, raw]) => [name, [...raw.matchAll(/"([^"]*)"/g)].map(m => m[1])]));
assert.equal(digest(JSON.stringify(tables)), '5ad3ce5ef7dbf72cde4cabe4dcbc6e3f49e057b597d802379201b7c9382f7386');
const atoms = new Set();
for (let at = 96600000; at < 97972704; at += 8) {
  const tag = b.readUInt32LE(at + 4) >>> 24;
  if (tag !== 0x10 && tag !== 0x12) continue;
  const entry = b.readUInt32LE(at);
  const start = pool + (entry >>> 8);
  atoms.add(b.toString('latin1', start, start + (entry & 255)));
}
const policy = Object.values(tables).flat();
for (const item of policy) assert(atoms.has(item), item);
const fields = ['hostPlatform', 'screenshotFiltering', 'onScreenKeyboard', 'systemPrompts',
  'checkAccessibility', 'checkScreenRecording', 'clipboardRead', 'clipboardWrite',
  'systemKeyCombos', 'getClipboardStash', 'onClipboardStashChanged',
  'alt+meta+h', 'ctrl+f1', 'ctrl+f7', 'alt+meta+space', 'meta+f5', 'alt+meta+f5',
  'shift+meta+space', 'ctrl+shift+meta+', '3456#$%^&"\'(-', 'alt+f11', 'alt+f8',
  'meta+h', 'ctrl+meta+s', 'ctrl+meta+l', 'alt+meta+m', '/snap/bin/', '/exports/bin/'];
for (const item of fields) {
  assert(b.subarray(pool, 93000000).includes(item), item);
}
// Only the deltas from the existing key vectors are stored. The optional
// replay below recomputes them from the reviewed supporting helpers.
const nonAscii = ['\u0085', '\u180e', '\u200b'].map(c => 'cmd+' + c + 'v' + c);
const supporting337KeyChanges = {
  darwinSystem: nonAscii,
  win32System: [...nonAscii, ...['meta', 'super', 'command', 'cmd', 'windows', 'win']
    .flatMap(m => [m + '+tab', 'tab+' + m, m + '+insert', 'insert+' + m])],
};
const fixture = { version: '2.1.347', nativeSha256, constants, chordCases, supporting337KeyChanges };
const path = new URL('fixtures/permissions-2.1.347.json', root);
const output = JSON.stringify(fixture, null, 2) + '\n';
if (process.argv.includes('--write')) writeFileSync(path, output);
else assert.equal(readFileSync(path, 'utf8'), output);
console.log(JSON.stringify({ version: fixture.version, verification: 'static literals',
  nativeSha256, fixtureSha256: digest(output), tableEntries: refs.size,
  policyEntries: policy.length, distinctPolicyAtoms: new Set(policy).size, tccMessages: tcc.setupTransitions.length,
  chordCases: chordCases.length }));

const supporting = process.argv.slice(3).find(arg => !arg.startsWith('--'))
  ?? process.argv.find(arg => arg.startsWith('--supporting-337='))?.slice('--supporting-337='.length);
if (supporting) await replay337(readFileSync(supporting));

async function replay337(binary) {
  assert.equal(digest(binary), '75b51a9f6ec341865954479a8ea2096e4831222816712b51bb32ace1ee45657f');
  const range = (start, end, hash) => {
    const bytes = binary.subarray(start, end);
    assert.equal(digest(bytes), hash, String(start));
    return bytes.toString('utf8');
  };
  const sandbox = () => vm.createContext({}, { codeGeneration: { strings: false, wasm: false } });
  const context = sandbox();
  const run = (code, ctx = context) => vm.runInContext(code, ctx, { timeout: 2000 });
  const evaluate = code => JSON.parse(run('JSON.stringify(' + code + ')'));
  const set = (name, value, ctx) => run('globalThis.' + name + '=' + JSON.stringify(value), ctx);
  const policy = range(351939300, 351959368, '21951f021eb0e7fb40ab9924c5fa654bd4ec9285a91b5fc7abdbd258a1523155');
  run('var ' + range(351935970, 351936102, 'fb5a0d4a056546edba2c9b31f5c3bf34c921b2babb60e8a2cec4d800b6b7635b'));
  run(range(351960373, 351965585, 'da5d566489d4ff6c3863ce71b171d80e714fd71ac2dcfcd21637bd2339efa643'));
  const groups = 'He tr rr $ma ar sr We J lr cr dr mr Me ur fr gr _r yr Sr wr Er br Rr Dr Pr Tr'.split(' ');
  // Minified names overlap across modules. Export only the observed seams.
  run('(()=>{' + policy + ';Object.assign(globalThis,{nWt,L6r,w4e,jma,ZCt,tWt,inventory:[' + groups + '].map(g=>[...g])})})()');
  assert.deepEqual(evaluate('inventory'), Object.values(tables));
  const corpus = legacy('claude-code');
  set('samples', corpus.classification.map(row => row.input));
  assert.deepEqual(evaluate('samples.map(a=>({category:nWt(a.bundleId,a.displayName),tier:L6r(a.bundleId,a.displayName),policyDenied:w4e(a.bundleId,a.displayName)}))'),
    corpus.classification.map(row => row.output));
  set('samples', corpus.normalization.map(row => row.input));
  assert.deepEqual(evaluate('samples.map(a=>jma(a.apps,a.denied,a.options))'), corpus.normalization.map(row => row.output));
  const mixed = corpus.normalization.find(row => row.input.apps.length === 4);
  set('apps', mixed.input.apps);
  set('samples', corpus.lookup.map(row => row.input));
  assert.deepEqual(evaluate('samples.map(a=>new ZCt(apps,["com.apple.finder"]).lookup(a.bundleId,a.displayName))'),
    corpus.lookup.map(row => row.output));
  set('denied', [' Foo ', 'com.example.Alpha', 'C:/Apps/Hidden.exe']);
  set('samples', ['FOO', 'com.example.ALPHA', 'C:\\APPS\\foo-1.2.exe', '/snap/bin/foo.runner',
    '/exports/bin/net.example.Foo', 'c:\\Apps\\HIDDEN.exe', 'com.example.AlphaSibling', 'D:/Elsewhere/Hidden.exe']);
  assert.deepEqual(evaluate('samples.map(tWt(denied))'), [true,true,true,true,true,true,false,false]);
  set('samples', ['win+h', 'alt+meta+h', 'ctrl+win+s', 'cmd+ctrl+l', 'alt+win+m', 'alt+h', 'win+f']);
  assert.deepEqual(evaluate('samples.map(k=>zed(k,"win32"))'), [true,true,true,true,true,false,false]);
  assert.equal(evaluate('samples.some(k=>zed(k,"darwin"))'), false);
  set('samples', corpus.keys.map(row => row.input));
  const keys = evaluate('samples.map(k=>({clipboard:[...zma(k)],darwinSystem:xOn(k,"darwin"),win32System:xOn(k,"win32")}))');
  assert.deepEqual(keys, corpus.keys.map(({input,output}) => ({
    clipboard: output.clipboard,
    darwinSystem: output.darwinSystem || supporting337KeyChanges.darwinSystem.includes(input),
    win32System: output.win32System || supporting337KeyChanges.win32System.includes(input),
  })));
  const changed = keys.filter((v, i) => JSON.stringify(v) !== JSON.stringify(corpus.keys[i].output));
  set('samples', chordCases);
  assert.deepEqual(evaluate('samples.map(([kind,chord])=>u8s(chord,kind))'), chordCases.map(row => row[2]));

  // Use the separately pinned 347 generic browser hint at the prompt seam.
  run(range(351993912, 351995116, '73b8a8381075048d77c9028f1e9a4baa454fbaa70f2717d7306bd6eb28c3d43c'));
  run(range(351997916, 351998286, '80dd6f9d3cd21e3d50f31e2482840a7b05f85c8540fb99d7a8160cd0400e3c42'));
  set('vt', browserHint);
  run(range(352198020, 352199653, '6777d9ba6d4fd21c7df992416181ed94741bb7f7eaf6e375148786e5bac7c28f'));
  run(range(352059954, 352060566, 'df0d4724ce93419a580d3989d4d2b9345cd86e3bbd27c7126cb3a8c42cdab3d6'));
  run(range(352092159, 352092523, '145311657aafdbb37501de0ffce1b82f5ae13e38e5e9aed9188fe53b6d63b623'));
  run(range(352208963, 352216416, '7576879a8b26e2472593fb1a049d4d568be4dc5e71891a88736553258d0d1324'));
  run('var ' + range(351999808, 352000084, 'e87eec791fec3995b4d64dc95dea18efef94d4839c8d2bddf82afb66798f000b'));
  assert.deepEqual(evaluate('[lu(true),du,iu,B,It,Pi,tc("background"),tc("full_control")]'),
    [constants.browserWarning, constants.terminalWarning, constants.selfDenied, constants.restriction,
      constants.systemPrompt, constants.scheduledRetry, constants.background, constants.fullScreen]);
  const grants = legacy('grants');
  for (const row of grants.labels) {
    set('sample', row.input);
    assert.equal(evaluate('Nz(sample)??null'), row.input === 'e\u0301' ? 'é' : row.expected);
  }
  for (const row of grants.ids) {
    set('sample', row.input);
    assert.equal(evaluate('Br(sample)'), row.expected);
  }
  for (const row of grants.suggestions) {
    set('sample', row);
    assert.deepEqual(evaluate('gu(sample.query,sample.installed)'), row.expected);
  }
  for (const row of grants.denialGuidance) {
    set('sample', row);
    if (row.userDenied) {
      assert.equal(evaluate('xr(sample.apps)'), row.userDenied.replace(/\(Settings .+?\)\. /, constants.deniedSettings));
      assert.equal(evaluate('Rr(sample.apps)'), row.policyDenied);
    } else assert.equal(evaluate('yu(sample.apps,sample.flags,false)'), row.notInstalled);
  }
  for (const row of grants.tierGuidance) {
    set('sample', row.input);
    assert.equal(evaluate('wu(sample,false,true)'), row.expected
      .replace(grants.constants.U, constants.restriction)
      .replace(/For browser interaction,.+?deferred\)\./, browserHint));
  }
  run(range(352218086, 352218310, '6e5278280d2c507779e357806246228c4eebefa60d46e6609e6d325030b817e7'));
  run(range(352205447, 352205993, '842ba81fa2bd81cb7186074a83e753df171ce7886daed09450f2dbd948f4f7b8'));
  for (const row of grants.windowLocations) {
    set('sample', row);
    const result = await run('pu({executor:{capabilities:{},listDisplays:async()=>sample.displays,findWindowDisplays:async()=>sample.windows}},sample.granted)');
    assert.deepEqual(JSON.parse(JSON.stringify(result)), row.expected);
  }
  // Expose just base64 cursor input and output data, never host Buffer objects.
  run(range(352236984, 352239034, 'e2d534e2242c587ae822beacfd85d5d2d85030537335a523ed0fa56521b234a6'));
  run(`const Buffer={from:(s,enc)=>({toString:to=>enc==="base64"?cursor:encoded[s]})}`);
  for (const row of grants.listApps) {
    set('sample', row);
    set('cursor', Buffer.from(row.input.cursor ?? '', 'base64').toString());
    set('encoded', row.apps.map((_,i) => Buffer.from(String(i)).toString('base64')));
    const result = await run(`ra({executor:{listAppsWithRunning:async()=>sample.apps,
      appScoped:{isEnabled:()=>true},capabilities:{platform:'darwin',hostBundleId:'com.example.host'}}},
      sample.input,{userDeniedBundleIds:[]})`);
    assert.equal(result.content[0].text, row.expectedModelText);
  }

  const tccCtx = sandbox();
  const tccRun = code => run(code, tccCtx);
  tccRun(range(351993093, 351993210, '4fc3e8c5ac6b64b68bc1127d50d8f6f5f61bd9e1b6ae66c2a2f05941708af525'));
  tccRun(range(351995447, 351995552, '70f093575138e542e9c7b8c29e7acf96ab2909e3c44a96f6bf317e39f393fb82'));
  tccRun(range(351992088, 351992221, '25edcb6fe41d5ca4a8d70ea2bee8837286a6527278ddb9b9f0ed6571d7ecd82e'));
  tccRun(range(352199653, 352205447, '50ba9f3b2e2ace5f5229e02615031acdf4b4ee392d087cfd85ea2ccd1b299222'));
  tccRun('const ensure=' + range(352344380, 352344533, 'ae3817791a2b07a4b3025ddac9d62a38b21006b3731710ede6d002d73ea78185'));
  tccRun(`const TOn='controlled-timeout';
    function or(){return 'controlled-request'}
    function VT(){return {tcc:{
      checkAccessibility(){trace.push('checkAccessibility');return state[0]},
      checkScreenRecording(){trace.push('checkScreenRecording');return state[1]}
    }}}`);
  for (const row of tcc.permissionStates) {
    set('state', row.state, tccCtx);
    tccRun('globalThis.trace=[]');
    assert.deepEqual(JSON.parse(JSON.stringify(await tccRun('ensure()'))), row.expected);
    assert.deepEqual(JSON.parse(tccRun('JSON.stringify(trace)')), row.trace);
  }
  for (const row of tcc.setupTransitions) {
    set('state', row.input.after, tccCtx);
    set('before', {accessibility:row.input.before[0],screenRecording:row.input.before[1]}, tccCtx);
    tccRun('globalThis.trace=[];globalThis.requests=[]');
    const actual = await tccRun(`uu({executor:{capabilities:{screenshotFiltering:"native",platform:"darwin"}},ensureOsPermissions:ensure},
      {reason:"set up computer access"}, {onPermissionRequest:async req=>{trace.push("permissionPanel");requests.push(req);return {}}}, before)`);
    assert.deepEqual(JSON.parse(JSON.stringify(actual)), row.expected);
    assert.deepEqual(JSON.parse(tccRun('JSON.stringify(trace)')), row.trace);
    assert.deepEqual(JSON.parse(tccRun('JSON.stringify(requests)')), row.requests.map(req=>({...req,hostPlatform:'darwin'})));
  }

  // Each invocation has an isolated in-memory clipboard. No native module is
  // loaded. Typing tests use the reference's non-paced path and fixed focus.
  const paste = range(352319157, 352319756, 'a24ceb056d7143081519f0ec74e78242f1fe11f9b65b2b3bd68e3ce8d54db543');
  const stash = range(351998286, 351998638, '4cabff78cca9eee8c6bf50a90017ed1f6d95ec594dda760d2fb1ae1ed665bdbd');
  const type = range(352227492, 352229837, '1d40e9ed7b33a1fe37c957f7d8645f8bad92104d7b81a7852cb6143022a19a11');
  for (const row of clipboard.cases) {
    const ctx = sandbox();
    const execute = code => run(code, ctx);
    set('config', row.config ?? {}, ctx);
    set('clipboardWrite', !!row.clipboardWrite, ctx);
    execute(`var events=[], clipboard="original", stash, Jo, reads=0;
      const text="line1\\nline2", state={grantFlags:{clipboardWrite},
        getClipboardStash(){return stash}, onClipboardStashChanged(v){stash=v}};
      const env={executor:{capabilities:{platform:"darwin"},
        async readClipboard(){events.push(["read"]);return clipboard},
        async writeClipboard(v){events.push(["write",v]);clipboard=v},
        async type(s,opts){events.push(["type",s,opts])},
        async key(k){events.push(["key",k])}}};`);
    if (row.kind === 'paste') {
      execute(paste);
      execute(`const xe=["command","v"], N=async a=>a, A=k=>k==="command", t=()=>{};
        const G=async ms=>events.push(["sleep",ms]);
        const keyboard={keys:async keys=>{events.push(["keys",keys]);if(config.keyFails)throw Error("key failed")}};
        async function ne(){
          events.push(["read"]);
          if(config.firstReadFails&&++reads===1)throw Error("read failed");
          return config.roundtripFails&&clipboard===text?"changed":clipboard
        }
        async function oe(s){
          events.push(["write",s]);
          if(config.restoreFails&&s==="original")throw Error("restore failed");
          clipboard=s
        }`);
      let error = null;
      try { await execute('St(keyboard,text)'); } catch (e) { error = e.message; }
      assert.equal(error, row.error);
    } else if (row.kind === 'stash') {
      execute(stash);
      for (const clear of row.sequence) await execute('ot(env,state,' + clear + ')');
      assert.equal(execute('stash??null'), row.stash);
    } else {
      execute(range(351965070, 351965245, '4b374e6cd9e12e762e59e04f0cf82fd6b1abf5d6def398e51a5f34033d01f0b9'));
      execute(`const be=(o,k)=>o[k], We=async()=>({block:null,approvedFrontmost:null}),
        $t=async()=>null, Ne=async()=>null, ne=fn=>fn(), Tn=async(e,i,o,s,m,fn)=>fn(),
        Vt=()=>false, zi=s=>[...s], Ce=async()=>{}, mn=8,
        U=text=>({content:[{type:"text",text}]})`);
      execute(type);
      const result = await execute('Au(env,{text},state,{clipboardPasteMultiline:true})');
      assert.deepEqual(JSON.parse(JSON.stringify(result)), row.output);
    }
    assert.deepEqual(JSON.parse(execute('JSON.stringify(events)')), row.events);
    if ('clipboard' in row) assert.equal(execute('clipboard'), row.clipboard);
  }
  console.log(JSON.stringify({ version: '2.1.337', verification: 'supporting JS, controlled hosts',
    classifications: corpus.classification.length, normalization: corpus.normalization.length, lookup: corpus.lookup.length,
    keys: keys.length, changedKeys: changed.length, tccStates: tcc.permissionStates.length,
    setupTransitions: tcc.setupTransitions.length, clipboardCases: clipboard.cases.length,
    grants: Object.fromEntries(['labels','ids','denialGuidance','tierGuidance','suggestions','listApps','windowLocations']
      .map(key=>[key, grants[key].length])) }));
}
