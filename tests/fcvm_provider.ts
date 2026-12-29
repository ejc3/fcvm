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

const sandbox = (config: FcvmConfig, id: string) => ({ sandbox: { id, config }, sandboxId: id });
const gateway = (id: string) => `/v1/sandboxes/${encodeURIComponent(id)}`;

export const fcvm = defineProvider<FcvmSandbox, FcvmConfig>({
  name: 'fcvm',
  methods: {
    instances: {
      create: async (config, options) => {
        const data = await call(config, 'POST', '/v1/sandboxes', {
          runtime: options?.runtime ?? config.runtime,
        });
        return sandbox(config, data.sandboxId);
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
      getInfo: async (s) => ({
        id: s.id,
        provider: 'fcvm',
        status: 'running',
        createdAt: new Date(),
        timeout: 0,
        metadata: {},
      }),
      getUrl: async () => {
        throw new Error('fcvm serve does not expose sandbox ports');
      },
    },
  },
});
