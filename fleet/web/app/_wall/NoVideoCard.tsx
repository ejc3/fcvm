"use client";

import type { NoVideo } from "../../core/index.ts";

/** Over the dark stage of a page with no live video: why, and the button that brings it here. */
export function NoVideoCard({ noVideo, onTake }: { noVideo: NoVideo; onTake: () => void }) {
  return (
    <div className="no-video" role="status" data-testid="no-video">
      <p>{noVideo.text}</p>
      {noVideo.button ? (
        <button type="button" className="btn primary" onClick={onTake} data-testid="watch-here">
          {noVideo.button}
        </button>
      ) : null}
    </div>
  );
}
