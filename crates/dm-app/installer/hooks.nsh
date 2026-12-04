; dm's additions to Tauri's NSIS installer. All of it is for the current user (HKCU)
; and is taken back on uninstall:
; - the browser helper (native-messaging host) for Chrome, Edge, Chromium, Brave and
;   Firefox: each browser's key points at a manifest next to dm-host.exe;
; - magnet: links open in dm. Whatever opened them before (for this user: its command
;   and icon) is kept and put back on uninstall. (.torrent files are Tauri's own
;   fileAssociations, which keep and restore the previous owner the same way.)
;
; Uninstalling also removes dm's "start with the system" entry (Settings) when it
; names this copy of dm.

!define DM_HOST_KEY "NativeMessagingHosts\app.dm.host"
!define DM_MAGNET_CMD '"$INSTDIR\${MAINBINARYNAME}.exe" "%1"'
!define DM_MAGNET "Software\Classes\magnet"

; Tauri's .torrent association saves whatever .torrent points at as its backup, so a
; reinstall would save dm's own class over the previous owner's and uninstalling would
; then leave .torrent pointing at nothing. dm notes the real previous owner first.
!macro NSIS_HOOK_PREINSTALL
  ReadRegStr $0 HKCU "Software\Classes\.torrent" ""
  StrCmp $0 "dm.torrent" dm_torrent_noted 0
    WriteRegStr HKCU "Software\dm\Before" "torrent_class" "$0"
  dm_torrent_noted:
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ; Tauri's backup = the previous owner dm noted (empty: there was none).
  ReadRegStr $0 HKCU "Software\dm\Before" "torrent_class"
  WriteRegStr HKCU "Software\Classes\.torrent" "dm.torrent_backup" "$0"

  WriteRegStr HKCU "Software\Google\Chrome\${DM_HOST_KEY}" "" "$INSTDIR\app.dm.host.json"
  WriteRegStr HKCU "Software\Microsoft\Edge\${DM_HOST_KEY}" "" "$INSTDIR\app.dm.host.json"
  WriteRegStr HKCU "Software\Chromium\${DM_HOST_KEY}" "" "$INSTDIR\app.dm.host.json"
  WriteRegStr HKCU "Software\BraveSoftware\Brave-Browser\${DM_HOST_KEY}" "" "$INSTDIR\app.dm.host.json"
  WriteRegStr HKCU "Software\Mozilla\${DM_HOST_KEY}" "" "$INSTDIR\app.dm.host.firefox.json"

  ; Keep what opened magnet links before (unless it was already this dm: a reinstall).
  ReadRegStr $0 HKCU "${DM_MAGNET}\shell\open\command" ""
  StrCmp $0 '${DM_MAGNET_CMD}' dm_magnet_kept 0
  StrCmp $0 "" dm_magnet_kept 0
    WriteRegStr HKCU "Software\dm\Before" "magnet_command" "$0"
    ReadRegStr $1 HKCU "${DM_MAGNET}\DefaultIcon" ""
    WriteRegStr HKCU "Software\dm\Before" "magnet_icon" "$1"
    ReadRegStr $1 HKCU "${DM_MAGNET}" ""
    WriteRegStr HKCU "Software\dm\Before" "magnet_name" "$1"
  dm_magnet_kept:
  ReadRegStr $1 HKCU "${DM_MAGNET}" ""
  StrCmp $1 "" 0 +2
    WriteRegStr HKCU "${DM_MAGNET}" "" "URL:Magnet link"
  WriteRegStr HKCU "${DM_MAGNET}" "URL Protocol" ""
  WriteRegStr HKCU "${DM_MAGNET}\DefaultIcon" "" "$INSTDIR\${MAINBINARYNAME}.exe,0"
  WriteRegStr HKCU "${DM_MAGNET}\shell\open\command" "" '${DM_MAGNET_CMD}'
!macroend

; Undoing happens after Tauri's uninstall steps (not before): the uninstall can still
; stop at its "is dm running?" check (an antivirus holding dm-app.exe open makes a
; silent uninstall give up), and dm must then stay fully registered.
!macro NSIS_HOOK_POSTUNINSTALL
  DeleteRegKey HKCU "Software\Google\Chrome\${DM_HOST_KEY}"
  DeleteRegKey HKCU "Software\Microsoft\Edge\${DM_HOST_KEY}"
  DeleteRegKey HKCU "Software\Chromium\${DM_HOST_KEY}"
  DeleteRegKey HKCU "Software\BraveSoftware\Brave-Browser\${DM_HOST_KEY}"
  DeleteRegKey HKCU "Software\Mozilla\${DM_HOST_KEY}"

  ; Only if magnet links still open in this dm: put back what was there, or nothing.
  ReadRegStr $0 HKCU "${DM_MAGNET}\shell\open\command" ""
  StrCmp $0 '${DM_MAGNET_CMD}' 0 dm_magnet_done
    ReadRegStr $1 HKCU "Software\dm\Before" "magnet_command"
    StrCmp $1 "" 0 dm_magnet_restore
      DeleteRegKey HKCU "${DM_MAGNET}"
      Goto dm_magnet_done
    dm_magnet_restore:
      WriteRegStr HKCU "${DM_MAGNET}\shell\open\command" "" "$1"
      ReadRegStr $1 HKCU "Software\dm\Before" "magnet_icon"
      WriteRegStr HKCU "${DM_MAGNET}\DefaultIcon" "" "$1"
      ReadRegStr $1 HKCU "Software\dm\Before" "magnet_name"
      WriteRegStr HKCU "${DM_MAGNET}" "" "$1"
  dm_magnet_done:
  ; Starting with the system, if it was this dm's (Settings): it would run nothing now.
  ReadRegStr $0 HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "dm"
  StrCmp $0 '"$INSTDIR\${MAINBINARYNAME}.exe" --tray' 0 dm_run_done
    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "dm"
    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run" "dm"
  dm_run_done:
  ; Only dm's own note (Tauri keeps the install folder under Software\dm\dm).
  DeleteRegKey HKCU "Software\dm\Before"
  DeleteRegKey /ifempty HKCU "Software\dm"

  ; Tauri has put .torrent back to its previous owner: drop its backup note, and if
  ; there was no previous owner, the empty value and key it leaves.
  DeleteRegValue HKCU "Software\Classes\.torrent" "dm.torrent_backup"
  ReadRegStr $0 HKCU "Software\Classes\.torrent" ""
  StrCmp $0 "" 0 dm_torrent_done
    DeleteRegValue HKCU "Software\Classes\.torrent" ""
    DeleteRegKey /ifempty HKCU "Software\Classes\.torrent"
  dm_torrent_done:
!macroend
