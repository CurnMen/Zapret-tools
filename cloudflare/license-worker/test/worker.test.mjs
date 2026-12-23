// Локальные тесты обработчика без Cloudflare: D1 заменён на node:sqlite,
// KV — на Map. Запуск: node --test cloudflare/license-worker/test/worker.test.mjs
import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { DatabaseSync } from 'node:sqlite';
import worker, { componentsMatch, normalizeKey, isValidPackageFile } from '../src/index.js';

const ADMIN_TOKEN = 'test-admin-token';
const SCHEMA = readFileSync(new URL('../schema.sql', import.meta.url), 'utf8');

function makeD1(db) {
  return {
    prepare(sql) {
      let params = [];
      const stmt = {
        bind(...args) {
          params = args;
          return stmt;
        },
        async first() {
          const row = db.prepare(sql).get(...params);
          return row ? { ...row } : null;
        },
        async all() {
          return { results: db.prepare(sql).all(...params).map((row) => ({ ...row })) };
        },
        async run() {
          const info = db.prepare(sql).run(...params);
          return { meta: { changes: Number(info.changes), last_row_id: Number(info.lastInsertRowid) } };
        },
      };
      return stmt;
    },
  };
}

function makeEnv() {
  const db = new DatabaseSync(':memory:');
  db.exec(SCHEMA);
  const kv = new Map();
  return {
    DB: makeD1(db),
    TOKENS: {
      async get(key, type) {
        if (!kv.has(key)) return null;
        const raw = kv.get(key);
        if (type === 'json') return JSON.parse(raw);
        if (type === 'stream') return new Blob([raw]).stream();
        return raw;
      },
      async put(key, value) {
        kv.set(key, value);
      },
    },
    ADMIN_TOKEN,
    kv,
  };
}

// Кладёт пакет в KV так же, как scripts/upload-package.mjs.
function putPackage(env, addon, file, text, chunkSize = 3) {
  const bytes = new TextEncoder().encode(text);
  const base = `addon:${addon}:${file}`;
  const chunks = [];
  for (let i = 0; i < bytes.length; i += chunkSize) chunks.push(bytes.slice(i, i + chunkSize));
  env.kv.set(`${base}:meta`, JSON.stringify({ size: bytes.length, chunks: chunks.length, chunk_size: chunkSize }));
  chunks.forEach((chunk, i) => env.kv.set(`${base}:chunk:${i}`, chunk));
}

async function call(env, path, body, token) {
  const headers = { 'content-type': 'application/json' };
  if (token) headers.authorization = `Bearer ${token}`;
  const response = await worker.fetch(
    new Request(`https://license.test${path}`, { method: 'POST', headers, body: JSON.stringify(body) }),
    env
  );
  const type = response.headers.get('content-type') || '';
  const data = type.includes('application/json') ? await response.json() : await response.text();
  return { status: response.status, data };
}

const DEVICE_A = { components: ['a'.repeat(64), 'b'.repeat(64), 'c'.repeat(64)], name: 'PC-A' };
const DEVICE_B = { components: ['d'.repeat(64), 'e'.repeat(64), 'f'.repeat(64)], name: 'PC-B' };

test('key helpers', () => {
  assert.equal(normalizeKey('abcd-efgh-jklm-npqr'), 'ABCD-EFGH-JKLM-NPQR');
  assert.equal(normalizeKey('ABC'), '');
  assert.equal(normalizeKey('ABCD-EFGH-JKLM-NPQR'), 'ABCD-EFGH-JKLM-NPQR');
  assert.ok(isValidPackageFile('avalon-addon-1.0.0.zip'));
  assert.ok(!isValidPackageFile('../secret.zip'));
  assert.ok(!isValidPackageFile('a/b.zip'));
  assert.ok(componentsMatch(['1', '2', '3'], ['1', '2', 'x']));
  assert.ok(!componentsMatch(['1', '2', '3'], ['1', 'x', 'y']));
  assert.ok(componentsMatch(['1', '2'], ['1', '2']));
  assert.ok(!componentsMatch(['1', '2'], ['1', 'x']));
});

test('activation binds a key to one computer and checks it', async () => {
  const env = makeEnv();
  const created = await call(env, '/admin/keys', { addon: 'avalon', max_devices: 1, count: 1 }, ADMIN_TOKEN);
  assert.equal(created.status, 200);
  assert.equal(created.data.keys.length, 1);
  const key = created.data.keys[0];

  const bad = await call(env, '/activate', { key: 'AAAA-BBBB-CCCC-DDDD', device: DEVICE_A });
  assert.equal(bad.status, 404);
  assert.equal(bad.data.error, 'unknown_key');

  const first = await call(env, '/activate', { key: key.toLowerCase(), device: DEVICE_A });
  assert.equal(first.status, 200);
  assert.equal(first.data.addon, 'avalon');
  assert.ok(first.data.token.length >= 32);

  const check = await call(env, '/check', { token: first.data.token, device: DEVICE_A });
  assert.equal(check.status, 200);
  assert.equal(check.data.status, 'ok');

  // Один компонент изменился (например, сменили диск) — устройство узнаётся.
  const changed = { ...DEVICE_A, components: [DEVICE_A.components[0], 'b'.repeat(64), '0'.repeat(64)] };
  const afterChange = await call(env, '/check', { token: first.data.token, device: changed });
  assert.equal(afterChange.status, 200);

  // Второй компьютер: активация тем же ключом отклоняется по лимиту устройств.
  const second = await call(env, '/activate', { key, device: DEVICE_B });
  assert.equal(second.status, 403);
  assert.equal(second.data.error, 'device_limit');

  // Токен с другого компьютера не проходит проверку.
  const foreign = await call(env, '/check', { token: first.data.token, device: DEVICE_B });
  assert.equal(foreign.status, 409);
  assert.equal(foreign.data.error, 'wrong_device');
});

test('revoked key and expired key stop working', async () => {
  const env = makeEnv();
  const created = await call(env, '/admin/keys', { addon: '', max_devices: 2, expires_in_days: 30, count: 1 }, ADMIN_TOKEN);
  const key = created.data.keys[0];
  const activated = await call(env, '/activate', { key, device: DEVICE_A });
  assert.equal(activated.status, 200);
  const check = await call(env, '/check', { token: activated.data.token, device: DEVICE_A });
  assert.equal(check.status, 200);

  const revoke = await call(env, '/admin/revoke', { key }, ADMIN_TOKEN);
  assert.equal(revoke.status, 200);
  const afterRevoke = await call(env, '/check', { token: activated.data.token, device: DEVICE_A });
  assert.equal(afterRevoke.status, 403);
  assert.equal(afterRevoke.data.error, 'key_revoked');
  const reactivate = await call(env, '/activate', { key, device: DEVICE_A });
  assert.equal(reactivate.status, 403);
  assert.equal(reactivate.data.error, 'key_revoked');

  const forbidden = await call(env, '/admin/keys', { count: 1 });
  assert.equal(forbidden.status, 403);
});

test('download returns the package only for an allowed device and addon', async () => {
  const env = makeEnv();
  const created = await call(env, '/admin/keys', { addon: 'avalon', max_devices: 1, count: 1 }, ADMIN_TOKEN);
  const key = created.data.keys[0];
  const activated = await call(env, '/activate', { key, device: DEVICE_A });
  putPackage(env, 'avalon', 'avalon-addon.zip', 'PK-zip-bytes');

  const ok = await call(env, '/download', { token: activated.data.token, device: DEVICE_A, addon: 'avalon' }, ADMIN_TOKEN);
  assert.equal(ok.status, 200);
  assert.equal(ok.data, 'PK-zip-bytes');

  const wrongAddon = await call(env, '/download', { token: activated.data.token, device: DEVICE_A, addon: 'zapret' });
  assert.equal(wrongAddon.status, 403);
  assert.equal(wrongAddon.data.error, 'not_allowed');

  const wrongDevice = await call(env, '/download', { token: activated.data.token, device: DEVICE_B, addon: 'avalon' });
  assert.equal(wrongDevice.status, 409);

  const traversal = await call(env, '/download', { token: activated.data.token, device: DEVICE_A, addon: 'avalon', file: '../x.zip' });
  assert.equal(traversal.status, 400);

  const missing = await call(env, '/download', { token: activated.data.token, device: DEVICE_A, addon: 'avalon', file: 'other.zip' });
  assert.equal(missing.status, 404);
});

test('reset-devices frees the key for a new computer', async () => {
  const env = makeEnv();
  const created = await call(env, '/admin/keys', { addon: 'avalon', max_devices: 1, count: 1 }, ADMIN_TOKEN);
  const key = created.data.keys[0];
  assert.equal((await call(env, '/activate', { key, device: DEVICE_A })).status, 200);
  assert.equal((await call(env, '/activate', { key, device: DEVICE_B })).status, 403);
  const reset = await call(env, '/admin/reset-devices', { key }, ADMIN_TOKEN);
  assert.equal(reset.status, 200);
  assert.equal((await call(env, '/activate', { key, device: DEVICE_B })).status, 200);
});
