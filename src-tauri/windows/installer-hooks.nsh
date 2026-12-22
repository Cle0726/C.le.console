!define CLE_CLEANUP_PATH "${__FILEDIR__}/../../sidecars/cle-cliproxy/bin/installer-cleanup.exe"

; Appending "\." to $INSTDIR prevents a trailing backslash from escaping the
; closing quote in Windows CommandLineToArgvW.
!macro CleRunCleanup
  Push $0
  nsExec::ExecToLog /TIMEOUT=20000 '"$PLUGINSDIR\cle-cleanup.exe" "$INSTDIR\."'
  Pop $0
  DetailPrint "C.le helper exit: $0"
  Pop $0
!macroend

; OPEN_EXISTING (3) with GENERIC_WRITE (0x40000000) and exclusive share (0)
; matches NSIS File replacement semantics without truncating the binary.
!macro CleWaitForWritable FILE_NAME TAG
  !define CLE_UID "${TAG}_${__LINE__}"
  Push $0
  Push $1
  Push $2
  StrCpy $0 "${FILE_NAME}"
  cle_retry_${CLE_UID}:
    StrCpy $2 40
  cle_probe_${CLE_UID}:
    IfFileExists "$INSTDIR\$0" 0 cle_done_${CLE_UID}
    System::Call 'kernel32::CreateFileW(w "$INSTDIR\$0", i 0x40000000, i 0, p 0, i 3, i 0x80, p 0) p.r1'
    StrCmp $1 -1 cle_busy_${CLE_UID}
    System::Call 'kernel32::CloseHandle(p r1)'
    Goto cle_done_${CLE_UID}
  cle_busy_${CLE_UID}:
    Sleep 250
    IntOp $2 $2 - 1
    IntCmp $2 0 cle_blocked_${CLE_UID} cle_blocked_${CLE_UID} cle_probe_${CLE_UID}
  cle_blocked_${CLE_UID}:
    DetailPrint "Cannot replace $INSTDIR\$0"
    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "无法更新 $0。请从托盘退出 C.le 控制台，关闭该目录中的后台程序后重试。如果仍失败，请检查目录写入权限。$\r$\n$INSTDIR\$0" /SD IDCANCEL IDRETRY cle_retry_stop_${CLE_UID}
    SetErrorLevel 1
    Abort
  cle_retry_stop_${CLE_UID}:
    !insertmacro CleRunCleanup
    Goto cle_retry_${CLE_UID}
  cle_done_${CLE_UID}:
  Pop $2
  Pop $1
  Pop $0
  !undef CLE_UID
!macroend

!macro ClePrepareBundledBinaries TAG
  ; Tauri's default check comes after this hook. Stop the parent before
  ; looking for leftover processes, or it can restart the proxy again.
  !insertmacro CheckIfAppIsRunning "${MAINBINARYNAME}.exe" "${PRODUCTNAME}"
  InitPluginsDir
  File "/oname=$PLUGINSDIR\cle-cleanup.exe" "${CLE_CLEANUP_PATH}"
  !insertmacro CleRunCleanup
  !insertmacro CleWaitForWritable "${MAINBINARYNAME}.exe" "${TAG}_main"
  !insertmacro CleWaitForWritable "cle-cliproxy.exe" "${TAG}_cle"
  !insertmacro CleWaitForWritable "cockpit-cliproxy.exe" "${TAG}_cockpit"
  !insertmacro CleWaitForWritable "jimeng-api.exe" "${TAG}_jimeng"
  !insertmacro CleWaitForWritable "cle-aws-quick.exe" "${TAG}_aws"
  !insertmacro CleWaitForWritable "mihomo.exe" "${TAG}_mihomo"
!macroend

!macro NSIS_HOOK_PREINSTALL
  !insertmacro ClePrepareBundledBinaries "inst"
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro ClePrepareBundledBinaries "uninst"
!macroend
