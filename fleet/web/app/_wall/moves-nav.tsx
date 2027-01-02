"use client";

// Whether this deployment has the moves demo (FLEET_MOVES_URL and FLEET_MOVES_VM_URL): page.tsx
// says so, and the top row of every view links it only then (ModeSwitch.tsx).

import { createContext, type ReactNode } from "react";

export const MovesOffered = createContext(false);

export function MovesNav({ offered, children }: { offered: boolean; children: ReactNode }) {
  return <MovesOffered.Provider value={offered}>{children}</MovesOffered.Provider>;
}
