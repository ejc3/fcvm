// Late IndexedDB resolution of the browser id (app/_wall/wall-client.ts):
// when another tab in the same renderer process stalls the event loop past
// BROWSER_ID_WAIT_MS, the connect timer resolves first with null, then IndexedDB
// answers milliseconds later. An unseated tab must still receive its id and
// reconnect once so the coordinator can offer "Watch here instead".
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { WallClient } from "../../app/_wall/wall-client.ts";

interface SentSeat {
  type: "seat";
  ticket: string | null;
  returning: boolean;
  browser: string | null;
  waits: boolean;
}

class FakeLiveSocket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  static readonly CLOSED = 3;
  static instances: FakeLiveSocket[] = [];
  static seats: SentSeat[] = [];
  static openDelayMs = 10;
  static admissionDelayMs = 0;
  static seatId: string | null = null;

  readyState = FakeLiveSocket.CONNECTING;
  onopen: (() => void) | null = null;
  onmessage: ((e: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;

  readonly url: string;

  constructor(url: string) {
    this.url = url;
    FakeLiveSocket.instances.push(this);
    setTimeout(() => {
      if (this.readyState !== FakeLiveSocket.CONNECTING) return;
      this.readyState = FakeLiveSocket.OPEN;
      this.onopen?.();
    }, FakeLiveSocket.openDelayMs);
  }

  send(text: string): void {
    const msg = JSON.parse(text) as { type?: string };
    if (msg.type === "seat") {
      const seat = msg as SentSeat;
      FakeLiveSocket.seats.push(seat);
      const locked = FakeLiveSocket.seatId === null;
      const admission = {
        type: "admission",
        seat: FakeLiveSocket.seatId,
        locked,
        reason: locked ? "2 pages on your network are showing live video." : null,
        direct: locked ? null : { value: "tok", expires_at: Date.now() + 60_000 },
        broadcast: null,
        seat_free: false,
        movable: locked && seat.browser !== null,
        capacity: null,
        verify: false,
      };
      const deliver = () => {
        if (this.readyState !== FakeLiveSocket.OPEN) return;
        this.onmessage?.({ data: JSON.stringify(admission) });
      };
      if (FakeLiveSocket.admissionDelayMs > 0) setTimeout(deliver, FakeLiveSocket.admissionDelayMs);
      else deliver();
    }
  }

  close(): void {
    this.readyState = FakeLiveSocket.CLOSED;
  }
}

function stubDelayedIndexedDb(delayMs: number, id: string): void {
  const indexedDB = {
    open() {
      const openReq: {
        result: unknown;
        onupgradeneeded: (() => void) | null;
        onsuccess: (() => void) | null;
        onerror: (() => void) | null;
      } = {
        result: null,
        onupgradeneeded: null,
        onsuccess: null,
        onerror: null,
      };
      setTimeout(() => {
        openReq.result = {
          transaction() {
            return {
              objectStore() {
                return {
                  get() {
                    const getReq: {
                      result: string;
                      onsuccess: (() => void) | null;
                      onerror: (() => void) | null;
                    } = {
                      result: id,
                      onsuccess: null,
                      onerror: null,
                    };
                    setTimeout(() => getReq.onsuccess?.(), 0);
                    return getReq;
                  },
                };
              },
            };
          },
          close() {},
        };
        openReq.onsuccess?.();
      }, delayMs);
      return openReq;
    },
  };
  vi.stubGlobal("window", { indexedDB });
}

describe("WallClient browserId late resolution", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    FakeLiveSocket.instances = [];
    FakeLiveSocket.seats = [];
    FakeLiveSocket.openDelayMs = 10;
    FakeLiveSocket.admissionDelayMs = 0;
    FakeLiveSocket.seatId = null;
    vi.stubGlobal("WebSocket", FakeLiveSocket);
  });

  afterEach(() => {
    vi.unstubAllGlobals();
    vi.useRealTimers();
  });

  it("reconnects an unseated tab once IndexedDB answers after BROWSER_ID_WAIT_MS", async () => {
    stubDelayedIndexedDb(1_500, "b-late-id");
    const client = new WallClient("ws://example-coordinator/live");
    client.start();

    await vi.advanceTimersByTimeAsync(1_100);
    expect(FakeLiveSocket.seats).toHaveLength(1);
    expect(FakeLiveSocket.seats[0]?.browser).toBeNull();
    expect(client.getState().admission?.movable).toBe(false);

    await vi.advanceTimersByTimeAsync(1_000);
    expect(client.browser).toBe("b-late-id");
    expect(FakeLiveSocket.seats).toHaveLength(2);
    expect(FakeLiveSocket.seats[1]?.browser).toBe("b-late-id");
    expect(FakeLiveSocket.seats[1]?.returning).toBe(true);
    expect(client.getState().admission?.movable).toBe(true);
    client.stop();
  });

  it("records a late browser id on a seated tab without dropping its open socket", async () => {
    FakeLiveSocket.seatId = "seat-1";
    stubDelayedIndexedDb(1_500, "b-seated-id");
    const client = new WallClient("ws://example-coordinator/live");
    client.start();

    await vi.advanceTimersByTimeAsync(2_000);
    expect(client.browser).toBe("b-seated-id");
    expect(FakeLiveSocket.instances).toHaveLength(1);
    client.stop();
  });

  it("uses a late browser id on open when the first socket is still connecting", async () => {
    FakeLiveSocket.openDelayMs = 700;
    stubDelayedIndexedDb(1_500, "b-connecting-id");
    const client = new WallClient("ws://example-coordinator/live");
    client.start();

    await vi.advanceTimersByTimeAsync(2_000);
    expect(client.browser).toBe("b-connecting-id");
    expect(FakeLiveSocket.instances).toHaveLength(1);
    expect(FakeLiveSocket.seats).toHaveLength(1);
    expect(FakeLiveSocket.seats[0]?.browser).toBe("b-connecting-id");
    client.stop();
  });

  it("waits for an in-flight admission before reconnecting and keeps the socket when seated", async () => {
    FakeLiveSocket.seatId = "seat-in-flight";
    FakeLiveSocket.admissionDelayMs = 800;
    stubDelayedIndexedDb(1_500, "b-inflight-seated");
    const client = new WallClient("ws://example-coordinator/live");
    client.start();

    // Socket opens at 1010 ms, IndexedDB answers at 1500 ms before admission arrives at 1810 ms.
    await vi.advanceTimersByTimeAsync(1_600);
    expect(client.browser).toBe("b-inflight-seated");
    expect(FakeLiveSocket.instances).toHaveLength(1);

    await vi.advanceTimersByTimeAsync(500);
    expect(FakeLiveSocket.instances).toHaveLength(1);
    expect(client.getState().admission?.seat).toBe("seat-in-flight");
    client.stop();
  });

  it("waits for an in-flight admission and reconnects once it confirms no seat", async () => {
    FakeLiveSocket.seatId = null;
    FakeLiveSocket.admissionDelayMs = 800;
    stubDelayedIndexedDb(1_500, "b-inflight-unseated");
    const client = new WallClient("ws://example-coordinator/live");
    client.start();

    await vi.advanceTimersByTimeAsync(1_600);
    expect(client.browser).toBe("b-inflight-unseated");
    expect(FakeLiveSocket.instances).toHaveLength(1);

    // Admission arrives at 1810 ms (unseated, movable: false) -> triggers reconnect with browser id.
    await vi.advanceTimersByTimeAsync(1_500);
    expect(FakeLiveSocket.seats).toHaveLength(2);
    expect(FakeLiveSocket.seats[1]?.browser).toBe("b-inflight-unseated");
    expect(client.getState().admission?.movable).toBe(true);
    client.stop();
  });
});
