// Browser-side helpers for the engine transport: OPFS uploads, WAV headers
// and impedance text parsing (the engine-web exports will replace the TS
// parsers when S4 exposes them; the shapes match audivane_protocol).

import type { IrInfo, ParsedImpedance } from "../transport";
import type { ImpedanceCurve, ImpedancePoint } from "../types";
import type { EngineHost } from "./host";

export function sanitizeFileName(name: string, fallback: string): string {
  let base = name.replace(/\\/g, "/").split("/").pop() ?? "";
  base = base.replace(/[\u0000-\u001f<>:"/\\|?*]/g, "_").trim();
  if (!base || base.startsWith(".")) base = fallback;
  if (base.length > 100) {
    const dot = base.lastIndexOf(".");
    const ext = dot > 0 ? base.slice(dot).slice(0, 12) : "";
    base = base.slice(0, 100 - ext.length) + ext;
  }
  return base;
}

async function uniqueUploadName(host: EngineHost, dir: string, fileName: string): Promise<string> {
  let entries: Array<{ name: string; kind: string }> = [];
  try {
    entries = await host.listHostDir(dir);
  } catch {
    entries = [];
  }
  const taken = new Set(entries.map((e) => e.name));
  if (!taken.has(fileName)) return fileName;
  const dot = fileName.lastIndexOf(".");
  const stem = dot > 0 ? fileName.slice(0, dot) : fileName;
  const ext = dot > 0 ? fileName.slice(dot) : "";
  for (let i = 1; i < 10000; i++) {
    const candidate = `${stem}-${i}${ext}`;
    if (!taken.has(candidate)) return candidate;
  }
  return `${stem}-${Date.now()}${ext}`;
}

/** Write one picked file into `/data/files/<kind>/<name>` and return its virtual path. */
export async function uploadSingleFile(host: EngineHost, kind: "ir" | "binaural", file: File): Promise<string> {
  const dir = `/data/files/${kind}`;
  const sanitized = sanitizeFileName(file.name, `${kind}.wav`);
  const name = await uniqueUploadName(host, dir, sanitized);
  const path = `${dir}/${name}`;
  await host.writeHostFile(path, new Uint8Array(await file.arrayBuffer()));
  return path;
}

/** Write a room bundle folder into `/data/files/room/<folder>/` and return its manifest path. */
export async function uploadRoomBundle(host: EngineHost, files: File[]): Promise<string> {
  const rels = files.map((f) => (f as File & { webkitRelativePath?: string }).webkitRelativePath || f.name);
  const top = rels[0]?.split("/")[0] || "bundle";
  const folder = sanitizeFileName(top, "bundle");
  const relDir = `/data/files/room/${folder}`;
  // Remove an old folder with the same name so a stale manifest cannot linger.
  try {
    await host.removeHostPath(relDir, true);
  } catch {
    /* absent */
  }
  let manifestPath: string | null = null;
  for (const file of files) {
    const rel = (file as File & { webkitRelativePath?: string }).webkitRelativePath || file.name;
    const parts = rel.replace(/\\/g, "/").split("/").filter((p) => p.length > 0);
    const inner = parts.length > 1 ? parts.slice(1).join("/") : parts[0];
    const cleanInner = inner
      .split("/")
      .map((seg) => sanitizeFileName(seg, "file"))
      .join("/");
    const path = `${relDir}/${cleanInner}`;
    await host.writeHostFile(path, new Uint8Array(await file.arrayBuffer()));
    if (/\.json$/i.test(file.name) && !manifestPath) manifestPath = path;
  }
  if (!manifestPath) throw new Error("Choose a room bundle folder with its JSON manifest and WAV files.");
  return manifestPath;
}

/** Write a picked stem model folder into `/data/stems-import/<uuid>/` and return its path. */
export async function uploadStemModelFolder(host: EngineHost, files: File[]): Promise<string> {
  const dir = `/data/stems-import/${crypto.randomUUID()}`;
  try {
    for (const file of files) {
      const rel = (file as File & { webkitRelativePath?: string }).webkitRelativePath || file.name;
      const parts = rel.replace(/\\/g, "/").split("/").filter((p) => p.length > 0);
      const inner = parts.length > 1 ? parts.slice(1).join("/") : parts[0];
      const cleanInner = inner
        .split("/")
        .map((seg) => sanitizeFileName(seg, "file"))
        .join("/");
      await host.writeHostFile(`${dir}/${cleanInner}`, new Uint8Array(await file.arrayBuffer()));
    }
    return dir;
  } catch (e) {
    await host.removeHostPath(dir, true).catch(() => {});
    throw e;
  }
}

/** Read the WAV header (fmt + data chunk sizes) from an OPFS file. */
export async function readWavIrInfo(host: EngineHost, path: string): Promise<IrInfo | null> {
  const bytes = await host.readHostFile(path);
  if (!bytes || bytes.byteLength < 44) return null;
  const dv = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const tag = (off: number) => String.fromCharCode(dv.getUint8(off), dv.getUint8(off + 1), dv.getUint8(off + 2), dv.getUint8(off + 3));
  if (tag(0) !== "RIFF" || tag(8) !== "WAVE") return null;
  let channels = 0;
  let rate = 0;
  let blockAlign = 0;
  let dataBytes = 0;
  let off = 12;
  while (off + 8 <= bytes.byteLength) {
    const id = tag(off);
    const size = dv.getUint32(off + 4, true);
    if (id === "fmt " && off + 8 + 16 <= bytes.byteLength) {
      channels = dv.getUint16(off + 10, true);
      rate = dv.getUint32(off + 12, true);
      blockAlign = dv.getUint16(off + 20, true);
    } else if (id === "data") {
      dataBytes = size;
      if (dataBytes === 0 || dataBytes === 0xffffffff || off + 8 + dataBytes > bytes.byteLength) {
        dataBytes = bytes.byteLength - (off + 8);
      }
      break;
    }
    const next = off + 8 + size + (size & 1);
    if (next <= off) break;
    off = next;
  }
  if (!channels || !rate || !blockAlign) return null;
  return { channels, frames: Math.floor(dataBytes / blockAlign), rate };
}

const IMPEDANCE_MIN_POINTS = 3;
const IMPEDANCE_MAX_POINTS = 2000;
const IMPEDANCE_MAX_IMPORT_POINTS = 500;
const IMPEDANCE_MIN_HZ = 1;
const IMPEDANCE_MAX_HZ = 200_000;
const IMPEDANCE_COVER_LOW_HZ = 20;
const IMPEDANCE_COVER_HIGH_HZ = 20_000;
const IMPEDANCE_MIN_OHM = 0.1;
const IMPEDANCE_MAX_OHM = 100_000;
const IMPEDANCE_MAX_NAME = 120;

function isCommentLine(line: string): boolean {
  return line.startsWith("*") || line.startsWith("#") || line.startsWith(";") || line.startsWith("//");
}

function stripQuotes(s: string): string {
  const t = s.trim();
  if (t.startsWith('"') && t.endsWith('"')) return t.slice(1, -1).trim();
  return t;
}

function splitImpedanceFields(line: string): { fields: string[]; decimalComma: boolean } {
  if (line.includes(";")) return { fields: line.split(";").map(stripQuotes), decimalComma: true };
  if (line.includes(",")) return { fields: line.split(",").map(stripQuotes), decimalComma: false };
  return { fields: line.trim().split(/\s+/).map(stripQuotes), decimalComma: false };
}

function parseImpedanceNumber(token: string, decimalComma: boolean): number {
  if (!token) throw new Error("empty value");
  const v = Number(decimalComma && token.includes(",") ? token.replace(",", ".") : token);
  if (!Number.isFinite(v)) throw new Error("not a number");
  return v;
}

function sortAndMergeImpedance(rows: ImpedancePoint[]): ImpedancePoint[] {
  const sorted = rows.slice().sort((a, b) => a.hz - b.hz);
  const out: ImpedancePoint[] = [];
  let i = 0;
  while (i < sorted.length) {
    const f0 = sorted[i].hz;
    let lnSum = Math.log(sorted[i].ohm);
    let degSum = sorted[i].deg ?? 0;
    const hasDeg = sorted[i].deg !== undefined;
    let count = 1;
    while (i + count < sorted.length && Math.abs(sorted[i + count].hz - f0) <= f0 * 1e-12) {
      lnSum += Math.log(sorted[i + count].ohm);
      if (hasDeg) degSum += sorted[i + count].deg ?? 0;
      count++;
    }
    const p: ImpedancePoint = { hz: f0, ohm: Math.exp(lnSum / count) };
    if (hasDeg) p.deg = Math.max(-90, Math.min(90, degSum / count));
    out.push(p);
    i += count;
  }
  return out;
}

function thinImpedance(points: ImpedancePoint[], target: number): ImpedancePoint[] {
  const n = points.length;
  const lnMin = Math.log(points[0].hz);
  const lnMax = Math.log(points[n - 1].hz);
  const out: ImpedancePoint[] = [];
  let cursor = 0;
  for (let i = 0; i < target; i++) {
    if (i === 0) {
      out.push(points[0]);
      continue;
    }
    if (i + 1 === target) {
      out.push(points[n - 1]);
      continue;
    }
    const lnF = lnMin + ((lnMax - lnMin) * i) / (target - 1);
    const f = Math.exp(lnF);
    while (cursor + 2 < n && points[cursor + 1].hz < f) cursor++;
    const p0 = points[cursor];
    const p1 = points[cursor + 1];
    const denom = Math.log(p1.hz) - Math.log(p0.hz);
    const t = denom > 0 ? Math.max(0, Math.min(1, (lnF - Math.log(p0.hz)) / denom)) : 0;
    const ohm = Math.exp(Math.log(p0.ohm) * (1 - t) + Math.log(p1.ohm) * t);
    const p: ImpedancePoint = { hz: f, ohm };
    if (p0.deg !== undefined && p1.deg !== undefined) {
      p.deg = Math.max(-90, Math.min(90, p0.deg * (1 - t) + p1.deg * t));
    }
    out.push(p);
  }
  return out;
}

/** Parse an impedance export (REW, ZMA, CSV or text), matching `parse_impedance_text`. */
export function parseImpedanceText(text: string, rawName: string): ParsedImpedance {
  const rows: ImpedancePoint[] = [];
  let hasPhase: boolean | null = null;
  let clamped = 0;
  const lines = text.split(/\r?\n/);
  for (let idx = 0; idx < lines.length; idx++) {
    const lineNo = idx + 1;
    let line = lines[idx];
    if (idx === 0 && line.startsWith("\ufeff")) line = line.slice(1);
    line = line.trim();
    if (!line || isCommentLine(line)) continue;
    const { fields, decimalComma } = splitImpedanceFields(line);
    if (fields.length === 0) continue;
    if (rows.length === 0) {
      try {
        parseImpedanceNumber(fields[0], decimalComma);
      } catch {
        continue;
      }
    }
    if (fields.length !== 2 && fields.length !== 3) {
      throw new Error(`line ${lineNo}: expected 2 or 3 numbers (hz, ohm[, deg]), got ${fields.length}`);
    }
    let hz: number;
    let ohm: number;
    try {
      hz = parseImpedanceNumber(fields[0], decimalComma);
    } catch (e) {
      throw new Error(`line ${lineNo}: invalid frequency (${e instanceof Error ? e.message : String(e)})`);
    }
    if (hz < IMPEDANCE_MIN_HZ || hz > IMPEDANCE_MAX_HZ) {
      throw new Error(`line ${lineNo}: frequency must be between ${IMPEDANCE_MIN_HZ} and ${IMPEDANCE_MAX_HZ} Hz`);
    }
    try {
      ohm = parseImpedanceNumber(fields[1], decimalComma);
    } catch (e) {
      throw new Error(`line ${lineNo}: invalid impedance (${e instanceof Error ? e.message : String(e)})`);
    }
    if (ohm < IMPEDANCE_MIN_OHM || ohm > IMPEDANCE_MAX_OHM) {
      throw new Error(`line ${lineNo}: impedance must be between ${IMPEDANCE_MIN_OHM} and ${IMPEDANCE_MAX_OHM} ohms`);
    }
    const rowHasPhase = fields.length === 3;
    if (hasPhase === null) hasPhase = rowHasPhase;
    else if (hasPhase !== rowHasPhase) {
      throw new Error(rowHasPhase ? `line ${lineNo}: unexpected phase column` : `line ${lineNo}: missing phase column`);
    }
    const p: ImpedancePoint = { hz, ohm };
    if (rowHasPhase) {
      let deg: number;
      try {
        deg = parseImpedanceNumber(fields[2], decimalComma);
      } catch (e) {
        throw new Error(`line ${lineNo}: invalid phase (${e instanceof Error ? e.message : String(e)})`);
      }
      if (Math.abs(deg) > 90) clamped++;
      p.deg = Math.max(-90, Math.min(90, deg));
    }
    rows.push(p);
  }
  if (rows.length === 0) throw new Error("no impedance data rows found");
  const rawPoints = rows.length;
  const merged = sortAndMergeImpedance(rows);
  const thinned = merged.length > IMPEDANCE_MAX_IMPORT_POINTS;
  const points = thinned ? thinImpedance(merged, IMPEDANCE_MAX_IMPORT_POINTS) : merged;
  const name = rawName.slice(0, IMPEDANCE_MAX_NAME);
  validateImpedanceCurve(name, points);
  const curve: ImpedanceCurve = { name, points };
  return { curve, raw_points: rawPoints, clamped_phase_points: clamped, thinned };
}

function validateImpedanceCurve(name: string, points: ImpedancePoint[]): void {
  if (name.length > IMPEDANCE_MAX_NAME) throw new Error(`name holds at most ${IMPEDANCE_MAX_NAME} characters`);
  if (points.length < IMPEDANCE_MIN_POINTS || points.length > IMPEDANCE_MAX_POINTS) {
    throw new Error(`points must hold ${IMPEDANCE_MIN_POINTS} to ${IMPEDANCE_MAX_POINTS} points`);
  }
  const withPhase = points[0].deg !== undefined;
  let last = 0;
  for (let i = 0; i < points.length; i++) {
    const p = points[i];
    if (!Number.isFinite(p.hz) || p.hz < IMPEDANCE_MIN_HZ || p.hz > IMPEDANCE_MAX_HZ) {
      throw new Error(`points[${i}].hz must be between ${IMPEDANCE_MIN_HZ} and ${IMPEDANCE_MAX_HZ} Hz`);
    }
    if (p.hz <= last) throw new Error(`points[${i}].hz must be above the point before it`);
    last = p.hz;
    if (!Number.isFinite(p.ohm) || p.ohm < IMPEDANCE_MIN_OHM || p.ohm > IMPEDANCE_MAX_OHM) {
      throw new Error(`points[${i}].ohm must be between ${IMPEDANCE_MIN_OHM} and ${IMPEDANCE_MAX_OHM} ohms`);
    }
    if (withPhase) {
      if (p.deg === undefined || !Number.isFinite(p.deg) || Math.abs(p.deg) > 90) {
        throw new Error(`points[${i}].deg must be between -90 and 90 degrees`);
      }
    } else if (p.deg !== undefined) {
      throw new Error(`points[${i}].deg must be absent when the curve has no phase`);
    }
  }
  if (points[0].hz > IMPEDANCE_COVER_LOW_HZ) {
    throw new Error(`points[0].hz must cover at most ${IMPEDANCE_COVER_LOW_HZ} Hz`);
  }
  if (points[points.length - 1].hz < IMPEDANCE_COVER_HIGH_HZ) {
    throw new Error(`the curve must reach at least ${IMPEDANCE_COVER_HIGH_HZ} Hz`);
  }
}
