const { execFileSync } = require('node:child_process');

execFileSync('cargo', [
  'test', '--locked', '-p', 'vilicus-helper', '--test', 'telemetry', 'otel_e2e',
  '--', '--ignored', '--nocapture',
], {
  env: { ...process.env, VILICUS_OTEL_SCREENSHOTS: '1' },
  stdio: 'inherit',
});
