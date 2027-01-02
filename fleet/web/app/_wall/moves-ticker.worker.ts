// Ten ticks a second for the moves page's lines. A worker's timer keeps its pace in a hidden
// tab, where the page's own is slowed, so the connection stays counted.

import { SEND_EVERY_MS } from "../../core/moves.ts";

setInterval(() => self.postMessage(null), SEND_EVERY_MS);
