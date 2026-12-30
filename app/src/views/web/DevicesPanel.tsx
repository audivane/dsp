// Device → Devices (web only): the browsers paired with this box. Rename,
// revoke, and Add a device with a QR code, the link and the code. The list
// and the invite are shared with the desktop app (DeviceList, InviteCard).

import { useMemo } from "react";
import { webPairing } from "../../api/pairing";
import type { WebTransport } from "../../api/web";
import { errorText } from "../../store/shared";
import { store } from "../../store/store";
import { DeviceList, useDevices } from "./DeviceList";
import { InviteCard, useInvite } from "./InviteCard";
import "./web.css";

/** The page's transport, when it is the web gateway's. */
export function webTransport(): WebTransport | null {
  const t = store().transport;
  return t.kind === "web" ? (t as WebTransport) : null;
}

export function DevicesPanel() {
  const t = webTransport();
  const pairing = useMemo(() => (t ? webPairing(t) : null), [t]);
  const { devices, error, refresh } = useDevices(pairing);
  const { invite, asking, open, close } = useInvite(pairing, devices);

  if (!pairing) return null;

  return (
    <div className="panel web-devices" aria-labelledby="web-devices-title">
      <h2 id="web-devices-title">Devices</h2>
      {error !== null && (
        <p className="err" role="alert">
          {errorText(error)}
        </p>
      )}
      {devices && <DeviceList devices={devices} pairing={pairing} onChanged={() => void refresh()} />}
      {invite ? (
        <InviteCard invite={invite.invite} issuedAt={invite.at} paired={invite.paired} onNew={() => void open()} onClose={close} />
      ) : (
        <div className="row">
          <button className="btn primary" disabled={asking} onClick={() => void open()}>
            {asking ? "Making a code…" : "Add a device"}
          </button>
        </div>
      )}
    </div>
  );
}
