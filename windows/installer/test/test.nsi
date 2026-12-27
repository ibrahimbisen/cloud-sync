; Tries app.nsh with a made-up program (test.ps1, which gives NAME, OUT, TO and EXE). Touches nothing of Cloud Sync.
Unicode true
!define APP_EXE "${NAME}.exe"
!define APP_WINDOW "${NAME}Tray"
!define APP_MUTEX "Local\${NAME}SingleInstance"
!include "LogicLib.nsh"
!include "FileFunc.nsh"
Name "${NAME}"
OutFile "${OUT}"
InstallDir "${TO}"
InstallDirRegKey HKCU "Software\${NAME}" "DisplayIcon"
RequestExecutionLevel user
SilentInstall silent
Page instfiles
!include "${PIECES}"
!ifmacrodef StopApp
  !insertmacro StopApp ""
!endif
Section "Install"
  Call StopApp
  Call PutApp
  FileOpen $9 "$INSTDIR\entered.txt" w
  FileClose $9
SectionEnd
