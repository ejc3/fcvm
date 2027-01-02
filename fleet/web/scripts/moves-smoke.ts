// What a visitor of the moves demo gets from a deployed page (docs/fleet/moves.md): the page names the
// two sockets, both connect, and one connection into the VM and the VM's own way out stay open and lose
// no line while the VM moves and a proxy is upgraded. Machines that two quiet days have stopped are
// started, as the page would.
//
//   node scripts/moves-smoke.ts <origin>
//
// With CF_ACCESS_CLIENT_ID and CF_ACCESS_CLIENT_SECRET set, the Access service-token headers go to
// <origin> only, and redirects are not followed.

import { pathToFileURL } from "node:url";
import { parseDirector, parseVm, SEND_EVERY_MS, type DirectorState, type MovesUrls } from "../core/moves.ts";

/** From stopped machines to a VM that answers. */
const START_MS = 6 * 60_000;
/** Three moves and an upgrade take half a minute. */
const STEPS_MS = 3 * 60_000;
const CONNECT_MS = 8_000;
const WAKE_EVERY_MS = 10_000;

/** The data that Next.js puts into a page for the browser: the strings of its scripts, in order. */
function payload(html: string): string {
  const parts = [...html.matchAll(/<script[^>]*>self\.__next_f\.push\((\[.*?\])\)<\/script>/gs)].map((m): unknown => JSON.parse(m[1]!));
  return parts.map((part) => (Array.isArray(part) && typeof part[1] === "string" ? part[1] : "")).join("");
}

/** The addresses in the page that the visitor's browser gets. */
export function urlsIn(html: string): MovesUrls {
  const data = payload(html);
  const found = (name: string): string | undefined => {
    const value = new RegExp(`"${name}":("(?:[^"\\\\]|\\\\.)*")`).exec(data)?.[1];
    return value === undefined ? undefined : (JSON.parse(value) as string);
  };
  const director = found("director");
  const vm = found("vm");
  const wake = found("wake");
  if (!director || !vm) throw new Error("the page names no director and VM: this deployment does not offer the demo");
  return { director, vm, ...(wake ? { wake } : {}) };
}

/** An open socket with its messages in order, or what it closed with. */
class Socket {
  private readonly ws: WebSocket;
  readonly opened: Promise<void>;
  closed: string | null = null;
  on: (text: string) => void = () => {};

  constructor(url: string) {
    this.ws = new WebSocket(url);
    this.ws.onmessage = (e) => this.on(String(e.data));
    this.opened = new Promise((open, no) => {
      const late = setTimeout(() => (this.ws.close(), no(new Error(`${url} did not connect in ${CONNECT_MS} ms`))), CONNECT_MS);
      this.ws.onopen = () => (clearTimeout(late), open());
      this.ws.onclose = (e) => {
        clearTimeout(late);
        this.closed = `${url} closed with ${e.code}`;
        no(new Error(this.closed));
      };
    });
  }
  send(text: string): void {
    this.ws.send(text);
  }
  close(): void {
    this.ws.close();
  }
}

const sleep = (ms: number) => new Promise((done) => setTimeout(done, ms));

export interface Result {
  lines: number;
  lines_after: number;
  longest_silence_ms: number;
  steps: string[];
  started_after_ms: number;
}

export async function smoke(urls: MovesUrls, limits = { start: START_MS, steps: STEPS_MS }): Promise<Result> {
  const began = performance.now();
  const late = (limit: number, from: number) => performance.now() - from > limit;

  let state: DirectorState | null = null;
  const steps: string[] = [];
  const failed: string[] = [];
  let director: Socket;
  let woken = -Infinity;
  // Both connections are watched, and the step that is under way began after that.
  let watching = false;
  let counts = false;
  for (;;) {
    director = new Socket(urls.director);
    director.on = (text) => {
      const told = parseDirector(text);
      if (told?.kind !== "state") return void failed.push(`the director said ${text.slice(0, 200)}`);
      const before = state;
      state = told.state;
      if (state.step !== null && before?.step === null) counts = watching;
      if (before?.step && state.step === null && state.last) {
        if (counts) steps.push(state.last.kind);
        if (!state.last.ok) failed.push(`a step failed: ${JSON.stringify(state.last)}`);
      }
    };
    const error = await director.opened.then(() => null, (e: Error) => e);
    if (error === null) break;
    if (late(limits.start, began)) throw error;
    if (urls.wake && late(WAKE_EVERY_MS, woken)) {
      woken = performance.now();
      const answer = await fetch(urls.wake, { method: "POST", signal: AbortSignal.timeout(CONNECT_MS) });
      if (!answer.ok) throw new Error(`waking the machines: ${answer.status}`);
      console.error(`waking: ${await answer.text()}`);
    }
    await sleep(1000);
  }

  let vm: Socket;
  for (;;) {
    vm = new Socket(urls.vm);
    const error = await vm.opened.then(() => null, (e: Error) => e);
    if (error === null) break;
    if (late(limits.start, began)) throw error;
    await sleep(1000);
  }
  const started = performance.now() - began;

  let sent = 0;
  let back = 0;
  let heard = performance.now();
  let longest = 0;
  let conns: string | null = null;
  let out = 0;
  vm.on = (text) => {
    const said = parseVm(text);
    if (said === null) return void failed.push(`the VM said ${text.slice(0, 200)}`);
    if (said.kind === "line") {
      if (said.n !== back) failed.push(`line ${said.n} came back where ${back} was due`);
      back = said.n + 1;
      longest = Math.max(longest, performance.now() - heard);
      heard = performance.now();
      return;
    }
    const { conn, out: own } = said.status;
    // Before its own connection is open the VM has no id for it.
    if (own.conn === "") return;
    conns ??= `${conn} ${own.conn}`;
    if (conns !== `${conn} ${own.conn}`) failed.push("a connection was opened again");
    if (!own.up || own.lost > 0) failed.push(`the VM's own connection: ${JSON.stringify(own)}`);
    out = own.lines;
    watching = true;
  };

  const from = performance.now();
  const both = () => steps.includes("move") && steps.includes("upgrade");
  // Once a move and an upgrade are seen, one more line has to go in and come back, and the VM's own
  // connection has to bring more: a connection that stands still is not closed, and has lost none.
  let after: { sent: number; out: number } | null = null;
  while (failed.length === 0 && !(after !== null && back === sent && out > after.out)) {
    if (both() && after === null) {
      after = { sent, out };
      vm.send(String(sent++));
    }
    if (vm.closed ?? director.closed) failed.push((vm.closed ?? director.closed)!);
    else if (late(limits.steps, from) && both() && back === sent) failed.push("the VM's own connection brought no line after the steps");
    else if (late(limits.steps, from)) failed.push(`in ${limits.steps} ms: steps [${steps.join(" ")}], ${back} of ${sent} lines back`);
    else if (!both()) vm.send(String(sent++));
    await sleep(SEND_EVERY_MS);
  }
  if (failed.length === 0 && conns === null) failed.push("the VM never said that its own connection is open");
  vm.close();
  director.close();
  if (failed.length > 0) throw new Error(failed.join("\n"));
  return { lines: back, lines_after: back - after!.sent, longest_silence_ms: Math.round(longest), steps, started_after_ms: Math.round(started) };
}

async function main(origin: string): Promise<void> {
  const id = process.env["CF_ACCESS_CLIENT_ID"];
  const secret = process.env["CF_ACCESS_CLIENT_SECRET"];
  const headers: Record<string, string> = id && secret ? { "CF-Access-Client-Id": id, "CF-Access-Client-Secret": secret } : {};
  const page = await fetch(`${origin.replace(/\/$/, "")}/?mode=moves`, { headers, redirect: "manual" });
  if (page.status !== 200) throw new Error(`the page answered ${page.status}`);
  console.log(JSON.stringify(await smoke(urlsIn(await page.text()))));
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) {
  const origin = process.argv[2];
  if (!origin || !/^https?:\/\//.test(origin)) {
    console.error("usage: node scripts/moves-smoke.ts <origin>");
    process.exit(2);
  }
  main(origin).then(
    () => process.exit(0),
    (e: Error) => (console.error(`FAILED: ${e.message}`), process.exit(1)),
  );
}
