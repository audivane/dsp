// The paired devices: online or last seen, Rename, Unpair, and (where the
// pairing offers it) Unpair all. Shared by the browser's Devices panel and
// the desktop app's phone control section, each through its own `Pairing`.

import { useCallback, useEffect, useState } from "react";
import type { PairedDevice, Pairing } from "../../api/pairing";
import { errorText } from "../../store/shared";
import { store } from "../../store/store";

/** "Online now", or when the device was last seen. */
export function seenText(d: Pick<PairedDevice, "online" | "last_seen">, now = Date.now() / 1000): string {
  if (d.online) return "Online now";
  if (!d.last_seen) return "Not seen yet";
  const ago = Math.max(0, now - d.last_seen);
  if (ago < 120) return "Seen a minute ago";
  if (ago < 3600) return `Seen ${Math.round(ago / 60)} minutes ago`;
  if (ago < 86400) return `Seen ${Math.round(ago / 3600)} hours ago`;
  return `Seen ${new Date(d.last_seen * 1000).toLocaleDateString()}`;
}

/** The device list, read again whenever the pairing says it changed. */
export function useDevices(pairing: Pairing | null) {
  const [devices, setDevices] = useState<PairedDevice[] | null>(null);
  const [error, setError] = useState<unknown>(null);
  const refresh = useCallback(async () => {
    if (!pairing) return;
    try {
      setDevices(await pairing.devices());
      setError(null);
    } catch (e) {
      setError(e);
    }
  }, [pairing]);
  useEffect(() => {
    if (!pairing) return;
    void refresh();
    return pairing.onDevicesChanged(() => void refresh());
  }, [pairing, refresh]);
  return { devices, error, refresh };
}

function DeviceRow({ d, pairing, onChanged, place }: { d: PairedDevice; pairing: Pairing; onChanged: () => void; place: string }) {
  const [editing, setEditing] = useState(false);
  const [name, setName] = useState(d.name);
  const [busy, setBusy] = useState(false);

  const rename = async () => {
    const next = name.trim();
    if (!next || next === d.name) return setEditing(false);
    setBusy(true);
    try {
      await pairing.rename(d.id, next);
      setEditing(false);
      onChanged();
    } catch (e) {
      store().toast(errorText(e), "error");
    } finally {
      setBusy(false);
    }
  };

  const revoke = async () => {
    const question = d.current
      ? `Unpair this device? It loses control of the ${place} at once, and you need a new code to pair it again.`
      : `Unpair ${d.name}? It loses control of the ${place} at once.`;
    if (!window.confirm(question)) return;
    setBusy(true);
    try {
      await pairing.unpair(d.id);
      onChanged();
    } catch (e) {
      store().toast(errorText(e), "error");
    } finally {
      setBusy(false);
    }
  };

  return (
    <li className="web-device">
      {editing ? (
        <form
          className="web-device-name"
          onSubmit={(e) => {
            e.preventDefault();
            void rename();
          }}
        >
          <input className="text-input" aria-label={`New name for ${d.name}`} maxLength={40} value={name} autoFocus onChange={(e) => setName(e.target.value)} disabled={busy} />
          <button className="btn small primary" type="submit" disabled={busy || !name.trim()}>
            Save
          </button>
          <button
            className="btn small"
            type="button"
            onClick={() => {
              setName(d.name);
              setEditing(false);
            }}
          >
            Cancel
          </button>
        </form>
      ) : (
        <div className="web-device-name">
          <span className="n">{d.name}</span>
          {d.current && <span className="tag">This device</span>}
        </div>
      )}
      <span className="hint">
        <span className={"web-dot" + (d.online ? " on" : "")} aria-hidden="true" />
        {seenText(d)}
      </span>
      {!editing && (
        <span className="web-device-actions">
          <button className="btn small" disabled={busy} onClick={() => setEditing(true)}>
            Rename
          </button>
          <button className="btn small danger" disabled={busy} onClick={() => void revoke()}>
            Unpair
          </button>
        </span>
      )}
    </li>
  );
}

/** The list, and Unpair all when the pairing has it and two or more devices are paired. */
export function DeviceList({ devices, pairing, onChanged, place = "box" }: { devices: PairedDevice[]; pairing: Pairing; onChanged: () => void; place?: string }) {
  const [busy, setBusy] = useState(false);
  const all = pairing.unpairAll;
  const unpairAll = async () => {
    if (!all) return;
    if (!window.confirm(`Unpair all ${devices.length} devices? Each loses control of the ${place} at once and needs a new code to pair again.`)) return;
    setBusy(true);
    try {
      await all();
      onChanged();
    } catch (e) {
      store().toast(errorText(e), "error");
    } finally {
      setBusy(false);
    }
  };
  return (
    <>
      <ul className="web-device-list">
        {devices.map((d) => (
          <DeviceRow key={d.id} d={d} pairing={pairing} onChanged={onChanged} place={place} />
        ))}
      </ul>
      {all && devices.length > 1 && (
        <div className="row">
          <button className="btn small danger" disabled={busy} onClick={() => void unpairAll()}>
            Unpair all
          </button>
        </div>
      )}
    </>
  );
}
