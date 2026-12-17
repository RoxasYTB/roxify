#!/usr/bin/env node
// `npm test` entry point (previously referenced but missing, so npm test
// always failed with MODULE_NOT_FOUND). Runs the fast, native-independent
// regression suites; native roundtrips stay in CI's dedicated steps.
const { execFileSync } = require('child_process');
const { join } = require('path');

const root = join(__dirname, '..');
const suites = [
  'scripts/check-pack.mjs',
  'scripts/check-hardening.mjs',
  'scripts/check-compression-profile.mjs',
];

for (const suite of suites) {
  console.log(`\n=== ${suite} ===`);
  execFileSync(process.execPath, [join(root, suite)], {
    cwd: root,
    stdio: 'inherit',
  });
}
console.log('\nAll test suites passed');
