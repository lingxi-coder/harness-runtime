// Keep the earlier scenarios stable so their receipts remain reproducible.
// Malformed SendMessage calls never have a recipient to deliver to.
import {agentProbes} from './agent-347.mjs';

function invalidMessage(name, input) {
  return {
    id: 'probe-agent-348-' + name, bare: false, format: 'stream-json',
    tools: 'Agent,SendMessage', flags: ['--allowedTools=Agent,SendMessage'],
    turns: ['Validate the message request.'],
    responses: [{tool: {name: 'SendMessage', input}}, {text: 'VALIDATION_DONE'}],
    outcome: 'error',
  };
}

export const messageProbes = [
  invalidMessage('missing-recipient', {message: 'No delivery'}),
  invalidMessage('invalid-recipient', {to: 42, message: 'No delivery'}),
  invalidMessage('empty-recipient', {to: '', message: ''}),
  invalidMessage('invalid-notify', {to: '', notify_when_idle: 'invalid'}),
];
export const agent348Probes = [...agentProbes, ...messageProbes];
