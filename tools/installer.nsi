; WinBeautify standalone NSIS 3.x installer (no Tauri / WebView2 dependency).
Unicode true
ManifestDPIAware true
ManifestDPIAwareness PerMonitorV2
SetCompressor /SOLID "lzma"
RequestExecutionLevel user

!include "MUI2.nsh"
!include "nsDialogs.nsh"
!include "LogicLib.nsh"
!include "FileFunc.nsh"
!include "x64.nsh"

!ifndef VERSION
  !define VERSION "0.3.4"
!endif
!ifndef BINARY_DIR
  !define BINARY_DIR "..\target\release"
!endif
!ifndef ICON_PATH
  !define ICON_PATH "..\app\icons\icon.ico"
!endif
!ifndef OUTPUT_FILE
  !define OUTPUT_FILE "..\target\release\dist\WinBeautify_${VERSION}_x64-setup.exe"
!endif

!define PRODUCTNAME "WinBeautify"
!define MANUFACTURER "winbeautify"
!define MAINBINARYNAME "winbeautify"
!define TAPDLLNAME "beautify_taskbar_tap.dll"
!define UNINSTKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCTNAME}"
!define MANUKEY "Software\${MANUFACTURER}"
!define MANUPRODUCTKEY "${MANUKEY}\${PRODUCTNAME}"
!define RUNKEY "Software\Microsoft\Windows\CurrentVersion\Run"

Name "${PRODUCTNAME}"
OutFile "${OUTPUT_FILE}"
InstallDir "$LOCALAPPDATA\${PRODUCTNAME}"
InstallDirRegKey HKCU "${MANUPRODUCTKEY}" ""

Var DeleteDataCheckbox
Var DeleteUserData

!define MUI_ICON "${ICON_PATH}"
!define MUI_UNICON "${ICON_PATH}"
!define MUI_ABORTWARNING

!define MUI_FINISHPAGE_RUN "$INSTDIR\${MAINBINARYNAME}.exe"
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

UninstPage custom un.ConfirmPageCreate un.ConfirmPageLeave
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

LangString DESC_RemoveData ${LANG_SIMPCHINESE} "同时删除个人配置、待办数据库与剪贴板历史数据"
LangString DESC_RemoveData ${LANG_ENGLISH} "Also delete configuration, database, and clipboard history"
LangString DESC_ConfirmTitle ${LANG_SIMPCHINESE} "卸载 WinBeautify"
LangString DESC_ConfirmTitle ${LANG_ENGLISH} "Uninstall WinBeautify"
LangString DESC_ConfirmSub ${LANG_SIMPCHINESE} "默认保留个人配置与历史记录，仅移除应用程序文件。"
LangString DESC_ConfirmSub ${LANG_ENGLISH} "Your configuration and history are preserved by default."

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_ICONSTOP "WinBeautify requires 64-bit Windows (x64)."
    Abort
  ${EndIf}
  ; Inherit InstallLocation from Uninstall key if MANUPRODUCTKEY wasn't set.
  ${If} $INSTDIR == "$LOCALAPPDATA\${PRODUCTNAME}"
    ReadRegStr $0 HKCU "${UNINSTKEY}" "InstallLocation"
    ${If} $0 != ""
      ; Strip optional surrounding quotes written by earlier installers.
      StrCpy $1 $0 1
      ${If} $1 == '"'
        StrLen $2 $0
        IntOp $2 $2 - 2
        StrCpy $0 $0 $2 1
      ${EndIf}
      ${If} $0 != ""
        StrCpy $INSTDIR $0
      ${EndIf}
    ${EndIf}
  ${EndIf}
FunctionEnd

Section "Install"
  SetOutPath "$INSTDIR"

  ; Gracefully ask a running instance to close and give it up to ~4s to finish
  ; flushing config/SQLite WAL before falling back to a forced kill.
  nsExec::ExecToStack 'taskkill /IM "${MAINBINARYNAME}.exe"'
  Pop $0
  ${If} $0 == "0"
    StrCpy $R3 0
    ${DoWhile} $R3 < 8
      Sleep 500
      nsExec::ExecToStack 'cmd /C tasklist /NH /FI "IMAGENAME eq ${MAINBINARYNAME}.exe" | find /I "${MAINBINARYNAME}.exe" >nul'
      Pop $1
      ${If} $1 != "0"
        ${ExitDo}
      ${EndIf}
      IntOp $R3 $R3 + 1
    ${Loop}
  ${EndIf}
  nsExec::ExecToStack 'taskkill /F /IM "${MAINBINARYNAME}.exe"'
  Pop $0
  ${If} $0 == "0"
    Sleep 300
  ${EndIf}

  ; Sweep stale leftovers when unlocked; rename locked TAP DLL aside using a
  ; free suffix (.old, .old.1, ...) instead of restarting explorer.exe.
  Delete "$INSTDIR\${TAPDLLNAME}.old*"
  ${If} ${FileExists} "$INSTDIR\${TAPDLLNAME}"
    ClearErrors
    Delete "$INSTDIR\${TAPDLLNAME}"
    ${If} ${Errors}
      StrCpy $R2 0
      ${DoWhile} $R2 < 10
        ClearErrors
        ${If} $R2 == 0
          Rename "$INSTDIR\${TAPDLLNAME}" "$INSTDIR\${TAPDLLNAME}.old"
        ${Else}
          Rename "$INSTDIR\${TAPDLLNAME}" "$INSTDIR\${TAPDLLNAME}.old.$R2"
        ${EndIf}
        ${IfNot} ${Errors}
          ${ExitDo}
        ${EndIf}
        IntOp $R2 $R2 + 1
      ${Loop}
    ${EndIf}
  ${EndIf}

  File /oname=${TAPDLLNAME} "${BINARY_DIR}\${TAPDLLNAME}"
  File /oname=${MAINBINARYNAME}.exe "${BINARY_DIR}\${MAINBINARYNAME}.exe"
  File /nonfatal /oname=NOTICE-MiSans.txt "${BINARY_DIR}\NOTICE-MiSans.txt"

  WriteUninstaller "$INSTDIR\uninstall.exe"

  ; Registry compatibility with v0.1.1 / v0.2.0 NSIS installers.
  WriteRegStr HKCU "${MANUPRODUCTKEY}" "" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTKEY}" "DisplayName" "${PRODUCTNAME}"
  WriteRegStr HKCU "${UNINSTKEY}" "DisplayIcon" "$\"$INSTDIR\${MAINBINARYNAME}.exe$\""
  WriteRegStr HKCU "${UNINSTKEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTKEY}" "Publisher" "${MANUFACTURER}"
  WriteRegStr HKCU "${UNINSTKEY}" "InstallLocation" "$\"$INSTDIR$\""
  WriteRegStr HKCU "${UNINSTKEY}" "UninstallString" "$\"$INSTDIR\uninstall.exe$\""
  WriteRegDWORD HKCU "${UNINSTKEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTKEY}" "NoRepair" 1

  ${GetSize} "$INSTDIR" "/M=${MAINBINARYNAME}.exe /S=0K /G=0" $0 $1 $2
  ${GetSize} "$INSTDIR" "/M=${TAPDLLNAME} /S=0K /G=0" $3 $1 $2
  IntOp $0 $0 + $3
  IntOp $0 $0 + 256
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD HKCU "${UNINSTKEY}" "EstimatedSize" "$0"

  CreateShortcut "$SMPROGRAMS\${PRODUCTNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
  ${IfNot} ${Silent}
    CreateShortcut "$DESKTOP\${PRODUCTNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
  ${EndIf}
SectionEnd

Function .onInstSuccess
  ${If} ${Silent}
    ${GetParameters} $R0
    ClearErrors
    ${GetOptions} $R0 "/R" $R1
    ${IfNot} ${Errors}
      Exec '"$INSTDIR\${MAINBINARYNAME}.exe" --updated'
    ${EndIf}
  ${EndIf}
FunctionEnd

Function un.ConfirmPageCreate
  !insertmacro MUI_HEADER_TEXT "$(DESC_ConfirmTitle)" "$(DESC_ConfirmSub)"
  nsDialogs::Create 1018
  Pop $0
  ${If} $0 == error
    Abort
  ${EndIf}

  ${NSD_CreateLabel} 0 8u 100% 24u "$INSTDIR"
  Pop $1

  ${NSD_CreateCheckbox} 0 42u 100% 14u "$(DESC_RemoveData)"
  Pop $DeleteDataCheckbox
  ${NSD_SetState} $DeleteDataCheckbox ${BST_UNCHECKED}

  nsDialogs::Show
FunctionEnd

Function un.ConfirmPageLeave
  ${NSD_GetState} $DeleteDataCheckbox $DeleteUserData
FunctionEnd

Section "Uninstall"
  nsExec::ExecToStack 'taskkill /IM "${MAINBINARYNAME}.exe"'
  Pop $0
  ${If} $0 == "0"
    Sleep 800
  ${EndIf}
  nsExec::ExecToStack 'taskkill /F /IM "${MAINBINARYNAME}.exe"'
  Pop $0

  Delete "$INSTDIR\${MAINBINARYNAME}.exe"
  Delete "$INSTDIR\NOTICE-MiSans.txt"
  Delete /REBOOTOK "$INSTDIR\${TAPDLLNAME}"
  Delete /REBOOTOK "$INSTDIR\${TAPDLLNAME}.old*"
  Delete "$INSTDIR\uninstall.exe"

  Delete "$SMPROGRAMS\${PRODUCTNAME}.lnk"
  Delete "$SMPROGRAMS\${PRODUCTNAME}\${PRODUCTNAME}.lnk"
  RMDir "$SMPROGRAMS\${PRODUCTNAME}"
  Delete "$DESKTOP\${PRODUCTNAME}.lnk"

  DeleteRegKey HKCU "${UNINSTKEY}"
  DeleteRegKey HKCU "${MANUPRODUCTKEY}"
  DeleteRegKey /ifempty HKCU "${MANUKEY}"
  DeleteRegValue HKCU "${RUNKEY}" "${PRODUCTNAME}"

  ; Preserve config.toml, winbeautify.db, clips, lyrics and logs unless the
  ; user explicitly opted in on the uninstall page.
  ${If} $DeleteUserData == ${BST_CHECKED}
    Delete "$LOCALAPPDATA\${PRODUCTNAME}\config.toml"
    Delete "$LOCALAPPDATA\${PRODUCTNAME}\config.toml.*"
    Delete "$LOCALAPPDATA\${PRODUCTNAME}\winbeautify.db*"
    RMDir /r "$LOCALAPPDATA\${PRODUCTNAME}\clipboard"
    RMDir /r "$LOCALAPPDATA\${PRODUCTNAME}\lyrics"
    RMDir /r "$LOCALAPPDATA\${PRODUCTNAME}\logs"
    RMDir /r "$LOCALAPPDATA\${PRODUCTNAME}\update"
  ${EndIf}

  ; Non-recursive RMDir leaves $LOCALAPPDATA\WinBeautify intact whenever user data remains.
  RMDir "$INSTDIR"
SectionEnd
