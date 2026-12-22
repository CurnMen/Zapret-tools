-- Схема базы лицензий (D1).
-- Применить: wrangler d1 execute zapret-license --file=schema.sql --remote

CREATE TABLE IF NOT EXISTS licenses (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  key TEXT NOT NULL UNIQUE,
  -- Пустая строка — ключ открывает все платные аддоны, иначе только этот id.
  addon TEXT NOT NULL DEFAULT '',
  max_devices INTEGER NOT NULL DEFAULT 1,
  -- 0 — срок не ограничен.
  expires_at INTEGER NOT NULL DEFAULT 0,
  revoked INTEGER NOT NULL DEFAULT 0,
  note TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS devices (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  license_id INTEGER NOT NULL,
  -- JSON-массив хэшей компонентов отпечатка (фиксированный порядок).
  components TEXT NOT NULL,
  name TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL,
  last_seen_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_devices_license ON devices(license_id);
