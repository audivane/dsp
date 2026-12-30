// The web gateway's plain HTTP side (docs/web-gateway.md): the session
// check, pairing, uploads, and the browser's own file picker and clipboard.

import type { Platform } from "../lib/platform";
import type { IrInfo } from "./transport";
import { setWebUi } from "./webUi";
import { markUploaded, notifyUploadsChanged } from "./uploadState";

export interface WebDevice {
  id: string;
  name: string;
}

/** `GET /api/session`. */
export interface WebSession {
  paired: boolean;
  device?: WebDevice;
  api: number;
  version: string;
  build: string;
  platform?: Platform;
}

/** The gateway's marker, inserted into the served page (not in Tauri, not in the plain Vite build). */
export function hasGatewayMarker(): boolean {
  return typeof document !== "undefined" && document.querySelector('meta[name="avdsp-gateway"]') !== null;
}

/** The build of this page: the gateway puts it in the marker's content. Null without one. */
export function pageBuild(doc: Pick<Document, "querySelector"> | null = typeof document !== "undefined" ? document : null): string | null {
  const content = doc?.querySelector('meta[name="avdsp-gateway"]')?.getAttribute("content")?.trim();
  return content ? content : null;
}

/** Ask the gateway whether this browser is paired. Rejects when the gateway cannot be reached. */
export async function fetchSession(fetcher: typeof fetch = fetch): Promise<WebSession> {
  const res = await fetcher("/api/session", { cache: "no-store", credentials: "same-origin" });
  if (res.status !== 200 && res.status !== 401) throw new Error(`The box answered ${res.status}.`);
  const body = (await res.json()) as WebSession;
  return { ...body, paired: res.status === 200 && body.paired !== false };
}

/** The code of a pairing link (`/p/483921`, or `/P/483921` from a QR code), if this is one. */
export function codeFromPath(pathname: string): string | null {
  const m = /^\/p\/(\d{6})\/?$/i.exec(pathname);
  return m ? m[1] : null;
}

/** Keep digits only, at most six. */
export function cleanCode(text: string): string {
  return text.replace(/\D/g, "").slice(0, 6);
}

/** A name for this device, guessed from the browser (the gateway caps it). */
export function guessDeviceName(ua: string = typeof navigator !== "undefined" ? navigator.userAgent : ""): string {
  if (/iPhone/i.test(ua)) return "iPhone";
  if (/iPad/i.test(ua)) return "iPad";
  if (/Android/i.test(ua)) return /Mobile/i.test(ua) ? "Android phone" : "Android tablet";
  if (/Windows/i.test(ua)) return "Windows computer";
  if (/Macintosh|Mac OS X/i.test(ua)) return "Mac";
  if (/CrOS/i.test(ua)) return "Chromebook";
  if (/Linux/i.test(ua)) return "Linux computer";
  return "Browser";
}

export type PairResult = { ok: true; device: WebDevice } | { ok: false; message: string };

/** `POST /api/pair`. Never throws: a failure comes back as the text to show. */
export async function pairWithCode(code: string, name?: string, fetcher: typeof fetch = fetch): Promise<PairResult> {
  let res: Response;
  try {
    res = await fetcher("/api/pair", {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(name ? { code, name } : { code }),
    });
  } catch {
    return { ok: false, message: "The box did not answer. Check that this device is on the same network." };
  }
  let body: { device?: WebDevice; error?: string } = {};
  try {
    body = await res.json();
  } catch {
    /* an empty or broken body: judged by the status */
  }
  if (res.ok && body.device) return { ok: true, device: body.device };
  if (body.error === "locked") return { ok: false, message: "Too many wrong codes. Make a new code on a paired device or in the desktop app, then try again." };
  if (res.status === 403) return { ok: false, message: "That code is wrong, used or expired. Codes work once, for 10 minutes." };
  return { ok: false, message: `Pairing failed (the box answered ${res.status}).` };
}

/**
 * Open the browser's file chooser. Call it straight from a tap or click,
 * with no `await` before it: iOS opens a file input only inside the user's
 * gesture. Resolves to null when cancelled.
 */
export function pickFile(accept: string): Promise<File | null> {
  return new Promise((resolve) => {
    const input = document.createElement("input");
    input.type = "file";
    input.accept = accept;
    input.style.display = "none";
    let done = false;
    const finish = (file: File | null) => {
      if (done) return;
      done = true;
      window.removeEventListener("focus", onFocus);
      input.remove();
      resolve(file);
    };
    // Browsers without the `cancel` event: the window gets focus back when
    // the chooser closes; a pick reports `change` shortly after.
    const onFocus = () => setTimeout(() => finish(input.files?.[0] ?? null), 1500);
    input.addEventListener("change", () => finish(input.files?.[0] ?? null));
    input.addEventListener("cancel", () => finish(null));
    if (!("oncancel" in input)) window.addEventListener("focus", onFocus);
    document.body.appendChild(input);
    input.click();
  });
}

export type UploadKind = "ir" | "binaural";
export type UploadSetKind = "room" | "model";

/** Where a browser cannot choose a folder for a stem model. */
export const MODEL_FOLDER_MESSAGE = "Choose a model folder from a computer's browser or the desktop app.";

export interface UploadReply {
  path: string;
  info: IrInfo | null;
}

/** A finished room bundle upload set: its manifest path and label. */
export interface UploadSetReply {
  path: string;
  label: string;
}

/** A finished stem model upload set: the engine's import number. */
export interface ModelSetReply {
  import: number;
}

/**
 * Open the browser's file chooser for a room bundle `.json` manifest and
 * its `.wav` files. Where the browser supports `webkitdirectory` this is a
 * folder chooser; otherwise a multi-file chooser. Resolves to null when
 * cancelled. Call it straight from a click or tap, with no await first.
 */
export function pickRoomBundleFiles(): Promise<File[] | null> {
  return new Promise((resolve, reject) => {
    if (typeof document === "undefined") {
      resolve(null);
      return;
    }
    const input = document.createElement("input");
    input.type = "file";
    input.accept = ".json,.JSON,.wav,.WAV,application/json,audio/wav";
    input.multiple = true;
    const folder = "webkitdirectory" in input;
    if (folder) (input as unknown as { webkitdirectory: boolean }).webkitdirectory = true;
    input.style.display = "none";
    let done = false;
    const finish = (files: File[] | null) => {
      if (done) return;
      done = true;
      try {
        window.removeEventListener?.("focus", onFocus);
      } catch {
        /* no removeEventListener */
      }
      try {
        input.remove();
      } catch {
        /* no remove */
      }
      const list = files && files.length ? files.filter((f) => !f.name.startsWith(".") && /\.(json|wav)$/i.test(f.name)) : [];
      if (list.length === 0) {
        if (files && files.length) {
          reject(new Error("Choose a room bundle folder with its JSON manifest and WAV files."));
        } else resolve(null);
        return;
      }
      if (folder) {
        for (const f of list) {
          const rel = (f as File & { webkitRelativePath?: string }).webkitRelativePath;
          if (rel && rel.split("/").length > 2) {
            reject(new Error("Subfolders are not part of a room bundle. Choose the folder that holds bundle.json and its WAV files."));
            return;
          }
        }
      }
      resolve(list);
    };
    // Browsers without the `cancel` event: the window gets focus back when
    // the chooser closes; a pick reports `change` shortly after.
    const onFocus = () => setTimeout(() => finish(input.files && input.files.length ? Array.from(input.files) : null), 1500);
    input.addEventListener("change", () => finish(input.files && input.files.length ? Array.from(input.files) : null));
    input.addEventListener("cancel", () => finish(null));
    if (!("oncancel" in input)) window.addEventListener("focus", onFocus);
    document.body.appendChild(input);
    input.click();
  });
}

/** Whether this browser can choose a folder (`webkitdirectory`). */
export function supportsModelFolder(): boolean {
  if (typeof document === "undefined") return false;
  try {
    const input = document.createElement("input");
    return "webkitdirectory" in input;
  } catch {
    return false;
  }
}

/** A chosen folder file's path inside the model folder: the folder's own name
 *  is stripped from `webkitRelativePath`; plain names stay as they are. */
function modelRelPath(file: File): string {
  const rel = (file as File & { webkitRelativePath?: string }).webkitRelativePath || file.name;
  const parts = rel.replace(/\\/g, "/").split("/").filter((p) => p.length > 0);
  return parts.length > 1 ? parts.slice(1).join("/") : (parts[0] ?? file.name);
}

export const MODEL_FOLDER_HINT =
  "Choose one Audivane Stems 1.0 tier folder containing model.json, weights.bin and SHA256SUMS. For ONNX, choose the folder containing stems-model.json or independent.json and its graphs.";

/** Only send the three native files or the legacy JSON and ONNX files. */
export function modelFolderFiles(files: File[]): File[] {
  const paths = files.map(modelRelPath);
  if (paths.includes("stems-model.json") || paths.includes("independent.json")) {
    if (paths.includes("model.json") && paths.includes("weights.bin")) throw new Error(MODEL_FOLDER_HINT);
    return files.filter((_, i) => /\.(json|onnx)$/i.test(paths[i]) && !paths[i].split("/").some((p) => p.startsWith(".")));
  }
  const required = ["model.json", "weights.bin", "SHA256SUMS"];
  const native = files.filter((_, i) => required.includes(paths[i]));
  if (native.length !== required.length || !required.every((name) => paths.includes(name))) throw new Error(MODEL_FOLDER_HINT);
  return native;
}

export function pickModelFiles(): Promise<File[] | null> {
  return new Promise((resolve, reject) => {
    if (typeof document === "undefined") {
      resolve(null);
      return;
    }
    const input = document.createElement("input");
    input.type = "file";
    // SHA256SUMS has no extension. Filter after the folder chooser returns.
    input.multiple = true;
    if (!("webkitdirectory" in input)) {
      reject(new Error(MODEL_FOLDER_MESSAGE));
      return;
    }
    (input as unknown as { webkitdirectory: boolean }).webkitdirectory = true;
    input.style.display = "none";
    let done = false;
    const finish = (files: File[] | null) => {
      if (done) return;
      done = true;
      try {
        window.removeEventListener?.("focus", onFocus);
      } catch {
        /* no removeEventListener */
      }
      try {
        input.remove();
      } catch {
        /* no remove */
      }
      if (!files || files.length === 0) {
        resolve(null);
        return;
      }
      try {
        resolve(modelFolderFiles(files));
      } catch (error) {
        reject(error);
      }
    };
    const onFocus = () => setTimeout(() => finish(input.files && input.files.length ? Array.from(input.files) : null), 1500);
    input.addEventListener("change", () => finish(input.files && input.files.length ? Array.from(input.files) : null));
    input.addEventListener("cancel", () => finish(null));
    if (!("oncancel" in input)) window.addEventListener("focus", onFocus);
    document.body.appendChild(input);
    input.click();
  });
}

/** The label shown while uploading a set, for the progress bar. */
async function setLabel(kind: UploadSetKind, files: File[]): Promise<string> {
  if (kind === "room") return bundleLabel(files);
  const rel = (files[0] as File & { webkitRelativePath?: string }).webkitRelativePath;
  if (rel && rel.replace(/\\/g, "/").includes("/")) return rel.split("/")[0];
  return "Stem model";
}

/** The manifest label of a picked room bundle, for the progress bar. */
async function bundleLabel(files: File[]): Promise<string> {
  const manifest = files.find((f) => /\.json$/i.test(f.name));
  if (manifest && manifest.size <= 1 << 20 && typeof manifest.text === "function") {
    try {
      const parsed = JSON.parse(await manifest.text()) as { label?: unknown };
      if (typeof parsed.label === "string" && parsed.label.trim()) return parsed.label.trim();
    } catch {
      /* the server reports a bad manifest */
    }
  }
  const rel = (files[0] as File & { webkitRelativePath?: string }).webkitRelativePath;
  if (rel && rel.includes("/")) return rel.split("/")[0];
  return "Room bundle";
}

function bundleFolder(manifestPath: string): string {
  const cut = Math.max(manifestPath.lastIndexOf("/"), manifestPath.lastIndexOf("\\"));
  return cut > 0 ? manifestPath.slice(0, cut) : manifestPath;
}

function responseError(text: string): string | null {
  try {
    const v = JSON.parse(text) as { error?: unknown };
    if (typeof v.error === "string" && v.error) return v.error;
  } catch {
    /* not JSON */
  }
  return null;
}

function bareUploadSetError(code: string, kind: UploadSetKind): string | null {
  switch (code) {
    case "size":
      return "That file did not match the size the box expected. Try uploading it again.";
    case "content":
      return kind === "model"
        ? MODEL_FOLDER_HINT
        : "The box did not accept that file. Choose a WAV file and try again.";
    case "too_large":
      return kind === "model"
        ? "That file is larger than the box allows for a stem model."
        : "That file is larger than the box allows for a room bundle.";
    case "name":
      return "The box refused that file name. Check the folder and choose it again.";
    case "busy":
      return "The box is busy with this upload. Wait a moment, then try again.";
  }
  return null;
}

function uploadSetErrorText(status: number, message?: string | null, kind: UploadSetKind = "room"): string {
  const code = message?.trim();
  if (code) {
    const bare = bareUploadSetError(code, kind);
    if (bare) return bare;
  }
  switch (status) {
    case 0:
      return "The upload stopped: the box did not answer.";
    case 401:
      return "This device is no longer paired with the box.";
    case 408:
      return "The upload stopped: the box received nothing for 30 seconds. Check the connection and try again.";
    case 507:
      return "The box does not have enough free disk space for that upload.";
    case 200:
      return "The box sent an answer this page does not understand.";
  }
  if (code) return code;
  if (status === 409) {
    return "Another upload from this device is still running. Wait for it to finish, then try again.";
  }
  return `The upload failed (the box answered ${status}).`;
}

function abandonSet(id: string, makeXhr: XhrFactory): void {
  try {
    const xhr = makeXhr();
    xhr.open("DELETE", `/api/upload-set/${encodeURIComponent(id)}`);
    xhr.onload = () => undefined;
    xhr.onerror = () => undefined;
    xhr.onabort = () => undefined;
    xhr.send();
  } catch {
    /* best effort: the box abandons an idle set on its own */
  }
}

interface XhrReply {
  status: number;
  text: string;
}

function xhrJson(
  makeXhr: XhrFactory,
  method: string,
  url: string,
  body?: string,
): { xhr: XMLHttpRequest; promise: Promise<XhrReply> } {
  const xhr = makeXhr();
  let settled = false;
  const done = (fn: () => void) => {
    if (settled) return;
    settled = true;
    fn();
  };
  const promise = new Promise<XhrReply>((resolve, reject) => {
    xhr.open(method, url);
    if (body !== undefined) xhr.setRequestHeader("Content-Type", "application/json");
    xhr.onload = () => done(() => resolve({ status: xhr.status, text: xhr.responseText }));
    xhr.onerror = () => done(() => reject(new UploadError(0, uploadSetErrorText(0))));
    xhr.onabort = () => done(() => resolve({ status: -1, text: "" }));
    xhr.send(body);
  });
  return { xhr, promise };
}

/**
 * Upload a set of files: a room bundle (`room`: flat manifest and WAVs) or a
 * stem model (`model`: native tier or ONNX paths under its folder).
 * Starts the set, sends each file with progress, then finishes it. Resolves
 * to the box's answer (room: manifest path and label; model: import number),
 * or null when cancelled (the set is abandoned). The progress bar names the
 * folder label and counts files and bytes.
 */
export function uploadSet(kind: "room", files: File[], makeXhr?: XhrFactory): Promise<UploadSetReply | null>;
export function uploadSet(kind: "model", files: File[], makeXhr?: XhrFactory): Promise<ModelSetReply | null>;
export async function uploadSet(
  kind: UploadSetKind,
  files: File[],
  makeXhr: XhrFactory = () => new XMLHttpRequest(),
): Promise<UploadSetReply | ModelSetReply | null> {
  if (files.length === 0)
    throw new UploadError(
      400,
      kind === "room"
        ? "Choose a room bundle folder with its JSON manifest and WAV files."
        : MODEL_FOLDER_HINT,
    );
  const total = files.reduce((sum, f) => sum + f.size, 0);
  const label = await setLabel(kind, files);
  const relPath = (f: File) => (kind === "model" ? modelRelPath(f) : f.name);
  let setId: string | null = null;
  let cancelled = false;
  let active: XMLHttpRequest | null = null;
  let loadedBase = 0;
  const clear = () => setWebUi({ upload: null });
  const show = (loaded: number, done: number) =>
    setWebUi({
      upload: {
        name: label,
        loaded,
        total,
        filesDone: done,
        filesTotal: files.length,
        cancel: () => {
          if (cancelled) return;
          cancelled = true;
          active?.abort();
          if (setId) abandonSet(setId, makeXhr);
          clear();
        },
      },
    });
  const abortOnError = () => {
    if (setId) abandonSet(setId, makeXhr);
    clear();
  };
  show(0, 0);
  try {
    const start = xhrJson(
      makeXhr,
      "POST",
      "/api/upload-set",
      JSON.stringify({ kind, files: files.map((f) => ({ path: relPath(f), bytes: f.size })) }),
    );
    active = start.xhr;
    const startReply = await start.promise;
    active = null;
    if (cancelled) {
      clear();
      return null;
    }
    if (startReply.status === -1) {
      clear();
      return null;
    }
    if (startReply.status !== 200) {
      const msg = responseError(startReply.text);
      throw new UploadError(startReply.status, uploadSetErrorText(startReply.status, msg, kind));
    }
    let parsed: { set?: unknown };
    try {
      parsed = JSON.parse(startReply.text) as { set?: unknown };
    } catch {
      throw new UploadError(200, uploadSetErrorText(200, null, kind));
    }
    if (typeof parsed.set !== "string" || !parsed.set) throw new UploadError(200, uploadSetErrorText(200, null, kind));
    setId = parsed.set;
    for (let i = 0; i < files.length; i++) {
      if (cancelled) {
        clear();
        return null;
      }
      const file = files[i];
      const rel = relPath(file);
      const encoded = rel.split("/").map(encodeURIComponent).join("/");
      show(loadedBase, i);
      const reply = await new Promise<XhrReply>((resolve, reject) => {
        const xhr = makeXhr();
        active = xhr;
        let settled = false;
        const done = (fn: () => void) => {
          if (settled) return;
          settled = true;
          active = null;
          fn();
        };
        xhr.open("POST", `/api/upload-set/${encodeURIComponent(setId!)}/${encoded}`);
        xhr.setRequestHeader("Content-Type", "application/octet-stream");
        xhr.upload.onprogress = (e) => {
          if (!cancelled) show(loadedBase + e.loaded, i);
        };
        xhr.onload = () => done(() => resolve({ status: xhr.status, text: xhr.responseText }));
        xhr.onerror = () => done(() => reject(new UploadError(0, uploadSetErrorText(0, null, kind))));
        xhr.onabort = () => done(() => resolve({ status: -1, text: "" }));
        xhr.send(file);
      });
      if (cancelled) {
        clear();
        return null;
      }
      if (reply.status === -1) {
        abandonSet(setId, makeXhr);
        clear();
        return null;
      }
      if (reply.status !== 200) {
        const msg = responseError(reply.text);
        throw new UploadError(reply.status, uploadSetErrorText(reply.status, msg, kind));
      }
      loadedBase += file.size;
      show(loadedBase, i + 1);
    }
    show(total, files.length);
    const fin = xhrJson(makeXhr, "POST", `/api/upload-set/${encodeURIComponent(setId)}/finish`);
    active = fin.xhr;
    const finishReply = await fin.promise;
    active = null;
    if (cancelled) {
      clear();
      return null;
    }
    if (finishReply.status === -1) {
      abandonSet(setId, makeXhr);
      clear();
      return null;
    }
    if (finishReply.status !== 200) {
      const msg = responseError(finishReply.text);
      throw new UploadError(finishReply.status, uploadSetErrorText(finishReply.status, msg, kind));
    }
    let body: Record<string, unknown>;
    try {
      body = JSON.parse(finishReply.text) as Record<string, unknown>;
    } catch {
      throw new UploadError(200, uploadSetErrorText(200, null, kind));
    }
    if (kind === "model") {
      if (typeof body.import !== "number" || !Number.isInteger(body.import) || body.import < 1)
        throw new UploadError(200, uploadSetErrorText(200, null, kind));
      const result: ModelSetReply = { import: body.import };
      clear();
      notifyUploadsChanged();
      return result;
    }
    if (typeof body.path !== "string" || !body.path) throw new UploadError(200, uploadSetErrorText(200, null, kind));
    const result: UploadSetReply = {
      path: body.path,
      label: typeof body.label === "string" ? body.label : label,
    };
    clear();
    // Room rows name the bundle folder, not its bundle.json manifest.
    markUploaded(bundleFolder(result.path));
    notifyUploadsChanged();
    return result;
  } catch (e) {
    abortOnError();
    throw e;
  }
}

export class UploadError extends Error {
  constructor(
    public status: number,
    message: string,
  ) {
    super(message);
    this.name = "UploadError";
  }
}

const CAP_TEXT: Record<UploadKind, string> = { ir: "128 MB", binaural: "256 MB" };
const TYPE_TEXT: Record<UploadKind, string> = { ir: "a WAV file", binaural: "a WAV or SOFA file" };

/** The text for a refused upload. */
export function uploadErrorText(kind: UploadKind, status: number): string {
  switch (status) {
    case 401:
      return "This device is no longer paired with the box.";
    case 408:
      return "The upload stopped: the box received nothing for 30 seconds. Check the connection and try again.";
    case 409:
      return "Another upload from this device is still running. Wait for it to finish, then try again.";
    case 413:
      return `That file is too large for the box. The limit is ${CAP_TEXT[kind]}, and 4 GB for all uploads.`;
    case 415:
      return `The box did not accept that file: it is not ${TYPE_TEXT[kind]}.`;
    case 507:
      return "The box does not have enough free disk space for that file.";
    case 0:
      return "The upload stopped: the box did not answer.";
    default:
      return `The upload failed (the box answered ${status}).`;
  }
}

/** The constructor `upload` uses (tests pass a fake). */
export type XhrFactory = () => XMLHttpRequest;

/**
 * Send a file to the box's uploads folder with `POST /api/upload/<kind>/<name>`,
 * showing its progress. Resolves to the box's path, or null when cancelled.
 */
export function uploadFile(kind: UploadKind, file: File, makeXhr: XhrFactory = () => new XMLHttpRequest()): Promise<UploadReply | null> {
  return new Promise((resolve, reject) => {
    const xhr = makeXhr();
    const clear = () => setWebUi({ upload: null });
    const progress = (loaded: number) => setWebUi({ upload: { name: file.name, loaded, total: file.size, cancel: () => xhr.abort() } });
    xhr.open("POST", `/api/upload/${kind}/${encodeURIComponent(file.name)}`);
    xhr.setRequestHeader("Content-Type", "application/octet-stream");
    xhr.upload.onprogress = (e) => progress(e.loaded);
    xhr.onload = () => {
      clear();
      if (xhr.status === 200) {
        try {
          const body = JSON.parse(xhr.responseText) as UploadReply;
          if (typeof body.path === "string" && body.path) {
            markUploaded(body.path);
            notifyUploadsChanged();
            return resolve({ path: body.path, info: body.info ?? null });
          }
        } catch {
          /* falls through to the error */
        }
        return reject(new UploadError(200, "The box sent an answer this page does not understand."));
      }
      reject(new UploadError(xhr.status, uploadErrorText(kind, xhr.status)));
    };
    xhr.onerror = () => {
      clear();
      reject(new UploadError(0, uploadErrorText(kind, 0)));
    };
    xhr.onabort = () => {
      clear();
      resolve(null);
    };
    progress(0);
    xhr.send(file);
  });
}

/**
 * Copy text without the Clipboard API, which plain HTTP does not offer:
 * a hidden text area and `execCommand("copy")`. False when the browser refused.
 */
export function copyWithTextArea(text: string): boolean {
  if (typeof document === "undefined") return false;
  const area = document.createElement("textarea");
  area.value = text;
  area.setAttribute("readonly", "");
  area.style.position = "fixed";
  area.style.top = "0";
  area.style.left = "0";
  area.style.opacity = "0";
  document.body.appendChild(area);
  const active = document.activeElement as HTMLElement | null;
  try {
    area.select();
    area.setSelectionRange(0, text.length);
    return document.execCommand("copy");
  } catch {
    return false;
  } finally {
    area.remove();
    active?.focus?.();
  }
}

/** The Clipboard API where the page is a secure context, then the text area, then a dialog to copy by hand. */
export async function copyTextWeb(text: string): Promise<void> {
  try {
    if (typeof navigator !== "undefined" && navigator.clipboard && (typeof window === "undefined" || window.isSecureContext)) {
      await navigator.clipboard.writeText(text);
      return;
    }
  } catch {
    /* refused: try the next way */
  }
  if (copyWithTextArea(text)) return;
  setWebUi({ copy: text });
}
