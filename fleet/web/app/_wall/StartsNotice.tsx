"use client";

// That Starts is still served by the shared GPU host, and why (core/starts-notice.ts makes the
// words). Nothing once the page streams from the Starts machine.

import { useEffect, useState, useSyncExternalStore } from "react";
import { serverNow, startsNotice, type StartsNotice as Notice } from "../../core/index.ts";
import type { StartsClient } from "./starts-client.ts";
import type { WallClient } from "./wall-client.ts";
import "./starts-notice.css";

const localNow = () => performance.timeOrigin + performance.now();
const noSubscribe = () => () => {};
const noState = () => null;
const noHost = () => null;

function useStartsNotice(fleet: WallClient | null, stream: StartsClient): Notice | null {
  const state = useSyncExternalStore(fleet ? fleet.subscribe : noSubscribe, fleet ? fleet.getState : noState, fleet ? fleet.getState : noState);
  const serving = useSyncExternalStore(stream.subscribeHud, stream.servingHost, noHost);
  const [, setSecond] = useState(0);
  const accepted = state?.accepted ?? null;
  const notice =
    state === null || accepted === null
      ? null
      : startsNotice({
          startsClass: accepted.fleet.starts_class,
          shortage: accepted.fleet.starts_shortage,
          boot: accepted.fleet.starts_boot,
          machineRate: accepted.fleet.starts_machine_rate,
          hosts: accepted.starts?.hosts ?? [],
          serving,
          now: serverNow(state.clock, localNow()),
        });
  const shown = notice !== null;
  useEffect(() => {
    if (!shown) return;
    const id = setInterval(() => setSecond((n) => n + 1), 1000);
    return () => clearInterval(id);
  }, [shown]);
  return notice;
}

export function StartsNotice({ fleet, stream, variant }: { fleet: WallClient | null; stream: StartsClient; variant: "line" | "short" }) {
  const notice = useStartsNotice(fleet, stream);
  if (notice === null) return null;
  return variant === "line" ? (
    <p className="starts-shared" data-testid="starts-shared">
      {notice.line}
    </p>
  ) : (
    <span className="starts-shared-short" data-testid="starts-shared-short">
      {notice.short}
    </span>
  );
}
