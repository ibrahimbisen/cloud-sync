; Cloud Sync for Windows installer (per-user, no admin needed). Build: makensis installer/installer.nsi
; Silent update (what the app's updater runs): CloudSync-<v>-windows-setup.exe /S /RELAUNCH
;   /S         no pages, no questions
;   /RELAUNCH  start Cloud Sync again when done (a normal install offers it on the last page instead)
; The running app is asked to quit first; then CloudSync.exe is replaced (app.nsh).
Unicode true
; makensis -DVERSION=1.2.3 -DEXE=..\target\release\cloudsync.exe installer/installer.nsi
!ifndef VERSION
  !define VERSION "4.7.0"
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
; Where it is installed already. (Before, an update always went to the folder above, beside a copy that the user had put elsewhere.)
InstallDirRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\CloudSync" "DisplayIcon"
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

!include "app.nsh"
!insertmacro StopApp ""
!insertmacro StopApp "un."

Section "Install"
  Call StopApp
  Call PutApp
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  CreateShortCut "$SMPROGRAMS\Cloud Sync.lnk" "$INSTDIR\CloudSync.exe"
  ; "0" there: the user turned the start at sign-in off in Cloud Sync. Nothing there (never chosen): on, as always.
  ReadRegDWORD $R4 HKCU "Software\CloudSync" "StartAtLogin"
  ${If} $R4 != "0"
    WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "CloudSync" '"$INSTDIR\CloudSync.exe" --started-by-windows'
  ${EndIf}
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
    Exec '"$INSTDIR\CloudSync.exe" --after-update' ; (startup.rs: no window opens by itself)
  ${EndIf}
SectionEnd

Section "Uninstall"
  Call un.StopApp
  ; Removes "Cloud Sync" from File Explorer and signs out. Files stay on the server.
  ExecWait '"$INSTDIR\CloudSync.exe" --unregister'
  Delete "$SMPROGRAMS\Cloud Sync.lnk"
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "CloudSync"
  DeleteRegKey HKCU "Software\CloudSync"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\CloudSync"
  ; What the app can make again: the cache of its windows, and a downloaded update. (The log and the list of blocked files stay.)
  RMDir /r "$LOCALAPPDATA\CloudSync\WebView2"
  RMDir /r "$LOCALAPPDATA\CloudSync\Updates"
  Delete "$INSTDIR\CloudSync.exe"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
SectionEnd
