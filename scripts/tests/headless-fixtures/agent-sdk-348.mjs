import assert from 'node:assert/strict';

const uuid = /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/;
const timings = ['duration_api_ms', 'duration_ms', 'ttft_ms', 'ttft_stream_ms',
  'time_to_request_ms', 'first_content_frame_ms'];

function maskTime(row, key) {
  if (!Object.hasOwn(row, key)) return;
  assert.ok(Number.isSafeInteger(row[key]) && row[key] >= 0, key);
  row[key] = '<elapsed>';
}

function maskPath(row, key) {
  if (!Object.hasOwn(row, key)) return;
  assert.match(row[key], /^\/.+/);
  row[key] = '<path>';
}

// 2.1.358 attributes the rendered text by UTF-16 code unit. Check the
// original spans before substituting generated values in the trailer only.
function foregroundParts(row, task) {
  const result = row.tool_use_result;
  const block = row.message.content[0];
  assert.equal(block.tool_use_id, task.tool_use_id, 'foreground tool link');
  assert.equal(result.agentType, task.subagent_type, 'foreground role link');
  assert.equal(row.tool_result_meta?.length, 1, 'foreground metadata');
  const [meta] = row.tool_result_meta;
  assert.deepEqual(Object.keys(meta), ['id', 'parts', 'permission_decision'], 'foreground metadata order');
  assert.equal(meta.id, task.tool_use_id, 'foreground metadata link');
  assert.equal(block.content.length, 1, 'expected one rendered report');
  assert.equal(result.content.length, 1, 'expected one structured report');
  const [item] = block.content;
  const header = item.text.slice(0, item.text.indexOf('\n') + 1);
  assert.equal(header.length, 475, 'hand-back header length');
  const report = '  ' + result.content[0].text.replace(/\r\n|[\n\v\f\r\x1c-\x1e\x85\u2028\u2029]/gu, '\n  ');
  const expected = [{kind: 'note', length: 0}, {kind: 'wording', length: header.length},
    {kind: 'report', length: report.length}];
  const oneShot = ['Explore', 'Plan'].includes(result.agentType);
  function trailer(id, duration) {
    const hint = result.canContinueAgent ? ` (use SendMessage with to: '${id}', summary: '<5-10 word recap>' to continue this agent)` : '';
    return `agentId: ${id}${hint}\n<usage>subagent_tokens: ${result.totalTokens}\ntool_uses: ${result.totalToolUseCount}\nduration_ms: ${duration}</usage>`;
  }
  const original = oneShot ? '' : trailer(result.agentId, result.totalDurationMs);
  if (!oneShot) expected.push({kind: 'other', length: 1}, {kind: 'wording', length: original.length});
  assert.equal(item.text, header + report + (oneShot ? '' : '\n' + original), 'foreground report or trailer');
  assert.equal(JSON.stringify(meta.parts), JSON.stringify(expected), 'foreground UTF-16 parts');
  if (!oneShot) {
    const normalized = trailer('<agent>', '<elapsed>');
    item.text = header + report + '\n' + normalized;
    meta.parts.at(-1).length = normalized.length;
  }
}

// Work only on validated, lossless JSON lines. Keep field order, array
// order, event multiplicity, Unicode spelling, tool input, usage and prices.
export function sdkFrames(stdout, fixture, version) {
  assert.ok(stdout.endsWith('\n'), 'missing final SDK newline');
  const raw = stdout.slice(0, -1).split('\n');
  const rows = raw.map(line => {
    const row = JSON.parse(line);
    assert.ok(JSON.stringify(row) === line, 'non-canonical SDK bytes');
    return row;
  });
  const session = rows.find(r => r.subtype === 'init').session_id;
  const task = rows.find(r => r.subtype === 'task_started');
  const data = rows.find(r => r.tool_use_result?.agentId)?.tool_use_result;
  const child = rows.find(r => r.parent_tool_use_id && r.type === 'assistant');
  const receipt = rows.find(r => r.subtype === 'task_notification');
  const seen = new Set();
  const checkParts = version === '2.1.358' && fixture.outcome === 'foreground';
  if (checkParts) {
    assert.equal(task?.is_backgrounded, false, 'missing foreground task');
    assert.equal(data?.status, 'completed', 'missing foreground result');
    assert.ok(Number.isSafeInteger(data.totalDurationMs) && data.totalDurationMs >= 0, 'foreground duration');
  }
  assert.match(session, uuid);
  if (task) {
    assert.ok(data?.agentId, 'missing SDK agent identifier');
    assert.equal(task.task_id, data.agentId, 'task/agent link');
    assert.match(task.run_id, /^[a-z0-9]{9}-[0-9a-f]{8}$/);
    assert.equal(receipt?.report_message_uuids?.length, 1, 'report message count');
    assert.match(receipt.report_message_uuids[0], uuid);
    if (task.is_backgrounded) {
      assert.equal(receipt.report_message_uuids[0], child?.uuid, 'child report link');
      assert.equal(rows.at(-1).origin?.runId, task.run_id, 'notification origin');
      assert.equal(receipt.output_file, data.outputFile, 'task output path link');
    }
  }
  function taskIds(row) {
    assert.equal(row.task_id, task?.task_id, 'task link');
    assert.equal(row.run_id, task?.run_id, 'run link');
    row.task_id = '<agent>';
    row.run_id = '<run>';
  }
  return rows.map((source, i) => {
    const row = structuredClone(source);
    const kind = row.type + '/' + (row.subtype ?? (row.parent_tool_use_id ? 'child' : 'parent'));
    assert.equal(row.session_id, session, 'SDK session');
    assert.match(row.uuid, uuid);
    assert.ok(!seen.has(row.uuid), 'duplicate SDK UUID');
    seen.add(row.uuid);
    row.uuid = '<uuid>';
    for (const key of ['timestamp', 'written_at']) {
      if (Object.hasOwn(row, key)) {
        assert.ok(Number.isFinite(Date.parse(row[key])), key);
        row[key] = '<time>';
      }
    }
    if (row.subtype === 'init') {
      if (fixture.tools.split(',').includes('SendMessage')) assert.ok(row.messaging_socket_path, 'missing inbox');
      maskPath(row, 'messaging_socket_path');
      if (row.memory_paths) maskPath(row.memory_paths, 'auto');
    }
    if (row.task_id) taskIds(row);
    if (row.parent_tool_use_id) {
      assert.equal(row.parent_tool_use_id, task.tool_use_id);
      assert.equal(row.agent_id, data.agentId);
      row.agent_id = '<agent>';
    }
    if (row.subtype === 'background_tasks_changed') {
      for (const item of row.tasks) {
        taskIds(item);
        maskTime(item, 'start_time');
      }
    }
    if (row.subtype === 'task_updated') maskTime(row.patch, 'end_time');
    if (row.subtype === 'task_notification') {
      maskTime(row.usage, 'duration_ms');
      maskPath(row, 'output_file');
      row.report_message_uuids = ['<report>'];
    }
    if (row.tool_use_result?.agentId) {
      const result = row.tool_use_result;
      if (checkParts) {
        foregroundParts(row, task);
      } else {
        for (const item of row.message.content[0].content) {
          item.text = item.text.replaceAll(result.agentId, '<agent>');
          if (Number.isInteger(result.totalDurationMs)) {
            item.text = item.text.replace('duration_ms: ' + result.totalDurationMs + '</usage>', 'duration_ms: <elapsed></usage>');
          }
        }
      }
      result.agentId = '<agent>';
      maskTime(result, 'totalDurationMs');
      maskPath(result, 'outputFile');
    }
    if (row.type === 'result') {
      for (const field of timings) maskTime(row, field);
      if (row.origin?.kind === 'task-notification') {
        assert.equal(row.origin.runId, task.run_id);
        row.origin.runId = '<run>';
      }
    }
    const stable = JSON.stringify(row);
    if (row.subtype === 'init') {
      // User installations, credential provenance and product catalogs
      // must stay truthful. Preserve the keys and check them separately.
      for (const key of ['agents', 'skills', 'plugins', 'capabilities', 'slash_commands', 'apiKeySource']) {
        if (Object.hasOwn(row, key)) row[key] = '<host>';
      }
      if (fixture.tools === 'default') row.tools = row.tools.filter(name => ['Agent', 'Task', 'SendMessage'].includes(name));
      if (!fixture.tools.split(',').includes('SendMessage')) delete row.messaging_socket_path;
    }
    return {kind, raw: raw[i], stable, contract: JSON.stringify(row)};
  });
}

export function compareSdk(runs, id, compare) {
  const streams = runs.map(run => run.frames);
  const order = compare('sdkEventOrder', id, streams.map(rows => rows.map(r => r.kind).join(',')));
  compare('sdkRawStream', id, streams.map(rows => rows.map(r => r.raw).join('\n')), false);
  compare('sdkStreamExceptGenerated', id, streams.map(rows => rows.map(r => r.stable).join('\n')), false);
  compare('sdkStreamExceptGeneratedAndHostInit', id, streams.map(rows => rows.map(r => r.contract).join('\n')));
  if (!order) return;
  for (const [i, frame] of streams[0].entries()) {
    const key = id + '/' + i + '/' + frame.kind;
    const values = field => streams.map(rows => rows[i][field]);
    compare('sdkRawFrame', key, values('raw'), false);
    if (frame.kind === 'system/init') {
      compare('sdkInitExceptGenerated', key, values('stable'), false);
      compare('sdkInitExceptGeneratedAndHost', key, values('contract'));
    } else {
      compare('sdkNonInitFrameExceptGenerated', key, values('stable'));
    }
  }
}
