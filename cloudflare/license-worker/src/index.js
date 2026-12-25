// Сервер лицензий Zapret Tools: выдача токена по ключу, привязка к
// компьютеру и выдача zip-пакетов платных аддонов из KV.
//
// Привязки к Cloudflare:
//   DB      — D1 (таблицы licenses и devices, см. schema.sql);
//   TOKENS  — KV (сессии «токен → лицензия и устройство» и пакеты аддонов:
//             addon:<addon>:<файл>:meta + части addon:<addon>:<файл>:chunk:<i>).
// Секрет ADMIN_TOKEN задаётся командой `wrangler secret put ADMIN_TOKEN`.

const TOKEN_TTL_DAYS = 7;
const KEY_ALPHABET = 'ABCDEFGHJKLMNPQRSTUVWXYZ23456789';
const MAX_COMPONENTS = 6;
const MAX_COMPONENT_LEN = 128;

function json(data, status = 200) {
  return new Response(JSON.stringify(data), {
    status,
    headers: { 'content-type': 'application/json; charset=utf-8', 'cache-control': 'no-store' },
  });
}

function fail(error, status, message) {
  return json(message ? { error, message } : { error }, status);
}

function nowSec() {
  return Math.floor(Date.now() / 1000);
}

function tokenTtl(env) {
  const days = Number(env && env.TOKEN_TTL_DAYS);
  return Math.max(60, (Number.isFinite(days) && days > 0 ? days : TOKEN_TTL_DAYS) * 86400);
}

function randomHex(bytes) {
  const buf = new Uint8Array(bytes);
  crypto.getRandomValues(buf);
  return Array.from(buf, (b) => b.toString(16).padStart(2, '0')).join('');
}

function formatKey(digits) {
  return digits.replace(/(.{4})(?=.)/g, '$1-');
}

// Ключ пользователя приводим к виду XXXX-XXXX-XXXX-XXXX: регистр и дефисы не важны.
export function normalizeKey(raw) {
  if (typeof raw !== 'string') return '';
  const digits = raw.toUpperCase().replace(/[^A-Z0-9]/g, '');
  if (digits.length !== 16) return '';
  return formatKey(digits);
}

export function generateKey() {
  const buf = new Uint8Array(16);
  crypto.getRandomValues(buf);
  let digits = '';
  for (const b of buf) digits += KEY_ALPHABET[b % KEY_ALPHABET.length];
  return formatKey(digits);
}

function bearer(request) {
  const header = request.headers.get('authorization') || '';
  const match = /^Bearer\s+(.+)$/i.exec(header.trim());
  return match ? match[1].trim() : '';
}

async function readJson(request) {
  try {
    const value = await request.json();
    return value && typeof value === 'object' && !Array.isArray(value) ? value : null;
  } catch {
    return null;
  }
}

function normalizeAddon(value) {
  return typeof value === 'string' && /^[a-z0-9_-]{1,40}$/.test(value) ? value : '';
}

function readDevice(value) {
  if (!value || typeof value !== 'object') return null;
  const raw = value.components;
  if (!Array.isArray(raw) || raw.length < 2 || raw.length > MAX_COMPONENTS) return null;
  const components = [];
  for (const item of raw) {
    if (typeof item !== 'string' || !/^[a-f0-9]{32,128}$/i.test(item)) return null;
    components.push(item.toLowerCase());
  }
  const name = typeof value.name === 'string' ? value.name.slice(0, 64) : '';
  return { components, name };
}

// Допускаем замену одного компонента из трёх (например, после смены диска):
// нужно совпадение max(2, N-1) позиций при одинаковой длине отпечатка.
export function componentsMatch(stored, incoming) {
  if (!Array.isArray(stored) || !Array.isArray(incoming)) return false;
  if (stored.length !== incoming.length || incoming.length < 2) return false;
  let equal = 0;
  for (let i = 0; i < incoming.length; i += 1) {
    if (String(stored[i]).toLowerCase() === String(incoming[i]).toLowerCase()) equal += 1;
  }
  return equal >= Math.max(2, incoming.length - 1);
}

function parseComponents(text) {
  try {
    const value = JSON.parse(text);
    return Array.isArray(value) ? value : [];
  } catch {
    return [];
  }
}

function licenseError(lic, now) {
  if (!lic) return ['license_not_found', 403];
  if (lic.revoked) return ['key_revoked', 403];
  if (lic.expires_at && lic.expires_at <= now) return ['key_expired', 403];
  return null;
}

async function authorize(env, body, request) {
  const token = typeof body.token === 'string' && body.token ? body.token.trim() : bearer(request);
  if (!token) return { response: fail('missing_token', 401) };
  const device = readDevice(body.device);
  if (!device) return { response: fail('bad_device', 400) };
  const session = await env.TOKENS.get(`token:${token}`, 'json');
  if (!session) return { response: fail('unknown_token', 401) };
  const lic = await env.DB.prepare('SELECT * FROM licenses WHERE id = ?').bind(session.license_id).first();
  const problem = licenseError(lic, nowSec());
  if (problem) return { response: fail(problem[0], problem[1]) };
  const row = await env.DB.prepare('SELECT * FROM devices WHERE id = ?').bind(session.device_id).first();
  if (!row) return { response: fail('device_not_found', 403) };
  if (!componentsMatch(parseComponents(row.components), device.components)) {
    return { response: fail('wrong_device', 409, 'Ключ привязан к другому компьютеру') };
  }
  return { token, session, lic, row, device };
}

async function touchDevice(env, row, device, now) {
  const changed = JSON.stringify(parseComponents(row.components)) !== JSON.stringify(device.components);
  if (changed) {
    await env.DB.prepare('UPDATE devices SET components = ?, name = ?, last_seen_at = ? WHERE id = ?')
      .bind(JSON.stringify(device.components), device.name || row.name || '', now, row.id)
      .run();
  } else {
    await env.DB.prepare('UPDATE devices SET last_seen_at = ? WHERE id = ?').bind(now, row.id).run();
  }
}

async function handleActivate(request, env) {
  const body = await readJson(request);
  if (!body) return fail('bad_request', 400);
  const key = normalizeKey(body.key);
  if (!key) return fail('bad_request', 400, 'Ключ должен состоять из 16 символов');
  const device = readDevice(body.device);
  if (!device) return fail('bad_device', 400);

  const lic = await env.DB.prepare('SELECT * FROM licenses WHERE key = ?').bind(key).first();
  if (!lic) return fail('unknown_key', 404);
  const now = nowSec();
  const problem = licenseError(lic, now);
  if (problem) return fail(problem[0], problem[1]);

  const devices = (await env.DB.prepare('SELECT * FROM devices WHERE license_id = ?').bind(lic.id).all()).results || [];
  let deviceRow = null;
  for (const row of devices) {
    if (componentsMatch(parseComponents(row.components), device.components)) {
      deviceRow = row;
      break;
    }
  }
  if (deviceRow) {
    await touchDevice(env, deviceRow, device, now);
  } else {
    if (devices.length >= lic.max_devices) return fail('device_limit', 403);
    const inserted = await env.DB.prepare(
      'INSERT INTO devices (license_id, components, name, created_at, last_seen_at) VALUES (?, ?, ?, ?, ?)'
    ).bind(lic.id, JSON.stringify(device.components), device.name, now, now).run();
    deviceRow = { id: inserted.meta.last_row_id, components: JSON.stringify(device.components) };
  }

  const token = randomHex(32);
  const session = { license_id: lic.id, device_id: deviceRow.id, addon: lic.addon || '' };
  await env.TOKENS.put(`token:${token}`, JSON.stringify(session), { expirationTtl: tokenTtl(env) });
  return json({
    status: 'ok',
    token,
    addon: lic.addon || '',
    expires_at: lic.expires_at || 0,
    checked_at: now,
  });
}

async function handleCheck(request, env) {
  const body = await readJson(request);
  if (!body) return fail('bad_request', 400);
  const auth = await authorize(env, body, request);
  if (auth.response) return auth.response;
  const now = nowSec();
  await touchDevice(env, auth.row, auth.device, now);
  // Продлеваем сессию при каждой удачной проверке.
  await env.TOKENS.put(`token:${auth.token}`, JSON.stringify(auth.session), { expirationTtl: tokenTtl(env) });
  return json({
    status: 'ok',
    addon: auth.lic.addon || '',
    expires_at: auth.lic.expires_at || 0,
    checked_at: now,
  });
}

export function isValidPackageFile(value) {
  return typeof value === 'string' && /^[a-z0-9][a-z0-9._-]{0,80}\.zip$/i.test(value) && !value.includes('..');
}

// Пакеты лежат в KV частями (значение KV — не больше 25 МБ), поэтому
// отдаём их потоком: части читаются по очереди по мере отправки.
function packageStream(env, base, chunks) {
  let next = 0;
  let reader = null;
  return new ReadableStream({
    async pull(controller) {
      for (;;) {
        if (!reader) {
          if (next >= chunks) {
            controller.close();
            return;
          }
          const stream = await env.TOKENS.get(`${base}:chunk:${next}`, 'stream');
          next += 1;
          if (!stream) {
            controller.error(new Error('Часть пакета не найдена'));
            return;
          }
          reader = stream.getReader();
        }
        const { done, value } = await reader.read();
        if (done) {
          reader = null;
          continue;
        }
        controller.enqueue(value);
        return;
      }
    },
    async cancel(reason) {
      if (reader) await reader.cancel(reason).catch(() => {});
    },
  });
}

async function readPackage(env, addon, file) {
  const base = `addon:${addon}:${file}`;
  const meta = await env.TOKENS.get(`${base}:meta`, 'json');
  if (!meta || !Number.isInteger(meta.chunks) || meta.chunks < 1 || meta.chunks > 1000) {
    return null;
  }
  const headers = {
    'content-type': 'application/zip',
    'content-disposition': `attachment; filename="${file}"`,
    'cache-control': 'no-store',
  };
  if (Number.isInteger(meta.size) && meta.size > 0) headers['content-length'] = String(meta.size);
  return new Response(packageStream(env, base, meta.chunks), { status: 200, headers });
}

async function handleDownload(request, env) {
  const body = await readJson(request);
  if (!body) return fail('bad_request', 400);
  const addon = normalizeAddon(body.addon);
  if (!addon) return fail('bad_request', 400, 'Некорректный id аддона');
  const file = typeof body.file === 'string' && body.file ? body.file : `${addon}-addon.zip`;
  if (!isValidPackageFile(file)) return fail('bad_request', 400, 'Некорректное имя файла');

  const auth = await authorize(env, body, request);
  if (auth.response) return auth.response;
  if (auth.lic.addon && auth.lic.addon !== addon) return fail('not_allowed', 403);

  const response = await readPackage(env, addon, file);
  if (!response) return fail('not_found', 404, 'Пакет не найден');
  await touchDevice(env, auth.row, auth.device, nowSec());
  return response;
}

// Сравнение без раннего выхода: длина уже видна по запросу, а побайтовое
// сравнение не даёт подобрать токен по времени ответа.
function constantTimeEqual(a, b) {
  const left = new TextEncoder().encode(String(a));
  const right = new TextEncoder().encode(String(b));
  if (left.length !== right.length) return false;
  let diff = 0;
  for (let i = 0; i < left.length; i += 1) diff |= left[i] ^ right[i];
  return diff === 0;
}

function adminAllowed(request, env) {
  return Boolean(env.ADMIN_TOKEN) && constantTimeEqual(bearer(request), env.ADMIN_TOKEN);
}

async function handleAdminKeys(request, env) {
  if (!adminAllowed(request, env)) return fail('forbidden', 403);
  const body = await readJson(request);
  if (!body) return fail('bad_request', 400);
  const addon = body.addon === undefined || body.addon === '' ? '' : normalizeAddon(body.addon);
  if (body.addon !== undefined && body.addon !== '' && !addon) return fail('bad_request', 400, 'Некорректный id аддона');
  const maxDevices = Math.min(50, Math.max(1, Math.trunc(Number(body.max_devices) || 1)));
  const count = Math.min(100, Math.max(1, Math.trunc(Number(body.count) || 1)));
  const days = Math.max(0, Math.trunc(Number(body.expires_in_days) || 0));
  const note = typeof body.note === 'string' ? body.note.slice(0, 200) : '';
  const now = nowSec();
  const expiresAt = days > 0 ? now + days * 86400 : 0;

  const keys = [];
  for (let i = 0; i < count; i += 1) {
    let key = generateKey();
    for (let attempt = 0; attempt < 5; attempt += 1) {
      const exists = await env.DB.prepare('SELECT id FROM licenses WHERE key = ?').bind(key).first();
      if (!exists) break;
      key = generateKey();
    }
    await env.DB.prepare(
      'INSERT INTO licenses (key, addon, max_devices, expires_at, revoked, note, created_at) VALUES (?, ?, ?, ?, 0, ?, ?)'
    ).bind(key, addon, maxDevices, expiresAt, note, now).run();
    keys.push(key);
  }
  return json({ keys, addon, max_devices: maxDevices, expires_at: expiresAt });
}

async function handleAdminRevoke(request, env) {
  if (!adminAllowed(request, env)) return fail('forbidden', 403);
  const body = await readJson(request);
  const key = normalizeKey(body && body.key);
  if (!key) return fail('bad_request', 400);
  const result = await env.DB.prepare('UPDATE licenses SET revoked = ? WHERE key = ?').bind(body.revoked === false ? 0 : 1, key).run();
  if (!result.meta || !result.meta.changes) return fail('unknown_key', 404);
  return json({ status: 'ok', key, revoked: body.revoked !== false });
}

async function handleResetDevices(request, env) {
  if (!adminAllowed(request, env)) return fail('forbidden', 403);
  const body = await readJson(request);
  const key = normalizeKey(body && body.key);
  if (!key) return fail('bad_request', 400);
  const lic = await env.DB.prepare('SELECT id FROM licenses WHERE key = ?').bind(key).first();
  if (!lic) return fail('unknown_key', 404);
  await env.DB.prepare('DELETE FROM devices WHERE license_id = ?').bind(lic.id).run();
  return json({ status: 'ok', key, devices: 0 });
}

export default {
  async fetch(request, env) {
    try {
      if (request.method !== 'POST') return fail('method_not_allowed', 405);
      const url = new URL(request.url);
      switch (url.pathname) {
        case '/activate':
          return await handleActivate(request, env);
        case '/check':
          return await handleCheck(request, env);
        case '/download':
          return await handleDownload(request, env);
        case '/admin/keys':
          return await handleAdminKeys(request, env);
        case '/admin/revoke':
          return await handleAdminRevoke(request, env);
        case '/admin/reset-devices':
          return await handleResetDevices(request, env);
        default:
          return fail('not_found', 404);
      }
    } catch (error) {
      return fail('server_error', 500, String(error && error.message ? error.message : error));
    }
  },
};
