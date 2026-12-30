// Device → Uploaded files: impulse, binaural and room-calibration files kept
// on the box. The engine lists them with their uses and removes them on
// request; the web gateway proxies those calls.

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { DaemonError, ErrorCode, isUnknownMethod } from "../../api/transport";
import type { EngineConfig, UploadEntry, UploadUse, UploadUseKind } from "../../api/types";
import { notifyUploadsChanged, onUploadsChanged, wasUploadedRecently } from "../../api/uploadState";
import type { WebFiles, WebTransport } from "../../api/web";
import { MODEL_FOLDER_HINT, MODEL_FOLDER_MESSAGE, supportsModelFolder } from "../../api/webHttp";
import { STEMS_ENABLED } from "../../lib/features";
import { errorText } from "../../store/shared";
import { store, useApp } from "../../store/store";
import "./web.css";

export type UploadRowKind = "ir" | "binaural" | "room";

interface UploadRow {
  kind: UploadRowKind;
  name: string;
  path: string;
  bytes: number;
  files: number;
  label: string | null;
  in_use: boolean;
  uses: UploadUse[];
}

export interface UploadListing {
  folder: string;
  files: UploadRow[];
  can_remove: boolean;
  old_engine?: boolean;
}

export const KIND_ORDER: UploadRowKind[] = ["ir", "binaural", "room"];
export const KIND_GROUP: Record<UploadRowKind, string> = {
  ir: "Impulse responses",
  binaural: "Binaural responses",
  room: "Room calibrations",
};

const USE_LABEL: Record<UploadUseKind, string> = {
  convolution: "Convolution",
  crossfeed: "Crossfeed",
  ab_b: "A/B side B",
  follower: "Follower",
  calibration: "Room calibration",
  calibration_b: "Room calibration (A/B side B)",
  preset: "Preset",
};

/** "12.4 MB" (decimal units, as file managers show them). */
export function fmtBytes(n: number): string {
  if (n < 1000) return `${n} B`;
  if (n < 1e6) return `${(n / 1e3).toFixed(n < 1e4 ? 1 : 0)} kB`;
  if (n < 1e9) return `${(n / 1e6).toFixed(n < 1e7 ? 1 : 0)} MB`;
  return `${(n / 1e9).toFixed(2)} GB`;
}

function useLabel(u: UploadUse): string {
  if (u.kind === "follower") return `Follower: ${u.detail ?? "?"}`;
  if (u.kind === "preset") return `Preset: ${u.detail ?? "?"}`;
  return USE_LABEL[u.kind] ?? u.kind;
}

/** The tags shown on a row: every use, or the old engine's plain "In use". */
function rowTags(row: Pick<UploadRow, "uses" | "in_use">): string[] {
  const labels = row.uses.map(useLabel);
  if (labels.length === 0 && row.in_use) return ["In use"];
  return labels;
}

export function liveUses(uses: UploadUse[]): UploadUse[] {
  return uses.filter((u) => u.kind !== "preset");
}

function presetNames(uses: UploadUse[]): string[] {
  const out: string[] = [];
  for (const u of uses) {
    if (u.kind !== "preset") continue;
    const name = u.detail ?? "?";
    if (!out.includes(name)) out.push(name);
  }
  return out;
}

/** Whether the stem model upload button is disabled (always, when Stems is hidden). */
function modelUploadDisabled(
  uploading: boolean,
  modelBusy: boolean,
  importRunning: boolean,
  web: boolean,
  folderSupported: boolean,
  stemsEnabled: boolean = STEMS_ENABLED,
): boolean {
  return !stemsEnabled || uploading || modelBusy || importRunning || (web && !folderSupported);
}

/** A live use blocks removal; presets only need the second confirmation. */
function removeBlocked(row: Pick<UploadRow, "uses" | "in_use">): boolean {
  if (liveUses(row.uses).length > 0) return true;
  return row.uses.length === 0 && row.in_use;
}

function confirmText(name: string): string {
  return `Remove ${name} from the box? This cannot be undone.`;
}

function presetConfirmText(name: string, presets: string[]): string {
  const list = presets.length ? presets.join(", ") : "stored presets";
  return `Presets name this file: ${list}. Remove ${name} anyway? Those presets will not load.`;
}

export type RemoveOutcome =
  | { kind: "busy"; message: string }
  | { kind: "in-use"; message: string }
  | { kind: "already-removed"; message: null }
  | { kind: "error"; message: string };

/** Why a removal failed, as the row shows it. */
function removeOutcome(e: unknown): RemoveOutcome {
  if (e instanceof DaemonError) {
    if (e.code === ErrorCode.BAD_STATE && /filter is still building/i.test(e.message)) {
      return { kind: "busy", message: "A filter is still building. Try again in a moment." };
    }
    if (e.code === ErrorCode.BAD_STATE && /^in use/i.test(e.message.trim())) {
      return { kind: "in-use", message: e.message };
    }
    if (e.code === ErrorCode.INVALID_PARAMS && /already removed/i.test(e.message)) {
      return { kind: "already-removed", message: null };
    }
  }
  return { kind: "error", message: errorText(e) };
}

function fromWeb(files: WebFiles): UploadListing {
  return {
    folder: files.folder,
    files: (files.files ?? []).map((f) => ({
      kind: f.kind as UploadRowKind,
      name: f.name,
      path: f.path,
      bytes: f.bytes,
      files: f.files ?? 1,
      label: f.label ?? null,
      uses: f.uses ?? [],
      in_use: f.in_use || (f.uses?.length ?? 0) > 0,
    })),
    can_remove: files.can_remove === true,
  };
}

function fromEngine(list: { folder: string; entries: UploadEntry[] }): UploadListing {
  return {
    folder: list.folder,
    files: (list.entries ?? []).map((e) => ({
      kind: e.kind as UploadRowKind,
      name: e.name,
      path: e.path,
      bytes: e.bytes,
      files: e.files ?? 1,
      label: e.label ?? null,
      uses: e.uses ?? [],
      in_use: (e.uses?.length ?? 0) > 0,
    })),
    can_remove: true,
  };
}

function collectApplied(v: unknown, out: Set<string>): void {
  if (Array.isArray(v)) {
    for (const item of v) collectApplied(item, out);
    return;
  }
  if (!v || typeof v !== "object") return;
  for (const [k, val] of Object.entries(v as Record<string, unknown>)) {
    if ((k === "ir_path" || k === "binaural_path" || k === "path") && typeof val === "string" && val) {
      out.add(val);
    } else {
      collectApplied(val, out);
    }
  }
}

/** The file paths the current config names (applied uploads drop "Just added"). */
function appliedPaths(config: EngineConfig | null): Set<string> {
  const out = new Set<string>();
  if (config) collectApplied(config, out);
  return out;
}

/** Whether the current config names this row's file or bundle manifest. */
function rowApplied(row: Pick<UploadRow, "kind" | "path">, applied: Set<string>): boolean {
  if (applied.has(row.path)) return true;
  if (row.kind !== "room") return false;
  const sep = row.path.includes("\\") ? "\\" : "/";
  return applied.has(`${row.path}${sep}bundle.json`);
}

/** The rows uploaded from this tab in the last ten minutes and not used yet. */
function recentlyAdded(files: UploadRow[], applied: Set<string>): Set<string> {
  const out = new Set<string>();
  for (const f of files) {
    if (!rowApplied(f, applied) && wasUploadedRecently(f.path)) out.add(f.path);
  }
  return out;
}

function UploadRowView({
  row,
  canRemove,
  justAdded,
  onRemove,
  onRelisted,
}: {
  row: UploadRow;
  canRemove: boolean;
  justAdded: boolean;
  onRemove: (path: string, ignorePresets: boolean) => Promise<void>;
  onRelisted: () => Promise<void>;
}) {
  const [confirm, setConfirm] = useState<0 | 1 | 2>(0);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const displayName = row.kind === "room" ? (row.label ?? row.name) : row.name;
  const tags = rowTags(row);
  const blocked = removeBlocked(row);
  const presets = presetNames(row.uses);
  const detail =
    row.kind === "room"
      ? `${row.files} file${row.files === 1 ? "" : "s"}${row.label && row.label !== row.name ? `, ${row.name}` : ""}, ${fmtBytes(row.bytes)}`
      : fmtBytes(row.bytes);

  const doRemove = async (ignorePresets: boolean) => {
    if (busy) return;
    setBusy(true);
    setError(null);
    try {
      await onRemove(row.path, ignorePresets);
      setConfirm(0);
      await onRelisted();
    } catch (e) {
      const out = removeOutcome(e);
      if (out.kind === "already-removed") {
        setConfirm(0);
        await onRelisted();
      } else if (out.kind === "in-use") {
        setConfirm(0);
        setError(null);
        await onRelisted();
      } else {
        setConfirm(0);
        setError(out.message);
      }
    } finally {
      setBusy(false);
    }
  };

  const confirmClick = () => {
    if (busy) return;
    if (confirm === 1 && presets.length > 0) {
      setConfirm(2);
      return;
    }
    void doRemove(confirm === 2);
  };

  return (
    <li className={"web-file" + (busy ? " busy" : "")} aria-busy={busy || undefined}>
      <span className="n" title={row.path}>
        {displayName}
      </span>
      {justAdded && <span className="tag">Just added</span>}
      {tags.map((tag) => (
        <span key={tag} className="tag">
          {tag}
        </span>
      ))}
      <span className="hint">{detail}</span>
      {canRemove && confirm === 0 && (
        <span className="web-file-actions">
          <button
            className="btn small danger"
            disabled={busy || blocked}
            title={blocked ? `In use: ${tags.join(", ")}` : undefined}
            onClick={() => {
              setError(null);
              setConfirm(1);
            }}
          >
            Remove
          </button>
        </span>
      )}
      {canRemove && confirm !== 0 && (
        <span className="web-file-confirm" role="group" aria-label={`Remove ${displayName}`}>
          <span className="text">{confirm === 1 ? confirmText(displayName) : presetConfirmText(displayName, presets)}</span>
          <button className="btn small danger" disabled={busy} onClick={confirmClick}>
            {busy ? "Removing…" : confirm === 2 ? "Remove anyway" : "Remove"}
          </button>
          <button
            className="btn small"
            disabled={busy}
            onClick={() => {
              setConfirm(0);
              setError(null);
            }}
          >
            Cancel
          </button>
        </span>
      )}
      {error && (
        <span className="err" role="alert">
          {error}
        </span>
      )}
    </li>
  );
}

export function UploadsPanel() {
  const t = store().transport;
  const web = t.kind === "web";
  // In use follows the live config, and a finished import's files may change
  // too: list again on those changes.
  const config = useApp((s) => s.config);
  const stemsImport = useApp((s) => s.status?.stems?.import ?? null);
  const stemsImportKey = JSON.stringify(stemsImport);
  const [listing, setListing] = useState<UploadListing | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [uploadError, setUploadError] = useState<string | null>(null);
  const [uploading, setUploading] = useState(false);
  const [modelBusy, setModelBusy] = useState(false);
  const [recentTick, setRecentTick] = useState(0);
  const seq = useRef(0);
  const folderSupported = supportsModelFolder();

  const refresh = useCallback(async () => {
    const mine = ++seq.current;
    try {
      let next: UploadListing;
      if (t.kind === "web") {
        next = fromWeb(await (t as WebTransport).filesList());
      } else {
        try {
          const list = await t.call<{ folder: string; entries: UploadEntry[] }>("uploads_list");
          next = fromEngine(list);
        } catch (e) {
          if (isUnknownMethod(e)) {
            next = { folder: "", files: [], can_remove: false, old_engine: true };
          } else {
            throw e;
          }
        }
      }
      if (mine !== seq.current) return;
      setListing(next);
      setError(null);
    } catch (e) {
      if (mine !== seq.current) return;
      setError(errorText(e));
    }
  }, [t]);

  useEffect(() => {
    void refresh();
  }, [refresh, config, stemsImportKey]);

  useEffect(
    () =>
      onUploadsChanged(() => {
        setRecentTick((n) => n + 1);
        void refresh();
      }),
    [refresh],
  );

  const removeRow = useCallback(
    async (path: string, ignorePresets: boolean) => {
      if (t.kind === "web") {
        await (t as WebTransport).filesRemove(path, ignorePresets);
      } else {
        await t.call("uploads_remove", ignorePresets ? { path, ignore_presets: true } : { path });
      }
    },
    [t],
  );

  const uploadRoom = useCallback(async () => {
    if (uploading) return;
    setUploadError(null);
    setUploading(true);
    try {
      if (t.kind === "web") {
        const reply = await (t as WebTransport).chooseAndUploadRoomBundle();
        if (!reply) {
          notifyUploadsChanged();
          await refresh();
          return;
        }
        // Load the bundle at once; its files stay if loading fails.
        const ok = await store().loadCalibrationPath(reply.path);
        if (!ok) setUploadError("The bundle was uploaded, but it could not be loaded. Its files are kept on the box.");
      } else if (t.kind === "tauri") {
        // On the box itself a bundle is loaded by its manifest path, as before.
        const ok = await store().loadCalibration();
        if (ok === false) setUploadError("The room calibration could not be loaded.");
      } else {
        return;
      }
      await refresh();
    } catch (e) {
      setUploadError(e instanceof Error && e.message.trim() ? e.message : errorText(e));
    } finally {
      setUploading(false);
    }
  }, [t, uploading, refresh]);

  const uploadModel = useCallback(async () => {
    if (!STEMS_ENABLED || uploading || modelBusy) return;
    setUploadError(null);
    setModelBusy(true);
    try {
      if (t.kind === "web") {
        if (!supportsModelFolder()) throw new Error(MODEL_FOLDER_MESSAGE);
        const reply = await (t as WebTransport).uploadStemsModel();
        if (!reply) return;
      } else if (t.kind === "tauri") {
        const path = await t.pickStemsModel();
        if (!path) return;
        await t.call<{ import: number }>("import_stems_model", { path });
      } else {
        return;
      }
    } catch (e) {
      // Covers upload errors and the engine's refusal (including memory).
      setUploadError(errorText(e));
    } finally {
      setModelBusy(false);
    }
  }, [t, uploading, modelBusy]);

  const importRunning = stemsImport?.state === "running";
  const uploadModelDisabled = modelUploadDisabled(uploading, modelBusy, importRunning, web, folderSupported);
  const applied = useMemo(() => appliedPaths(config), [config]);
  const files = listing?.files ?? [];
  const recent = useMemo(() => recentlyAdded(files, applied), [files, applied, recentTick]);
  const groups = KIND_ORDER.map((kind) => ({ kind, rows: files.filter((f) => f.kind === kind) })).filter((g) => g.rows.length > 0);
  const canRemove = listing?.can_remove ?? false;

  if (t.kind === "mock") return null;

  return (
    <div className="panel web-files" aria-labelledby="web-files-title">
      <h2 id="web-files-title">Uploaded files</h2>
      <div className="row web-file-upload">
        <button
          className="btn small"
          disabled={uploading || modelBusy}
          aria-busy={uploading || undefined}
          onClick={() => void uploadRoom()}
        >
          {uploading ? "Uploading…" : web ? "Upload room bundle…" : "Load room bundle…"}
        </button>
      </div>
      {STEMS_ENABLED && (web || t.kind === "tauri") && (
        <div className="row web-file-upload">
          <button
            className="btn small"
            disabled={uploadModelDisabled}
            aria-busy={modelBusy || undefined}
            onClick={() => void uploadModel()}
          >
            {modelBusy ? (web ? "Uploading…" : "Importing…") : web ? "Upload stem model…" : "Import stem model…"}
          </button>
          <span className="hint">
            {web && !folderSupported ? MODEL_FOLDER_MESSAGE : MODEL_FOLDER_HINT}
          </span>
        </div>
      )}
      {STEMS_ENABLED && stemsImport && (
        <p className={stemsImport.state === "failed" ? "err" : "hint"} role={stemsImport.state === "failed" ? "alert" : "status"}>
          {stemsImport.state === "running"
            ? `Importing stem model: ${stemsImport.step}…`
            : stemsImport.state === "done"
              ? `Stem model installed (${stemsImport.id}).`
              : `Stem model import failed: ${stemsImport.error}`}
        </p>
      )}
      {uploadError && (
        <p className="err" role="alert">
          {uploadError}
        </p>
      )}
      {error && (
        <p className="err" role="alert">
          {error}
        </p>
      )}
      {listing && files.length === 0 && !listing.old_engine && (
        <p className="hint">None yet. Files added under Convolution or Crossfeed appear here.</p>
      )}
      {groups.map((g) => (
        <section key={g.kind} className="web-file-group" aria-label={KIND_GROUP[g.kind]}>
          <h3>{KIND_GROUP[g.kind]}</h3>
          <ul className="web-file-list">
            {g.rows.map((row) => (
              <UploadRowView
                key={row.path}
                row={row}
                canRemove={canRemove}
                justAdded={recent.has(row.path)}
                onRemove={removeRow}
                onRelisted={refresh}
              />
            ))}
          </ul>
        </section>
      ))}
      {listing && !canRemove && (
        <p className="hint">
          {listing.old_engine || !listing.folder ? (
            "This engine cannot remove uploaded files. To remove a file, delete it on the box by hand."
          ) : (
            <>
              To remove a file, delete it on the box from <code className="web-folder">{listing.folder}</code>.
            </>
          )}
        </p>
      )}
    </div>
  );
}
