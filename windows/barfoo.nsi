; barfoo installer for 64-bit Windows 10/11. Rebuilt to do what the previous barfoo-setup.exe did:
; install to Program Files\barfoo, Start menu and (optional) desktop shortcuts, "Open with"
; entry for the audio types, uninstaller, and a "Start barfoo" box on the last page.
Unicode true
SetCompressor /SOLID lzma
SetCompressorDictSize 32
ManifestSupportedOS Win10
ManifestDPIAware true
RequestExecutionLevel admin

!define NAME "barfoo"
!define VERSION "0.1.4"
!ifndef STAGE
  !define STAGE "stage"
!endif

!include MUI2.nsh
!include x64.nsh

Name "${NAME}"
OutFile "barfoo-setup.exe"
InstallDir "$PROGRAMFILES64\barfoo"

VIProductVersion "0.1.4.0"
VIAddVersionKey "ProductName" "barfoo"
VIAddVersionKey "FileDescription" "barfoo installer"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"

!define MUI_ICON "${STAGE}\..\barfoo.ico"
!define MUI_UNICON "${STAGE}\..\barfoo.ico"
; Through Explorer, so barfoo runs with the user's own rights, not the installer's: files can then be
; dragged onto it, and "Open with" reaches it.
!define MUI_FINISHPAGE_RUN
!define MUI_FINISHPAGE_RUN_FUNCTION StartBarfoo
!define MUI_FINISHPAGE_RUN_TEXT "Start barfoo"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_OK|MB_ICONSTOP "barfoo needs 64-bit Windows."
    Abort
  ${EndIf}
  SetRegView 64
  ; An earlier version's folder, unless /D= names one. InstallDirRegKey would look for it in the registry
  ; of 32-bit programs, whatever SetRegView says.
  ${If} $INSTDIR == "$PROGRAMFILES64\barfoo"
    ReadRegStr $0 HKLM "Software\barfoo" "InstallDir"
    ${If} $0 != ""
      StrCpy $INSTDIR $0
    ${EndIf}
  ${EndIf}
FunctionEnd

Function StartBarfoo
  Exec '"$WINDIR\explorer.exe" "$INSTDIR\barfoo.exe"'
FunctionEnd

Function un.onInit
  SetRegView 64
FunctionEnd

Section "barfoo (required)" SecMain
  SectionIn RO
  SetShellVarContext all
  SetOutPath "$INSTDIR"
  File /r "${STAGE}\*.*"
  ; Earlier versions had the player in barfoo-app.exe, started by barfoo.exe. The taskbar may have it
  ; pinned, so where there was one it stays, as a copy. (Not a link: an older installer run later writes
  ; different files to the two names.)
  ${If} ${FileExists} "$INSTDIR\barfoo-app.exe"
    CopyFiles /SILENT "$INSTDIR\barfoo.exe" "$INSTDIR\barfoo-app.exe"
  ${EndIf}
  WriteUninstaller "$INSTDIR\Uninstall.exe"

  WriteRegStr HKLM "Software\barfoo" "InstallDir" "$INSTDIR"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\barfoo" "DisplayName" "barfoo"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\barfoo" "DisplayVersion" "${VERSION}"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\barfoo" "DisplayIcon" "$INSTDIR\barfoo.exe"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\barfoo" "InstallLocation" "$INSTDIR"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\barfoo" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\barfoo" "NoModify" 1
  WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\barfoo" "NoRepair" 1

  ; An "Open with" entry a user has for barfoo.exe goes before the one below, and Windows makes one when
  ; barfoo.exe is picked by hand: it could go on starting an older copy in another folder. Every user
  ; signed in gets this one instead (the installer may run as another user, the administrator).
  StrCpy $0 0
  ${Do}
    EnumRegKey $1 HKU "" $0
    ${If} $1 == ""
      ${ExitDo}
    ${EndIf}
    DeleteRegKey HKU "$1\Software\Classes\Applications\barfoo.exe"
    IntOp $0 $0 + 1
  ${Loop}

  ; Listed under "Open with" for the audio types.
  WriteRegStr HKLM "Software\Classes\Applications\barfoo.exe" "FriendlyAppName" "barfoo"
  WriteRegStr HKLM "Software\Classes\Applications\barfoo.exe\DefaultIcon" "" "$INSTDIR\barfoo.exe,0"
  WriteRegStr HKLM "Software\Classes\Applications\barfoo.exe\shell\open\command" "" '"$INSTDIR\barfoo.exe" "%1"'
  !macro TYPE ext
    WriteRegStr HKLM "Software\Classes\Applications\barfoo.exe\SupportedTypes" "${ext}" ""
  !macroend
  !insertmacro TYPE ".flac"
  !insertmacro TYPE ".wav"
  !insertmacro TYPE ".mp3"
  !insertmacro TYPE ".m4a"
  !insertmacro TYPE ".aac"
  !insertmacro TYPE ".ogg"
  !insertmacro TYPE ".opus"
  !insertmacro TYPE ".wv"
  !insertmacro TYPE ".ape"
  !insertmacro TYPE ".aif"
  !insertmacro TYPE ".aiff"
  !insertmacro TYPE ".dsf"
  !insertmacro TYPE ".dff"
  !insertmacro TYPE ".iso"
  !insertmacro TYPE ".cue"
  !insertmacro TYPE ".mka"
  !insertmacro TYPE ".wma"
  !insertmacro TYPE ".mp2"
  !insertmacro TYPE ".ac3"
  !insertmacro TYPE ".eac3"
  !insertmacro TYPE ".ec3"
  !insertmacro TYPE ".dts"
  !insertmacro TYPE ".dtshd"
  !insertmacro TYPE ".thd"
  !insertmacro TYPE ".truehd"
  !insertmacro TYPE ".mlp"
  !insertmacro TYPE ".wave"
  !insertmacro TYPE ".w64"
  !insertmacro TYPE ".aifc"
  !insertmacro TYPE ".oga"
  !insertmacro TYPE ".tta"
  !insertmacro TYPE ".tak"
  !insertmacro TYPE ".mpc"
  !insertmacro TYPE ".m3u"
  !insertmacro TYPE ".m3u8"
  !insertmacro TYPE ".fpl"
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'

  CreateDirectory "$SMPROGRAMS\barfoo"
  CreateShortcut "$SMPROGRAMS\barfoo\barfoo.lnk" "$INSTDIR\barfoo.exe" "" "$INSTDIR\barfoo.exe" 0
  CreateShortcut "$SMPROGRAMS\barfoo\Uninstall barfoo.lnk" "$INSTDIR\Uninstall.exe"
SectionEnd

Section "Desktop shortcut" SecDesktop
  SetShellVarContext all
  CreateShortcut "$DESKTOP\barfoo.lnk" "$INSTDIR\barfoo.exe" "" "$INSTDIR\barfoo.exe" 0
SectionEnd

Section "Uninstall"
  SetShellVarContext all
  Delete "$DESKTOP\barfoo.lnk"
  Delete "$SMPROGRAMS\barfoo\barfoo.lnk"
  Delete "$SMPROGRAMS\barfoo\Uninstall barfoo.lnk"
  RMDir "$SMPROGRAMS\barfoo"

  DeleteRegKey HKLM "Software\Classes\Applications\barfoo.exe"
  DeleteRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\barfoo"
  DeleteRegKey HKLM "Software\barfoo"
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'

  ; Only what the installer put there: playlists (%LOCALAPPDATA%\barfoo) and settings
  ; (%APPDATA%\barfoo) are left alone.
  Delete "$INSTDIR\*.dll"
  Delete "$INSTDIR\barfoo.exe"
  Delete "$INSTDIR\barfoo-app.exe"
  Delete "$INSTDIR\barfoo-cli.exe"
  Delete "$INSTDIR\gdbus.exe"
  Delete "$INSTDIR\barfoo-remote.apk"
  Delete "$INSTDIR\README.txt"
  Delete "$INSTDIR\keep-playlist"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir /r "$INSTDIR\licenses"
  RMDir /r "$INSTDIR\share"
  RMDir "$INSTDIR"
SectionEnd
