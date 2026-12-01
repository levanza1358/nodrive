; NSIS hooks injected into Tauri's generated installer.nsi (bundle.windows.nsis.installerHooks).
;
; A real uninstall must leave nothing behind. The stock template only removes $INSTDIR when it is
; already empty and only touches $APPDATA\$BUNDLEID, which this app never uses: every client file
; lives in %LOCALAPPDATA%\NoDrive (the same folder as the binary for a currentUser install) and the
; saved password sits in Windows Credential Manager. Left alone, reinstalling would find the old
; settings, baselines, and credential and skip first-run setup.
;
; /UPDATE installs (the in-place upgrade path) skip all of this, so upgrading keeps the config.
; Synchronised user files live in the folder the user picked and are never touched here.

!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $UpdateMode <> 1
    ; Saved password: keyring uses the default Windows target name "{user}.{service}".
    nsExec::ExecToLog 'cmdkey /delete:sync-password.NoDrive'
    Pop $0

    ; Settings, profiles, activity history, logs, and the binary itself for a currentUser install,
    ; which puts $INSTDIR in the same folder.
    RMDir /r "$LOCALAPPDATA\NoDrive"
  ${EndIf}
!macroend
