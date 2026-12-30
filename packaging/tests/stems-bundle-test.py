"""Exercise the packaging CLI with tiny, independently pinned fixtures."""

from hashlib import sha256
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
import zipfile


def digest(path):
    return sha256(path.read_bytes()).hexdigest()


def write_sums(root, files):
    sums = root / "SHA256SUMS"
    sums.write_text("".join(f"{digest(root / name)}  {name}\n" for name in files))
    return digest(sums)


class BundleTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.source = self.root / "models"
        self.dest = self.root / "stage"
        self.archive = self.root / "models.zip"
        self.pins = self.root / "stems-bundle.sha256"
        self.script = self.root / "stems-bundle.sh"
        for ext in ("py", "sh"):
            shutil.copy(Path(__file__).resolve().parents[1] / f"stems-bundle.{ext}", self.root)
        self.small = self.source / "small"
        self.medium = self.source / "medium"
        self.quality = self.source / "quality"
        self.make_model(self.small, "R48BZS")
        self.make_model(self.medium, "R48BZ")
        self.pin()

    def make_model(self, folder, arch, tensors=None):
        folder.mkdir(parents=True, exist_ok=True)
        weights = folder / "weights.bin"
        weights.write_bytes(arch.encode())
        if arch == "R48B" and tensors is None:
            tensors = [{"name": name, "shape": [64]} for name in ("a", "b")]
        (folder / "model.json").write_text(json.dumps({
            "version": 2, "architecture": arch, "sha256": digest(weights), "tensors": tensors
        }))
        write_sums(folder, ["model.json", "weights.bin"])

    def pin(self):
        self.pins.write_text("".join(
            f"{digest(folder / 'SHA256SUMS')}  {folder.name}/SHA256SUMS\n"
            for folder in (self.small, self.medium, self.quality) if folder.exists()
        ))

    def invoke(self, *args, override="", ok=True):
        result = subprocess.run([self.script, *args], capture_output=True, text=True,
                                env=dict(os.environ, AUDIVANE_STEMS_BUNDLE_SUMS=override))
        self.assertEqual(result.returncode == 0, ok, result.stderr)
        return result.stdout

    def zip(self, prefix="", extra=None):
        with zipfile.ZipFile(self.archive, "w") as archive:
            for path in sorted(self.source.glob("*/*")):
                archive.write(path, prefix + path.relative_to(self.source).as_posix())
            if extra:
                archive.writestr(extra, b"extra")

    def test_restrictive_build_umask(self):
        old = os.umask(0o077)
        try:
            self.invoke(self.source, self.dest)
        finally:
            os.umask(old)
        for path in [self.dest, *self.dest.rglob("*")]:
            self.assertEqual(path.stat().st_mode & 0o777, 0o755 if path.is_dir() else 0o644)

    def test_directory_and_zip(self):
        pair_id = digest(self.pins)
        self.make_model(self.quality, "R48B")
        self.pin()
        trio_id = digest(self.pins)
        self.assertNotEqual(pair_id, trio_id)
        self.check_bundle(trio_id)
        shutil.rmtree(self.quality)
        self.check_bundle(pair_id)

    def check_bundle(self, identity):
        for prefix in ("", "wrapped/"):
            self.zip(prefix)
            for source in (self.source, self.archive):
                self.assertEqual(self.invoke("--verify", source), identity + "\n")
                self.invoke(source, self.dest)
                def contents(root):
                    return {p.relative_to(root): p.read_bytes() for p in root.rglob("*") if p.is_file()}
                self.assertEqual(contents(self.dest), contents(self.source))

    def test_quality_pin_and_architecture(self):
        self.make_model(self.quality, "R48B")
        override = digest(self.quality / "SHA256SUMS")
        self.invoke("--verify", self.source, override=override, ok=False)
        self.pin()
        self.make_model(self.quality, "R48BZ")
        override = digest(self.quality / "SHA256SUMS")
        self.invoke("--verify", self.source, override=override, ok=False)
        self.pin()
        self.invoke("--verify", self.source, ok=False)

    def test_quality_tensors(self):
        a = {"name": "a", "shape": [64]}
        b = {"name": "b", "shape": [64]}
        for tensors in ([a], [b], [a, b, b], [a, dict(b, shape=[32])]):
            self.make_model(self.quality, "R48B", tensors)
            self.pin()
            self.invoke("--verify", self.source, ok=False)

    def test_incomplete_or_extra_quality_files(self):
        self.make_model(self.quality, "R48B")
        self.pin()
        self.zip(extra="quality/extra")
        self.invoke("--verify", self.archive, ok=False)
        (self.quality / "SHA256SUMS").unlink()
        self.invoke("--verify", self.source, ok=False)
        self.make_model(self.quality, "R48B")
        shutil.rmtree(self.medium)
        self.invoke("--verify", self.source, ok=False)

    def test_invalid_second_slot_preserves_existing_destination(self):
        self.dest.mkdir()
        (self.dest / "original").touch()
        (self.medium / "weights.bin").write_bytes(b"changed")
        self.invoke(self.source, self.dest, ok=False)
        self.assertEqual(list(self.dest.iterdir()), [self.dest / "original"])
        override = write_sums(self.medium, ["model.json", "weights.bin"])
        self.invoke("--verify", self.source, override=override, ok=False)

    def test_slot_pin_and_architecture(self):
        self.make_model(self.small, "R48BZ")
        self.invoke("--verify", self.source, override=digest(self.small / "SHA256SUMS"), ok=False)
        self.pin()
        self.invoke("--verify", self.source, ok=False)

    def test_ambiguous_and_missing(self):
        (self.source / "model.json").touch()
        self.invoke("--verify", self.source, ok=False)
        (self.source / "model.json").unlink()
        shutil.rmtree(self.medium)
        self.invoke("--verify", self.source, override=digest(self.small / "SHA256SUMS"), ok=False)

    def test_unsafe_paths(self):
        for extra in ("../escaped", "/absolute", "other/SHA256SUMS", "qualitty/model.json", "unexpected", "small/../model.json"):
            self.zip(extra=extra)
            self.invoke("--verify", self.archive, ok=False)
        self.medium.rename(self.root / "linked")
        self.medium.symlink_to(self.root / "linked")
        self.invoke("--verify", self.source, ok=False)

    def test_explicit_flat(self):
        self.invoke("--verify", self.small, ok=False)
        pin = digest(self.small / "SHA256SUMS")
        self.assertEqual(self.invoke("--verify", self.small, override=pin), pin + "\n")
        self.invoke(self.small, self.dest, override=pin)
        self.assertEqual(digest(self.dest / "SHA256SUMS"), pin)

    def test_flat_onnx(self):
        files = ["independent.json", "split/split.json", "split/drums.onnx", "split/bass.onnx",
                 "split/vocals.onnx", "split/merge.onnx", "LICENSE-StemgenRT.txt", "partition.onnx"]
        flat = self.root / "onnx"
        (flat / "split").mkdir(parents=True)
        for name in files:
            (flat / name).write_text(name)
        notices = self.root / "notices"
        notices.touch()
        for _ in range(2):
            self.invoke(flat, self.dest, notices, override=write_sums(flat, files))
        self.assertEqual(notices.read_text().count("BUNDLED STEM SEPARATION MODEL"), 1)
        self.assertEqual(digest(flat / "SHA256SUMS"), digest(self.dest / "SHA256SUMS"))


if __name__ == "__main__":
    unittest.main()
