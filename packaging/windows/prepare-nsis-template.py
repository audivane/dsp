# SPDX-License-Identifier: AGPL-3.0-only
"""Insert Audivane's hooks into the pinned Tauri NSIS template."""

import hashlib
from pathlib import Path
import sys

source, output = map(Path, sys.argv[1:])
expected = "d00089d3b1a2c4a30d7b6e098079100cb8f25e980f84d4515aca4597b95e967d"
template = source.read_bytes()
if hashlib.sha256(template).hexdigest() != expected:
    sys.exit("The Tauri NSIS template differs from the audited 2.12.4 source.")

text = template.decode()

def replace(old, new):
    global text
    if text.count(old) != 1:
        sys.exit("Cannot locate the Tauri NSIS template section: " + old.splitlines()[0])
    text = text.replace(old, new)


replace("Unicode true\n", "Target x86-unicode\n")
replace("Function .onInit\n", "Function .onInit\n  !insertmacro AUDIVANE_INSTALLER_INIT\n")
replace("Function un.onInit\n  !insertmacro SetContext\n",
        "Function un.onInit\n  !insertmacro SetContext\n  !insertmacro AUDIVANE_UNINSTALLER_INIT\n")
replace(
    "  ; Upgrading\n  ${ElseIf} $R0 = 1\n",
    "  ; An Audivane NSIS upgrade keeps the old files until driver setup succeeds.\n"
    "  ${ElseIf} $R0 = 1\n"
    "  ${AndIf} $WixMode <> 1\n"
    "    Abort\n"
    "  ${ElseIf} $R0 = 1\n",
)
replace(
    'Section Install\n  SetOutPath $INSTDIR\n\n'
    '  !ifmacrodef NSIS_HOOK_PREINSTALL\n'
    '    !insertmacro NSIS_HOOK_PREINSTALL\n'
    '  !endif\n\n'
    '  !insertmacro CheckIfAppIsRunning "$INSTDIR\\${MAINBINARYNAME}.exe" "${PRODUCTNAME}"\n',
    'Section Install\n'
    '  !insertmacro CheckIfAppIsRunning "$INSTDIR\\${MAINBINARYNAME}.exe" "${PRODUCTNAME}"\n'
    '  !insertmacro NSIS_HOOK_PREINSTALL\n'
    '  SetOutPath $INSTDIR\n',
)
replace(
    'Section Uninstall\n\n'
    '  !ifmacrodef NSIS_HOOK_PREUNINSTALL\n'
    '    !insertmacro NSIS_HOOK_PREUNINSTALL\n'
    '  !endif\n\n'
    '  !insertmacro CheckIfAppIsRunning "$INSTDIR\\${MAINBINARYNAME}.exe" "${PRODUCTNAME}"\n',
    'Section Uninstall\n'
    '  !insertmacro CheckIfAppIsRunning "$INSTDIR\\${MAINBINARYNAME}.exe" "${PRODUCTNAME}"\n'
    '  !insertmacro NSIS_HOOK_PREUNINSTALL\n',
)
# The limited version explains on the finish page how to get the full one.
replace(
    "!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfPassive\n!insertmacro MUI_PAGE_FINISH\n",
    "!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfPassive\n"
    "!define MUI_FINISHPAGE_TEXT_LARGE\n"
    "!define MUI_PAGE_CUSTOMFUNCTION_SHOW AudivaneFinishShow\n"
    "!insertmacro MUI_PAGE_FINISH\n"
    "Function AudivaneFinishShow\n"
    "  ${If} $AudivaneFinish != \"\"\n"
    "    SendMessage $mui.FinishPage.Text ${WM_SETTEXT} 0 \"STR:$AudivaneFinish\"\n"
    "  ${EndIf}\n"
    "FunctionEnd\n",
)
helper = str(output.resolve().parent / "bin" / "audivane-driver-setup.exe")
if '"' in helper or "\n" in helper:
    sys.exit("The NSIS stage path cannot contain quotes or line breaks.")
helper = helper.replace("$", "$$")
payload = (output.parent / "bin" / "audivane-driver-setup.exe").read_bytes()
prefix = (
    f'!define AUDIVANE_HELPER_FILE "{helper}"\n'
    f'!define AUDIVANE_HELPER_SIZE {len(payload)}\n'
    f'!define AUDIVANE_HELPER_HASH "{hashlib.sha256(payload).hexdigest()}"\n'
)
output.write_text(prefix + text)
