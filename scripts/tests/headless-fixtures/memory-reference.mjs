// Only run known reference executables. The version selects both the
// onboarding state and fixture, including for --refresh.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {readFileSync} from 'node:fs';

const versions = new Map([
  ['5dc9dac5dede526b8c9fc7b8cceebc3c8b731f0bf705ba59b569897412894e57', '2.1.347'],
  ['3d2258f595959d3fc8034b80c91dde095774637dbaddc791b21f5013c35e1763', '2.1.358'],
]);

export function memoryReference(binary, suite) {
  const binarySha256 = createHash('sha256').update(readFileSync(binary)).digest('hex');
  const version = versions.get(binarySha256);
  assert(version, 'Unknown memory reference executable: ' + binarySha256);
  const fixture = new URL('../fixtures/' + suite + '_' + version.split('.').at(-1) + '.json', import.meta.url);
  return {binarySha256, version, fixture};
}
