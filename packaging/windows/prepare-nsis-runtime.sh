#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Patch the x86 Unicode NSIS runtime used by the Windows setup and uninstaller.
set -euo pipefail
: "${NSISDIR:?Set NSISDIR to a writable copy of the NSIS 3.13 data directory}"

if [[ $(makensis -VERSION) != v3.13* ]]; then
  echo 'Use MakeNSIS 3.13 and its matching data directory.' >&2
  exit 1
fi

data=$(realpath "$NSISDIR")
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
curl --fail --silent --show-error --location \
  https://codeload.github.com/NSIS-Dev/nsis/tar.gz/refs/tags/v313 -o "$scratch/nsis.tar.gz"
(
  cd "$scratch"
  printf '%s\n' 'fa78402fb4c8f83f203f527fee5f798a3891830ab62bea6ad2bf74b400bc95f1  nsis.tar.gz' |
    sha256sum --check --quiet
  tar xzf nsis.tar.gz --strip-components=1

  python3 - <<'PY'
from pathlib import Path

main = Path("Source/exehead/Main.c")
source = main.read_text()
old = "  GetTempPath(NSIS_MAX_STRLEN, state_temp_dir);\n  if (!ValidateTempDir())"
new = """  if (UserIsAdminGrpMember())
  {
    // Set the internal $TEMP before extracting the uninstaller or any plugin.
    // Normal users cannot replace children of the Program Files directory.
    HKEY key;
    DWORD bytes = sizeof(TCHAR) * NSIS_MAX_STRLEN, type = 0;
    LONG status = RegOpenKeyEx(HKEY_LOCAL_MACHINE,
        _T("SOFTWARE\\\\Microsoft\\\\Windows\\\\CurrentVersion"),
        0, KEY_QUERY_VALUE | KEY_WOW64_64KEY, &key);
    if (status == ERROR_SUCCESS)
    {
      status = RegQueryValueEx(key, _T("ProgramFilesDir"), NULL, &type,
          (LPBYTE) state_temp_dir, &bytes);
      RegCloseKey(key);
    }
    if (status != ERROR_SUCCESS || type != REG_SZ)
    {
      ret = 2;
      goto end;
    }
  }
  else
  {
    GetTempPath(NSIS_MAX_STRLEN, state_temp_dir);
  }
  if (!ValidateTempDir())"""
assert source.count(old) == 1
source = source.replace(old, new)
fallback = "  if (!ValidateTempDir())\n  {\n    GetWindowsDirectory"
checked = "  if (!ValidateTempDir())\n  {\n    if (UserIsAdminGrpMember()) { ret = 2; goto end; }\n    GetWindowsDirectory"
assert source.count(fallback) == 1
main.write_text(source.replace(fallback, checked))
util = Path("Source/exehead/util.c")
source = util.read_text()
old = "SECURITY_DESCRIPTOR sd = { 1, 0, SE_DACL_PRESENT, admingrpsid"
new = "SECURITY_DESCRIPTOR sd = { 1, 0, SE_DACL_PRESENT | SE_DACL_PROTECTED, admingrpsid"
assert source.count(old) == 1
util.write_text(source.replace(old, new))
PY
  scons -Q -j "${AUDIVANE_CPUS:-2}" UNICODE=yes SKIPSTUBS=zlib,bzip2 \
    SKIPPLUGINS=all SKIPUTILS=all SKIPMISC=all stubs makensis
  stub=$(find build -path '*/stub_lzma_solid-x86-unicode/stub_lzma.exe' -print -quit)
  compiler=$(find build -type f -name makensis -print -quit)
  [ -n "$stub" ] && [ -n "$compiler" ]
  install -m 0755 "$compiler" "$data/audivane-makensis"
  install -m 0644 "$stub" "$data/Stubs/lzma_solid-x86-unicode"
)
(cd "$data" && sha256sum Stubs/lzma_solid-x86-unicode audivane-makensis > audivane-runtime.sha256)
