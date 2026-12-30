import { MusicPlayer } from "../../api/music/player";
import { dbToLinear } from "../../api/music/level";
import { RATE, type ComparisonAudio } from "./comparisonLogic";

export type Button = "a" | "b" | "x" | "difference";

export class ComparisonDeck {
  readonly player: MusicPlayer;
  private readonly buffers: AudioBuffer[];
  private difference = false;
  private xSince: number | null = null;
  heardX = false;

  private monitorDb: number;
  private endsAt = Infinity;
  private clock = 0;
  private progressedAt = 0;

  watchClock(now = performance.now()) {
    this.clock = this.context.currentTime;
    this.progressedAt = now;
  }

  stalled(now = performance.now()) {
    if (this.context.currentTime > this.clock) this.watchClock(now);
    return now - this.progressedAt >= 2000;
  }

  setMonitor(db: number, gain: number) {
    this.monitorDb = db;
    if (this.difference) this.setDifferenceGain(gain);
    else this.player.setVolume(db);
  }

  constructor(
    readonly context: AudioContext,
    readonly audio: ComparisonAudio,
    monitorDb: number,
  ) {
    this.monitorDb = Number.isFinite(monitorDb) ? Math.min(0, monitorDb) : -18;
    this.buffers = audio.channels.map((channels, i) => {
      const buffer = context.createBuffer(2, channels[0].length, RATE);
      channels.forEach((samples, c) => {
        const out = buffer.getChannelData(c);
        out.set(samples);
        // Store the ceiling-limited residual once. The slider only attenuates.
        if (i === 2) {
          const scale = dbToLinear(audio.maxGain);
          for (let j = 0; j < out.length; j++) out[j] *= scale;
        }
      });
      return buffer;
    });
    this.player = new MusicPlayer(context);
    this.player.loadBuffers(this.buffers[0], this.buffers[1]);
    this.player.setVolume(this.monitorDb);
    this.player.setLoop(true);
  }

  setDifferenceGain(gain: number) {
    if (this.difference) this.player.setVolume(this.monitorDb + Math.min(0, gain - this.audio.maxGain));
  }

  select(button: Button, side: "a" | "b", gain: number, play = false) {
    const p = this.player;
    this.tick();
    const difference = button === "difference";
    const restart = this.difference !== difference && p.playing;
    if (restart) this.pause();
    if (this.difference !== difference) {
      this.difference = difference;
      if (difference) p.loadBuffers(this.buffers[2], this.buffers[2]);
      else p.loadBuffers(this.buffers[0], this.buffers[1]);
    }
    if (difference) this.setDifferenceGain(gain);
    else p.setVolume(this.monitorDb);
    p.select(side);
    if (restart || (play && !p.playing)) this.play();
    if (button !== "x") this.xSince = null;
    else if (p.playing && this.xSince === null) this.xSince = this.context.currentTime;
  }

  // MusicPlayer.position() counts all previous wraps after loop is turned
  // off. Track the actual end of the current pass without restarting sources.
  position() {
    if (!this.player.playing || this.player.loop) return this.player.position();
    return Math.min(this.player.duration, this.player.duration + this.context.currentTime - this.endsAt);
  }

  setLoop(loop: boolean) {
    this.tick();
    const remaining = this.player.duration - this.position();
    this.player.setLoop(loop);
    this.endsAt = loop ? Infinity : this.context.currentTime + remaining;
  }

  private play() {
    const when = this.context.currentTime;
    const remaining = this.player.duration - this.player.position();
    this.endsAt = this.player.loop ? Infinity : when + remaining;
    this.player.play(when);
  }

  tick() {
    if (!this.player.playing) return;
    const now = this.context.currentTime;
    if (this.xSince !== null && this.context.state === "running") {
      if (Math.min(now, this.endsAt) - this.xSince >= 0.15) this.heardX = true;
    }
    if (now >= this.endsAt) this.resetPlayback();
  }

  pause() {
    this.tick();
    this.xSince = null;
    const offset = this.position();
    this.player.pause();
    this.player.seek(offset);
  }

  resetPlayback() {
    this.xSince = null;
    this.player.stop();
  }

  resetTrial() {
    this.resetPlayback();
    this.heardX = false;
    this.select("a", "a", 0);
  }

  // MusicPlayer.seek holds the instantaneous fade weight. Restart on the
  // selected side so a seek mid-crossfade cannot leave a blend playing.
  move(position: number, button: Button | null) {
    const p = this.player;
    const playing = p.playing;
    this.pause();
    p.seek(position >= p.duration ? 0 : position);
    if (playing) {
      this.play();
      if (button === "x") this.xSince = this.context.currentTime;
    }
  }
}
