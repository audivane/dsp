; Audivane DSP: hooks for Tauri's NSIS installer template
; (bundle.windows.nsis.installerHooks in tauri.installer.json).
;
; The per-user setup is `avdsp setup install|uninstall` (crates/cli/src/setup.rs):
; the bin folder on the user's PATH, the engine's scheduled task, the app's
; start at login, and starting or stopping the engine. Everything runs as the
; user; nothing here needs elevation.
;
; Driver (later): an elevated helper will install the driver package
; (pnputil /add-driver, the root devnode, the control device's local group)
; from POSTINSTALL and remove it from PREUNINSTALL. The per-user steps below
; stay unelevated.

!macro AUDIVANE_SETUP VERB
  ${If} ${FileExists} "$INSTDIR\bin\avdsp.exe"
    Push $0
    nsExec::ExecToLog '"$INSTDIR\bin\avdsp.exe" setup ${VERB}'
    Pop $0
    ${If} $0 != 0
      DetailPrint "avdsp setup ${VERB} reported a problem (exit $0); see the lines above."
    ${EndIf}
    Pop $0
  ${EndIf}
!macroend

; Before the files are copied. An upgrade has already run the old
; uninstaller (which saved the user's choices); a reinstall over the same
; version has not, so stop that install's engine here and save its choices,
; or its files would be in use.
!macro NSIS_HOOK_PREINSTALL
  !insertmacro AUDIVANE_SETUP "uninstall"
!macroend

; After the files are copied: put back the saved choices, or set everything
; up for a first install and start the engine.
!macro NSIS_HOOK_POSTINSTALL
  DetailPrint "Setting up the engine for this user"
  !insertmacro AUDIVANE_SETUP "install"
!macroend

; Before the files are removed: stop the engine and remove what setup added.
!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro AUDIVANE_SETUP "uninstall"
!macroend

; "Delete the application data" ticked: also remove the engine's config,
; presets, state and log. The parent "Audivane" folders go only when empty.
!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $DeleteAppDataCheckboxState = 1
  ${AndIf} $UpdateMode <> 1
    SetShellVarContext current
    RMDir /r "$APPDATA\Audivane\DSP"
    RMDir "$APPDATA\Audivane"
    RMDir /r "$LOCALAPPDATA\Audivane\DSP"
    RMDir "$LOCALAPPDATA\Audivane"
  ${EndIf}
!macroend
