/**
 * Comprehensive E2E test for fcvm serve using the public ComputeSDK API.
 *
 * This test is fully self-contained: it starts `fcvm serve` on a random port,
 * runs all tests using the standard `computesdk` package with the provider in
 * `fcvm_provider.ts`, then cleans up. Endpoints the SDK has no call for
 * (health, ready, run/code, files) are requested directly.
 *
 * Usage:
 *   make test-serve-sdk
 */

import { compute } from 'computesdk';
import { spawn, ChildProcess } from 'child_process';
import * as net from 'net';
import * as path from 'path';
import * as fs from 'fs';
import { fileURLToPath } from 'url';
import { fcvm } from './fcvm_provider.ts';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);

// ============================================================================
// Helpers
// ============================================================================

/** Find a free port by binding to port 0 */
function findFreePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const server = net.createServer();
    server.listen(0, () => {
      const addr = server.address();
      if (!addr || typeof addr === 'string') {
        reject(new Error('Could not get port'));
        return;
      }
      const port = addr.port;
      server.close(() => resolve(port));
    });
    server.on('error', reject);
  });
}

/** Find the fcvm binary */
function findFcvmBinary(): string {
  // Check relative to project root
  const candidates = [
    path.join(process.cwd(), 'target/release/fcvm'),
    path.join(__dirname, '..', 'target/release/fcvm'),
  ];
  for (const p of candidates) {
    if (fs.existsSync(p)) return p;
  }
  // Fall back to PATH
  return 'fcvm';
}

/** Wait for server to accept connections */
async function waitForServer(url: string, timeoutMs: number = 30000): Promise<void> {
  const start = Date.now();
  while (Date.now() - start < timeoutMs) {
    try {
      const resp = await fetch(`${url}/v1/sandboxes`);
      if (resp.ok) return;
    } catch {
      // Server not ready yet
    }
    await new Promise(r => setTimeout(r, 500));
  }
  throw new Error(`Server at ${url} did not start within ${timeoutMs}ms`);
}

let passed = 0;
let failed = 0;

function pass(name: string) {
  passed++;
  console.log(`  ✓ ${name}`);
}

function fail(name: string, err: any) {
  failed++;
  console.error(`  ✗ ${name}: ${err}`);
}

function assert(condition: boolean, message: string) {
  if (!condition) throw new Error(`Assertion failed: ${message}`);
}

function assertEqual(actual: any, expected: any, message: string) {
  if (actual !== expected) {
    throw new Error(`${message}: expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
  }
}

// ============================================================================
// Main Test Suite
// ============================================================================

async function main() {
  console.log('=== fcvm serve — ComputeSDK E2E Integration Test ===\n');

  // 1. Find fcvm binary and start server
  const fcvmPath = findFcvmBinary();
  console.log(`Binary: ${fcvmPath}`);

  const port = await findFreePort();
  const gatewayUrl = `http://localhost:${port}`;
  console.log(`Port: ${port}`);
  console.log(`Gateway: ${gatewayUrl}\n`);

  const serveProcess: ChildProcess = spawn(fcvmPath, ['serve', '--port', port.toString()], {
    stdio: ['ignore', 'inherit', 'inherit'],
    env: { ...process.env, RUST_LOG: 'info' },
  });

  // Ensure cleanup on exit
  const cleanup = () => {
    if (serveProcess.pid) {
      try { process.kill(serveProcess.pid, 'SIGTERM'); } catch {}
    }
  };
  process.on('exit', cleanup);
  process.on('SIGINT', cleanup);
  process.on('SIGTERM', cleanup);

  try {
    // Wait for server
    console.log('Waiting for server...');
    await waitForServer(gatewayUrl);
    console.log('Server ready.\n');

    // 2. Configure ComputeSDK
    compute.setConfig({ provider: fcvm({ url: gatewayUrl }) });

    /** Request one of the endpoints of a sandbox that the SDK has no call for. */
    const endpoint = async (method: string, path: string, body?: unknown) => {
      const response = await fetch(`${gatewayUrl}/s/${sandbox.sandboxId}${path}`, {
        method,
        headers: body === undefined ? {} : { 'Content-Type': 'application/json' },
        body: body === undefined ? undefined : JSON.stringify(body),
      });
      const text = await response.text();
      return { status: response.status, json: text ? JSON.parse(text) : undefined };
    };
    const runCode = async (code: string) =>
      (await endpoint('POST', '/run/code', { code, language: 'python' })).json.data;

    // =====================================================================
    // Test: Create Sandbox
    // =====================================================================
    console.log('--- Sandbox Lifecycle ---');
    let sandbox: Awaited<ReturnType<typeof compute.instances.create>>;
    try {
      sandbox = await compute.instances.create({ envs: { CREATE_VAR: 'from_create' }, timeout: 600000 });
      assert(!!sandbox.sandboxId, 'sandboxId should be set');
      pass(`create sandbox (id=${sandbox.sandboxId})`);
    } catch (err) {
      fail('create sandbox', err);
      throw err; // Can't continue without a sandbox
    }

    // =====================================================================
    // Test: Health Check
    // =====================================================================
    try {
      const health = (await endpoint('GET', '/health')).json;
      assert(health.status === 'ok', `health status should be "ok", got "${health.status}"`);
      pass('health check');
    } catch (err) {
      fail('health check', err);
    }

    // =====================================================================
    // Test: Ready Check
    // =====================================================================
    try {
      const ready = (await endpoint('GET', '/ready')).json;
      assert(ready.ready === true, 'ready should be true');
      pass('ready check');
    } catch (err) {
      fail('ready check', err);
    }

    // =====================================================================
    // Test: Run Code (Python)
    // =====================================================================
    console.log('\n--- Code Execution ---');
    try {
      const result = await runCode('print(40 + 2)');
      assertEqual(result.output.trim(), '42', 'runCode output');
      assertEqual(result.exit_code, 0, 'runCode exitCode');
      assertEqual(result.language, 'python', 'runCode language');
      pass('runCode (python arithmetic)');
    } catch (err) {
      fail('runCode (python arithmetic)', err);
    }

    // Test: Run code with multi-line output
    try {
      const result = await runCode('for i in range(3): print(f"line {i}")');
      const lines = result.output.trim().split('\n');
      assertEqual(lines.length, 3, 'multi-line output line count');
      assertEqual(lines[0], 'line 0', 'first line');
      assertEqual(lines[2], 'line 2', 'last line');
      pass('runCode (multi-line output)');
    } catch (err) {
      fail('runCode (multi-line output)', err);
    }

    // Test: Run code with non-zero exit
    try {
      const result = await runCode('import sys; sys.exit(42)');
      assertEqual(result.exit_code, 42, 'non-zero exit code');
      pass('runCode (non-zero exit)');
    } catch (err) {
      fail('runCode (non-zero exit)', err);
    }

    // Test: Run code with stderr
    try {
      const result = await runCode('import sys; print("err", file=sys.stderr)');
      assert(result.output.includes('err'), 'stderr should be in output');
      pass('runCode (stderr)');
    } catch (err) {
      fail('runCode (stderr)', err);
    }

    // =====================================================================
    // Test: Run Command
    // =====================================================================
    console.log('\n--- Command Execution ---');
    try {
      const result = await sandbox.runCommand('echo hello world');
      assertEqual(result.stdout.trim(), 'hello world', 'runCommand stdout');
      assertEqual(result.exitCode, 0, 'runCommand exitCode');
      assert(typeof result.durationMs === 'number' && result.durationMs >= 0, 'durationMs should be a number >= 0');
      pass('runCommand (echo)');
    } catch (err) {
      fail('runCommand (echo)', err);
    }

    // Test: Run command with env vars
    try {
      const result = await sandbox.runCommand('echo $MY_VAR', { env: { MY_VAR: 'test_value' } });
      assertEqual(result.stdout.trim(), 'test_value', 'env var in command');
      pass('runCommand (env vars)');
    } catch (err) {
      fail('runCommand (env vars)', err);
    }

    // Test: an environment variable given at create
    try {
      const result = await sandbox.runCommand('echo $CREATE_VAR');
      assertEqual(result.stdout.trim(), 'from_create', 'env var from create');
      pass('create (envs)');
    } catch (err) {
      fail('create (envs)', err);
    }

    // Test: what serve cannot do is refused, not done some other way
    for (const [name, options] of [['background', { background: true }], ['timeout', { timeout: 1000 }]] as const) {
      try {
        const refusal = await sandbox.runCommand('true', options).then(() => 'none', (err) => String(err));
        assert(refusal.includes('fcvm serve cannot'), `expected a refusal, got ${refusal}`);
        pass(`runCommand (${name} refused)`);
      } catch (err) {
        fail(`runCommand (${name} refused)`, err);
      }
    }

    // Test: Run command with cwd
    try {
      const result = await sandbox.runCommand('pwd', { cwd: '/tmp' });
      assertEqual(result.stdout.trim(), '/tmp', 'cwd in command');
      pass('runCommand (cwd)');
    } catch (err) {
      fail('runCommand (cwd)', err);
    }

    // Test: Run command with non-zero exit
    try {
      const result = await sandbox.runCommand('exit 7');
      assertEqual(result.exitCode, 7, 'non-zero exit code');
      pass('runCommand (non-zero exit)');
    } catch (err) {
      fail('runCommand (non-zero exit)', err);
    }

    // =====================================================================
    // Test: Filesystem Operations
    // =====================================================================
    console.log('\n--- Filesystem ---');

    // Write file
    try {
      await sandbox.filesystem.writeFile('/tmp/sdk-test.txt', 'hello from computesdk');
      pass('filesystem.writeFile');
    } catch (err) {
      fail('filesystem.writeFile', err);
    }

    // Read file
    try {
      const content = await sandbox.filesystem.readFile('/tmp/sdk-test.txt');
      assertEqual(content.trim(), 'hello from computesdk', 'readFile content');
      pass('filesystem.readFile');
    } catch (err) {
      fail('filesystem.readFile', err);
    }

    // File exists
    try {
      const exists = await sandbox.filesystem.exists('/tmp/sdk-test.txt');
      assertEqual(exists, true, 'exists for existing file');
      pass('filesystem.exists (true)');
    } catch (err) {
      fail('filesystem.exists (true)', err);
    }

    // File not exists
    try {
      const exists = await sandbox.filesystem.exists('/tmp/does-not-exist-xyz.txt');
      assertEqual(exists, false, 'exists for missing file');
      pass('filesystem.exists (false)');
    } catch (err) {
      fail('filesystem.exists (false)', err);
    }

    // Mkdir
    try {
      await sandbox.filesystem.mkdir('/tmp/sdk-test-dir/nested');
      const result = await sandbox.runCommand('test -d /tmp/sdk-test-dir/nested && echo yes');
      assertEqual(result.stdout.trim(), 'yes', 'mkdir created directory');
      pass('filesystem.mkdir');
    } catch (err) {
      fail('filesystem.mkdir', err);
    }

    // Write file in new directory
    try {
      await sandbox.filesystem.writeFile('/tmp/sdk-test-dir/nested/file.txt', 'nested content');
      const content = await sandbox.filesystem.readFile('/tmp/sdk-test-dir/nested/file.txt');
      assertEqual(content.trim(), 'nested content', 'nested file content');
      pass('filesystem.writeFile + readFile (nested)');
    } catch (err) {
      fail('filesystem.writeFile + readFile (nested)', err);
    }

    // Readdir
    try {
      // Create some files for listing
      await sandbox.filesystem.writeFile('/tmp/sdk-list-test/a.txt', 'a');
      await sandbox.filesystem.writeFile('/tmp/sdk-list-test/b.txt', 'b');
      const entries = await sandbox.filesystem.readdir('/tmp/sdk-list-test');
      assert(entries.length >= 2, `readdir should return >= 2 entries, got ${entries.length}`);
      const names = entries.map(e => e.name).sort();
      assert(names.includes('a.txt'), 'readdir should include a.txt');
      assert(names.includes('b.txt'), 'readdir should include b.txt');
      pass('filesystem.readdir');
    } catch (err) {
      fail('filesystem.readdir', err);
    }

    // Remove file
    try {
      await sandbox.filesystem.remove('/tmp/sdk-test.txt');
      const exists = await sandbox.filesystem.exists('/tmp/sdk-test.txt');
      assertEqual(exists, false, 'file should be removed');
      pass('filesystem.remove');
    } catch (err) {
      fail('filesystem.remove', err);
    }

    // =====================================================================
    // Test: File endpoints of serve
    // =====================================================================
    console.log('\n--- File endpoints ---');
    const file = '/files/%2Ftmp%2Flowlevel.txt';

    try {
      const created = await endpoint('POST', '/files', { path: '/tmp/lowlevel.txt', content: 'low-level content' });
      assertEqual(created.status, 201, 'POST /files status');
      pass('POST /files');
    } catch (err) {
      fail('POST /files', err);
    }

    try {
      const read = await endpoint('GET', file);
      assertEqual(read.json.data.content.trim(), 'low-level content', 'file content');
      pass('GET /files/{path}');
    } catch (err) {
      fail('GET /files/{path}', err);
    }

    try {
      assertEqual((await endpoint('HEAD', file)).status, 200, 'HEAD status');
      pass('HEAD /files/{path}');
    } catch (err) {
      fail('HEAD /files/{path}', err);
    }

    try {
      const listed = await endpoint('GET', '/files?path=%2Ftmp');
      assert(listed.json.data.files.length > 0, 'the listing should return files');
      pass('GET /files');
    } catch (err) {
      fail('GET /files', err);
    }

    try {
      assertEqual((await endpoint('DELETE', file)).status, 204, 'DELETE status');
      assertEqual((await endpoint('HEAD', file)).status, 404, 'HEAD status after delete');
      pass('DELETE /files/{path}');
    } catch (err) {
      fail('DELETE /files/{path}', err);
    }

    // =====================================================================
    // Test: Get sandbox by ID
    // =====================================================================
    console.log('\n--- Sandbox Management ---');
    try {
      const found = await compute.instances.getById(sandbox.sandboxId);
      assert(found !== null, 'getById should find sandbox');
      assertEqual(found!.sandboxId, sandbox.sandboxId, 'getById sandboxId');
      pass('compute.instances.getById');
    } catch (err) {
      fail('compute.instances.getById', err);
    }

    // =====================================================================
    // Test: Destroy Sandbox
    // =====================================================================
    try {
      await sandbox.destroy();
      pass('sandbox.destroy');
    } catch (err) {
      fail('sandbox.destroy', err);
    }

    // Verify sandbox is gone
    try {
      const gone = await compute.instances.getById(sandbox.sandboxId);
      assertEqual(gone, null, 'destroyed sandbox should not be found');
      pass('verify sandbox destroyed');
    } catch (err) {
      fail('verify sandbox destroyed', err);
    }

    try {
      const refusal = await sandbox.getInfo().then((info) => info.status, (err) => String(err));
      assert(refusal.includes('404'), `expected a 404, got ${refusal}`);
      pass('getInfo of a destroyed sandbox');
    } catch (err) {
      fail('getInfo of a destroyed sandbox', err);
    }

    // =====================================================================
    // Summary
    // =====================================================================
    console.log(`\n${'='.repeat(50)}`);
    console.log(`Results: ${passed} passed, ${failed} failed`);
    console.log('='.repeat(50));

    if (failed > 0) {
      process.exit(1);
    }
  } finally {
    cleanup();
    // Wait a bit for server to shut down
    await new Promise(r => setTimeout(r, 1000));
  }

  process.exit(0);
}

main().catch(err => {
  console.error('Fatal error:', err);
  process.exit(1);
});
