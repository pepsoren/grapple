; "Delete the application data" in the uninstaller: Tauri only knows the folders named after the app id. grapple keeps
; its own in %LOCALAPPDATA%\grapple, next to the program, so every part is named here: anything else in there stays.
!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $DeleteAppDataCheckboxState = 1
  ${AndIf} $UpdateMode <> 1
    SetShellVarContext current
    Delete "$LOCALAPPDATA\grapple\*.db"
    Delete "$LOCALAPPDATA\grapple\*.db-wal"
    Delete "$LOCALAPPDATA\grapple\*.db-shm"
    Delete "$LOCALAPPDATA\grapple\grapple.log"
    Delete "$LOCALAPPDATA\grapple\grapple.old.log"
    RMDir /r "$LOCALAPPDATA\grapple\art"
    RMDir /r "$LOCALAPPDATA\grapple\cache"
    RMDir /r "$LOCALAPPDATA\grapple\eos-overlay"
    RMDir /r "$LOCALAPPDATA\grapple\logs"
    RMDir /r "$LOCALAPPDATA\grapple\store-web"
    RMDir "$LOCALAPPDATA\grapple"
    Delete "$APPDATA\grapple\theme.css"
    RMDir "$APPDATA\grapple"
  ${EndIf}
!macroend
