// The Stems model picker: the same button and menu as the page preset
// pickers, listing the installed models with what each can play here, a
// remove button for imported ones, and the folder import.

import { useEffect, useRef, useState } from "react";
import type { StemsModelInfo } from "../../api/types";
import { MODEL_FOLDER_HINT, MODEL_FOLDER_MESSAGE, supportsModelFolder } from "../../api/webHttp";
import { Check, ChevronDown, Download, Info, Trash } from "../../components/Icons";
import { bundledTier, fmtBytes, modelPatch } from "../../lib/stems";
import { store, useApp } from "../../store/store";

/** What a model holds, in a few words. */
function modelSub(m: StemsModelInfo, tier: ReturnType<typeof bundledTier>): string {
  if (m.error) return m.layouts.length ? "error" : "unavailable";
  const four = m.layouts.includes("four");
  const stems = m.layouts.includes("six") ? (four ? "4 or 6 stems" : "6 stems") : "4 stems";
  if (tier === "Quality") return `${stems} / 7-hop lookahead`;
  if (tier) return `${stems} / ${tier === "Small" ? "less CPU" : "more CPU"}`;
  return `${stems} / ${m.bundled ? "built in" : fmtBytes(m.bytes)}`;
}

/** The model's tooltip: why it cannot be used, or that it runs at once. */
function modelNote(m: StemsModelInfo): string {
  return m.error ?? "Runs as soon as it is chosen; the stage steps up or turns off if this computer falls behind.";
}

export function StemsModelMenu({ models, selected, disabled }: { models: StemsModelInfo[] | null; selected: string | null; disabled: boolean }) {
  const st = store();
  const imp = useApp((s) => s.status?.stems?.import ?? null);
  const web = useApp((s) => s.transport === "web");
  // Web only where this browser can choose a folder (webkitdirectory).
  const canImport = !web || supportsModelFolder();
  const running = imp?.state === "running";
  const [open, setOpen] = useState(false);
  const [about, setAbout] = useState(false);
  const root = useRef<HTMLDivElement>(null);
  const btn = useRef<HTMLButtonElement>(null);
  const menu = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!open) return;
    const onDown = (e: MouseEvent) => {
      if (!root.current?.contains(e.target as Node)) setOpen(false);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setOpen(false);
        btn.current?.focus();
      }
    };
    document.addEventListener("mousedown", onDown);
    document.addEventListener("keydown", onKey);
    (menu.current?.querySelector<HTMLElement>("[aria-checked='true']:not(:disabled)") ?? menu.current?.querySelector<HTMLElement>("button:not(:disabled)"))?.focus();
    return () => {
      document.removeEventListener("mousedown", onDown);
      document.removeEventListener("keydown", onKey);
    };
  }, [open]);

  const current = models?.find((m) => m.id === selected) ?? null;
  const tier = (m: StemsModelInfo) => bundledTier(models ?? [], m);
  const label = current ? tier(current) ?? current.name : selected ?? (models?.length ? "None" : "No model installed");
  const smallAvailable = models?.some((m) => !m.error && tier(m) === "Small");
  const pick = (id: string) => {
    setOpen(false);
    btn.current?.focus();
    if (id === (selected ?? "")) return;
    st.editStems(modelPatch(models, id, st.stemsConfig().layout));
  };
  const importFolder = () => {
    setOpen(false);
    void st.importStemsModel();
  };

  return (
    <>
      <div className="preset page stems-model" ref={root}>
        <button
          ref={btn}
          id="stems-model"
          className="btn preset-btn small"
          aria-haspopup="menu"
          aria-expanded={open}
          aria-label={`Stems model: ${label}`}
          disabled={disabled}
          title={current ? `${modelSub(current, tier(current))}. ${modelNote(current)}` : undefined}
          onClick={() => setOpen(!open)}
        >
          <span className="name">{label}</span>
          <ChevronDown />
        </button>
        {open && (
          <div className="menu page-presets stems-model-menu" role="menu" aria-label="Stems models" ref={menu}>
            <div className="label">Models</div>
            {!models?.length && <p className="note">No model installed</p>}
            {models?.map((m) => (
              <div className="stems-model-item" key={m.id}>
                <button
                  className="item"
                  role="menuitemradio"
                  aria-checked={m.id === selected}
                  disabled={!!m.error}
                  title={`${m.id}. ${modelNote(m)}`}
                  onClick={() => pick(m.id)}
                >
                  <span className="check">{m.id === selected && <Check />}</span>
                  <span className="name">{tier(m) ?? m.name}</span>
                  <span className="sub">{modelSub(m, tier(m))}</span>
                </button>
                {!m.bundled && (
                  <button
                    className="icon-btn"
                    aria-label={`Remove ${m.name}`}
                    disabled={m.id === selected}
                    title={m.id === selected ? "Choose another model first" : "Remove this model"}
                    onClick={() => void st.removeStemsModel(m.id)}
                  >
                    <Trash />
                  </button>
                )}
              </div>
            ))}
            {smallAvailable && <p className="note">Choose Small for low latency. If audio skips, choose a larger processing block.</p>}
            {!!models?.length && (
              <button className="item" role="menuitemradio" aria-checked={!selected} onClick={() => pick("")}>
                <span className="check">{!selected && <Check />}</span>
                None
              </button>
            )}
            <hr />
            {canImport ? (
              <button className="item" role="menuitem" disabled={running} title={MODEL_FOLDER_HINT} onClick={importFolder}>
                <Download />
                Import folder…
              </button>
            ) : (
              <p className="note">{MODEL_FOLDER_MESSAGE}</p>
            )}
          </div>
        )}
      </div>
      {current?.notice && (
        <button className="icon-btn" aria-expanded={about} aria-label={`About ${current.name}`} title={`About ${current.name}`} onClick={() => setAbout(!about)}>
          <Info />
        </button>
      )}
      {imp && (
        <span className={"hint" + (imp.state === "failed" ? " warn" : "")} aria-live="polite">
          {imp.state === "running" ? `Importing: ${imp.step}…` : imp.state === "done" ? `Imported ${imp.id}.` : `Import failed: ${imp.error}`}
        </span>
      )}
      {about && current?.notice && <p className="hint stems-about">{current.notice}</p>}
    </>
  );
}
