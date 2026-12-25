"use client";

// The video shown while the fleet sleeps or wakes. It sits over the canvas,
// which draws its first frame (and the live tiles as they arrive) beneath:
// the poster shows until the video plays, and stays if it cannot (a missing
// file) or should not start by itself (less motion asked for, saving data). Once
// the fleet is awake and every region of the live image has a frame, the video
// fades out over it; nothing blank is ever shown in between.

import { useEffect, useRef, useState, type CSSProperties } from "react";
import type { ReelView } from "../../core/index.ts";

/** The crossfade from the video to the live image (wall.css uses the same). */
const FADE_MS = 700;

export function Reel({ reel, box, onDone, badgeTop }: { reel: ReelView; box: CSSProperties | undefined; onDone: () => void; badgeTop: number }) {
  const video = useRef<HTMLVideoElement | null>(null);
  const [playing, setPlaying] = useState(false);
  const [failed, setFailed] = useState(false);
  const [started, setStarted] = useState(reel.autoplay);
  // The tier is chosen when the video starts to load and kept: a video does not take new sources as
  // its box or connection changes, and restarting it would jump. One waiting for its button has
  // loaded nothing, so it follows them.
  const [sources, setSources] = useState(reel.sources);
  if (reel.sources.length > 0 && (sources.length === 0 || !started) && sources[0]?.src !== reel.sources[0]!.src) setSources(reel.sources);
  const gone = failed || reel.missing;

  // Leaving: the video fades out over the live image (its CSS transition), then
  // goes. A video that never played has nothing to fade and goes at once.
  useEffect(() => {
    if (!reel.leaving) return;
    const t = setTimeout(onDone, playing && !gone ? FADE_MS : 0);
    return () => clearTimeout(t);
  }, [reel.leaving, playing, gone, onDone]);

  const onSourceError = (last: boolean) => {
    if (last) setFailed(true);
  };

  return (
    <div className={`reel${reel.leaving ? " leaving" : ""}`} style={box} data-testid="reel" data-state={gone ? "failed" : playing ? "playing" : started || sources.length === 0 ? "loading" : "manual"}>
      {gone || sources.length === 0 ? null : (
        <video
          key={sources[0]!.src}
          ref={video}
          className={playing ? "on" : undefined}
          muted
          playsInline
          loop
          autoPlay={reel.autoplay}
          preload={reel.autoplay ? "auto" : "none"}
          crossOrigin="anonymous"
          aria-hidden="true"
          data-testid="reel-video"
          onPlaying={() => setPlaying(true)}
          onError={() => setFailed(true)}
        >
          {sources.map((s, i) => (
            <source key={s.src} src={s.src} type={s.type} onError={() => onSourceError(i === sources.length - 1)} />
          ))}
          <track kind="captions" src={reel.track.src} srcLang={reel.track.lang} label={reel.track.label} default />
        </video>
      )}
      {!started && !gone && sources.length > 0 ? (
        // Its own clicks: the stage under it would open the tile beneath.
        <span className="reel-play" onPointerDown={(e) => e.stopPropagation()} onPointerUp={(e) => e.stopPropagation()}>
          <button
            type="button"
            className="btn"
            data-testid="reel-play"
            onClick={() => {
              setStarted(true);
              void video.current?.play().catch(() => setFailed(true));
            }}
          >
            {reel.play}
          </button>
          <span className="plate note">{reel.manualNote}</span>
        </span>
      ) : null}
      {playing && !gone && (reel.badge || reel.caption) ? (
        <span className={`reel-badge${reel.leaving ? " live" : ""}`} data-testid="reel-badge" style={{ top: badgeTop }}>
          <span className="mark">{reel.badge}</span>
          {reel.caption ? <span className="caption-line">{reel.caption}</span> : null}
        </span>
      ) : null}
    </div>
  );
}
