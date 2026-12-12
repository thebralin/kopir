; Правило фаервола на всю программу: поиск устройств и входящие подключения.
; profile=any, потому что новая домашняя сеть в Windows по умолчанию считается общедоступной.
!macro NSIS_HOOK_POSTINSTALL
  nsExec::Exec 'netsh advfirewall firewall delete rule name="Kopir"'
  nsExec::Exec 'netsh advfirewall firewall add rule name="Kopir" dir=in action=allow program="$INSTDIR\kopir.exe" enable=yes profile=any'
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  nsExec::Exec 'netsh advfirewall firewall delete rule name="Kopir"'
!macroend
