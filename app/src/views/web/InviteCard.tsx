// Add a device: the pairing code with its link and QR code and the time
// left, and the hook that asks for one and closes it. Shared by the
// browser's Devices panel and the desktop app's phone control section,
// each through its own `Pairing`.

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { PairedDevice, Pairing, PairingInvite } from "../../api/pairing";
import { errorText } from "../../store/shared";
import { store } from "../../store/store";
import { spacedCode } from "./PairPage";

/** "Valid for 9:41" for a code's remaining seconds. */
export function expiryText(seconds: number): string {
  if (seconds <= 0) return "Expired";
  const m = Math.floor(seconds / 60);
  const s = Math.floor(seconds % 60);
  return `Valid for ${m}:${String(s).padStart(2, "0")}`;
}

/** The host and port of a pairing link, for the address picker. */
function linkHost(url: string): string {
  try {
    return new URL(url).host;
  } catch {
    return url;
  }
}

export interface OpenInvite {
  invite: PairingInvite;
  /** When it was issued (ms). */
  at: number;
  /** Devices paired before the code was made. */
  known: Set<string>;
  /** Names of those paired since. */
  paired: string[];
}

/** Whether an invite still works at `now` (ms). */
export function inviteLive(inv: OpenInvite, now = Date.now()): boolean {
  return inv.at + inv.invite.expires_in_s * 1000 > now;
}

/**
 * One open invite at a time, outside React:
 * a new code cancels the one before, closing cancels a code that still
 * works, and new devices are noted as paired since the code was made.
 */
class InviteLife {
  current: OpenInvite | null = null;
  constructor(
    private pairing: Pairing,
    private onChange: (inv: OpenInvite | null) => void,
    private now: () => number = Date.now,
  ) {}

  /** Ask for a code; `devices` are the ones paired before it. */
  async open(devices: PairedDevice[] | null): Promise<void> {
    const inv = await this.pairing.invite();
    this.cancel(this.current);
    this.set({ invite: inv, at: this.now(), known: new Set((devices ?? []).map((d) => d.id)), paired: [] });
  }

  /** Close it, cancelling the code if it still works. */
  close(): void {
    const inv = this.current;
    this.set(null);
    this.cancel(inv);
  }

  /** The device list changed: the names paired since the code was made. */
  devicesChanged(devices: PairedDevice[]): string[] {
    const inv = this.current;
    if (!inv) return [];
    const added = devices.filter((d) => !inv.known.has(d.id));
    if (!added.length) return [];
    this.set({ ...inv, known: new Set([...inv.known, ...added.map((d) => d.id)]), paired: [...inv.paired, ...added.map((d) => d.name)] });
    return added.map((d) => d.name);
  }

  private set(inv: OpenInvite | null) {
    this.current = inv;
    this.onChange(inv);
  }

  private cancel(inv: OpenInvite | null) {
    if (inv && inviteLive(inv, this.now())) void this.pairing.cancelInvite(inv.invite.code).catch(() => undefined);
  }
}

/** Where the page can hide: the document, or an injected stand-in. */
interface HidingDoc {
  visibilityState: string;
  addEventListener(type: "visibilitychange", fn: () => void): void;
  removeEventListener(type: "visibilitychange", fn: () => void): void;
}

/** Close `life` when the page hides; the returned function closes it too (the section closes, the page changes). */
function closeOnLeave(life: InviteLife, doc: HidingDoc): () => void {
  const onHide = () => {
    if (doc.visibilityState === "hidden") life.close();
  };
  doc.addEventListener("visibilitychange", onHide);
  return () => {
    doc.removeEventListener("visibilitychange", onHide);
    life.close();
  };
}

/**
 * An invite and its life. `devices` is the latest list (for which devices
 * pair while it is open). With `cancelOnLeave` an open code is cancelled
 * when the component goes (the section closes, the page changes) and when
 * the window hides; `toastPaired` says each new device in a toast.
 */
export function useInvite(pairing: Pairing | null, devices: PairedDevice[] | null, opts: { cancelOnLeave?: boolean; toastPaired?: boolean } = {}) {
  const [invite, setInvite] = useState<OpenInvite | null>(null);
  const [asking, setAsking] = useState(false);
  const life = useMemo(() => (pairing ? new InviteLife(pairing, setInvite) : null), [pairing]);
  const devicesRef = useRef(devices);
  devicesRef.current = devices;
  const { cancelOnLeave = false, toastPaired = true } = opts;

  const close = useCallback(() => life?.close(), [life]);

  const open = useCallback(async () => {
    if (!life) return;
    setAsking(true);
    try {
      await life.open(devicesRef.current);
    } catch (e) {
      store().toast(errorText(e), "error");
    } finally {
      setAsking(false);
    }
  }, [life]);

  // A new device. The box does not say which code it used (another invite,
  // or `avdsp web pair`), so the invite stays open until it expires or is closed.
  useEffect(() => {
    if (!life || !devices) return;
    const added = life.devicesChanged(devices);
    if (toastPaired) for (const name of added) store().toast(`Paired ${name}.`);
  }, [life, devices, toastPaired]);

  useEffect(() => {
    if (!cancelOnLeave || !life) return;
    return closeOnLeave(life, document);
  }, [cancelOnLeave, life]);

  return { invite, asking, open, close };
}

/** The code, its link (with an address picker when there are several) and QR code, with the time left. */
export function InviteCard({
  invite,
  issuedAt,
  paired,
  onNew,
  onClose,
  onCopy,
  newAlways = false,
  asking = false,
  place = "box",
}: {
  invite: PairingInvite;
  issuedAt: number;
  paired: string[];
  onNew: () => void;
  onClose: () => void;
  /** Offer Copy for the link. */
  onCopy?: (text: string) => void;
  /** Offer New code while the code still works, not only once it expired. */
  newAlways?: boolean;
  asking?: boolean;
  /** What the code pairs with: "this box's address". */
  place?: string;
}) {
  const [now, setNow] = useState(() => Date.now());
  const [pick, setPick] = useState(0);
  useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(t);
  }, []);
  useEffect(() => setPick(0), [invite]);
  const link = invite.links[Math.min(pick, invite.links.length - 1)] ?? { url: "", qr_svg: null };
  const left = invite.expires_in_s - (now - issuedAt) / 1000;
  const expired = left <= 0;
  return (
    <div className="web-invite" role="group" aria-label="Add a device">
      {!expired && link.qr_svg && <div className="web-qr" aria-label="QR code of the pairing link" role="img" dangerouslySetInnerHTML={{ __html: link.qr_svg }} />}
      <div className="web-invite-text">
        <p>Scan the code with the new device's camera, or open the link on it:</p>
        {invite.links.length > 1 && (
          <label className="web-invite-addr">
            <span className="hint">Address</span>
            <select aria-label="Address for the link" value={pick} onChange={(e) => setPick(Number(e.target.value))}>
              {invite.links.map((l, i) => (
                <option key={l.url} value={i}>
                  {linkHost(l.url)}
                </option>
              ))}
            </select>
          </label>
        )}
        <p className="web-link-row">
          <code className="web-link">{link.url}</code>
          {onCopy && (
            <button className="btn small" onClick={() => onCopy(link.url)}>
              Copy
            </button>
          )}
        </p>
        <p>
          Or open this {place}'s address and enter <b className="web-code-big">{spacedCode(invite.code)}</b>
        </p>
        <p className="hint" role="status">
          {expiryText(left)}. It works once.
        </p>
        {paired.length > 0 && (
          <p className="hint">
            Paired since this code was made: {paired.join(", ")}. The box does not say which code a device used, so this code may still work. Close this when you are done.
          </p>
        )}
        <div className="row">
          {(expired || newAlways) && (
            <button className={"btn small" + (expired ? " primary" : "")} disabled={asking} onClick={onNew}>
              New code
            </button>
          )}
          <button className="btn small" onClick={onClose}>
            {expired || paired.length > 0 ? "Close" : "Cancel"}
          </button>
        </div>
      </div>
    </div>
  );
}
