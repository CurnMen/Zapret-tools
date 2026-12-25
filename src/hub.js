// Хаб: список аддонов, установка пакетов, загрузка интерфейса аддона.
(function () {
  'use strict';
  const Hub = window.ZapretHub;
  const { $id, escapeHtml, showToast, showConfirm, tauriInvoke, open, withTimeout } = Hub;
  const { enable, disable, isEnabled } = window.__TAURI__.autostart;

  // На Windows файлы аддонов отдаёт пользовательский протокол Tauri.
  const ADDON_ORIGIN = 'http://addon.localhost/';
  const FLASH_KEY = 'zapretHub.flash';

  let addons = [];
  // Идёт операция с аддоном: кнопки карточки блокируются, чтобы двойной
  // клик не запустил установку или удаление дважды.
  const addonBusy = new Set();
  function markAddonBusy(id, busy) {
    if (busy) addonBusy.add(id);
    else addonBusy.delete(id);
    renderManager();
  }
  const baseAddons = [
    { id: 'zapret', name: 'Zapret', description: 'Управление версиями Zapret и обход DPI.' },
    { id: 'switcher', name: 'Свитчер раскладки', description: 'Автопереключение раскладки и замена слов.' },
  ];
  let hubConfig = { auto_check_updates: true };
  let licenseStatus = null;
  let activeView = 'manager';
  const loaded = new Map();

  // --- Геометрия окна ---
  const GEOMETRY_KEY = 'zapretTools.windowGeometry';
  const win = window.__TAURI__?.window;
  const appWindow = win?.appWindow ?? win?.getCurrentWindow?.() ?? null;

  async function restoreWindowGeometry() {
    if (!appWindow) return;
    let saved = null;
    try { saved = JSON.parse(localStorage.getItem(GEOMETRY_KEY) || 'null'); } catch { saved = null; }
    if (!saved || !Number.isFinite(saved.width) || !Number.isFinite(saved.height)) return;

    const width = Math.round(saved.width);
    const height = Math.round(saved.height);
    if (width < 800 || height < 600 || width > 6000 || height > 4000) return;

    try {
      if (win.PhysicalSize) await appWindow.setSize(new win.PhysicalSize(width, height));
    } catch { /* размер не применился — остаёмся на дефолтном */ }

    if (!Number.isFinite(saved.x) || !Number.isFinite(saved.y)) return;
    const x = Math.round(saved.x);
    const y = Math.round(saved.y);
    if (Math.abs(x) > 20000 || Math.abs(y) > 20000) return;

    let onScreen = true;
    try {
      if (typeof win.availableMonitors === 'function') {
        const monitors = await win.availableMonitors();
        if (Array.isArray(monitors) && monitors.length > 0) {
          onScreen = monitors.some(m => {
            const p = m.position || { x: 0, y: 0 };
            const s = m.size || { width: 0, height: 0 };
            return x < p.x + s.width && x + width > p.x && y < p.y + s.height && y + height > p.y;
          });
        }
      }
    } catch { /* нет доступа к мониторам — доверяем сохранённым координатам */ }

    if (!onScreen) return;
    try {
      if (win.PhysicalPosition) await appWindow.setPosition(new win.PhysicalPosition(x, y));
    } catch { /* позиция не применилась */ }
  }

  let geometrySaveTimer = null;
  function scheduleGeometrySave() {
    if (!appWindow) return;
    clearTimeout(geometrySaveTimer);
    geometrySaveTimer = setTimeout(async () => {
      try {
        // setSize задаёт размер клиентской области, поэтому сохраняем innerSize,
        // а не outerSize: иначе окно после перезапуска «растёт» на рамку.
        const size = await appWindow.innerSize();
        const position = await appWindow.outerPosition();
        localStorage.setItem(GEOMETRY_KEY, JSON.stringify({
          width: size.width,
          height: size.height,
          x: position.x,
          y: position.y
        }));
      } catch { /* окно ещё не готово */ }
    }, 400);
  }

  async function watchWindowGeometry() {
    if (!appWindow) return;
    try { await appWindow.onResized(scheduleGeometrySave); } catch { /* слушатель недоступен */ }
    try { await appWindow.onMoved(scheduleGeometrySave); } catch { /* слушатель недоступен */ }
  }

  function setAutostartUI(on) {
    $id('btnAutostartLabel').textContent = on ? 'Автозапуск: вкл' : 'Автозапуск: выкл';
    $id('btnAutostart').classList.toggle('is-on', on);
    $id('btnAutostart').setAttribute('aria-pressed', String(on));
  }

  // --- Обновления хаба ---
  let appUpdateInFlight = false;
  let appUpdateTimer = null;
  const APP_UPDATE_INTERVAL_MS = 6 * 60 * 60 * 1000;
  const LICENSE_CHECK_INTERVAL_MS = 6 * 60 * 60 * 1000;

  // withTimeout берётся из Hub (hub-api.js): плагин updater не всегда
  // возвращает управление, если GitHub не отвечает.
  async function runAppUpdateCheck({ silent = false } = {}) {
    if (appUpdateInFlight) return;
    appUpdateInFlight = true;
    try {
      const update = await withTimeout(tauriInvoke('plugin:updater|check'), 5000, 'Сервер не отвечает');
      if (update && update.version) {
        showToast(`Доступна новая версия Zapret Tools ${update.version}.`, 'info', {
          timeout: 60000,
          actionLabel: 'Установить',
          onAction: () => installAppUpdate(update.version),
        });
      } else if (!silent) {
        showToast('У вас последняя версия программы.', 'success');
      }
    } catch (err) {
      if (silent) return;
      const text = String(err && err.message ? err.message : err);
      if (text.includes('Сервер не отвечает')) {
        showToast('Сервер не отвечает', 'error');
        return;
      }
      const isPrivate = /could not fetch a valid release json|releasenotfound|\b(403|404)\b|forbidden|not found|private|unauthorized|authentication/i.test(text);
      showToast(
        isPrivate
          ? 'Не удалось проверить обновления: репозиторий приватный'
          : 'Не удалось проверить обновления: ' + text,
        'error'
      );
    } finally {
      appUpdateInFlight = false;
    }
  }

  function scheduleAppUpdateCheck(delay = 2000) {
    clearTimeout(appUpdateTimer);
    appUpdateTimer = null;
    if (!hubConfig.auto_check_updates) return;
    appUpdateTimer = setTimeout(async () => {
      appUpdateTimer = null;
      await runAppUpdateCheck({ silent: true });
      if (hubConfig.auto_check_updates) scheduleAppUpdateCheck(APP_UPDATE_INTERVAL_MS);
    }, delay);
  }

  async function installAppUpdate(version) {
    showToast(`Устанавливаю Zapret Tools ${version}. Приложение перезапустится.`, 'info', { timeout: 60000 });
    try {
      await tauriInvoke('install_app_update');
    } catch (err) {
      showToast('Не удалось установить обновление: ' + String(err && err.message ? err.message : err), 'error', { timeout: 12000 });
    }
  }

  // --- Список аддонов ---
  function iconHtml(addon) {
    if (addon.icon) {
      return '<img class="addon-nav-icon" src="' + escapeHtml(ADDON_ORIGIN + addon.id + '/' + addon.icon) + '" alt="">';
    }
    return '<svg class="icon"><use href="#i-layers"></use></svg>';
  }

  function addonById(id) {
    return addons.find((item) => item.id === id) || null;
  }

  // --- Порядок вкладок ---
  const TAB_ORDER_KEY = 'zapretHub.tabOrder';
  let lastTabDragAt = 0;

  function loadTabOrder() {
    try {
      const value = JSON.parse(localStorage.getItem(TAB_ORDER_KEY) || '[]');
      return Array.isArray(value) ? value.filter((id) => typeof id === 'string') : [];
    } catch {
      return [];
    }
  }

  function saveTabOrder(ids) {
    try { localStorage.setItem(TAB_ORDER_KEY, JSON.stringify(ids)); } catch { /* порядок не сохранится */ }
  }

  function orderedEnabledAddons() {
    const order = loadTabOrder();
    const rank = (id) => {
      const index = order.indexOf(id);
      return index === -1 ? order.length : index;
    };
    return addons
      .filter((item) => item.enabled)
      .map((item, index) => ({ item, index }))
      .sort((a, b) => rank(a.item.id) - rank(b.item.id) || a.index - b.index)
      .map((entry) => entry.item);
  }

  function renderNav() {
    const tabs = $id('addonTabs');
    const enabled = orderedEnabledAddons();
    const addonTabs = enabled.map((addon) => `
        <button class="workspace-tab ${activeView === addon.id ? 'active' : ''}" type="button" data-view="${escapeHtml(addon.id)}" title="${escapeHtml(addon.description || addon.name)}">
          ${iconHtml(addon)}
          <span class="addon-tab-name">${escapeHtml(addon.name)}</span>
        </button>`).join('');
    tabs.innerHTML = addonTabs + `
        <button id="openManagerBtn" class="workspace-tab hub-tab-manager ${activeView === 'manager' ? 'active' : ''}" type="button" data-view="manager" title="Управление аддонами">
          <svg class="icon"><use href="#i-settings"></use></svg>
          <span class="addon-tab-name">Аддоны</span>
        </button>`;
  }

  function bindTabDrag() {
    const container = $id('addonTabs');
    if (!container) return;
    let drag = null;

    function stopDrag(commit) {
      if (!drag) return;
      const { tab, moved } = drag;
      drag = null;
      tab.classList.remove('dragging');
      document.body.classList.remove('tab-dragging');
      if (!moved) return;
      lastTabDragAt = Date.now();
      if (!commit) return;
      const order = [...container.querySelectorAll('.workspace-tab[data-view]')]
        .map((node) => node.dataset.view)
        .filter((id) => id && id !== 'manager');
      saveTabOrder(order);
    }

    container.addEventListener('pointerdown', (event) => {
      if (event.button !== 0) return;
      const tab = event.target.closest('.workspace-tab[data-view]');
      if (!tab || tab.dataset.view === 'manager') return;
      drag = { tab, startX: event.clientX, pointerId: event.pointerId, moved: false };
    });

    window.addEventListener('pointermove', (event) => {
      if (!drag || event.pointerId !== drag.pointerId) return;
      if (!drag.moved && Math.abs(event.clientX - drag.startX) < 5) return;
      if (!drag.moved) {
        drag.moved = true;
        drag.tab.classList.add('dragging');
        document.body.classList.add('tab-dragging');
      }
      event.preventDefault();
      const addonTabs = [...container.querySelectorAll('.workspace-tab[data-view]')]
        .filter((node) => node !== drag.tab && node.dataset.view !== 'manager');
      const manager = container.querySelector('.hub-tab-manager');
      let target = manager;
      for (const tab of addonTabs) {
        const rect = tab.getBoundingClientRect();
        if (event.clientX < rect.left + rect.width / 2) {
          target = tab;
          break;
        }
      }
      if (target && drag.tab.nextElementSibling !== target) {
        container.insertBefore(drag.tab, target);
      }
    });

    window.addEventListener('pointerup', (event) => {
      if (!drag || event.pointerId !== drag.pointerId) return;
      stopDrag(true);
    });
    window.addEventListener('pointercancel', (event) => {
      if (!drag || event.pointerId !== drag.pointerId) return;
      stopDrag(false);
    });
    window.addEventListener('blur', () => stopDrag(false));
  }

  function renderManager() {
    const list = $id('addonList');
    const installedIds = new Set(addons.map((a) => a.id));
    const available = baseAddons.filter((b) => !installedIds.has(b.id));
    if (!addons.length && !available.length) {
      list.innerHTML = '<div class="empty-state">Аддоны пока не установлены. Нажмите «Установить аддон» и выберите zip-пакет, например <code>zapret-addon.zip</code> или <code>switcher-addon.zip</code>.</div>';
      return;
    }
    let html = '';
    if (addons.length) {
      html += addons.map((addon) => {
      const statusText = !addon.enabled ? 'Отключён' : (addon.running ? 'Запущен' : 'Остановлен');
      const dotClass = addon.enabled && addon.running ? 'on' : '';
      const busy = addonBusy.has(addon.id) ? ' disabled' : '';
      return `
        <div class="addon-card">
          <div class="addon-card-icon">${iconHtml(addon)}</div>
          <div class="addon-card-body">
            <div class="addon-card-title">
              <span>${escapeHtml(addon.name)}</span>
              ${addon.paid ? '<span class="addon-card-paid">Платный</span>' : ''}
              <span class="addon-card-version">v${escapeHtml(addon.version)}</span>
              <span class="addon-status"><span class="status-dot ${dotClass}"></span>${statusText}</span>
            </div>
            ${addon.description ? `<p class="addon-card-desc">${escapeHtml(addon.description)}</p>` : ''}
            <div class="addon-card-actions">
              <label class="switch" title="Включить или отключить аддон">
                <input type="checkbox" data-addon-toggle="${escapeHtml(addon.id)}" ${addon.enabled ? 'checked' : ''}${busy}>
                <span class="switch-track"><span class="switch-thumb"></span></span>
                <span>Включён</span>
              </label>
              <button class="btn btn-secondary btn-sm" type="button" data-addon-restart="${escapeHtml(addon.id)}" ${addon.enabled ? '' : 'disabled'}${busy}>
                <svg class="icon"><use href="#i-rotate"></use></svg>
                Перезапустить
              </button>
              <button class="btn btn-secondary btn-sm" type="button" data-addon-update="${escapeHtml(addon.id)}"${busy}>
                <svg class="icon"><use href="#i-download"></use></svg>
                Обновить
              </button>
              <button class="btn btn-danger btn-sm" type="button" data-addon-remove="${escapeHtml(addon.id)}"${busy}>
                <svg class="icon"><use href="#i-trash"></use></svg>
                Удалить
              </button>
            </div>
          </div>
        </div>`;
    }).join('');
    }
    if (available.length) {
      html += '<div class="addon-available-section"><h3>Доступные для установки</h3></div>';
      html += available.map((addon) => `
        <div class="addon-card addon-card-available">
          <div class="addon-card-icon">${iconHtml({ icon: null })}</div>
          <div class="addon-card-body">
            <div class="addon-card-title"><span>${escapeHtml(addon.name)}</span></div>
            ${addon.description ? `<p class="addon-card-desc">${escapeHtml(addon.description)}</p>` : ''}
            <div class="addon-card-actions">
              <button class="btn btn-primary btn-sm" type="button" data-addon-install-free="${escapeHtml(addon.id)}"${addonBusy.has(addon.id) ? ' disabled' : ''}>
                <svg class="icon"><use href="#i-download"></use></svg>
                Установить
              </button>
            </div>
          </div>
        </div>`).join('');
    }
    list.innerHTML = html;
  }

  async function refreshAddons() {
    try {
      addons = await tauriInvoke('list_addons');
    } catch (err) {
      addons = [];
      showToast('Не удалось получить список аддонов: ' + err, 'error');
    }
    renderNav();
    renderManager();
    if (licenseStatus) renderLicense();
    // Открытый аддон мог выключиться (истекла или удалена лицензия).
    if (activeView !== 'manager') {
      const active = addonById(activeView);
      if (!active || !active.enabled) showManager();
    }
  }

  function formatUnixDate(ts) {
    if (!ts) return '';
    try { return new Date(ts * 1000).toLocaleDateString('ru-RU'); } catch { return ''; }
  }

  function renderLicense() {
    const statusEl = $id('licenseStatus');
    if (!statusEl) return;
    const dot = $id('licenseDot');
    if (!licenseStatus) {
      statusEl.textContent = 'Не удалось получить состояние лицензии';
      if (dot) dot.classList.remove('on');
      return;
    }
    if (dot) dot.classList.toggle('on', !!licenseStatus.active);
    if (licenseStatus.active) {
      const until = licenseStatus.expires_at ? ('до ' + formatUnixDate(licenseStatus.expires_at)) : 'бессрочно';
      const addon = addonById(licenseStatus.addon);
      const addonLabel = addon ? addon.name : licenseStatus.addon;
      statusEl.textContent = licenseStatus.addon
        ? ('Активна (' + addonLabel + '), ' + until)
        : ('Активна, ' + until);
    } else if (licenseStatus.configured) {
      statusEl.textContent = licenseStatus.last_error || 'Лицензия не активна';
    } else {
      statusEl.textContent = 'Не активирована';
    }
    const input = $id('licenseKeyInput');
    if (input) {
      // Полный ключ не показываем: сервер отдаёт его замаскированным
      // (••••-••••-••••-XXXX), а поле служит для ввода нового ключа.
      input.placeholder = licenseStatus.configured
        ? ('Ключ скрыт: ' + (licenseStatus.key || '••••-••••-••••-••••'))
        : 'XXXX-XXXX-XXXX-XXXX';
      if (document.activeElement !== input) input.value = '';
    }
    const checkBtn = $id('licenseCheckBtn');
    if (checkBtn) checkBtn.hidden = !licenseStatus.configured;
    const downloadBtn = $id('licenseDownloadBtn');
    if (downloadBtn) {
      const canDownload = !!(licenseStatus.active && licenseStatus.addon);
      downloadBtn.hidden = !canDownload;
      if (canDownload) downloadBtn.textContent = 'Скачать ' + licenseStatus.addon;
    }
    const clearBtn = $id('licenseClearBtn');
    if (clearBtn) clearBtn.hidden = !licenseStatus.configured && !licenseStatus.key;
    const hint = $id('licenseHint');
    if (hint) {
      hint.textContent = (licenseStatus.last_error && !licenseStatus.active)
        ? ('Последняя ошибка: ' + licenseStatus.last_error)
        : 'Ключ привязывается к этому компьютеру. Платные аддоны запускаются только с активной лицензией.';
    }
  }

  async function refreshLicense() {
    try { licenseStatus = await tauriInvoke('get_license_status'); }
    catch (err) { licenseStatus = null; console.error(err); }
    renderLicense();
  }

  async function activateLicense() {
    const input = $id('licenseKeyInput');
    const key = input ? input.value.trim() : '';
    if (!key) { showToast('Введите ключ лицензии.', 'error'); if (input) input.focus(); return; }
    const btn = $id('licenseActivateBtn');
    if (btn) btn.disabled = true;
    try {
      licenseStatus = await tauriInvoke('activate_license', { key });
      renderLicense();
      showToast('Лицензия активирована.', 'success');
      await refreshAddons();
      if (licenseStatus && licenseStatus.active && licenseStatus.addon) {
        renderLicense();
      }
    } catch (err) {
      showToast('Не удалось активировать ключ: ' + err, 'error', { timeout: 10000 });
      await refreshLicense();
    } finally {
      if (btn) btn.disabled = false;
    }
  }

  async function checkLicense(manual) {
    let checked = false;
    try {
      licenseStatus = await tauriInvoke('check_license');
      checked = true;
    } catch (err) {
      if (manual) showToast('Проверка лицензии: ' + err, 'error', { timeout: 10000 });
    }
    await refreshLicense();
    await refreshAddons();
    // При ошибке связи проверка не удалась: не показываем ложное «действительна».
    if (manual && checked) {
      showToast(licenseStatus && licenseStatus.active ? 'Лицензия действительна.' : 'Лицензия не активна.', licenseStatus && licenseStatus.active ? 'success' : 'info');
    }
  }

  async function downloadPaidAddon() {
    const btn = $id('licenseDownloadBtn');
    if (!licenseStatus || !licenseStatus.active || !licenseStatus.addon) {
      showToast('Для скачивания платного аддона нужна активная лицензия.', 'info');
      return;
    }
    const addonId = licenseStatus.addon;
    if (btn) btn.disabled = true;
    showToast('Скачиваю платный аддон…', 'info');
    try {
      const info = await tauriInvoke('download_paid_addon', { addon: addonId });
      await refreshAddons();
      if (info.enabled) {
        showToast('Аддон «' + info.name + '» установлен.', 'success');
        await openAddon(info.id);
      } else {
        showToast('Аддон «' + info.name + '» установлен. Для запуска нужна лицензия — активируйте ключ ниже.', 'info', { timeout: 10000 });
        showManager();
      }
    } catch (err) {
      const message = String(err);
      if (/лиценз/i.test(message)) {
        showToast(message, 'info', { timeout: 10000 });
      } else {
        showToast('Не удалось скачать аддон: ' + message, 'error', { timeout: 12000 });
      }
      await refreshLicense();
    } finally {
      if (btn) btn.disabled = false;
    }
  }

  async function clearLicense() {
    if (!(await showConfirm('Удалить ключ лицензии с этого компьютера?'))) return;
    try {
      licenseStatus = await tauriInvoke('clear_license');
      renderLicense();
      showToast('Ключ лицензии удалён.', 'info');
      await refreshAddons();
    } catch (err) {
      showToast('Не удалось удалить ключ: ' + err, 'error');
    }
  }

  function showManager() {
    activeView = 'manager';
    $id('managerView').hidden = false;
    $id('addonView').hidden = true;
    for (const entry of loaded.values()) {
      if (entry.root) entry.root.classList.remove('active');
    }
    renderNav();
    renderManager();
  }

  async function loadAddon(addon) {
    const entry = { id: addon.id, root: null };
    loaded.set(addon.id, entry);
    let styleLink = null;
    try {
      const base = ADDON_ORIGIN + addon.id + '/';
      const response = await fetch(base + addon.ui);
      if (!response.ok) throw new Error('интерфейс не найден (код ' + response.status + ')');
      const markup = await response.text();
      const holder = document.createElement('div');
      holder.innerHTML = markup.trim();
      const root = holder.firstElementChild;
      if (!root) throw new Error('пустой интерфейс аддона');
      root.classList.add('workspace');
      entry.root = root;
      $id('addonView').appendChild(root);
      if (addon.style) {
        const link = document.createElement('link');
        link.rel = 'stylesheet';
        link.href = base + addon.style;
        link.dataset.addonStyle = addon.id;
        document.head.appendChild(link);
        styleLink = link;
      }
      await new Promise((resolve, reject) => {
        const script = document.createElement('script');
        script.src = base + addon.script;
        script.dataset.addonScript = addon.id;
        script.onload = () => resolve();
        script.onerror = () => { script.remove(); reject(new Error('скрипт аддона не загрузился')); };
        document.head.appendChild(script);
      });
    } catch (err) {
      // Неудачная загрузка не должна оставлять стиль и половину разметки:
      // следующая попытка добавила бы второй <link>.
      if (styleLink) styleLink.remove();
      if (entry.root) entry.root.remove();
      loaded.delete(addon.id);
      throw err;
    }
  }

  let openQueue = Promise.resolve();

  function openAddon(id) {
    openQueue = openQueue.then(() => doOpenAddon(id)).catch((err) => {
      showToast('Ошибка при открытии аддона: ' + err, 'error');
    });
    return openQueue;
  }

  async function doOpenAddon(id) {
    const addon = addonById(id);
    if (!addon || !addon.enabled) {
      showManager();
      return;
    }
    activeView = id;
    $id('managerView').hidden = true;
    $id('addonView').hidden = false;
    renderNav();
    if (!loaded.has(id)) {
      try {
        await loadAddon(addon);
      } catch (err) {
        showToast('Не удалось открыть аддон «' + addon.name + '»: ' + err, 'error', { timeout: 10000 });
        showManager();
        return;
      }
    }
    const entry = loaded.get(id);
    if (!entry || !entry.root) return;
    for (const [otherId, other] of loaded) {
      if (other.root) other.root.classList.toggle('active', otherId === id);
    }
  }

  // --- Действия в менеджере аддонов ---
  function reloadWithFlash(message) {
    try { sessionStorage.setItem(FLASH_KEY, message); } catch { /* не критично */ }
    location.reload();
  }

  async function installAddonFromDialog() {
    let selected;
    try {
      selected = await open({
        multiple: false,
        directory: false,
        filters: [{ name: 'Пакет аддона', extensions: ['zip'] }],
        title: 'Выберите zip-пакет аддона',
      });
    } catch (err) {
      showToast('Не удалось открыть выбор файла: ' + err, 'error');
      return;
    }
    const path = Array.isArray(selected) ? selected[0] : selected;
    if (!path) return;

    const button = $id('installAddonBtn');
    button.disabled = true;
    showToast('Устанавливаю аддон…', 'info');
    try {
      const info = await tauriInvoke('install_addon', { path });
      await refreshAddons();
      if (info.enabled) {
        showToast('Аддон «' + info.name + '» установлен.', 'success');
        await openAddon(info.id);
      } else if (info.paid) {
        showToast('Аддон «' + info.name + '» установлен. Для запуска нужна лицензия — активируйте ключ ниже.', 'info', { timeout: 10000 });
        showManager();
      } else {
        showToast('Аддон «' + info.name + '» установлен выключенным.', 'info');
        showManager();
      }
    } catch (err) {
      showToast('Не удалось установить аддон: ' + err, 'error', { timeout: 12000 });
      await refreshAddons();
    } finally {
      button.disabled = false;
    }
  }

  async function installFreeAddon(id) {
    if (addonBusy.has(id)) return;
    markAddonBusy(id, true);
    showToast('Устанавливаю аддон…', 'info');
    try {
      const info = await tauriInvoke('install_free_addon', { id });
      await refreshAddons();
      if (info.enabled) {
        showToast('Аддон «' + info.name + '» установлен.', 'success');
        await openAddon(info.id);
      } else {
        showToast('Аддон «' + info.name + '» установлен.', 'success');
        showManager();
      }
    } catch (err) {
      showToast('Не удалось установить аддон: ' + err, 'error', { timeout: 12000 });
      await refreshAddons();
    } finally {
      markAddonBusy(id, false);
    }
  }

  async function setAddonEnabled(id, enabled) {
    const addon = addonById(id);
    if (!addon || addonBusy.has(id)) return;
    markAddonBusy(id, true);
    try {
      await tauriInvoke('set_addon_enabled', { id, enabled });
      if (loaded.has(id)) {
        reloadWithFlash(!enabled ? 'Аддон «' + addon.name + '» отключён.' : '');
        return;
      }
      showToast(
        !enabled ? 'Аддон «' + addon.name + '» отключён.' : 'Аддон «' + addon.name + '» включён.',
        !enabled ? 'info' : 'success'
      );
      await refreshAddons();
    } catch (err) {
      showToast('Не удалось изменить состояние аддона: ' + err, 'error');
      await refreshAddons();
    } finally {
      markAddonBusy(id, false);
    }
  }

  async function restartAddon(id) {
    if (addonBusy.has(id)) return;
    markAddonBusy(id, true);
    try {
      const info = await tauriInvoke('restart_addon', { id });
      showToast('Аддон «' + info.name + '» перезапущен.', 'success');
      await refreshAddons();
    } catch (err) {
      showToast('Не удалось перезапустить аддон: ' + err, 'error');
    } finally {
      markAddonBusy(id, false);
    }
  }

  async function updateAddon(id) {
    if (addonBusy.has(id)) return;
    const addon = addonById(id);
    markAddonBusy(id, true);
    showToast('Обновление аддона «' + (addon ? addon.name : id) + '»...', 'info');
    try {
      const info = await tauriInvoke('update_addon', { id });
      showToast('Аддон «' + info.name + '» обновлён до v' + info.version + '.', 'success');
      await refreshAddons();
      if (loaded.has(id)) reloadWithFlash('Аддон «' + info.name + '» обновлён.');
    } catch (err) {
      showToast('Не удалось обновить аддон: ' + err, 'error');
    } finally {
      markAddonBusy(id, false);
    }
  }

  async function removeAddon(id) {
    const addon = addonById(id);
    if (!addon || addonBusy.has(id)) return;
    if (!(await showConfirm('Удалить аддон «' + addon.name + '»? Настройки аддона сохранятся, пакет можно установить снова.'))) return;
    markAddonBusy(id, true);
    try {
      await tauriInvoke('uninstall_addon', { id });
      if (loaded.has(id)) {
        reloadWithFlash('Аддон «' + addon.name + '» удалён.');
        return;
      }
      showToast('Аддон «' + addon.name + '» удалён.', 'success');
      await refreshAddons();
    } catch (err) {
      showToast('Не удалось удалить аддон: ' + err, 'error');
    } finally {
      markAddonBusy(id, false);
    }
  }

  // --- Запуск хаба ---
  (async function init() {
    restoreWindowGeometry().then(watchWindowGeometry);

    try { setAutostartUI(await isEnabled()); } catch { /* автозапуск недоступен */ }
    $id('btnAutostart').onclick = async () => {
      try {
        const autoStart = await isEnabled();
        if (autoStart) { await disable(); setAutostartUI(false); }
        else { await enable(); setAutostartUI(true); }
      } catch (err) {
        showToast('Не удалось изменить автозапуск: ' + err, 'error');
      }
    };

    try { hubConfig = await tauriInvoke('get_hub_config'); } catch { /* значения по умолчанию */ }
    $id('toggleAppUpdates').checked = hubConfig.auto_check_updates !== false;
    $id('licenseActivateBtn').onclick = activateLicense;
    const licenseCheckBtn = $id('licenseCheckBtn');
    if (licenseCheckBtn) licenseCheckBtn.onclick = () => checkLicense(true);
    const licenseClearBtn = $id('licenseClearBtn');
    if (licenseClearBtn) licenseClearBtn.onclick = clearLicense;
    const licenseDownloadBtn = $id('licenseDownloadBtn');
    if (licenseDownloadBtn) licenseDownloadBtn.onclick = downloadPaidAddon;
    const licenseKeyInput = $id('licenseKeyInput');
    if (licenseKeyInput) licenseKeyInput.addEventListener('keydown', (e) => {
      if (e.key === 'Enter') { e.preventDefault(); activateLicense(); }
    });

    await refreshLicense();
    if (licenseStatus && licenseStatus.configured) {
      checkLicense(false);
    }
    setInterval(() => {
      if (licenseStatus && licenseStatus.configured) checkLicense(false);
    }, LICENSE_CHECK_INTERVAL_MS);

    $id('toggleAppUpdates').onchange = async (e) => {
      hubConfig.auto_check_updates = e.target.checked;
      try {
        await tauriInvoke('set_auto_check_updates', { enabled: e.target.checked });
      } catch (err) {
        e.target.checked = !e.target.checked;
        hubConfig.auto_check_updates = e.target.checked;
        showToast('Не удалось сохранить настройку: ' + err, 'error');
      }
      scheduleAppUpdateCheck();
      showToast(
        hubConfig.auto_check_updates
          ? 'Автопроверка обновлений Zapret Tools включена.'
          : 'Автопроверка обновлений Zapret Tools выключена.',
        hubConfig.auto_check_updates ? 'success' : 'info'
      );
    };

    tauriInvoke('get_addons_dir').then((dir) => {
      $id('addonsDirHint').textContent = 'Папка аддонов: ' + dir;
    }).catch(() => { /* подсказка не критична */ });

    bindTabDrag();
    $id('addonTabs').addEventListener('click', (event) => {
      if (Date.now() - lastTabDragAt < 250) return;
      const button = event.target.closest('[data-view]');
      if (!button) return;
      if (button.dataset.view === 'manager') showManager();
      else openAddon(button.dataset.view);
    });
    $id('installAddonBtn').onclick = installAddonFromDialog;
    $id('addonList').addEventListener('click', (event) => {
      const restart = event.target.closest('[data-addon-restart]');
      if (restart) { restartAddon(restart.dataset.addonRestart); return; }
      const update = event.target.closest('[data-addon-update]');
      if (update) { updateAddon(update.dataset.addonUpdate); return; }
      const remove = event.target.closest('[data-addon-remove]');
      if (remove) removeAddon(remove.dataset.addonRemove);
      const installFree = event.target.closest('[data-addon-install-free]');
      if (installFree) installFreeAddon(installFree.dataset.addonInstallFree);
    });
    $id('addonList').addEventListener('change', (event) => {
      const toggle = event.target.closest('[data-addon-toggle]');
      if (toggle) setAddonEnabled(toggle.dataset.addonToggle, toggle.checked);
    });

    await refreshAddons();
    const flash = sessionStorage.getItem(FLASH_KEY);
    if (flash) {
      try { sessionStorage.removeItem(FLASH_KEY); } catch { /* не критично */ }
      if (flash) showToast(flash, 'info');
    }
    const first = orderedEnabledAddons()[0];
    if (first) await openAddon(first.id);
    else showManager();
    scheduleAppUpdateCheck();
  })();
})();
