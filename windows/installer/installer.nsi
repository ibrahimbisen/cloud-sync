; Cloud Sync for Windows installer (per-user, no admin needed). Build: makensis installer/installer.nsi
Unicode true
; makensis -DVERSION=1.2.3 -DEXE=..\target\release\cloudsync.exe installer/installer.nsi
!ifndef VERSION
  !define VERSION "1.0.0"
!endif
!ifndef EXE
  !define EXE "..\target\x86_64-pc-windows-gnu\release\cloudsync.exe"
!endif
!include "MUI2.nsh"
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

Section "Install"
  nsExec::Exec 'taskkill /IM CloudSync.exe /F'
  SetOutPath "$INSTDIR"
  File "/oname=CloudSync.exe" "${EXE}"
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
