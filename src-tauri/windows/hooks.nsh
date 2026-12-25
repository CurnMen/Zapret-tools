; Хуки NSIS-инсталлятора Zapret Tools (подключается через bundle.windows.nsis.installerHooks).
;
; Перед копированием файлов предлагаем добавить в исключения Windows Defender
; папку установки и папку данных с аддонами (%APPDATA%\com.zapret.tools):
; ML-эвристика Defender иногда ошибочно помечает zapret-tools.exe и
; zapret-addon.exe как Trojan:Win32/Bearfoos.*!ml и удаляет их.
; Вопрос задаётся только в обычной установке:
; тихая установка (обновление, redeploy) его пропускает.

!macro NSIS_HOOK_PREINSTALL
  IfSilent zt_defender_skip

  MessageBox MB_YESNO|MB_ICONQUESTION "Zapret Tools — открытая программа для обхода блокировок. Windows Defender иногда ошибочно считает её вирусом и удаляет.$\r$\n$\r$\nДобавить программу и её аддоны в исключения Defender, чтобы они не пропадали?$\r$\n$\r$\nWindows запросит подтверждение администратора." IDNO zt_defender_skip

  ; Скрипт пишем только ASCII: путь установки (может быть с кириллицей)
  ; передаётся аргументом командной строки в Unicode.
  Delete "$TEMP\zt_defender_exclusion.ps1"
  Delete "$TEMP\zt_defender_exclusion.done"
  FileOpen $0 "$TEMP\zt_defender_exclusion.ps1" w
  FileWrite $0 "param([string]$$InstallDir, [string]$$AddonsDir, [string]$$Done)$\r$\n"
  FileWrite $0 "$$ErrorActionPreference = 'SilentlyContinue'$\r$\n"
  FileWrite $0 "foreach ($$p in @($$InstallDir, $$AddonsDir)) { if ($$p) { Add-MpPreference -ExclusionPath $$p } }$\r$\n"
  FileWrite $0 "foreach ($$pr in @('zapret-tools.exe', 'zapret-addon.exe')) { Add-MpPreference -ExclusionProcess $$pr }$\r$\n"
  FileWrite $0 "if ($$Done) { Set-Content -Path $$Done -Value 'ok' }$\r$\n"
  FileClose $0

  ExecShell "runas" "powershell.exe" "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File $\"$TEMP\zt_defender_exclusion.ps1$\" -InstallDir $\"$INSTDIR$\" -AddonsDir $\"$APPDATA\com.zapret.tools$\" -Done $\"$TEMP\zt_defender_exclusion.done$\"" SW_HIDE

  ; Ждём до 20 секунд: подтверждение UAC и команду Add-MpPreference.
  StrCpy $1 0
  zt_defender_wait:
    IfFileExists "$TEMP\zt_defender_exclusion.done" zt_defender_done
    IntOp $1 $1 + 1
    IntCmp $1 40 zt_defender_done zt_defender_wait zt_defender_done
    Sleep 500
    Goto zt_defender_wait

  zt_defender_done:
  Delete "$TEMP\zt_defender_exclusion.ps1"
  Delete "$TEMP\zt_defender_exclusion.done"
  zt_defender_skip:
!macroend
