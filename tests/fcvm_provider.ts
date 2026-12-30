/**
 * A ComputeSDK provider for `fcvm serve`.
 *
 *   compute.setConfig({ provider: fcvm({ url: 'http://127.0.0.1:8090' }) });
 *
 * The `filesystem` calls need no method here: without one the SDK runs them as
 * shell commands through `runCommand`.
 */
import { defineProvider } from 'computesdk';

export interface FcvmConfig {
  /** Base URL of `fcvm serve`. */
  url: string;
  /** Runtime passed to serve (`python`, `node`, ...) or an image name. */
  runtime?: string;
}

interface FcvmSandbox {
  id: string;
  config: FcvmConfig;
  /** When this handle was made; serve's responses carry no creation time. */
  createdAt: Date;
  /** The lifetime asked for at create, in ms. 0 if none, or not known to this handle. */
  timeout: number;
}

/** Call serve and return the `data` of its JSON answer. */
async function call(config: FcvmConfig, method: string, path: string, body?: unknown): Promise<any> {
  const response = await fetch(`${config.url}${path}`, {
    method,
    headers: body === undefined ? {} : { 'Content-Type': 'application/json' },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await response.text();
  if (!response.ok) {
    throw new Error(`fcvm ${method} ${path}: ${response.status} ${text.slice(0, 300)}`);
  }
  return text ? JSON.parse(text).data : undefined;
}

const sandbox = (config: FcvmConfig, id: string, timeout = 0) => ({
  sandbox: { id, config, createdAt: new Date(), timeout },
  sandboxId: id,
});
const gateway = (id: string) => `/v1/sandboxes/${encodeURIComponent(id)}`;

export const fcvm = defineProvider<FcvmSandbox, FcvmConfig>({
  name: 'fcvm',
  methods: {
    instances: {
      create: async (config, options) => {
        const data = await call(config, 'POST', '/v1/sandboxes', {
          runtime: options?.runtime ?? config.runtime,
          timeout_ms: options?.timeout,
          env: options?.envs,
        });
        return sandbox(config, data.sandboxId, options?.timeout);
      },
      getById: async (config, id) => {
        const response = await fetch(`${config.url}${gateway(id)}`);
        if (response.status === 404) return null;
        if (!response.ok) throw new Error(`fcvm GET ${gateway(id)}: ${response.status}`);
        return sandbox(config, id);
      },
      list: async (config) => {
        const data = await call(config, 'GET', '/v1/sandboxes');
        return data.map((s: { sandboxId: string }) => sandbox(config, s.sandboxId));
      },
      destroy: async (config, id) => {
        await call(config, 'DELETE', gateway(id));
      },
      runCommand: async (s, command, options) => {
        // Serve answers when the command has ended, and it has no deadline for one.
        if (options?.background) throw new Error('fcvm serve cannot run a command in the background');
        if (options?.timeout !== undefined) throw new Error('fcvm serve cannot time a command out');
        const data = await call(s.config, 'POST', `/s/${encodeURIComponent(s.id)}/run/command`, {
          command,
          cwd: options?.cwd,
          env: options?.env,
        });
        return {
          stdout: data.stdout,
          stderr: data.stderr,
          exitCode: data.exit_code,
          durationMs: data.duration_ms,
        };
      },
      getInfo: async (s) => {
        // Fails for a sandbox that serve no longer has: destroyed, or past its lifetime.
        // Serve still has one that has stopped until its reaper removes it.
        const data = await call(s.config, 'GET', gateway(s.id));
        const status = data.status === 'healthy' ? 'running' : data.status === 'stopped' ? 'stopped' : 'error';
        return {
          id: s.id,
          provider: 'fcvm',
          status,
          createdAt: s.createdAt,
          timeout: s.timeout,
          metadata: {},
        };
      },
      getUrl: async () => {
        throw new Error('fcvm serve does not expose sandbox ports');
      },
    },
  },
});
