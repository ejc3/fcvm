import type { LaunchOptions } from 'playwright';
export * from 'playwright';

export interface FcvmOptions {
  /** Ports of this host's loopback that the browser reaches as localhost:PORT. None by default. */
  localhost?: number[];
  /** Virtual CPUs of the VM. Default 4. */
  cpu?: number;
  /** Memory of the VM in MiB. Default 2048. */
  memory?: number;
}
declare module 'playwright-core' {
  interface LaunchOptions {
    /** For a browser in a VM: `launch` of fcvm-playwright, or `launchOptions` in a Playwright Test config. */
    fcvm?: FcvmOptions;
  }
}
/** Make the snapshot that `launch` with the same options restores, also if there is one. */
export function prepare(browser?: 'chromium' | 'firefox' | 'webkit', options?: LaunchOptions): Promise<void>;
