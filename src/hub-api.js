// Общие помощники окна хаба и аддонов: тосты, подтверждения, консоль,
// вызовы команд аддонов и события. Аддоны используют window.ZapretHub.
(function () {
  'use strict';
  const { invoke: tauriInvoke } = window.__TAURI__.core;

  function $id(id) { return document.getElementById(id); }
  function escapeHtml(s) {
    return String(s).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');
  }
  // ---- Глобальная консоль (bottom drawer) ---------------------------------
  // Ограничение действует только на #versionsLog: остальные логи
  // (#log, #trashLog, #fileLog) остаются локальными и растут как раньше.
  const LOG_DRAWER_LIMIT = 100;

  // Высота выезжающей панели зависит от числа строк: при 1–2 строках не
  // нужно оставлять под ней 220 пустых пикселей. Заголовок — 36 px, тело
  // ограничено 168 px (box-sizing: border-box), рамка сверху — 1 px, поэтому
  // отступ под панель равен её фактической высоте.
  function syncLogDrawerSpace() {
    const drawer = $id('logDrawer');
    const body = $id('versionsLog');
    if (!drawer || !body) return;
    const count = body.childElementCount;
    const content = drawer.classList.contains('is-open') && count > 0
      ? Math.min(168, body.scrollHeight)
      : 0;
    const space = count > 0 ? 36 + 1 + content : 0;
    document.body.style.setProperty('--log-drawer-space', space + 'px');
  }

  function syncLogDrawer() {
    const drawer = $id('logDrawer');
    const body = $id('versionsLog');
    if (!drawer || !body) return;
    const count = body.childElementCount;
    drawer.hidden = count === 0;
    document.body.classList.toggle('has-log-drawer', count > 0);
    const badge = $id('logDrawerCount');
    if (badge) badge.textContent = String(count);
    syncLogDrawerSpace();
  }

  function setLogDrawerOpen(open) {
    const drawer = $id('logDrawer');
    if (!drawer) return;
    drawer.classList.toggle('is-open', open);
    document.body.classList.toggle('log-drawer-open', open);
    const toggle = $id('logDrawerToggle');
    if (toggle) toggle.setAttribute('aria-expanded', String(open));
    const hint = $id('logDrawerHint');
    if (hint) hint.textContent = open ? 'Свернуть' : 'Развернуть';
    syncLogDrawerSpace();

    if (open) {
      const body = $id('versionsLog');
      if (!body) return;
      body.scrollTop = body.scrollHeight;
      // max-height анимируется 220 мс: до конца анимации scrollHeight
      // ещё не отражает итоговую высоту панели.
      setTimeout(() => { body.scrollTop = body.scrollHeight; }, 240);
    }
  }

  $id('logDrawerToggle').onclick = () => {
    setLogDrawerOpen(!$id('logDrawer').classList.contains('is-open'));
  };

  // При изменении ширины окна строки переносятся и scrollHeight меняется:
  // без пересчёта отступ под панель остался бы от прежней раскладки.
  window.addEventListener('resize', syncLogDrawerSpace);
  function logTo(el, msg, cls) {
    if (!el) return;
    const d = document.createElement('div');
    d.className = 'log-line ' + (cls || '');
    // Текст приходит из файлов и вывода процессов: разметку здесь не исполняем.
    if (msg instanceof Node) d.appendChild(msg);
    else d.textContent = String(msg);

    const isDrawer = el.id === 'versionsLog';
    if (isDrawer) {
      // Держим только последние 100 строк, иначе панель растёт бесконечно.
      while (el.childElementCount >= LOG_DRAWER_LIMIT) el.firstElementChild.remove();
    }

    el.appendChild(d);

    if (isDrawer) {
      syncLogDrawer();
      // Новое сообщение само раскрывает панель: иначе лог «Старт/Стоп»
      // не видно, когда открыта вкладка «Списки» или «Импорт».
      setLogDrawerOpen(true);
    }

    el.scrollTop = el.scrollHeight;
  }

  function runToastCallback(callback) {
    try {
      Promise.resolve(callback()).catch((error) => console.warn('Toast callback failed', error));
    } catch (error) {
      console.warn('Toast callback failed', error);
    }
  }

  function showToast(message, type = 'info', options = null) {
    const host = $id('toastContainer');
    if (!host) return;
    const toast = document.createElement('div');
    toast.className = 'toast toast-' + (type === 'success' || type === 'error' ? type : 'info');
    toast.setAttribute('role', type === 'error' ? 'alert' : 'status');
    toast.textContent = String(message);
    toast.addEventListener('click', () => dismissToast(toast, 'dismiss'));
    if (typeof options?.onDismiss === 'function') toast.__onDismiss = options.onDismiss;

    if (options?.actionLabel && typeof options.onAction === 'function') {
      const action = document.createElement('button');
      action.type = 'button';
      action.className = 'toast-action';
      action.textContent = options.actionLabel;
      action.addEventListener('click', (event) => {
        event.stopPropagation();
        // Повторный клик до удаления тоста не должен запускать действие дважды.
        if (toast.classList.contains('is-leaving')) return;
        dismissToast(toast, 'action');
        runToastCallback(options.onAction);
      });
      toast.appendChild(action);
    }

    if (options?.cancelLabel) {
      const cancel = document.createElement('button');
      cancel.type = 'button';
      cancel.className = 'toast-action toast-cancel';
      cancel.textContent = options.cancelLabel;
      cancel.addEventListener('click', (event) => {
        event.stopPropagation();
        dismissToast(toast, 'dismiss');
      });
      toast.appendChild(cancel);
    }

    host.appendChild(toast);
    while (host.children.length > 4) host.firstElementChild.remove();
    setTimeout(() => dismissToast(toast, 'timeout'), options?.timeout ?? 4200);
  }

  function dismissToast(toast, reason = 'dismiss') {
    if (!toast || !toast.isConnected || toast.classList.contains('is-leaving')) return;
    toast.classList.add('is-leaving');
    if (reason === 'dismiss' && typeof toast.__onDismiss === 'function') {
      const callback = toast.__onDismiss;
      toast.__onDismiss = null;
      runToastCallback(callback);
    }
    setTimeout(() => toast.remove(), 180);
  }
  let confirmResolve = null;
  let confirmKeyHandler = null;

  function showConfirm(message) {
    return new Promise((resolve) => {
      // Второй запрос поверх открытого окна: прежний считаем отменённым,
      // иначе его обработчик ждал бы ответа вечно.
      if (confirmResolve) confirmResolve(false);
      if (confirmKeyHandler) {
        document.removeEventListener('keydown', confirmKeyHandler);
        confirmKeyHandler = null;
      }
      confirmResolve = resolve;

      const modal = $id('customConfirm');
      $id('confirmMessage').textContent = message;
      modal.classList.add('is-open');

      const btnYes = $id('confirmYes');
      const btnNo = $id('confirmNo');

      btnYes.onclick = null;
      btnNo.onclick = null;

      const close = (result) => {
        modal.classList.remove('is-open');
        if (confirmKeyHandler === onKey) {
          document.removeEventListener('keydown', onKey);
          confirmKeyHandler = null;
        }
        if (confirmResolve === resolve) confirmResolve = null;
        resolve(result);
      };
      const onKey = (event) => {
        if (event.key === 'Escape') {
          event.preventDefault();
          close(false);
        }
      };
      confirmKeyHandler = onKey;
      document.addEventListener('keydown', onKey);

      btnYes.onclick = () => close(true);
      btnNo.onclick = () => close(false);
      btnNo.focus();
    });
  }

  // Команды самого хаба и плагинов Tauri идут напрямую, остальные — в бэкенд аддона.
  const HUB_COMMANDS = new Set(['install_app_update', 'create_start_menu_shortcut']);

  async function invoke(addonId, command, args) {
    if (command.startsWith('plugin:') || HUB_COMMANDS.has(command)) {
      return tauriInvoke(command, args);
    }
    return tauriInvoke('addon_call', { addon: addonId, command, params: args || {} });
  }

  // События всех аддонов приходят одним событием addon-event: хаб раскладывает
  // их по паре «аддон + имя события».
  const eventHandlers = new Map();
  let eventsBound = false;
  function bindEvents() {
    if (eventsBound) return;
    const event = window.__TAURI__?.event;
    if (!event?.listen) return;
    eventsBound = true;
    event.listen('addon-event', (message) => {
      const { addon, event: name, payload } = message?.payload || {};
      const handlers = eventHandlers.get(addon + ':' + name) || [];
      handlers.forEach((handler) => {
        try { handler({ payload }); } catch (err) { console.error(err); }
      });
    });
  }
  function on(addonId, eventName, handler) {
    bindEvents();
    const key = addonId + ':' + eventName;
    if (!eventHandlers.has(key)) eventHandlers.set(key, []);
    eventHandlers.get(key).push(handler);
  }

  function withTimeout(promise, ms, message) {
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(message)), ms);
      Promise.resolve(promise).then(
        value => { clearTimeout(timer); resolve(value); },
        error => { clearTimeout(timer); reject(error); }
      );
    });
  }
  // Доступно аддонам по имени withTimeout (они выполняются в том же окне).
  window.withTimeout = withTimeout;

  window.ZapretHub = {
    $id, escapeHtml, logTo, showToast, showConfirm, invoke, on, tauriInvoke,
    open: window.__TAURI__.dialog.open,
    withTimeout,
  };
})();
