"""Verify package inputs before publishing any files into the staged tree."""

import argparse
from contextlib import ExitStack
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import shutil
import stat
import tempfile
import zipfile

SLOTS = {"small": "R48BZS", "medium": "R48BZ", "quality": "R48B"}
NATIVE = ("model.json", "weights.bin")
LICENSE = "LICENSE-StemgenRT.txt"
ONNX = ("independent.json", "split/split.json", "split/drums.onnx", "split/bass.onnx",
        "split/vocals.onnx", "split/merge.onnx", LICENSE)
PINS = Path(__file__).with_suffix(".sha256")


def safe_path(name):
    if (not name or any(part in ("", ".", "..") for part in name.split("/"))
            or re.search(r"[\\:\x00-\x1f]", name)):
        raise ValueError(f"unsafe path {name!r}")


def checksums(data):
    entries = {}
    for line in data.decode("utf-8").splitlines():
        match = re.fullmatch(r"([0-9a-f]{64}) [ *](.+)", line)
        if not match:
            raise ValueError("malformed SHA256SUMS entry")
        digest, name = match.groups()
        safe_path(name)
        if name in entries:
            raise ValueError(f"duplicate checksum for {name}")
        entries[name] = digest
    return entries


def source_files(source, stack):
    # Index the archive without extracting it. Only open fixed package paths.
    names = set()
    if source.is_symlink() or not (source.is_dir() or source.is_file()):
        raise ValueError(f"unsafe or missing source {source}")
    if source.is_dir():
        for path in source.rglob("*"):
            if path.is_symlink() or not (path.is_dir() or path.is_file()):
                raise ValueError(f"unsafe source entry {path}")
            names.add(path.relative_to(source).as_posix())
        def open_file(name):
            return (source / name).open("rb")
    else:
        archive = stack.enter_context(zipfile.ZipFile(source))
        for entry in archive.infolist():
            name = entry.filename.removesuffix("/")
            safe_path(name)
            kind = stat.S_IFMT(entry.external_attr >> 16)
            expected = stat.S_IFDIR if entry.is_dir() else stat.S_IFREG
            if entry.orig_filename != entry.filename or kind not in (0, expected) or name in names:
                raise ValueError(f"unsafe or duplicate ZIP entry {name!r}")
            names.add(name)
        prefix = ""
        # A ZIP can wrap the entire bundle in one folder.
        roots = {name.split("/")[0] for name in names}
        if len(roots) == 1 and not roots.intersection(SLOTS):
            prefix = roots.pop() + "/"
            names = {name[len(prefix):] for name in names if name.startswith(prefix)}
        def open_file(name):
            return archive.open(prefix + name)
    return names, open_file


def verify(source, stage):
    with ExitStack() as stack:
        names, open_file = source_files(source, stack)
        roots = {name.split("/")[0] for name in names}
        sums = {name for name in names if name.split("/")[-1] == "SHA256SUMS"}
        if roots.intersection(SLOTS):
            slots = ("small", "medium", "quality") if "quality" in roots else ("small", "medium")
            lists = [f"{slot}/SHA256SUMS" for slot in slots]
            if roots != set(slots) or sums != set(lists):
                raise ValueError("expected small and medium bundles with optional quality")
            pins = checksums(PINS.read_bytes())
            for slot in slots:
                prefix = slot + "/"
                if {name[len(prefix):] for name in names if name.startswith(prefix)} != {*NATIVE, "SHA256SUMS"}:
                    raise ValueError(f"unexpected or missing files in {slot}")
                if prefix + "SHA256SUMS" not in pins:
                    raise ValueError(f"missing pin for {slot}")
                verify_model(open_file, stage, prefix, pins[prefix + "SHA256SUMS"], SLOTS[slot])
            # Include only shipped slots, in canonical order, so the pair keeps its identity.
            identity = "".join(f"{pins[name]}  {name}\n" for name in lists)
            return sha256(identity.encode()).hexdigest()
        override = os.getenv("AUDIVANE_STEMS_BUNDLE_SUMS")
        if sums != {"SHA256SUMS"} or not override:
            raise ValueError("expected R48 models or flat bundle with AUDIVANE_STEMS_BUNDLE_SUMS")
        if names.intersection(NATIVE) and names.intersection(ONNX):
            raise ValueError("ambiguous native and ONNX bundle")
        verify_model(open_file, stage, "", override, None)
        return override


def verify_model(open_file, stage, prefix, pin, architecture):
    with open_file(prefix + "SHA256SUMS") as stream:
        data = stream.read(1024 * 1024)
        if stream.read(1):
            raise ValueError("oversized SHA256SUMS")
    if sha256(data).hexdigest() != pin:
        raise ValueError(f"{prefix}SHA256SUMS does not match pin")
    entries = checksums(data)
    if architecture and set(entries) != set(NATIVE):
        raise ValueError(f"unexpected or missing checksums in {prefix}SHA256SUMS")
    if architecture or entries.keys() & set(NATIVE):
        if entries.keys() & set(ONNX):
            raise ValueError("ambiguous native and ONNX bundle")
        files = NATIVE
    else:
        files = ONNX + (("partition.onnx",) if "partition.onnx" in entries else ())

    for name in files:
        if name not in entries:
            raise ValueError(f"missing checksum for {prefix}{name}")
        digest = sha256()
        manifest = bytearray() if architecture and name == "model.json" else None
        with ExitStack() as stack:
            stream = stack.enter_context(open_file(prefix + name))
            if stage:
                dest = stage / prefix / name
                dest.parent.mkdir(parents=True, exist_ok=True)
                output = stack.enter_context(dest.open("wb"))
            while chunk := stream.read(1024 * 1024):
                digest.update(chunk)
                if manifest is not None:
                    if len(manifest) + len(chunk) > 1024 * 1024:
                        raise ValueError("oversized model.json")
                    manifest.extend(chunk)
                if stage:
                    output.write(chunk)
        if digest.hexdigest() != entries[name]:
            raise ValueError(f"checksum mismatch for {prefix}{name}")
        if manifest is not None:
            model = json.loads(manifest)
            if (not isinstance(model, dict) or model.get("version") != 2 or model.get("architecture") != architecture
                    or model.get("sha256") != entries.get("weights.bin")):
                raise ValueError(f"{prefix}model.json must describe the {architecture} weights")
            if architecture == "R48B":
                tensors = model.get("tensors")
                if not isinstance(tensors, list) or any(not isinstance(t, dict) for t in tensors):
                    raise ValueError("expected R48B tensor list")
                for tensor_name in ("a", "b"):
                    if [t.get("shape") for t in tensors if t.get("name") == tensor_name] != [[64]]:
                        raise ValueError(f"expected one R48B tensor {tensor_name} of shape [64]")
    if stage:
        lines = "".join(f"{entries[name]}  {name}\n" for name in files)
        (stage / prefix / "SHA256SUMS").write_text(lines, encoding="utf-8")


def add_notice(notices, license_file):
    marker = "BUNDLED STEM SEPARATION MODEL"
    if marker not in notices.read_text(encoding="utf-8"):
        with notices.open("a", encoding="utf-8") as stream:
            rule = "=" * 78
            stream.write(f"\n{rule}\n{marker}\n{rule}\n\n")
            stream.write("The bundled stem separation model (stems/) uses the StemgenRT architecture,\n"
                         "distributed under the following license:\n\n")
            stream.write(license_file.read_text(encoding="utf-8"))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--verify", action="store_true")
    parser.add_argument("source", type=Path)
    parser.add_argument("dest", type=Path, nargs="?")
    parser.add_argument("notices", type=Path, nargs="?")
    args = parser.parse_args()
    if args.verify:
        if args.dest:
            parser.error("--verify takes only a source")
        print(verify(args.source, None))
        return
    dest = args.dest
    if not dest:
        parser.error("missing destination")
    source = args.source.resolve()
    target = dest.resolve()
    if (dest.is_symlink() or source.is_relative_to(target) or Path.cwd().is_relative_to(target)
            or (source.is_dir() and target.is_relative_to(source))):
        raise ValueError(f"unsafe destination {dest}")
    dest.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=dest.parent) as temp:
        stage = Path(temp) / "stems"
        identity = verify(args.source, stage)
        # The installer runs as root, but the engine reads these as the
        # desktop user. Set package modes independently of the build umask.
        stage.chmod(0o755)
        for path in stage.rglob("*"):
            path.chmod(0o755 if path.is_dir() else 0o644)
        if args.notices and (stage / LICENSE).exists():
            add_notice(args.notices, stage / LICENSE)
        if dest.exists():
            shutil.rmtree(dest)
        stage.rename(dest)
    print(f"stems bundle: verified {identity} in {dest}")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, zipfile.BadZipFile, RuntimeError) as error:
        raise SystemExit(f"error: stems bundle: {error}") from None
