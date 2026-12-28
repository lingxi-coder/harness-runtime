import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';

// Use the configured namespace. Fail if the product constants stop being
// string literals, so changing that contract requires an explicit review.
const branding = readFileSync(new URL('../../../crates/branding/src/lib.rs', import.meta.url), 'utf8');
function constant(name) {
  const literal = branding.split('pub const ' + name + ': &str = ')[1]?.split(';')[0];
  assert.ok(literal, 'missing brand constant ' + name);
  return JSON.parse(literal);
}
const directory = constant('DOT_DIR');
export const nativeAgentDirectory = constant('NATIVE_AGENT_DIRECTORY');
const upstream = nativeAgentDirectory.split('/')[0];
export const product = constant('PRODUCT_NAME');
const sdkRole = constant('NATIVE_AGENT_SDK_IDENTITY');
const instructions = constant('MEMORY_FILE');
export const nativeInstructions = constant('NATIVE_INSTRUCTION_FILE');
const nativeRole = "You are a Claude agent, built on Anthropic's Claude Agent SDK.";

// These sessions use fresh homes. Their only extra role is the one supplied
// via --agents. A host guide is intentional, a missing shared role is not.
export function expectedAgents(agents, bare) {
  const roles = agents.filter(name => name !== upstream.slice(1));
  assert.equal(roles.length + 1, agents.length, 'reference catch-all');
  if (bare) return [];
  const plan = roles.indexOf('Plan');
  assert.ok(plan > 0 && roles.includes('Explore') && roles.includes('general-purpose'));
  roles.splice(plan, 0, directory.slice(1) + '-code-guide');
  return roles;
}

// Predict the expected host bytes *from the reference*. Never patch
// candidate data, including any matching text in user or custom content.
function expectedTool(tool) {
  let text = tool.description;
  switch (tool.name) {
    case 'Agent':
      text = text.replace(upstream + '/agents/*.md', directory + '/agents/*.md');
      break;
    case 'Bash':
      // None of the explicit shell scenarios admits Monitor.
      text = text.replace(upstream + '/settings.local.json', directory + '/settings.local.json')
        .replace(' To wait on a condition, use Monitor with an until-loop, not a long foreground `sleep`.', '')
        .replace('  - Use the Monitor tool to stream events from a background process (each stdout line is a notification). For one-shot "wait until done," use Bash with run_in_background instead.\n', '')
        .replace('  - To poll until a condition is met, use Monitor with an until-loop (e.g. `until <check>; do sleep 2; done`), not a long foreground `sleep` — you get a notification when the loop exits.',
          '  - If you must poll an external process, use a check command (e.g. `gh run view`) rather than sleeping first.\n  - If you must sleep, keep the duration short to avoid blocking the user.');
      break;
    case 'Read':
      text = text.replace('This tool allows Claude Code to read images (eg PNG, JPG, etc). When reading an image file the contents are presented visually as Claude Code is a multimodal LLM.',
        'This tool reads images (eg PNG, JPG, etc). When reading an image file, the contents are presented visually to the selected model.');
      break;
    case 'Grep':
      text = text.replace('as a Bash command', 'through a registered shell tool')
        .replace('via Bash', 'via a registered shell tool');
      break;
    default: return tool;
  }
  return {...tool, description: text};
}

function expectedSystem(blocks, fixture, child) {
  assert.equal(blocks.length, 3);
  assert.equal(blocks[1].text, nativeRole);
  const system = structuredClone(blocks);
  system[1].text = sdkRole;
  if (!child) return system;
  const role = fixture.responses[0].tool.input.subagent_type ?? 'general-purpose';
  // Forks inherit the supplied system verbatim. The custom role is
  // caller-owned, only its separate engine consent paragraph may change.
  if (role === 'fork') return system;
  let text = blocks[2].text;
  if (['general-purpose', 'Explore', 'Plan'].includes(role)) {
    const host = constant(role === 'Plan' ? 'NATIVE_AGENT_HOST' : 'NATIVE_AGENT_HOST_DESCRIPTION');
    const prefix = text.slice(0, text.indexOf('\n'));
    assert.ok(prefix.includes(host));
    text = prefix.replace(host, product) + text.slice(prefix.length);
  }
  const clause = 'changing your permission settings, ' + nativeInstructions + ', or configuration.';
  const at = text.lastIndexOf(clause);
  assert.ok(at > 0, 'missing consent clause');
  system[2].text = text.slice(0, at) + text.slice(at).replace(clause, clause.replace(nativeInstructions, instructions));
  return system;
}

// The fork inherits the parent's roster. Constrain the projection to the
// first announcement, including the exact reference-only line and its LF.
function expectedRoster(messages, fixture) {
  const result = structuredClone(messages);
  const marker = 'Available agent types for the Agent tool:\n';
  const catchAll = "- " + upstream.slice(1) + ": Catch-all for any task that doesn't fit a more specific agent. FleetView's default when no agent name is typed. (Tools: *)\n";
  const guide = '- ' + directory.slice(1) + '-code-guide: Read-only guidance for multi-part questions about '
    + product + ' usage, configuration, Bots, media, Local Apps and SDK integration. Returns version-aware explanations and next checks; the parent performs requested actions. Use ordinary coding agents for unrelated repository work. (Tools: Read, Grep, Glob)\n';
  function project(text) {
    if (!text.includes(marker)) return text;
    assert.equal(text.split(marker + catchAll).length, 2, 'reference roster');
    let roster = text.replace(marker + catchAll, marker);
    if (fixture.tools.split(',').includes('Read')) {
      const status = "- statusline-setup: Use this agent to configure the user's ";
      assert.ok(roster.includes(status + 'Claude Code status line setting.'));
      roster = roster.replace(status + 'Claude Code', status + product)
        .replace('\n- Plan: ', '\n' + guide + '- Plan: ');
    }
    return roster;
  }
  for (const row of result) {
    if (row.role === 'assistant') break;
    if (row.role === 'system' && typeof row.content === 'string') row.content = project(row.content);
    else if (Array.isArray(row.content)) {
      for (const item of row.content) {
        if (item.type === 'text' && (row.role === 'system' || item.text.startsWith('<system-reminder>\n' + marker))) {
          item.text = project(item.text);
        }
      }
    }
  }
  return result;
}

export function hostContract(body, request, label, child, fixture) {
  const reference = label !== 'harness';
  const tools = request.tools ?? [];
  const agent = tools.find(tool => tool.name === 'Agent');
  if (agent) {
    const path = (reference ? upstream : directory) + '/agents/*.md';
    assert.equal(agent.description.split(path).length, 2, 'expected one ' + path);
  }
  const projectedAgent = agent && JSON.stringify(reference ? expectedTool(agent) : agent);
  if (!child && fixture.tools === 'default') return {projectedAgent};
  const system = reference ? expectedSystem(request.system, fixture, child) : request.system;
  let projectedBody = body;
  const fields = [['system', system], ['tools', reference ? tools.map(expectedTool) : tools]];
  if (reference && (!child || fixture.id.endsWith('-fork'))) {
    fields.push(['messages', expectedRoster(request.messages, fixture)]);
  }
  for (const [field, value] of fields) {
    const prefix = JSON.stringify(field) + ':';
    const original = prefix + JSON.stringify(request[field]);
    assert.equal(body.split(original).length, 2, 'expected a single exact ' + field + ' array');
    if (reference) projectedBody = projectedBody.replace(original, () => prefix + JSON.stringify(value));
  }
  return {projectedAgent, projectedSystem: JSON.stringify(system), projectedBody};
}
