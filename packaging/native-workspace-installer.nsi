Unicode true
!include "MUI2.nsh"

Name "Kvalah Workspace 0.10.0"
OutFile "${KVALAH_OUTPUT}"
InstallDir "$PROGRAMFILES64\Kvalah Workspace"
RequestExecutionLevel admin
ManifestSupportedOS all
VIProductVersion "0.10.0.0"
VIAddVersionKey "ProductName" "Kvalah Workspace"
VIAddVersionKey "ProductVersion" "0.10.0"
VIAddVersionKey "FileVersion" "0.10.0"
VIAddVersionKey "FileDescription" "Kvalah Workspace setup"
!uninstfinalize '"${KVALAH_PWSH}" -NoProfile -File "${KVALAH_SIGNER}" -Action SignUninstaller -Uninstaller "%1"' = 0

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_LICENSE "${KVALAH_LICENSE}"
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

Section "Kvalah Workspace"
    SetShellVarContext all
    SetRegView 64
    IfFileExists "$INSTDIR\*.*" 0 empty_install
        Abort "This installer requires an empty Kvalah Workspace installation directory."
    empty_install:
    !include "${KVALAH_INSTALL}"
    SetOutPath "$INSTDIR"
    WriteUninstaller "$INSTDIR\Uninstall.exe"
    CreateShortcut "$SMPROGRAMS\Kvalah Workspace.lnk" "$INSTDIR\Kvalah.exe"
    WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\KvalahWorkspaceNative" "DisplayName" "Kvalah Workspace"
    WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\KvalahWorkspaceNative" "DisplayVersion" "0.10.0"
    WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\KvalahWorkspaceNative" "UninstallString" '$\"$INSTDIR\Uninstall.exe$\"'
SectionEnd

Section "Uninstall"
    SetShellVarContext all
    SetRegView 64
    Delete "$SMPROGRAMS\Kvalah Workspace.lnk"
    !include "${KVALAH_REMOVE}"
    Delete "$INSTDIR\Uninstall.exe"
    RMDir "$INSTDIR"
    DeleteRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\KvalahWorkspaceNative"
SectionEnd
