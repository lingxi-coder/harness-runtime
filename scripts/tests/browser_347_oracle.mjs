// Compatibility entry point for the published 2.1.347 replay commands.
process.argv.push('--expect-347');
await import('./browser_oracle.mjs');
