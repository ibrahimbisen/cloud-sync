; Cloud Sync for Windows installer (per-user, no admin needed). Build: makensis installer/installer.nsi
; Silent update (what the app's updater runs): CloudSync-<v>-windows-setup.exe /S /RELAUNCH
;   /S         no pages, no questions
;   /RELAUNCH  start Cloud Sync again when done (a normal install offers it on the last page instead)
; The running app is stopped first; the installer waits until CloudSync.exe can be replaced.
Unicode true
; makensis -DVERSION=1.2.3 -DEXE=..\target\release\cloudsync.exe installer/installer.nsi
!ifndef VERSION
  !define VERSION "1.0.0"
!endif
!ifndef EXE
  !define EXE "..\target\x86_64-pc-windows-gnu\release\cloudsync.exe"
!endif
!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "LogicLib.nsh"
Name "Cloud Sync"
OutFile "..\dist\CloudSync-Setup-${VERSION}.exe"
InstallDir "$LOCALAPPDATA\Programs\Cloud Sync"
RequestExecutionLevel user
!define MUI_ICON "..\res\app.ico"
!define MUI_UNICON "..\res\app.ico"
!define MUI_FINISHPAGE_RUN "$INSTDIR\CloudSync.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Start Cloud Sync and sign in"
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

; Waits up to 15 s until $INSTDIR\CloudSync.exe is not in use (the app quits by itself during an update).
Function WaitForApp
  StrCpy $R0 0
  loop:
    IfFileExists "$INSTDIR\CloudSync.exe" 0 done
    ClearErrors
    FileOpen $R1 "$INSTDIR\CloudSync.exe" a
    IfErrors 0 free
    IntOp $R0 $R0 + 1
    IntCmp $R0 60 done
    Sleep 250
    Goto loop
  free:
    FileClose $R1
  done:
FunctionEnd

Section "Install"
  nsExec::Exec 'taskkill /IM CloudSync.exe /F'
  Call WaitForApp
  SetOutPath "$INSTDIR"
  ClearErrors
  SetOverwrite try          ; a locked file sets the error flag instead of asking
  File "/oname=CloudSync.exe" "${EXE}"
  SetOverwrite on
  ${If} ${Errors}
    ; Still locked: try once more after a pause instead of failing a silent update.
    Sleep 2000
    nsExec::Exec 'taskkill /IM CloudSync.exe /F'
    Call WaitForApp
    File "/oname=CloudSync.exe" "${EXE}"
  ${EndIf}
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  CreateShortCut "$SMPROGRAMS\Cloud Sync.lnk" "$INSTDIR\CloudSync.exe"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "CloudSync" '"$INSTDIR\CloudSync.exe"'
  !define UK "Software\Microsoft\Windows\CurrentVersion\Uninstall\CloudSync"
  WriteRegStr HKCU "${UK}" "DisplayName" "Cloud Sync"
  WriteRegStr HKCU "${UK}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UK}" "Publisher" "Ibrahim Bisen"
  WriteRegStr HKCU "${UK}" "DisplayIcon" "$INSTDIR\CloudSync.exe"
  WriteRegStr HKCU "${UK}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKCU "${UK}" "NoModify" 1
  WriteRegDWORD HKCU "${UK}" "NoRepair" 1
  ; Silent update from the app: start it again.
  ${GetParameters} $R2
  ClearErrors
  ${GetOptions} $R2 "/RELAUNCH" $R3
  ${IfNot} ${Errors}
    Exec '"$INSTDIR\CloudSync.exe"'
  ${EndIf}
SectionEnd

Section "Uninstall"
  nsExec::Exec 'taskkill /IM CloudSync.exe /F'
  ; Removes "Cloud Sync" from File Explorer and signs out. Files stay on the server.
  ExecWait '"$INSTDIR\CloudSync.exe" --unregister'
  Delete "$SMPROGRAMS\Cloud Sync.lnk"
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "CloudSync"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\CloudSync"
  Delete "$INSTDIR\CloudSync.exe"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
SectionEnd
