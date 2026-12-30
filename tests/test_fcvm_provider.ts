/**
 * What the ComputeSDK provider sends to `fcvm serve` and makes of its answers, against a
 * server that is not fcvm: it starts no VM. `make test-serve-sdk` runs it before the test
 * that does.
 */
import { createServer } from 'node:http';
import type { AddressInfo } from 'node:net';
import { compute } from 'computesdk';
import { fcvm } from './fcvm_provider.ts';

function assertEqual(actual: unknown, expected: unknown, what: string): void {
  if (actual !== expected) {
    throw new Error(`${what}: expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
  }
}

/** The body of the create that serve was sent, and the status it answers a GET with. */
let created: any;
let health = 'healthy';

const server = createServer((request, response) => {
  let body = '';
  request.on('data', (chunk) => (body += chunk));
  request.on('end', () => {
    if (request.method === 'POST') created = JSON.parse(body);
    const data = { sandboxId: 'example-sandbox', status: health };
    response.end(JSON.stringify({ success: true, data }));
  });
});

await new Promise<void>((listening) => server.listen(0, '127.0.0.1', listening));
try {
  const { port } = server.address() as AddressInfo;
  compute.setConfig({ provider: fcvm({ url: `http://127.0.0.1:${port}` }) });
  const sandbox = await compute.instances.create({ timeout: 600000 });
  assertEqual(created.timeout_ms, 600000, 'the lifetime serve was sent');
  assertEqual((await sandbox.getInfo()).timeout, 600000, 'the lifetime getInfo reports');

  // serve keeps a sandbox that has stopped until its reaper removes it.
  for (const [answer, status] of [
    ['healthy', 'running'],
    ['stopped', 'stopped'],
    ['unhealthy', 'error'],
    ['timeout', 'error'],
    ['unreachable', 'error'],
    ['unknown', 'error'],
  ]) {
    health = answer;
    assertEqual((await sandbox.getInfo()).status, status, `the status of a ${answer} sandbox`);
  }
  console.log('fcvm provider: all passed');
} finally {
  server.close();
}
