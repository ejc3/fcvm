// Offline Web Audio engine for `?mode=starts`:
// - Rate-modulated mechanical Solari split-flap clack driven by verified PONG flips
//   (uses shipped ElevenLabs Foley `/audio/solari-clack.mp3` with procedural fallback).
// - Optional holiday instrumental loop (`/audio/starts-holiday.mp3`) synced to the Show mode
//   with Bluetooth A/V offset slider (`-300..+300 ms`).

export function computeMusicOffsetSec(nowMs: number, btOffsetMs: number, durationSec: number): number {
  if (!(durationSec > 0)) return 0;
  const raw = ((nowMs + btOffsetMs) / 1000) % durationSec;
  return raw < 0 ? raw + durationSec : raw;
}

export class StartsAudioEngine {
  private ctx: AudioContext | null = null;
  private clackBuf: AudioBuffer | null = null;
  private musicBuf: AudioBuffer | null = null;
  private musicSource: AudioBufferSourceNode | null = null;
  private musicGain: GainNode | null = null;
  private masterGain: GainNode | null = null;
  private loadPromise: Promise<void> | null = null;
  private lastClackAtMs = 0;
  private appliedBtOffsetMs = 0;
  private wantMusic = false;
  private requestSeq = 0;
  private readonly musicClockMs: () => number;

  enabled = false;
  musicPlaying = false;
  btOffsetMs = 0;

  constructor(musicClockMs: () => number = () => performance.now()) {
    this.musicClockMs = musicClockMs;
  }

  async setEnabled(on: boolean, wantMusic: boolean): Promise<void> {
    const seq = ++this.requestSeq;
    this.enabled = on;
    this.wantMusic = on && wantMusic;
    if (!on) {
      this.stopMusic();
      if (this.ctx && this.ctx.state === "running") {
        await this.ctx.suspend().catch(() => {});
      }
      return;
    }
    if (!this.wantMusic) {
      this.stopMusic();
    }
    if (!this.ctx) {
      const AC = window.AudioContext ?? (window as unknown as { webkitAudioContext?: typeof AudioContext }).webkitAudioContext;
      if (!AC) return;
      this.ctx = new AC();
      this.masterGain = this.ctx.createGain();
      this.masterGain.gain.value = 0.65;
      this.masterGain.connect(this.ctx.destination);
    }
    if (this.ctx.state === "suspended") {
      await this.ctx.resume().catch(() => {});
    }
    await this.ensureAssets();
    if (seq !== this.requestSeq) return;
    if (this.enabled && this.wantMusic) {
      this.startMusic();
    } else {
      this.stopMusic();
    }
  }

  private async ensureAssets(): Promise<void> {
    if (!this.ctx || (this.clackBuf && this.musicBuf)) return;
    if (this.loadPromise) {
      await this.loadPromise;
      return;
    }
    const ctx = this.ctx;
    const loadBuf = async (url: string): Promise<AudioBuffer | null> => {
      try {
        const res = await fetch(url);
        if (!res.ok) return null;
        const ab = await res.arrayBuffer();
        return await ctx.decodeAudioData(ab);
      } catch {
        return null;
      }
    };
    this.loadPromise = (async () => {
      try {
        const [clack, music] = await Promise.all([
          this.clackBuf ? Promise.resolve(this.clackBuf) : loadBuf("/audio/solari-clack.mp3"),
          this.musicBuf ? Promise.resolve(this.musicBuf) : loadBuf("/audio/starts-holiday.mp3"),
        ]);
        if (clack) this.clackBuf = clack;
        if (music) this.musicBuf = music;
      } finally {
        this.loadPromise = null;
      }
    })();
    await this.loadPromise;
  }

  startMusic(): void {
    if (!this.enabled || !this.ctx || !this.masterGain || !this.musicBuf) return;
    if (this.musicPlaying) {
      if (this.appliedBtOffsetMs === this.btOffsetMs) return;
      this.stopMusic();
    }
    const src = this.ctx.createBufferSource();
    src.buffer = this.musicBuf;
    src.loop = true;
    const gain = this.ctx.createGain();
    gain.gain.value = 0.38;
    src.connect(gain);
    gain.connect(this.masterGain);
    const offsetSec = computeMusicOffsetSec(this.musicClockMs(), this.btOffsetMs, this.musicBuf.duration);
    src.start(0, offsetSec);
    this.musicSource = src;
    this.musicGain = gain;
    this.musicPlaying = true;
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
    this.wantMusic = false;
    this.stopMusic();
    if (this.ctx) {
      void this.ctx.close().catch(() => {});
      this.ctx = null;
    }
  }
}
