// The web gateway's pairing page: shown before the app when this browser is
// not paired (`GET /api/session` answered 401, or the socket closed with
// 4001). A link of the form `/p/<code>` pairs by itself.

import { useEffect, useRef, useState } from "react";
import { Brand } from "../../components/Icons";
import { cleanCode, guessDeviceName, pairWithCode } from "../../api/webHttp";
import "./web.css";

export interface PairPageProps {
  /** From a pairing link: sent at once. */
  linkCode?: string | null;
  /** Why the page shows (this device was revoked). */
  reason?: string | null;
  /** Paired: start the app. */
  onPaired: () => void;
}

/** "483921" shown as "483 921". */
export function spacedCode(code: string): string {
  return code.length > 3 ? `${code.slice(0, 3)} ${code.slice(3)}` : code;
}

export function PairPage({ linkCode = null, reason = null, onPaired }: PairPageProps) {
  const [code, setCode] = useState(linkCode ?? "");
  const [name, setName] = useState(guessDeviceName);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const sentLink = useRef(false);

  const submit = async (c: string) => {
    if (busy || c.length !== 6) return;
    setBusy(true);
    setError(null);
    const r = await pairWithCode(c, name.trim() || undefined);
    if (r.ok) {
      onPaired();
      return;
    }
    setBusy(false);
    setError(r.message);
  };

  useEffect(() => {
    if (!linkCode || sentLink.current) return;
    sentLink.current = true;
    void submit(linkCode);
    // Once, for the link's code.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [linkCode]);

  return (
    <main className="down web-pair">
      <form
        className="down-card"
        aria-labelledby="pair-title"
        onSubmit={(e) => {
          e.preventDefault();
          void submit(code);
        }}
      >
        <Brand />
        <h1 id="pair-title">Pair this device</h1>
        {reason && <p role="status">{reason}</p>}
        <p>Enter the six-digit code to control Audivane DSP on this box from here. A code works once, for 10 minutes.</p>
        <label className="web-pair-field">
          <span>Code</span>
          <input
            className="text-input web-code"
            name="code"
            inputMode="numeric"
            autoComplete="one-time-code"
            pattern="[0-9 ]*"
            placeholder="000 000"
            aria-label="Pairing code"
            autoFocus={!linkCode}
            value={spacedCode(code)}
            onChange={(e) => setCode(cleanCode(e.target.value))}
            disabled={busy}
          />
        </label>
        <label className="web-pair-field">
          <span>Name for this device</span>
          <input className="text-input" name="name" maxLength={40} value={name} onChange={(e) => setName(e.target.value)} disabled={busy} />
        </label>
        <button className="btn primary" type="submit" disabled={busy || code.length !== 6}>
          {busy ? "Pairing…" : "Pair"}
        </button>
        {error && (
          <p className="err" role="alert">
            {error}
          </p>
        )}
        <div className="web-pair-help">
          <p>Where to get a code:</p>
          <ul>
            <li>
              On a device that is already paired: Device, then Devices, then <b>Add a device</b>.
            </li>
            <li>
              In the desktop app, open <b>Device</b>, then <b>Phone and other computers</b> and pair a device.
            </li>
          </ul>
        </div>
      </form>
    </main>
  );
}
