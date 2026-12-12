// Streams and app routing, the stream levels, and the output device.

import type { AppStore } from "../store";
import { isUnknownMethod } from "../../api/transport";
import type { DeviceAssignment, DeviceInfo, OutputChannels, RoutingMode, SinkChoice, StreamInfo, StreamVolume } from "../../api/types";
import { followerOn } from "../../lib/device/followers";
import { DEFAULT_PAIR, isDefaultPair } from "../../lib/device/outputChannels";
import { reportsStreamLevels, STREAM_VOLUME_NEEDS_UPDATE, type StreamLevelEdit, streamLimitNote, type StreamMessage } from "../../lib/volume/streamVolume";
import { throttleLatest } from "../../lib/throttle";
import { errorText, VOLUME_INTERVAL_MS } from "../shared";
import type { AppState } from "../types";

export const routingMethods = {
  async refreshStreams() {
    const streams = await this.call<StreamInfo[]>("list_streams").catch(() => null);
    if (streams) this.setStreams(streams);
  },

  /** New stream list: learn whether the engine sets stream levels, and
   *  forget the drafts and messages of streams that are gone. */
  setStreams(streams: StreamInfo[]) {
    this.streamsSeq++;
    const patch: Partial<AppState> = { streams };
    if (this.state.caps.streamVolume !== true && reportsStreamLevels(streams)) patch.caps = { ...this.state.caps, streamVolume: true };
    const live = new Set(streams.map((s) => s.node));
    const keep = <T,>(rec: Record<number, T>): Record<number, T> | null => {
      const gone = Object.keys(rec).filter((k) => !live.has(Number(k)));
      if (gone.length === 0) return null;
      const next = { ...rec };
      for (const k of gone) delete next[Number(k)];
      return next;
    };
    const drafts = keep(this.state.streamDrafts);
    if (drafts) patch.streamDrafts = drafts;
    const messages = keep(this.state.streamMessages);
    if (messages) patch.streamMessages = messages;
    this.set(patch);
  },

  /** A stream's level as shown: the draft of an edit on its way, else the engine's. */
  streamLevel(s: StreamInfo): { db: number | null; muted: boolean } {
    const d = this.state.streamDrafts[s.node];
    return { db: d?.volume_db ?? (typeof s.volume_db === "number" ? s.volume_db : null), muted: d?.muted ?? s.muted };
  },

  streamBusy(node: number): boolean {
    return this.streamDragging.has(node) || this.streamPending.has(node) || this.queue.waiting(`stream:${node}`) > 0;
  },

  setStreamDraft(node: number, edit: StreamLevelEdit | undefined) {
    const next = { ...this.state.streamDrafts };
    if (edit === undefined) delete next[node];
    else next[node] = edit;
    this.set({ streamDrafts: next });
  },

  setStreamMessage(node: number, message: StreamMessage | null) {
    const cur = this.state.streamMessages[node] ?? null;
    if (cur === message || (cur && message && cur.text === message.text && cur.error === message.error)) return;
    const next = { ...this.state.streamMessages };
    if (message === null) delete next[node];
    else next[node] = message;
    this.set({ streamMessages: next });
  },

  clearStreamMessage(node: number) {
    this.setStreamMessage(node, null);
  },

  /**
   * One edit of an app stream's level or mute, with `set_stream_volume`.
   * The draft shows it at once; `drag` sends at most ~25 times a second
   * and keeps the draft up, `commit` sends now and ends the drag. The
   * engine's answer (the level it plays at) replaces the draft.
   */
  setStreamLevel(node: number, edit: StreamLevelEdit, mode: "drag" | "commit" = "commit") {
    if (this.state.caps.streamVolume === false) return;
    this.setStreamDraft(node, { ...this.state.streamDrafts[node], ...edit });
    this.streamPending.set(node, { ...this.streamPending.get(node), ...edit });
    let t = this.streamThrottles.get(node);
    if (!t) {
      t = throttleLatest(() => this.flushStreamLevel(node), VOLUME_INTERVAL_MS);
      this.streamThrottles.set(node, t);
    }
    if (mode === "drag") this.streamDragging.add(node);
    else this.streamDragging.delete(node);
    t.push(true);
    if (mode === "commit") t.flush();
  },

  flushStreamLevel(node: number) {
    const edit = this.streamPending.get(node);
    this.streamPending.delete(node);
    if (!edit) return;
    void this.queue.latest<StreamLevelEdit>(
      `stream:${node}`,
      edit,
      (e) => this.runStreamLevel(node, e),
      (older, newer) => ({ ...older, ...newer }),
    );
  },

  /** Queued job: send one stream edit and show what the engine applied. */
  async runStreamLevel(node: number, edit: StreamLevelEdit) {
    try {
      const seq = this.streamsSeq;
      const r = await this.call<StreamVolume>("set_stream_volume", { node, ...edit });
      const patch: Partial<AppState> = {};
      // The answer is the level playing now, unless a stream list came in
      // meanwhile: that is newer (another client, the desktop, the guard)
      // or carries this write itself, and the next list settles it.
      if (seq === this.streamsSeq) {
        patch.streams = this.state.streams.map((s) => (s.node === node ? { ...s, volume_db: r.volume_db, muted: r.muted } : s));
      }
      if (this.state.caps.streamVolume !== true) patch.caps = { ...this.state.caps, streamVolume: true };
      this.set(patch);
      if (edit.volume_db !== undefined) {
        const note = streamLimitNote(r);
        this.setStreamMessage(node, note ? { text: note, error: false } : null);
      } else if (this.state.streamMessages[node]?.error) {
        this.setStreamMessage(node, null);
      }
      if (this.streamBusy(node)) return;
      this.setStreamDraft(node, undefined);
    } catch (e) {
      if (isUnknownMethod(e)) {
        this.set({ caps: { ...this.state.caps, streamVolume: false } });
        this.setStreamMessage(node, { text: STREAM_VOLUME_NEEDS_UPDATE, error: true });
      } else {
        this.setStreamMessage(node, { text: errorText(e), error: true });
      }
      if (this.streamBusy(node)) return;
      this.setStreamDraft(node, undefined);
      await this.refreshStreams();
    }
  },

  /** A routing mode, or an edit of the mode the daemon holds when the job runs. */
  async setRoutingMode(mode: RoutingMode | ((cur: RoutingMode) => RoutingMode | null)) {
    await this.mutate(async () => {
      const next = typeof mode === "function" ? mode((await this.freshConfig()).routing) : mode;
      if (next) await this.call("set_routing_mode", next);
      await this.refreshStreams();
    });
  },

  /** Move a stream now; in Selected-apps mode also remember it for the app. */
  async routeStream(s: StreamInfo, sink: SinkChoice) {
    await this.mutate(async () => {
      await this.call("route", { target: { node: s.node }, sink });
      const app = s.app_name || s.binary;
      const routing = (await this.freshConfig()).routing;
      if (routing.mode === "apps" && app) {
        const rules = routing.rules.filter((r) => r.app.toLowerCase() !== app.toLowerCase());
        if (sink !== "default") rules.push({ app, sink });
        await this.call("set_routing_mode", { mode: "apps", rules });
      }
      await this.refreshStreams();
    });
  },

  async removeAppRule(app: string) {
    if (this.state.config?.routing.mode !== "apps") return;
    await this.setRoutingMode((cur) => (cur.mode === "apps" ? { mode: "apps", rules: cur.rules.filter((r) => r.app !== app) } : null));
  },

  /**
   * The configured device's list entry. The daemon marks it `active`, which
   * also covers other spellings of the same device (`hw:1,0`, `hw:USB,0,0`).
   */
  currentDevice(): DeviceInfo | undefined {
    const s = this.state;
    return s.devices.find((d) => d.active) ?? s.devices.find((d) => d.id === s.config?.device);
  },

  async setDevice(id: string) {
    const cfg = this.state.config;
    if (!cfg || cfg.device === id || this.currentDevice()?.id === id) return;
    // The engine refuses a main device that a follower plays: say why and
    // let the Device page offer to remove the follower first.
    if (followerOn(id, this.followers())) {
      this.set({ deviceConflict: id });
      if (this.state.view !== "device") this.toast(`${id} is already saved under “Also play on”. Remove it there on the Device page first.`, "error");
      return;
    }
    if (this.state.deviceConflict !== null) this.set({ deviceConflict: null });
    await this.editField(
      "set_device",
      (c) => ({ device: c.device }),
      () => ({ device: id }),
      (c, d) => ({ ...c, device: d.device }),
      "Output device changed",
    );
    void this.refreshDevices();
  },

  /**
   * The device channels the main output's left and right play on, for a
   * device with more than two (`[0, 1]`: the first two). The engine reopens
   * the device at the channel count the pair needs.
   */
  async setOutputChannels(pair: OutputChannels) {
    await this.editField(
      "set_device",
      (c) => ({ device: c.device, output_channels: c.output_channels ?? DEFAULT_PAIR }),
      (cur) => ({ device: cur.device, output_channels: pair }),
      (c, d) => ({ ...c, output_channels: isDefaultPair(d.output_channels) ? undefined : d.output_channels }),
      "Output channels changed",
    );
  },

  /** Remove the follower on `id`, then move the main device there. */
  async moveDeviceToFollower(id: string) {
    this.set({ deviceConflict: null });
    if (followerOn(id, this.followers())) {
      const ok = await this.mutate(() => this.call("set_follower", { device: id, remove: true }));
      if (!ok) return;
    }
    await this.setDevice(id);
  },

  clearDeviceConflict() {
    this.set({ deviceConflict: null });
  },

  /** Say which card each held output is (identical DACs that moved USB ports): every output at once. */
  assignDevices(assignments: DeviceAssignment[]) {
    return this.mutate(async () => {
      await this.call("assign_devices", { assignments });
      await this.refreshDevices();
    }, "Outputs assigned");
  }
} satisfies ThisType<AppStore>;

export type RoutingSlice = typeof routingMethods;
