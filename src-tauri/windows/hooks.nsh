; Хуки NSIS-инсталлятора Zapret Tools (подключается через bundle.windows.nsis.installerHooks).
;
; Перед копированием файлов показываем простое объяснение и предлагаем
; добавить в исключения Windows Defender папку установки и папку данных
; с аддонами (%APPDATA%\com.zapret.tools): сам хаб Defender не
; трогает, но аддоны (zapret-addon.exe и др.) эвристика иногда ошибочно
; помечает как Trojan:Win32/Bearfoos.*!ml и удаляет.
; При отказе показываем предупреждение. Вопрос задаётся только в обычной
; установке: тихая установка (обновление, redeploy) его пропускает.

!macro NSIS_HOOK_PREINSTALL
  IfSilent zt_defender_skip

  MessageBox MB_YESNO|MB_ICONINFORMATION "Zapret Tools — открытая программа для обхода блокировок. Сам хаб безопасен, и Windows Defender на него не жалуется.$\r$\n$\r$\nЖалобы бывают только на аддоны — отдельные маленькие программы (например, Zapret или свитчер раскладки). Defender иногда по ошибке принимает их за вирусы и удаляет, хотя вреда в них нет.$\r$\n$\r$\nЧтобы аддоны не пропадали, добавьте папку программы и папку аддонов в исключения Defender.$\r$\n$\r$\nНажмите «Да», чтобы добавить (Windows попросит подтверждение администратора). Нажмите «Нет», чтобы пропустить.$\r$\n$\r$\nЕсли пропустить, Defender может удалить аддоны, и ими нельзя будет пользоваться." IDNO zt_defender_warn

  ; Скрипт пишем только ASCII: пути (могут быть с кириллицей)
  ; передаются аргументами командной строки в Unicode.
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
  Goto zt_defender_skip

  zt_defender_warn:
  MessageBox MB_OK|MB_ICONEXCLAMATION "Исключения не добавлены.$\r$\n$\r$\nЕсли Defender удалит аддоны, ими нельзя будет пользоваться. Разрешить их можно вручную: «Безопасность Windows» → «Журнал защиты»."

  zt_defender_skip:
!macroend
