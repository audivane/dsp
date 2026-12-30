// Device → Phone and other computers (the desktop app): turn the web gateway
// on or off, pair a phone with a code on this screen, and see and manage
// the paired devices. Live things come from the gateway's socket, changes to
// the computer from `avdsp web check | fix | off --json` (api/phone.ts);
// the panel offers guided fixes for supported steps.

import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import type { CheckReport, CheckStep, PhoneControl, PhoneStatus } from "../../api/phone";
import { isUnknownMethod } from "../../api/transport";
import { ceilingPrefill, panelView, parseCeiling, phoneStepText, type PanelView } from "../../lib/phone/panelState";
import { usePhoneSectionRequests } from "../../lib/phone/openRequest";
import { onWindows } from "../../lib/platform";
import { errorText } from "../../store/shared";
import { store, useApp } from "../../store/store";
import { DeviceList, useDevices } from "../web/DeviceList";
import { InviteCard, useInvite } from "../web/InviteCard";
import { FoldPanel } from "./FoldPanel";
import "../web/web.css";
import "./phone.css";

const TITLE = "Phone and other computers";

function copy(text: string) {
  store()
    .transport.copyText(text)
    .then(
      () => store().toast("Copied."),
      (e) => store().toast(errorText(e), "error"),
    );
}

/** The section, where the app has phone control (the desktop app; the mock with `?phone=`). */
export function PhonePanel() {
  const pc = store().transport.phoneControl;
  const asked = usePhoneSectionRequests();
  useEffect(() => {
    if (asked) document.getElementById("phone-title")?.scrollIntoView({ block: "start" });
  }, [asked]);
  if (!pc) return null;
  return (
    <FoldPanel titleId="phone-title" title={TITLE} className="phone-panel" open={asked > 0}>
      <PhoneBody pc={pc} />
    </FoldPanel>
  );
}

/** A report's steps, each with its state: what Turn on, Turn off or a fix did. */
/** The notice before a firewall change: a password on Linux, the administrator prompt on Windows. */
function askText(platform: string | null, when: "once" | "may"): string {
  if (platform === "windows") return when === "once" ? "Windows asks for administrator permission once." : "Windows may ask for administrator permission.";
  return when === "once" ? "Your computer asks for your password once." : "Your computer may ask for your password.";
}

function StepResults({ report }: { report: CheckReport }) {
  return (
    <ul className="phone-results">
      {report.steps.map((s, i) => (
        <li key={`${s.id}-${i}`} className={"phone-result " + s.state}>
          <span className="phone-mark" aria-hidden="true">
            {s.state === "ok" ? "✓" : s.state === "fail" ? "✗" : "•"}
          </span>
          <span className="phone-result-text">{phoneStepText(s)}</span>
        </li>
      ))}
    </ul>
  );
}

function TodoItem({ s, busy, onFix }: { s: CheckStep; busy: boolean; onFix: (id: string) => void }) {
  return (
    <li className="phone-todo-item">
      <span className="phone-todo-text">{phoneStepText(s, true)}</span>
      {s.can_fix && (
        <button className="btn small" disabled={busy} onClick={() => onFix(s.id)}>
          Fix
        </button>
      )}
    </li>
  );
}

/** Something left to do: the checklist from `check --json`, with Check again. */
function Checklist({ view, busy, onFix, onCheck }: { view: PanelView; busy: boolean; onFix: (id: string) => void; onCheck: () => void }) {
  if (!view.todo.length && !view.headless.length) return null;
  return (
    <div className="phone-todo" role="group" aria-labelledby="phone-todo-title">
      <h3 id="phone-todo-title">Left to do</h3>
      {view.todo.length > 0 && (
        <ul className="phone-todo-list">
          {view.todo.map((s) => (
            <TodoItem key={s.id} s={s} busy={busy} onFix={onFix} />
          ))}
        </ul>
      )}
      {view.headless.length > 0 && (
        <details className="phone-headless">
          <summary>For a computer without a screen</summary>
          <ul className="phone-todo-list">
            {view.headless.map((s) => (
              <TodoItem key={s.id} s={s} busy={busy} onFix={onFix} />
            ))}
          </ul>
        </details>
      )}
      <div className="row">
        <button className="btn small" disabled={busy} onClick={onCheck}>
          Check again
        </button>
      </div>
    </div>
  );
}

/** A modal question with its own buttons. Escape cancels. */
function Dialog({ title, children, onCancel }: { title: string; children: ReactNode; onCancel: () => void }) {
  const ref = useRef<HTMLDivElement>(null);
  useEffect(() => {
    ref.current?.querySelector<HTMLElement>("button.primary, input, button")?.focus();
  }, []);
  return (
    <div className="web-scrim" onMouseDown={(e) => e.target === e.currentTarget && onCancel()}>
      <div
        ref={ref}
        className="web-dialog phone-dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby="phone-dialog-title"
        onKeyDown={(e) => {
          if (e.key === "Escape") {
            e.preventDefault();
            onCancel();
          }
        }}
      >
        <h2 id="phone-dialog-title">{title}</h2>
        {children}
      </div>
    </div>
  );
}

function TurnOnDialog({ view, onCancel, onConfirm }: { view: PanelView; onCancel: () => void; onConfirm: (ceiling: number | null) => void }) {
  const vol = useApp((s) => s.config?.volume);
  const existing = vol?.max_volume_db ?? null;
  const [limit, setLimit] = useState(false);
  const [text, setText] = useState(() => String(ceilingPrefill(vol?.volume_db)));
  const ceiling = parseCeiling(text);
  const linux = !onWindows();
  return (
    <Dialog title="Turn on phone control?" onCancel={onCancel}>
      <p>
        Phone control lets a phone or computer on your network control Audivane DSP as fully as this app: volume, presets, outputs and every setting. Only devices you pair can connect, and pairing needs a code shown on this screen. You can unpair any device here at any time.
      </p>
      {linux && <p>On a laptop the port stays open on other networks you join, such as a cafe's Wi-Fi. A code is still needed to pair. Turn phone control off when you do not need it.</p>}
      {view.firewallWillRun && <p>{askText(view.platform, "once")}</p>}
      {existing !== null ? (
        <p className="hint">Volume ceiling: {existing} dB, for every device, this app included.</p>
      ) : (
        <div className="phone-ceiling">
          <label className="phone-check">
            <input type="checkbox" checked={limit} onChange={(e) => setLimit(e.target.checked)} />
            <span>Limit the volume for every device, this app included</span>
          </label>
          <label className="phone-db">
            <input className="text-input" aria-label="Volume ceiling in dB" inputMode="decimal" value={text} disabled={!limit} onChange={(e) => setText(e.target.value)} />
            <span>dB</span>
          </label>
          {limit && ceiling === null && <span className="err">Enter a number from -120 to 0.</span>}
        </div>
      )}
      <div className="row phone-dialog-buttons">
        <button className="btn" onClick={onCancel}>
          Cancel
        </button>
        <button className="btn primary" disabled={limit && ceiling === null} onClick={() => onConfirm(limit && existing === null ? ceiling : null)}>
          Turn on
        </button>
      </div>
    </Dialog>
  );
}

function TurnOffDialog({ view, firewall, onCancel, onConfirm }: { view: PanelView; firewall: boolean; onCancel: () => void; onConfirm: (closeFirewall: boolean) => void }) {
  const [close, setClose] = useState(true);
  return (
    <Dialog title="Turn off phone control?" onCancel={onCancel}>
      <p>Paired devices can no longer connect. They stay paired, so they work again when you turn phone control back on.</p>
      {firewall && (
        <label className="phone-check">
          <input type="checkbox" checked={close} onChange={(e) => setClose(e.target.checked)} />
          <span>Also close port {view.port} in the firewall</span>
        </label>
      )}
      <div className="row phone-dialog-buttons">
        <button className="btn" onClick={onCancel}>
          Cancel
        </button>
        <button className="btn primary" onClick={() => onConfirm(firewall && close)}>
          Turn off
        </button>
      </div>
    </Dialog>
  );
}

function PhoneBody({ pc }: { pc: PhoneControl }) {
  const [status, setStatus] = useState<PhoneStatus | null>(null);
  const [report, setReport] = useState<CheckReport | null>(null);
  const [olderSeen, setOlderSeen] = useState(false);
  const [busy, setBusy] = useState<string | null>(null);
  const [result, setResult] = useState<{ title: string; report: CheckReport | null; error: string | null } | null>(null);
  const [dialog, setDialog] = useState<"on" | "off" | null>(null);

  const loadStatus = useCallback(async () => {
    try {
      setStatus(await pc.status());
    } catch (e) {
      setStatus({ available: true, gateway: null, older: false, error: errorText(e) });
    }
  }, [pc]);
  const loadCheck = useCallback(async () => {
    try {
      setReport(await pc.check());
    } catch {
      setReport(null);
    }
  }, [pc]);

  useEffect(() => {
    void loadStatus().then(() => loadCheck());
    return pc.onEvent((e) => {
      if (e === "older") setOlderSeen(true);
      if (e === "up" || e === "down") void loadStatus();
    });
  }, [pc, loadStatus, loadCheck]);

  const on = !!(status?.available && status.gateway && !status.older && !olderSeen);
  const pairing = on ? pc.pairing : null;
  const { devices, error: listError, refresh } = useDevices(pairing);
  const { invite, asking, open, close } = useInvite(pairing, devices, { cancelOnLeave: true, toastPaired: false });

  useEffect(() => {
    if (listError && isUnknownMethod(listError)) setOlderSeen(true);
  }, [listError]);

  const view = panelView(status, report, devices, olderSeen);

  // On with nothing paired: the invite opens by itself, once per visit.
  const autoOpened = useRef(false);
  useEffect(() => {
    if (view.main === "on" && devices && devices.length === 0 && !invite && !asking && !autoOpened.current) {
      autoOpened.current = true;
      void open();
    }
  }, [view.main, devices, invite, asking, open]);

  /** Run an `avdsp` step and show what it did, then read everything again. */
  const run = async (what: string, title: string, job: () => Promise<CheckReport>) => {
    setBusy(what);
    setResult(null);
    try {
      const r = await job();
      setResult({ title, report: r, error: null });
    } catch (e) {
      setResult({ title, report: null, error: errorText(e) });
    } finally {
      // Read everything again before the result shows, so no stale checklist sits beside it.
      setOlderSeen(false);
      await loadStatus();
      await loadCheck();
      setBusy(null);
    }
  };

  const turnOn = (ceiling: number | null) => {
    setDialog(null);
    autoOpened.current = false;
    void run("on", "Turn on", () => pc.fix("on", ceiling));
  };
  const turnOff = (closeFirewall: boolean) => {
    setDialog(null);
    close();
    void run("off", "Turn off", () => pc.off(closeFirewall));
  };
  const fix = (id: string) => void run(id, "Fix", () => pc.fix(id));
  const restart = () => void run("restart", "Restart phone control", () => pc.fix("restart"));
  const checkAgain = () => {
    setBusy("check");
    void loadCheck().finally(() => setBusy(null));
  };

  const firewallStep = !report || report.steps.some((s) => s.id === "firewall" && s.state !== "skip");
  const working = busy && busy !== "check" && (
    <p className="hint" role="status">
      {busy === "on" ? "Turning on phone control…" : busy === "off" ? "Turning off phone control…" : busy === "restart" ? "Restarting phone control…" : "Working…"}
      {(busy === "on" && view.firewallWillRun) || busy === "firewall" ? ` ${askText(view.platform, "may")}` : ""}
    </p>
  );
  const shownResult = result && !busy && (
    <div className={"phone-outcome" + (result.error || result.report?.steps.some((s) => s.state === "fail") ? " bad" : "")} role="status">
      <div className="phone-outcome-head">
        <b>{result.title}</b>
        <button className="btn small" onClick={() => setResult(null)}>
          Close
        </button>
      </div>
      {result.error && <p className="err">{result.error}</p>}
      {result.report && <StepResults report={result.report} />}
    </div>
  );

  let body: ReactNode = null;
  switch (view.main) {
    case "loading":
      body = <p className="hint">Checking phone control…</p>;
      break;
    case "unavailable":
      body =
        view.why === "appimage" ? (
          <p className="hint">Phone control needs the Audivane DSP package for your system. The AppImage does not include the web gateway that phones connect to.</p>
        ) : (
          <p className="hint">This install has no web gateway, so phones and other computers cannot connect to it. Install the Audivane DSP package to use phone control.</p>
        );
      break;
    case "older":
      body = (
        <>
          <p className="notice warn" role="status">
            Phone control is still running the version from before the last update. Restart it to manage it here.
          </p>
          <div className="row">
            <button className="btn primary" disabled={!!busy} onClick={restart}>
              Restart phone control
            </button>
          </div>
        </>
      );
      break;
    case "off":
      body = (
        <>
          <p className="hint">Control Audivane DSP from a phone or another computer on your network, in its web browser. It is off.</p>
          {view.error && <p className="err">{view.error}</p>}
          <div className="row">
            <button className="btn primary" disabled={!!busy} onClick={() => setDialog("on")}>
              Turn on
            </button>
          </div>
        </>
      );
      break;
    case "on":
      body = (
        <>
          <p className="hint">On. Paired devices control Audivane DSP as fully as this app.</p>
          <Checklist view={view} busy={!!busy} onFix={fix} onCheck={checkAgain} />
          {listError !== null && !isUnknownMethod(listError) && (
            <p className="err" role="alert">
              {errorText(listError)}
            </p>
          )}
          <div className={"phone-grid" + (invite ? " with-invite" : "")}>
            {invite && (
              <div className="phone-invite">
                <InviteCard invite={invite.invite} issuedAt={invite.at} paired={invite.paired} onNew={() => void open()} onClose={close} onCopy={copy} newAlways asking={asking} place="computer" />
              </div>
            )}
            <div className="phone-devices">
              {devices && devices.length > 0 ? <DeviceList devices={devices} pairing={pc.pairing} onChanged={() => void refresh()} place="computer" /> : devices && <p className="hint">No devices are paired yet.</p>}
              <div className="row">
                {!invite && (
                  <button className="btn primary" disabled={asking} onClick={() => void open()}>
                    {asking ? "Making a code…" : devices && devices.length > 0 ? "Pair another device" : "Pair a device"}
                  </button>
                )}
                <button className="btn" disabled={!!busy} onClick={() => setDialog("off")}>
                  Turn off
                </button>
              </div>
            </div>
          </div>
        </>
      );
      break;
  }

  return (
    <div className="phone-body">
      {working}
      {shownResult}
      {body}
      {dialog === "on" && <TurnOnDialog view={view} onCancel={() => setDialog(null)} onConfirm={turnOn} />}
      {dialog === "off" && <TurnOffDialog view={view} firewall={firewallStep} onCancel={() => setDialog(null)} onConfirm={turnOff} />}
    </div>
  );
}
