import { expect, it } from "vitest";
import { MODEL_FOLDER_HINT, modelFolderFiles } from "./webHttp";

function folder(...paths: string[]): File[] {
  return paths.map((path) => ({ name: path.split("/").at(-1), webkitRelativePath: `Small/${path}` }) as File);
}

it("only uploads the three native tier files", () => {
  const tier = folder("model.json", "weights.bin", "SHA256SUMS");
  expect(modelFolderFiles([...tier, ...folder("other.bin", "private.json", ".cache/weights.bin", "foo.onnx")])).toEqual(tier);
});

it("requires exact native root names and a single tier", () => {
  for (const paths of [
    ["model.json", "weights.bin"],
    ["Model.json", "weights.bin", "SHA256SUMS"],
    ["model.json", "other.bin", "SHA256SUMS"],
    ["model.json", "weights.bin", "sha256sums"],
    ["model.json", "tier/weights.bin", "SHA256SUMS"],
    ["small/model.json", "small/weights.bin", "small/SHA256SUMS"],
    ["model.json", "weights.bin", "SHA256SUMS", "independent.json"],
  ]) {
    expect(() => modelFolderFiles(folder(...paths))).toThrow(MODEL_FOLDER_HINT);
  }
});

it.each(["independent.json", "stems-model.json"])("keeps nested ONNX files for %s", (manifest) => {
  const model = folder(manifest, "split/info.json", "split/model.ONNX");
  expect(modelFolderFiles([...model, ...folder(".hidden/a.json", "SHA256SUMS", "other.bin")])).toEqual(model);
});
