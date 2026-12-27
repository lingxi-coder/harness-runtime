// The fixture invokes this command once per hook. Preserve stdin exactly,
// including its line ending, independently of stdout event serialization.
import {appendFileSync, readFileSync} from 'node:fs';
const input = readFileSync(0);
const {hook_event_name: event} = JSON.parse(input);
const response = event === 'UserPromptSubmit'
  ? {hookSpecificOutput: {hookEventName: event, additionalContext: 'Hook Ω 🌿\nsecond line'}}
  : {continue: true};
const stdout = JSON.stringify(response) + '\n';
appendFileSync(process.argv[2], JSON.stringify({event, stdin: input.toString('base64'), stdout}) + '\n');
process.stdout.write(stdout);
