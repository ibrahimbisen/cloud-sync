; How the installer and the uninstaller stop the running Cloud Sync, and how its exe is replaced.
; (A file of its own so that installer/test can try it with a made-up program: the names are set before the !include there.)
!ifndef APP_EXE
  !define APP_EXE "CloudSync.exe"
  !define APP_WINDOW "CloudSyncTray"                      ; tray.rs, CLASS
  !define APP_MUTEX "Local\CloudSyncSingleInstance"       ; main.rs
!endif

Var AppWasRunning

; Cloud Sync is asked to quit, as its own updater does it: it then writes down what still waits for the server. Only
; when it is not gone after 15 s is it ended by force. Before, it was always ended by force and at once, in the middle
; of whatever it did, also when it was just quitting for the update.
!macro StopApp un
Function ${un}StopApp
  FindWindow $0 "${APP_WINDOW}"
  ${If} $0 <> 0
    ; WM_APP + 2: "quit for the update" (tray.rs, WM_QUIT_NOW; the same in every version that updates itself).
    System::Call 'user32::PostMessageW(p r0, i 0x8002, p 1, p 0)'
  ${EndIf}
  StrCpy $1 0
  ${Do}
    ; It has this mutex for as long as it runs.
    System::Call 'kernel32::OpenMutexW(i 0x100000, i 0, w "${APP_MUTEX}") p .r0'
    ${If} $0 = 0
      ${ExitDo}
    ${EndIf}
    System::Call 'kernel32::CloseHandle(p r0)'
    StrCpy $AppWasRunning 1
    Sleep 250
    IntOp $1 $1 + 1
  ${LoopUntil} $1 >= 60
  nsExec::Exec '"$SYSDIR\taskkill.exe" /IM ${APP_EXE} /F'
  Pop $0
FunctionEnd
!macroend

; Puts the new exe in the place of the old one, in one step. Before, the old one was overwritten: with a full disk
; nothing that starts was left, and when it was locked the old version stayed and was entered as the new one.
Function PutApp
  SetOutPath "$INSTDIR"
  ClearErrors
  SetOverwrite try
  File "/oname=${APP_EXE}.new" "${EXE}"
  SetOverwrite on
  ${If} ${Errors}
    Goto failed
  ${EndIf}
  StrCpy $2 "$INSTDIR\${APP_EXE}.new"
  StrCpy $3 "$INSTDIR\${APP_EXE}"
  StrCpy $1 0
  ${Do}
    ; Replace what is there | go on when it is on the disk.
    System::Call 'kernel32::MoveFileExW(w r2, w r3, i 9) i .r0'
    ${If} $0 <> 0
      Return
    ${EndIf}
    Sleep 250 ; (it is still ending, or a virus scanner reads it)
    IntOp $1 $1 + 1
  ${LoopUntil} $1 >= 60
  failed:
  MessageBox MB_OK|MB_ICONSTOP "Cloud Sync could not be installed: $INSTDIR\${APP_EXE} can't be replaced.$\r$\n$\r$\nQuit Cloud Sync and try again. Nothing was changed." /SD IDOK
  Abort
FunctionEnd

; Nothing was installed (also when the disk is full): the version that was there and ran goes on.
Function .onInstFailed
  Delete "$INSTDIR\${APP_EXE}.new"
  ; An update that the app began by itself (/RELAUNCH) always starts it again: it may have been gone before StopApp looked.
  ${GetParameters} $0
  ClearErrors
  ${GetOptions} $0 "/RELAUNCH" $1
  ${IfNot} ${Errors}
    StrCpy $AppWasRunning 1
  ${EndIf}
  ${If} $AppWasRunning = 1
  ${AndIf} ${FileExists} "$INSTDIR\${APP_EXE}"
    Exec '"$INSTDIR\${APP_EXE}" --started-by-windows' ; (startup.rs: nobody asked for a window)
  ${EndIf}
FunctionEnd
