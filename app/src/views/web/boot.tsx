// The web gateway's gate before the app starts: is this browser paired, and
// is the address a pairing link? Used by main.tsx.

import { Brand } from "../../components/Icons";
import { codeFromPath, fetchSession, type WebSession } from "../../api/webHttp";
import "./web.css";

export type WebGate =
  /** Paired: start the app. */
  | { kind: "app"; session: WebSession }
  /** Not paired: the pairing page, sending the link's code at once if there is one. */
  | { kind: "pair"; linkCode: string | null }
  /** The gateway did not answer. */
  | { kind: "unreachable" };

/** Decide what the page shows. A pairing link opened on a paired browser does not use its code. */
export async function webGate(pathname: string, session: () => Promise<WebSession> = () => fetchSession()): Promise<WebGate> {
  const linkCode = codeFromPath(pathname);
  let s: WebSession;
  try {
    s = await session();
  } catch {
    return { kind: "unreachable" };
  }
  if (s.paired) return { kind: "app", session: s };
  return { kind: "pair", linkCode };
}

/** Drop a pairing link's code from the address bar and history. */
export function forgetPairingPath(): void {
  if (typeof location !== "undefined" && codeFromPath(location.pathname) !== null) history.replaceState(null, "", "/");
}

export function GatewayUnreachable() {
  return (
    <main className="down">
      <div className="down-card">
        <Brand />
        <h1>Cannot reach the box</h1>
        <p>The Audivane web service on the box did not answer. Check that this device is on the same network and that the box is on.</p>
        <button className="btn primary" onClick={() => location.reload()}>
          Try again
        </button>
      </div>
    </main>
  );
}
