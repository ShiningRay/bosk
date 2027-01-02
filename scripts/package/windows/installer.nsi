; NSIS installer script for Bosk (compile via makensis /DVERSION=0.1.0 /DSRCDIR=<stage-dir> /DOUTFILE=Bosk-setup.exe scripts/package/windows/installer.nsi)
; Installs per-user to %LOCALAPPDATA%\Bosk (no admin required).
; Uninstall intentionally does NOT touch %APPDATA%\bosk (user settings/layout).

Unicode true

!ifndef VERSION
  !define VERSION "0.1.0"
!endif
!ifndef SRCDIR
  !define SRCDIR "..\..\target\release"
!endif
!ifndef OUTFILE
  !define OUTFILE "Bosk-setup.exe"
!endif

!include "MUI2.nsh"

Name "Bosk ${VERSION}"
OutFile "${OUTFILE}"
InstallDir "$LOCALAPPDATA\Bosk"
RequestExecutionLevel user
ShowInstDetails show
ShowUninstDetails show

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_WELCOME
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_UNPAGE_FINISH

!insertmacro MUI_LANGUAGE "English"

Section "Bosk" SecMain
  SetOutPath "$INSTDIR"
  File "${SRCDIR}\ui-workbench.exe"
  File "${SRCDIR}\README.md"
  File "${SRCDIR}\LICENSE"
  File "${SRCDIR}\version.json"

  SetOutPath "$INSTDIR\docs"
  File /r "${SRCDIR}\docs\*"
  SetOutPath "$INSTDIR"

  CreateShortcut "$SMPROGRAMS\Bosk.lnk" "$INSTDIR\ui-workbench.exe"
  WriteUninstaller "$INSTDIR\Uninstall.exe"

  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Bosk" "DisplayName" "Bosk"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Bosk" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Bosk" "Publisher" "ShiningRay"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Bosk" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Bosk" "DisplayIcon" "$INSTDIR\ui-workbench.exe"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Bosk" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Bosk" "NoModify" 1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Bosk" "NoRepair" 1
SectionEnd

Section "Uninstall"
  Delete "$INSTDIR\ui-workbench.exe"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\version.json"
  RMDir /r "$INSTDIR\docs"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
  Delete "$SMPROGRAMS\Bosk.lnk"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Bosk"
  ; Keep user data in %APPDATA%\bosk on purpose.
SectionEnd
