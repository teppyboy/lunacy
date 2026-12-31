Unicode true
AllowSkipFiles off
!include "LogicLib.nsh"
!include "x64.nsh"
!define ARP "Software\Microsoft\Windows\CurrentVersion\Uninstall\LunacyUI"

Name "Lunacy UI"
OutFile "${SETUP}"
Icon "assets/icons/lunacy.ico"
UninstallIcon "assets/icons/lunacy.ico"
RequestExecutionLevel user
InstallDir "$LOCALAPPDATA\Programs\Lunacy UI"
Page instfiles
UninstPage uninstConfirm
UninstPage instfiles

Section
  ${IfNot} ${RunningX64}
    MessageBox MB_OK|MB_ICONSTOP "Lunacy UI requires 64-bit Windows." /SD IDOK
    Abort
  ${EndIf}
  SetOutPath "$INSTDIR"
  File /oname=lunacy-ui.new "${UI_BIN}"
  ; Replace only after extraction succeeds. A locked destination stays intact.
  System::Call 'kernel32::MoveFileExW(w "$INSTDIR\lunacy-ui.new", w "$INSTDIR\lunacy-ui.exe", i 1) i.r0'
  ${If} $0 == 0
    Delete "$INSTDIR\lunacy-ui.new"
    MessageBox MB_OK|MB_ICONSTOP "Could not replace Lunacy UI. Close the app and run setup again." /SD IDOK
    Abort
  ${EndIf}
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  CreateShortcut "$SMPROGRAMS\Lunacy UI.lnk" "$INSTDIR\lunacy-ui.exe"
  WriteRegStr HKCU "${ARP}" "DisplayName" "Lunacy UI"
  WriteRegStr HKCU "${ARP}" "DisplayIcon" "$INSTDIR\lunacy-ui.exe"
  WriteRegStr HKCU "${ARP}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKCU "${ARP}" "NoModify" 1
  WriteRegDWORD HKCU "${ARP}" "NoRepair" 1
  IfErrors 0 +2
    Abort "Could not finish registering Lunacy UI. Run setup again."
SectionEnd

Section "Uninstall"
  Delete "$INSTDIR\lunacy-ui.exe"
  IfErrors 0 +2
    Abort "Close Lunacy UI and try uninstalling again."
  Delete "$SMPROGRAMS\Lunacy UI.lnk"
  DeleteRegKey HKCU "${ARP}"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
SectionEnd
