Unicode true
Name "C.le.控制台"
OutFile preflight.exe
RequestExecutionLevel user
!include LogicLib.nsh
!macro CheckIfAppIsRunning executableName productName
  DetailPrint "Check ${executableName}"
!macroend
!include "../src-tauri/windows/installer-hooks.nsh"
!define MAINBINARYNAME "C.le.控制台"
!define PRODUCTNAME "C.le.控制台"
Section Install
  SetOutPath $INSTDIR
  !insertmacro NSIS_HOOK_PREINSTALL
  !insertmacro CheckIfAppIsRunning "${MAINBINARYNAME}.exe" "${PRODUCTNAME}"
  FileOpen $0 "$INSTDIR\test-ok" w
  FileClose $0
SectionEnd
