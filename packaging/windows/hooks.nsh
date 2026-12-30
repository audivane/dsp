; Windows driver setup finishes before Tauri replaces any application files.
Var AudivaneHelper
Var AudivaneRequest
Var AudivaneRoutes
Var AudivaneResume
Var AudivaneContinuation
Var AudivaneQuiet
Var AudivaneResult
Var AudivaneLockCount
Var AudivaneLocks
Var AudivaneNote
Var AudivaneTier
Var AudivaneFinish

; Saved when a limited install removes the driver; a later full install
; restores these Audivane routes where the user has not changed them.
!define AUDIVANE_ROUTE_INTENT "$LOCALAPPDATA\Audivane\DSP\route-intent.xml"

; The signed setup and uninstaller can each carry the same helper payload.
!macro AUDIVANE_EXTRACT_HELPER
  InitPluginsDir
  SetOutPath "$PLUGINSDIR"
  File "/oname=audivane-driver-setup.exe" "${AUDIVANE_HELPER_FILE}"
  StrCpy $AudivaneHelper "$PLUGINSDIR\audivane-driver-setup.exe"
!macroend

!macro AUDIVANE_USE_DESKTOP_ACCOUNT EXE
  nsExec::ExecToStack '"$AudivaneHelper" desktop-account'
  Pop $AudivaneResult
  Pop $0
  ${If} $AudivaneResult = 10
    ${GetOptions} $CMDLINE "/AUDIVANE-USER" $0
    ${IfNot} ${Errors}
      MessageBox MB_ICONSTOP "Start Audivane setup from the intended Windows account." /SD IDOK
      SetErrorLevel 1
      Quit
    ${EndIf}
    ${GetParameters} $0
    nsis_tauri_utils::RunAsUser "${EXE}" '/AUDIVANE-USER $0'
    Pop $0
    ${If} $0 != 0
      MessageBox MB_ICONSTOP "Audivane could not start setup in the desktop account." /SD IDOK
      SetErrorLevel 1
    ${EndIf}
    Quit
  ${ElseIf} $AudivaneResult != 0
    MessageBox MB_ICONSTOP "Audivane could not check the installer account." /SD IDOK
    SetErrorLevel 1
    Quit
  ${EndIf}
!macroend

!macro AUDIVANE_INSTALLER_INIT
  !insertmacro AUDIVANE_EXTRACT_HELPER
  !insertmacro AUDIVANE_USE_DESKTOP_ACCOUNT "$EXEPATH"
  ${GetOptions} $CMDLINE "/AUDIVANE-RESUME=" $AudivaneResume
  ${If} ${Errors}
    StrCpy $AudivaneResume ""
  ${Else}
    nsExec::ExecToStack '"$AudivaneHelper" validate-request "$AudivaneResume"'
    Pop $AudivaneResult
    Pop $AudivaneResume
    ${If} $AudivaneResult != 0
      SetErrorLevel 1
      Quit
    ${EndIf}
  ${EndIf}
  ; Setup picks the tier before the administrator prompt and before the
  ; engine stops: "full" (test driver, Test Mode on), "full-release"
  ; (Microsoft-signed driver) or "limited" (no driver: Test Mode off, or
  ; /TIER=limited). Setup never changes Test Mode. A resumed install is full.
  StrCpy $AudivaneNote ""
  StrCpy $AudivaneTier "full"
  StrCpy $AudivaneFinish ""
  ${If} $AudivaneResume == ""
    StrCpy $1 ""
    ${GetOptions} $CMDLINE "/TIER=" $0
    ${IfNot} ${Errors}
      ${If} $0 == "limited"
        StrCpy $1 "limited"
      ${ElseIf} $0 != "full"
        MessageBox MB_ICONSTOP "Unknown /TIER value. Use /TIER=limited for Player mode, or leave it out." /SD IDOK
        SetErrorLevel 1
        Quit
      ${EndIf}
    ${EndIf}
    StrCpy $3 $1
    nsExec::ExecToStack '"$AudivaneHelper" preflight $1'
    Pop $AudivaneResult
    Pop $AudivaneNote
    ${If} $AudivaneResult != 0
      MessageBox MB_ICONSTOP "Audivane could not check the driver requirements." /SD IDOK
      SetErrorLevel 1
      Quit
    ${EndIf}
    ; The first line is the tier; the rest is a note for the log.
    StrCpy $0 $AudivaneNote 12
    StrCpy $1 $AudivaneNote 7
    StrCpy $2 $AudivaneNote 4
    ${If} $0 == "full-release"
      StrCpy $AudivaneTier "full-release"
      StrCpy $AudivaneNote $AudivaneNote "" 14
    ${ElseIf} $1 == "limited"
      StrCpy $AudivaneTier "limited"
      StrCpy $AudivaneNote $AudivaneNote "" 9
      ${If} $3 == "limited"
        StrCpy $AudivaneFinish "Audivane DSP is installed in Player mode, as /TIER=limited asked. In a 64-bit player, choose Audivane DSP or Audivane Direct as the output. Windows sounds and other apps keep using your normal Windows output.$\r$\n$\r$\nIn the Audivane DSP app, choose your DAC. Run this setup again without /TIER=limited for System-wide mode."
      ${Else}
        StrCpy $AudivaneFinish "Audivane DSP is installed in Player mode. In a 64-bit player, choose Audivane DSP or Audivane Direct as the output. Windows sounds and other apps keep using your normal Windows output.$\r$\n$\r$\nIn the Audivane DSP app, choose your DAC. Optional System-wide mode adds Windows sound outputs and per-app routing. In this build it needs Windows Test Mode; the installation details list the steps."
      ${EndIf}
    ${ElseIf} $2 == "full"
      StrCpy $AudivaneNote $AudivaneNote "" 6
    ${Else}
      MessageBox MB_ICONSTOP "Audivane could not check the driver requirements." /SD IDOK
      SetErrorLevel 1
      Quit
    ${EndIf}
  ${EndIf}
!macroend

; One installer log line per line of the preflight note.
!macro AUDIVANE_PRINT_NOTE
  StrCpy $R1 ""
  StrCpy $R2 0
  ${Do}
    StrCpy $R3 $AudivaneNote 1 $R2
    ${If} $R3 == ""
    ${OrIf} $R3 == "$\n"
      ${If} $R1 != ""
        DetailPrint "$R1"
      ${EndIf}
      StrCpy $R1 ""
      ${If} $R3 == ""
        ${ExitDo}
      ${EndIf}
    ${ElseIf} $R3 != "$\r"
      StrCpy $R1 "$R1$R3"
    ${EndIf}
    IntOp $R2 $R2 + 1
  ${Loop}
!macroend

!macro AUDIVANE_UNINSTALLER_INIT
  !insertmacro AUDIVANE_EXTRACT_HELPER
  !insertmacro AUDIVANE_USE_DESKTOP_ACCOUNT "$INSTDIR\uninstall.exe"
!macroend

; The web gateway's task (`avdsp web setup` registers it, the installer
; never creates one): "stop" ends its supervisor and gateway before files
; are replaced, "start" re-registers and runs it again only if its task
; exists (including an old task that ran audivane-web.exe directly),
; "remove" deletes the task and the firewall rule on a real uninstall (one
; administrator prompt when the rule is there). Only an install that shipped
; the gateway has these verbs.
!macro AUDIVANE_WEB STEP
  ${If} ${FileExists} "$INSTDIR\bin\audivane-web.exe"
  ${AndIf} ${FileExists} "$INSTDIR\bin\avdsp.exe"
    nsExec::ExecToLog '"$INSTDIR\bin\avdsp.exe" web installer ${STEP}'
    Pop $0
    ${If} $0 != 0
      DetailPrint "avdsp web installer ${STEP} reported a problem (exit $0)."
    ${EndIf}
  ${EndIf}
!macroend

; The engine's per-user setup, with the web gateway around it: stopped
; before the engine, started after it.
!macro AUDIVANE_SETUP VERB
  !if "${VERB}" == "uninstall"
    !insertmacro AUDIVANE_WEB "stop"
  !endif
  ${If} ${FileExists} "$INSTDIR\bin\avdsp.exe"
    nsExec::ExecToLog '"$AudivaneHelper" user-setup "$INSTDIR\bin\avdsp.exe" ${VERB}'
    Pop $0
    ${If} $0 != 0
      DetailPrint "avdsp setup ${VERB} reported a problem (exit $0)."
    ${EndIf}
  ${EndIf}
  !if "${VERB}" == "install"
    !insertmacro AUDIVANE_WEB "start"
  !endif
!macroend

; Sets $AudivaneResult to 4003 when the engine, its supervisor or the web
; gateway still runs from the install folder after "avdsp setup uninstall"
; (for example when
; Windows Security quarantined avdsp.exe, so nothing could stop them).
; Windows cannot replace a running program file, and setup would otherwise
; leave the old engine in place and still report success. A running image
; refuses write access; a stopping process gets up to 10 s.
!macro AUDIVANE_ENGINE_STOPPED
  Push $R4
  Push $R5
  Push $R6
  ${For} $R4 1 50
    StrCpy $R5 ""
    ${If} ${FileExists} "$INSTDIR\bin\audivane-dsp.exe"
      System::Call 'kernel32::CreateFileW(w "$INSTDIR\bin\audivane-dsp.exe", i 0x40000000, i 0, p 0, i 3, i 0x80, p 0) p.r16'
      ${If} $R6 = -1
        StrCpy $R5 "audivane-dsp.exe"
      ${Else}
        System::Call 'kernel32::CloseHandle(p r16)'
      ${EndIf}
    ${EndIf}
    ${If} ${FileExists} "$INSTDIR\bin\audivane-dsp-supervisor.exe"
      System::Call 'kernel32::CreateFileW(w "$INSTDIR\bin\audivane-dsp-supervisor.exe", i 0x40000000, i 0, p 0, i 3, i 0x80, p 0) p.r16'
      ${If} $R6 = -1
        StrCpy $R5 "audivane-dsp-supervisor.exe"
      ${Else}
        System::Call 'kernel32::CloseHandle(p r16)'
      ${EndIf}
    ${EndIf}
    ${If} ${FileExists} "$INSTDIR\bin\audivane-web.exe"
      System::Call 'kernel32::CreateFileW(w "$INSTDIR\bin\audivane-web.exe", i 0x40000000, i 0, p 0, i 3, i 0x80, p 0) p.r16'
      ${If} $R6 = -1
        StrCpy $R5 "audivane-web.exe"
      ${Else}
        System::Call 'kernel32::CloseHandle(p r16)'
      ${EndIf}
    ${EndIf}
    ${If} $R5 == ""
      ${Break}
    ${EndIf}
    Sleep 200
  ${Next}
  ${If} $R5 != ""
    DetailPrint "The Audivane engine still runs ($R5 is in use), so setup cannot replace it."
    StrCpy $AudivaneResult 4003
  ${EndIf}
  Pop $R6
  Pop $R5
  Pop $R4
!macroend

!macro AUDIVANE_PIN_DIRECTORIES
  StrCpy $AudivaneLockCount 0
  StrCpy $AudivaneLocks ""
  StrCpy $R9 "$PLUGINSDIR"
  Push ""
  ; Stack the path from the leaf to the drive root.
  ${DoWhile} $R9 != ""
    ${GetParent} "$R9" $R8
    ${If} $R8 != ""
      Push "$R9"
    ${EndIf}
    StrCpy $R9 "$R8"
  ${Loop}

  ; Lock top down. Ancestors cannot be replaced while CreateProcess and
  ; ShellExecute resolve the verified helper's path.
  StrCpy $R6 1
  ${Do}
    Pop $R9
    ${If} $R9 == ""
      ${ExitDo}
    ${EndIf}
    ${If} $R6 = 1
      System::Call 'kernel32::CreateFileW(w r19, i 0x80, i 1, p 0, i 3, i 0x02200000, p 0) p.r11'
      ${If} $R1 = -1
        StrCpy $R6 0
      ${Else}
        ${If} $AudivaneLocks == ""
          StrCpy $AudivaneLocks "$R1"
        ${Else}
          StrCpy $AudivaneLocks "$AudivaneLocks|$R1"
        ${EndIf}
        IntOp $AudivaneLockCount $AudivaneLockCount + 1
        System::Call 'kernel32::GetFileAttributesW(w r19) i.r12'
        IntOp $R2 $R2 & 0x400
        ${If} $R2 != 0
          StrCpy $R6 0
        ${EndIf}
      ${EndIf}
    ${EndIf}
  ${Loop}
!macroend

!macro AUDIVANE_UNPIN_DIRECTORIES
  ${For} $R0 1 $AudivaneLockCount
    ${WordFind} "$AudivaneLocks" "|" "+$R0" $R1
    System::Call 'kernel32::CloseHandle(p r11)'
  ${Next}
!macroend

!macro AUDIVANE_PIN_HELPER
  ; Deny write and delete before checking the exact packaged image.
  StrCpy $5 ""
  System::Call 'kernel32::CreateFileW(w "$AudivaneHelper", i 0x80000000, i 1, p 0, i 3, i 0x80, p 0) p.r6'
  ${If} $6 != -1
    System::Call 'kernel32::GetFileSize(p r6, p 0) i.r7'
    ${If} $7 = ${AUDIVANE_HELPER_SIZE}
      System::Alloc $7
      Pop $8
      System::Alloc 32
      Pop $9
      ${If} $8 <> 0
      ${AndIf} $9 <> 0
        System::Call 'kernel32::ReadFile(p r6, p r8, i r7, *i .r3, p 0) i.r4'
        ${If} $4 <> 0
        ${AndIf} $3 = $7
          System::Call 'crypt32::CryptHashCertificate2(w "SHA256", i 0, p 0, p r8, i r7, p r9, *i 32) i.r4'
          ${If} $4 <> 0
            System::Call 'crypt32::CryptBinaryToStringW(p r9, i 32, i 0x4000000c, w .r5, *i 65) i.r4'
          ${EndIf}
        ${EndIf}
      ${EndIf}
      System::Free $8
      System::Free $9
    ${EndIf}
  ${EndIf}
!macroend

!macro AUDIVANE_LAUNCH VERB
  StrCpy $AudivaneQuiet ""
  IfSilent 0 +2
  StrCpy $AudivaneQuiet "quiet"
  nsExec::ExecToStack '"$AudivaneHelper" request'
  Pop $AudivaneResult
  Pop $AudivaneRequest
  ${If} $AudivaneResult = 0
    StrCpy $5 ""
    StrCpy $6 -1
    !insertmacro AUDIVANE_PIN_DIRECTORIES
    ${If} $R6 = 1
      !insertmacro AUDIVANE_PIN_HELPER
    ${EndIf}
    ${If} $5 == "${AUDIVANE_HELPER_HASH}"
      nsExec::ExecToLog '"$AudivaneHelper" launch ${VERB} $AudivaneRequest $AudivaneQuiet'
      Pop $AudivaneResult
    ${Else}
      DetailPrint "The Audivane driver helper does not match the installer."
      StrCpy $AudivaneResult 1
    ${EndIf}
    ${If} $6 != -1
      System::Call 'kernel32::CloseHandle(p r6)'
    ${EndIf}
    !insertmacro AUDIVANE_UNPIN_DIRECTORIES
  ${EndIf}
!macroend

!macro AUDIVANE_RESTORE_ROUTES
  ${If} ${FileExists} "$AudivaneRoutes"
    nsExec::ExecToLog '"$AudivaneHelper" user-routes restore "$AudivaneRoutes"'
    Pop $0
    ${If} $0 != 0
      MessageBox MB_ICONEXCLAMATION "Windows could not restore every Audivane audio route. See installer details." /SD IDOK
    ${EndIf}
  ${EndIf}
!macroend

!macro AUDIVANE_DRIVER_ERROR
  ${If} $AudivaneResult = 1223
    MessageBox MB_ICONSTOP "Audivane setup was cancelled at the administrator prompt." /SD IDOK
  ${ElseIf} $AudivaneResult = 4003
    MessageBox MB_ICONSTOP "Audivane setup could not stop the running Audivane engine, so it cannot replace its files. Setup stopped before replacing application files.$\r$\n$\r$\nIn Task Manager, end audivane-dsp.exe, audivane-dsp-supervisor.exe and audivane-web.exe, then run setup again. If Microsoft Defender quarantined or blocked an Audivane file, do not run setup again: report it on the Audivane DSP GitHub issues page with the Protection history entry." /SD IDOK
  ${ElseIf} $AudivaneTier == "limited"
    MessageBox MB_ICONSTOP "Audivane setup could not set up the Audivane DSP and Audivane Direct player outputs for Player mode. Setup stopped before replacing application files." /SD IDOK
  ${ElseIf} $AudivaneResult = 4001
    MessageBox MB_ICONSTOP "Windows Test Mode was turned off during setup, and System-wide mode in this Audivane build needs it for its test-signed audio driver. Run setup again to install Player mode, or turn Test Mode on and restart first. Setup stopped before replacing application files." /SD IDOK
  ${ElseIf} $AudivaneResult = 4002
    MessageBox MB_ICONSTOP "Windows does not trust the Audivane driver catalog. Setup stopped before replacing application files." /SD IDOK
  ${Else}
    MessageBox MB_ICONSTOP "The Audivane driver step failed. Audivane setup stopped before replacing application files." /SD IDOK
  ${EndIf}
  SetErrorLevel 1
  Abort
!macroend

!macro AUDIVANE_KEEP_CHOICES
  ${If} ${FileExists} "$LOCALAPPDATA\Audivane\DSP\install-choices.txt"
    CopyFiles /SILENT "$LOCALAPPDATA\Audivane\DSP\install-choices.txt" "$AudivaneContinuation\choices.txt"
  ${EndIf}
!macroend

!macro AUDIVANE_RESTORE_CHOICES
  ${If} ${FileExists} "$AudivaneContinuation\choices.txt"
    CopyFiles /SILENT "$AudivaneContinuation\choices.txt" "$LOCALAPPDATA\Audivane\DSP\install-choices.txt"
  ${EndIf}
!macroend

!macro AUDIVANE_CLEAN_CONTINUATION
  Delete "$AudivaneContinuation\choices.txt"
  Delete /REBOOTOK "$AudivaneContinuation\setup.exe"
  Delete "$AudivaneRoutes"
  RMDir /REBOOTOK "$AudivaneContinuation"
  RMDir "$LOCALAPPDATA\AudivaneDriverSetup"
!macroend

; The limited version installs no driver and registers the player outputs
; ("Audivane DSP", "Audivane Direct") in one elevated step. Over a full
; install that step also removes the driver, after the engine gave its routes
; back, and setup keeps the Audivane routes for a later full install. The
; full version registers the player outputs too (with the driver).
!macro AUDIVANE_LIMITED
  nsExec::ExecToStack '"$AudivaneHelper" driver-present'
  Pop $R7
  Pop $1
  ${If} $R7 = 3
    DetailPrint "Windows finishes removing the Audivane audio driver at the next restart."
  ${ElseIf} $R7 != 2
    DetailPrint "Removing the Audivane audio driver (Player mode)"
  ${EndIf}
  DetailPrint "Setting up the Audivane DSP and Audivane Direct player outputs"
  !insertmacro AUDIVANE_LAUNCH "limited"
  ${If} $AudivaneResult = 0
  ${OrIf} $AudivaneResult = 3010
    ${If} $R7 != 2
    ${AndIf} $R7 != 3
      nsExec::ExecToLog '"$AudivaneHelper" user-routes save-intent "$AudivaneRoutes" "${AUDIVANE_ROUTE_INTENT}"'
      Pop $0
      ${If} $0 != 0
        DetailPrint "Audivane could not keep its audio routes for a later System-wide install."
      ${EndIf}
    ${EndIf}
    ${If} $AudivaneResult = 3010
      DetailPrint "Restart Windows to finish removing the Audivane audio driver."
      MessageBox MB_ICONINFORMATION "Restart Windows to finish removing the Audivane driver." /SD IDOK
    ${EndIf}
    StrCpy $AudivaneResult 0
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREINSTALL
  ReadRegStr $0 HKCU "${MANUPRODUCTKEY}" ""
  ${If} $0 != ""
  ${AndIf} $0 != $INSTDIR
    MessageBox MB_ICONSTOP "Use the existing Audivane installation folder for this update." /SD IDOK
    SetErrorLevel 1
    Abort
  ${EndIf}

  ${If} $AudivaneResume == ""
    GetTempFileName $AudivaneRoutes "$LOCALAPPDATA\Temp"
    nsExec::ExecToLog '"$AudivaneHelper" user-routes capture "$AudivaneRoutes"'
    Pop $AudivaneResult
    ${If} $AudivaneResult != 0
      Delete "$AudivaneRoutes"
      !insertmacro AUDIVANE_DRIVER_ERROR
    ${EndIf}
    !insertmacro AUDIVANE_SETUP "uninstall"
    !insertmacro AUDIVANE_ENGINE_STOPPED
    ${If} $AudivaneResult = 0
      !insertmacro AUDIVANE_PRINT_NOTE
      ${If} $AudivaneTier == "limited"
        !insertmacro AUDIVANE_LIMITED
      ${Else}
        DetailPrint "Setting up the Audivane audio driver"
        !insertmacro AUDIVANE_LAUNCH "install"
      ${EndIf}
    ${EndIf}
  ${Else}
    StrCpy $AudivaneContinuation "$LOCALAPPDATA\AudivaneDriverSetup\$AudivaneResume"
    StrCpy $AudivaneRoutes "$AudivaneContinuation\routes.xml"
    nsExec::ExecToLog '"$AudivaneHelper" wait $AudivaneResume'
    Pop $AudivaneResult
    ${If} $AudivaneResult = 0
      !insertmacro AUDIVANE_SETUP "uninstall"
      !insertmacro AUDIVANE_RESTORE_CHOICES
      !insertmacro AUDIVANE_ENGINE_STOPPED
    ${EndIf}
  ${EndIf}

  ${If} $AudivaneResult = 3010
  ${OrIf} $AudivaneResult = 3011
    ${If} $AudivaneResume == ""
      StrCpy $AudivaneResume $AudivaneRequest
      StrCpy $AudivaneContinuation "$LOCALAPPDATA\AudivaneDriverSetup\$AudivaneResume"
      CreateDirectory "$AudivaneContinuation"
      CopyFiles /SILENT "$EXEPATH" "$AudivaneContinuation\setup.exe"
      CopyFiles /SILENT "$AudivaneRoutes" "$AudivaneContinuation\routes.xml"
      Delete "$AudivaneRoutes"
      !insertmacro AUDIVANE_KEEP_CHOICES
      !insertmacro AUDIVANE_SETUP "install"
    ${EndIf}
    WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\RunOnce" "AudivaneDriverSetup" \
      '"$AudivaneContinuation\setup.exe" /P /AUDIVANE-RESUME=$AudivaneResume /D=$INSTDIR'
    ${If} $AudivaneResult = 3011
      MessageBox MB_ICONSTOP "The driver setup failed. Restart Windows to finish restoring the previous driver." /SD IDOK
    ${Else}
      MessageBox MB_ICONINFORMATION "Restart Windows to finish the Audivane installation." /SD IDOK
    ${EndIf}
    SetErrorLevel $AudivaneResult
    Abort
  ${ElseIf} $AudivaneResult != 0
    ${If} $AudivaneResume != ""
      !insertmacro AUDIVANE_RESTORE_CHOICES
    ${EndIf}
    !insertmacro AUDIVANE_SETUP "install"
    !insertmacro AUDIVANE_RESTORE_ROUTES
    ${If} $AudivaneResume != ""
      !insertmacro AUDIVANE_CLEAN_CONTINUATION
    ${Else}
      Delete "$AudivaneRoutes"
    ${EndIf}
    !insertmacro AUDIVANE_DRIVER_ERROR
  ${EndIf}
  ; The web UI's file names change with every build: start its folder
  ; afresh, so old files neither pile up nor outlive an uninstall.
  RMDir /r "$INSTDIR\bin\web"
!macroend

!macro NSIS_HOOK_POSTINSTALL
  DetailPrint "Setting up the engine for this user"
  !insertmacro AUDIVANE_SETUP "install"
  ${If} $AudivaneTier == "limited"
    DetailPrint "Installed Player mode: no Audivane audio driver. In a 64-bit player, choose the Audivane DSP or Audivane Direct output."
  ${Else}
    !insertmacro AUDIVANE_RESTORE_ROUTES
    ${If} ${FileExists} "${AUDIVANE_ROUTE_INTENT}"
      DetailPrint "Restoring the Audivane routes from before Player mode"
      nsExec::ExecToLog '"$AudivaneHelper" user-routes restore-intent "${AUDIVANE_ROUTE_INTENT}" "$AudivaneRoutes"'
      Pop $0
      ${If} $0 != 0
        DetailPrint "Windows could not restore every earlier Audivane route."
      ${EndIf}
    ${ElseIf} ${FileExists} "$AudivaneRoutes"
      ; A first full install: DSP becomes the Windows default (only when
      ; there were no Audivane endpoints before; never over a user choice).
      nsExec::ExecToLog '"$AudivaneHelper" user-routes default-dsp "$AudivaneRoutes"'
      Pop $0
      ${If} $0 != 0
        DetailPrint "Windows could not make DSP (Audivane) the default sound output."
      ${EndIf}
    ${EndIf}
  ${EndIf}
  ${If} $AudivaneResume != ""
    !insertmacro AUDIVANE_CLEAN_CONTINUATION
  ${Else}
    Delete "$AudivaneRoutes"
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  GetTempFileName $AudivaneRoutes "$LOCALAPPDATA\Temp"
  ${If} $UpdateMode <> 1
    nsExec::ExecToLog '"$AudivaneHelper" user-routes capture "$AudivaneRoutes"'
    Pop $AudivaneResult
    ${If} $AudivaneResult != 0
      Delete "$AudivaneRoutes"
      !insertmacro AUDIVANE_DRIVER_ERROR
    ${EndIf}
  ${EndIf}
  !insertmacro AUDIVANE_SETUP "uninstall"
  StrCpy $AudivaneResult 0
  ; A running engine keeps its files: stop here, before the driver step and
  ; before anything is removed, and leave the engine as it was.
  ${If} $UpdateMode <> 1
    !insertmacro AUDIVANE_ENGINE_STOPPED
    ${If} $AudivaneResult = 4003
      !insertmacro AUDIVANE_SETUP "install"
      !insertmacro AUDIVANE_RESTORE_ROUTES
      Delete "$AudivaneRoutes"
      MessageBox MB_ICONSTOP "Audivane could not stop the running Audivane engine, so it cannot remove its files. Nothing was removed.$\r$\n$\r$\nIn Task Manager, end audivane-dsp.exe, audivane-dsp-supervisor.exe and audivane-web.exe, then uninstall again." /SD IDOK
      SetErrorLevel 1
      Abort
    ${EndIf}
  ${EndIf}
  ; One elevated step removes the driver and the player outputs, when
  ; either is there. An update leaves both to the new setup.
  StrCpy $R7 ""
  ${If} $UpdateMode <> 1
    nsExec::ExecToStack '"$AudivaneHelper" driver-present'
    Pop $0
    Pop $1
    ${If} $0 != 2
    ${AndIf} $0 != 3
      StrCpy $R7 "remove"
    ${EndIf}
    nsExec::ExecToStack '"$AudivaneHelper" player-out-present'
    Pop $0
    Pop $1
    ${If} $0 = 0
      StrCpy $R7 "remove"
    ${EndIf}
  ${EndIf}
  ${If} $R7 == "remove"
    !insertmacro AUDIVANE_LAUNCH "remove"
    ${If} $AudivaneResult = 3010
      SetRebootFlag true
      MessageBox MB_ICONINFORMATION "Restart Windows to finish removing the Audivane driver." /SD IDOK
    ${ElseIf} $AudivaneResult != 0
      !insertmacro AUDIVANE_SETUP "install"
      !insertmacro AUDIVANE_RESTORE_ROUTES
      Delete "$AudivaneRoutes"
      !insertmacro AUDIVANE_DRIVER_ERROR
    ${EndIf}
  ${EndIf}
  Delete "$AudivaneRoutes"
  ; Nothing is restored after this point: the gateway's task and its
  ; firewall rule go.
  ${If} $UpdateMode <> 1
    !insertmacro AUDIVANE_WEB "remove"
    ; Also the web UI files of earlier builds, which this uninstaller does
    ; not list.
    RMDir /r "$INSTDIR\bin\web"
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $DeleteAppDataCheckboxState = 1
  ${AndIf} $UpdateMode <> 1
    SetShellVarContext current
    RMDir /r "$APPDATA\Audivane\DSP"
    RMDir "$APPDATA\Audivane"
    RMDir /r "$LOCALAPPDATA\Audivane\DSP"
    RMDir "$LOCALAPPDATA\Audivane"
  ${EndIf}
  ${If} ${RebootFlag}
    SetErrorLevel 3010
  ${EndIf}
!macroend
