// Offline Web Audio engine for `?mode=starts`:
// - Rate-modulated mechanical Solari split-flap clack driven by verified PONG flips
//   (uses shipped ElevenLabs Foley `/audio/solari-clack.mp3` with procedural fallback).
// - Each Show scene's song (core/starts-scenes.ts), looped on the board's clock, with a delay
//   slider for Bluetooth speakers (`-300..+300 ms`).

import type { SceneMusic } from "../../core/starts-scenes.ts";

/** Where in a loop of `durationSec` the clock is, so that every viewer hears the same beat. */
export function computeMusicOffsetSec(nowMs: number, btOffsetMs: number, durationSec: number): number {
  if (!(durationSec > 0)) return 0;
  const raw = ((nowMs + btOffsetMs) / 1000) % durationSec;
  return raw < 0 ? raw + durationSec : raw;
}

/** This browser's audio context, or null where it has none. */
function defaultContext(): AudioContext | null {
  const AC = window.AudioContext ?? (window as unknown as { webkitAudioContext?: typeof AudioContext }).webkitAudioContext;
  return AC ? new AC() : null;
}

export class StartsAudioEngine {
  private ctx: AudioContext | null = null;
  private clackBuf: AudioBuffer | null = null;
  /** The songs loaded so far, by URL. One that failed is not here, and is asked for again. */
  private songs = new Map<string, AudioBuffer>();
  private loadingSongs = new Map<string, Promise<void>>();
  private music: SceneMusic | null = null;
  private playingUrl: string | null = null;
  private musicSource: AudioBufferSourceNode | null = null;
  private musicGain: GainNode | null = null;
  private masterGain: GainNode | null = null;
  private loadPromise: Promise<void> | null = null;
  private lastClackAtMs = 0;
  private appliedBtOffsetMs = 0;
  private requestSeq = 0;
  private hidden = false;
  private readonly musicClockMs: () => number;
  private readonly makeContext: () => AudioContext | null;

  enabled = false;
  musicPlaying = false;
  btOffsetMs = 0;
  /** The wanted song's URL when it could not be loaded, so that the page says it is not playing. */
  failedSong: string | null = null;
  /** Sound is wanted on a page in front, and the browser has no audio or holds it back. */
  blocked = false;
  /** Called when `blocked` changes. */
  onBlocked: () => void = () => {};

  constructor(musicClockMs: () => number = () => performance.now(), makeContext = defaultContext) {
    this.musicClockMs = musicClockMs;
    this.makeContext = makeContext;
  }

  private setBlocked(blocked: boolean): void {
    if (this.blocked === blocked) return;
    this.blocked = blocked;
    this.onBlocked();
  }

  /** Play if the context runs; if it does not, stop the song so that it starts again in its place. */
  private follow(): void {
    if (!this.enabled || this.hidden || !this.ctx) return;
    if (this.ctx.state === "running") {
      this.setBlocked(false);
      this.startMusic();
    } else {
      this.stopMusic();
      this.setBlocked(true);
    }
  }

  /** Ask for a context the system suspended (WebKit: "interrupted", after a call) to run again.
   *  True when there was one to ask. A press calls this, which is when a browser is sure to agree. */
  resume(): boolean {
    const ctx = this.ctx;
    if (!ctx || !this.enabled || this.hidden) return false;
    this.follow();
    if (ctx.state !== "running") void ctx.resume().then(() => this.follow(), () => {});
    return true;
  }

  /** A hidden page plays nothing and suspends its context, so that the music does not keep a
   *  phone working. A page back in front resumes it and takes the song up on the beat. */
  setHidden(hidden: boolean): void {
    this.hidden = hidden;
    if (!hidden) {
      this.resume();
      return;
    }
    this.stopMusic();
    this.setBlocked(false);
    if (this.ctx?.state === "running") void this.ctx.suspend().catch(() => {});
  }

  /** `music` is the song to play while enabled, or null for flap sounds alone. */
  async setEnabled(on: boolean, music: SceneMusic | null): Promise<void> {
    const seq = ++this.requestSeq;
    this.enabled = on;
    this.music = on ? music : null;
    this.failedSong = null;
    if (!on) {
      this.setBlocked(false);
      this.stopMusic();
      if (this.ctx && this.ctx.state === "running") {
        await this.ctx.suspend().catch(() => {});
      }
      return;
    }
    if (this.playingUrl !== null && this.playingUrl !== this.music?.url) this.stopMusic();
    if (!this.ctx) {
      this.ctx = this.makeContext();
      if (!this.ctx) {
        this.setBlocked(true);
        return;
      }
      this.ctx.onstatechange = () => {
        const running = this.ctx?.state === "running";
        // Suspending a hidden or muted page is ours and needs no answer. One that runs anyway (a
        // resume or the end of a call landing late) is suspended again.
        if (!this.enabled || this.hidden) {
          if (running) void this.ctx?.suspend().catch(() => {});
          return;
        }
        this.follow();
        if (!running) void this.ctx?.resume().catch(() => {});
      };
      this.masterGain = this.ctx.createGain();
      this.masterGain.gain.value = 0.65;
      this.masterGain.connect(this.ctx.destination);
    }
    if (this.ctx.state !== "running" && !this.hidden) {
      await this.ctx.resume().catch(() => {});
    }
    const wanted = this.music?.url ?? null;
    await Promise.all([this.ensureClack(), wanted === null ? null : this.ensureSong(wanted)]);
    if (seq !== this.requestSeq) return;
    if (wanted !== null && !this.songs.has(wanted)) this.failedSong = wanted;
    this.follow();
  }

  private async load(url: string): Promise<AudioBuffer | null> {
    try {
      const res = await fetch(url);
      if (!res.ok) return null;
      return await this.ctx!.decodeAudioData(await res.arrayBuffer());
    } catch {
      return null;
    }
  }

  private ensureClack(): Promise<void> | null {
    if (this.clackBuf) return null;
    this.loadPromise ??= this.load("/audio/solari-clack.mp3").then((buf) => {
      this.clackBuf = buf;
      this.loadPromise = null;
    });
    return this.loadPromise;
  }

  private ensureSong(url: string): Promise<void> | null {
    if (this.songs.has(url)) return null;
    let loading = this.loadingSongs.get(url);
    if (!loading) {
      loading = this.load(url).then((buf) => {
        if (buf) this.songs.set(url, buf);
        this.loadingSongs.delete(url);
      });
      this.loadingSongs.set(url, loading);
    }
    return loading;
  }

  startMusic(): void {
    const music = this.music;
    const buffer = music ? this.songs.get(music.url) : undefined;
    if (!this.enabled || this.hidden || !this.ctx || !this.masterGain || !music || !buffer) return;
    if (this.ctx.state !== "running") return;
    if (this.musicPlaying) {
      if (this.playingUrl === music.url && this.appliedBtOffsetMs === this.btOffsetMs) return;
      this.stopMusic();
    }
    const src = this.ctx.createBufferSource();
    src.buffer = buffer;
    src.loop = true;
    src.loopStart = 0;
    src.loopEnd = music.loopSec;
    const gain = this.ctx.createGain();
    gain.gain.value = 0.38;
    src.connect(gain);
    gain.connect(this.masterGain);
    src.start(0, computeMusicOffsetSec(this.musicClockMs(), this.btOffsetMs, music.loopSec));
    this.musicSource = src;
    this.musicGain = gain;
    this.musicPlaying = true;
    this.playingUrl = music.url;
    this.appliedBtOffsetMs = this.btOffsetMs;
  }

  stopMusic(): void {
    if (this.musicSource) {
      try {
        this.musicSource.stop();
        this.musicSource.disconnect();
      } catch {
        // ignore
      }
      this.musicSource = null;
    }
    if (this.musicGain) {
      this.musicGain.disconnect();
      this.musicGain = null;
    }
    this.musicPlaying = false;
    this.playingUrl = null;
  }

  /** Trigger mechanical Solari flap clack density proportional to verified flips this frame. */
  triggerFlips(flipCount: number): void {
    if (!this.enabled || flipCount <= 0 || !this.ctx || !this.masterGain || this.ctx.state !== "running") return;
    const nowMs = performance.now();
    // Rate-limit individual sample voices to ~28 Hz so 1,000/s sounds like a rich Solari waterfall, not clipping.
    const minIntervalMs = flipCount > 15 ? 32 : 55;
    if (nowMs - this.lastClackAtMs < minIntervalMs) return;
    this.lastClackAtMs = nowMs;

    const gain = this.ctx.createGain();
    const intensity = Math.min(1, 0.28 + Math.log1p(flipCount) * 0.22);
    gain.gain.value = intensity * 0.35;
    gain.connect(this.masterGain);

    if (this.clackBuf) {
      const src = this.ctx.createBufferSource();
      src.buffer = this.clackBuf;
      // Subtle pitch spread mimics 1,000 distinct plastic Solari leaves.
      src.playbackRate.value = 0.92 + ((Math.floor(nowMs) * 17) % 19) * 0.01;
      src.connect(gain);
      src.start(this.ctx.currentTime, 0, 0.12);
      return;
    }

    // Procedural fallback: 22 ms crisp filtered click
    const t = this.ctx.currentTime;
    const osc = this.ctx.createOscillator();
    osc.type = "triangle";
    osc.frequency.setValueAtTime(980, t);
    osc.frequency.exponentialRampToValueAtTime(180, t + 0.022);
    gain.gain.exponentialRampToValueAtTime(0.001, t + 0.024);
    osc.connect(gain);
    osc.start(t);
    osc.stop(t + 0.025);
  }

  destroy(): void {
    this.requestSeq += 1;
    this.enabled = false;
    this.music = null;
    this.stopMusic();
    if (this.ctx) {
      void this.ctx.close().catch(() => {});
      this.ctx = null;
    }
  }
}
