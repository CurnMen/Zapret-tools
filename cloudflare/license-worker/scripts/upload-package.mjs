// Загружает zip-пакет платного аддона в KV сервера лицензий частями.
//
// Использование:
//   node scripts/upload-package.mjs <путь-к-zip> <id-аддона> [имя-файла-в-сервере]
//
// По умолчанию имя файла в сервере — <id-аддона>-addon.zip (именно его просит хаб).
// Части и метаданные пишутся в namespace TOKENS из wrangler.toml:
//   addon:<addon>:<file>:meta      — JSON { size, chunks, chunk_size }
//   addon:<addon>:<file>:chunk:<i> — часть zip-файла (не больше 20 МБ)
import { spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const CHUNK_SIZE = 20 * 1024 * 1024;
const WORKER_DIR = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const ADDON_RE = /^[a-z0-9_-]{1,40}$/;
const FILE_RE = /^[a-z0-9][a-z0-9._-]{0,80}\.zip$/i;

function fail(message) {
  console.error(message);
  process.exit(1);
}

function kvNamespaceId() {
  const toml = readFileSync(join(WORKER_DIR, 'wrangler.toml'), 'utf8');
  const block = toml.split('[[kv_namespaces]]')[1] || '';
  const match = /^\s*id\s*=\s*"([^"]+)"/m.exec(block);
  if (!match || match[1].startsWith('REPLACE_')) fail('В wrangler.toml не указан id KV namespace TOKENS');
  return match[1];
}

function putKey(namespaceId, key, file) {
  const args = ['--yes', 'wrangler@4', 'kv', 'key', 'put', '--namespace-id', namespaceId, '--remote', key, '--path', file];
  for (let attempt = 1; attempt <= 5; attempt += 1) {
    const result = spawnSync('npx', args, { cwd: WORKER_DIR, encoding: 'utf8', shell: process.platform === 'win32' });
    if (result.status === 0) return;
    const output = `${result.stdout || ''}${result.stderr || ''}`.trim();
    console.error(`Попытка ${attempt} для ${key} не удалась: ${output.split('\n').slice(-2).join(' ')}`);
  }
  fail(`Не удалось записать ключ ${key}`);
}

const [zipArg, addonArg, fileArg] = process.argv.slice(2);
if (!zipArg || !addonArg) fail('Использование: node scripts/upload-package.mjs <zip> <addon> [file]');
const addon = addonArg.trim();
const file = (fileArg || `${addon}-addon.zip`).trim();
if (!ADDON_RE.test(addon)) fail(`Некорректный id аддона: ${addon}`);
if (!FILE_RE.test(file) || file.includes('..')) fail(`Некорректное имя файла: ${file}`);

const zipPath = resolve(zipArg);
const data = readFileSync(zipPath);
if (data.length === 0) fail('Пустой zip-файл');
const namespaceId = kvNamespaceId();
const base = `addon:${addon}:${file}`;
const temp = mkdtempSync(join(tmpdir(), 'zapret-pkg-'));

try {
  const chunks = Math.ceil(data.length / CHUNK_SIZE);
  const meta = { size: data.length, chunks, chunk_size: CHUNK_SIZE };
  const metaPath = join(temp, 'meta.json');
  writeFileSync(metaPath, JSON.stringify(meta));
  for (let i = 0; i < chunks; i += 1) {
    const partPath = join(temp, `chunk-${i}.bin`);
    writeFileSync(partPath, data.subarray(i * CHUNK_SIZE, (i + 1) * CHUNK_SIZE));
    console.log(`Загружаю ${base}:chunk:${i} (${i + 1}/${chunks})...`);
    putKey(namespaceId, `${base}:chunk:${i}`, partPath);
  }
  // Метаданные пишем последними: пока их нет, пакет считается незагруженным.
  console.log(`Загружаю ${base}:meta...`);
  putKey(namespaceId, `${base}:meta`, metaPath);
  console.log(`Готово: ${addon}/${file}, ${data.length} байт, частей: ${chunks}`);
} finally {
  rmSync(temp, { recursive: true, force: true });
}
