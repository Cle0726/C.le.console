!define CLE_CLEANUP_PATH "${__FILEDIR__}\..\..\sidecars\cle-cliproxy\bin\installer-cleanup.exe"

; OPEN_EXISTING with GENERIC_WRITE verifies the target without truncating it.
Function CleWaitForWritable
  Exch $0
  Push $1
  Push $2
  cle_retry:
    StrCpy $2 40
  cle_probe:
    IfFileExists "$INSTDIR\$0" 0 cle_done
    System::Call 'kernel32::CreateFileW(w "$INSTDIR\$0", i 0x40000000, i 7, p 0, i 3, i 0x80, p 0) p.r1'
    StrCmp $1 -1 cle_busy
    System::Call 'kernel32::CloseHandle(p r1)'
    Goto cle_done
  cle_busy:
    Sleep 250
    IntOp $2 $2 - 1
    IntCmp $2 0 cle_blocked cle_blocked cle_probe
  cle_blocked:
    DetailPrint "Cannot replace $INSTDIR\$0"
    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "无法更新 $0。请从托盘退出 C.le 控制台，关闭该目录中的后台程序后重试。如果仍失败，请检查目录写入权限。$\r$\n$INSTDIR\$0" /SD IDCANCEL IDRETRY cle_retry
    SetErrorLevel 1
    Abort
  cle_done:
  Pop $2
  Pop $1
  Pop $0
FunctionEnd

!macro NSIS_HOOK_PREINSTALL
  ; Tauri's default check comes after this hook. Stop the parent before
  ; looking for leftover processes, or it can start the proxy again.
  !insertmacro CheckIfAppIsRunning "${MAINBINARYNAME}.exe" "${PRODUCTNAME}"
  InitPluginsDir
  File "/oname=$PLUGINSDIR\cle-cleanup.exe" "${CLE_CLEANUP_PATH}"
  Push $0
  nsExec::ExecToLog /TIMEOUT=20000 '"$PLUGINSDIR\cle-cleanup.exe" "$INSTDIR"'
  Pop $0
  DetailPrint "C.le helper exit: $0"
  Pop $0
  Push "cle-cliproxy.exe"
  Call CleWaitForWritable
  Push "cockpit-cliproxy.exe"
  Call CleWaitForWritable
  Push "jimeng-api.exe"
  Call CleWaitForWritable
  Push "cle-aws-quick.exe"
  Call CleWaitForWritable
  Push "mihomo.exe"
  Call CleWaitForWritable
!macroend
