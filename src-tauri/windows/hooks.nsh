; Хуки NSIS-инсталлятора Zapret Tools (подключается через bundle.windows.nsis.installerHooks).
;
; Перед копированием файлов предлагаем добавить папку установки в исключения
; Windows Defender: свитчер ставит хук клавиатуры, и ML-эвристика Defender
; иногда помечает zapret-tools.exe как Trojan:Win32/Bearfoos.B!ml и удаляет его
; прямо во время установки. Вопрос задаётся только в обычной установке:
; тихая установка (обновление, redeploy) его пропускает.

!macro NSIS_HOOK_PREINSTALL
  IfSilent zt_defender_skip

  MessageBox MB_YESNO|MB_ICONQUESTION "Добавить папку установки в исключения Windows Defender?$\r$\n$\r$\nСвитчер раскладки ставит хук клавиатуры, поэтому Defender иногда считает zapret-tools.exe трояном. Исключение не даст ему удалить программу.$\r$\n$\r$\nПотребуются права администратора." IDNO zt_defender_skip

  ; Скрипт пишем только ASCII: путь установки (может быть с кириллицей)
  ; передаётся аргументом командной строки в Unicode.
  Delete "$TEMP\zt_defender_exclusion.ps1"
  Delete "$TEMP\zt_defender_exclusion.done"
  FileOpen $0 "$TEMP\zt_defender_exclusion.ps1" w
  FileWrite $0 "param([string]$$Path, [string]$$Done)$\r$\n"
  FileWrite $0 "$$ErrorActionPreference = 'SilentlyContinue'$\r$\n"
  FileWrite $0 "if ($$Path) { Add-MpPreference -ExclusionPath $$Path }$\r$\n"
  FileWrite $0 "if ($$Done) { Set-Content -Path $$Done -Value 'ok' }$\r$\n"
  FileClose $0

  ExecShell "runas" "powershell.exe" "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File $\"$TEMP\zt_defender_exclusion.ps1$\" -Path $\"$INSTDIR$\" -Done $\"$TEMP\zt_defender_exclusion.done$\"" SW_HIDE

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
