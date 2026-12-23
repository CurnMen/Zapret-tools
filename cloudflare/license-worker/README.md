# Сервер лицензий Zapret Tools (Cloudflare Workers)

Сервер выдаёт ключи, привязывает их к компьютеру и отдаёт zip-пакеты
платных аддонов. Использует Workers, D1 и KV (R2 не нужен — он требует
привязать карту).

## 1. Подготовка

```bash
npm install -g wrangler
wrangler login
```

## 2. Создание ресурсов

```bash
wrangler d1 create zapret-license
wrangler kv namespace create TOKENS
```

Вставьте выданные идентификаторы в `wrangler.toml`:
`d1_databases[0].database_id` и `kv_namespaces[0].id`.

## 3. Схема базы

```bash
wrangler d1 execute zapret-license --file=schema.sql --remote
```

## 4. Секрет администратора

```bash
wrangler secret put ADMIN_TOKEN
```

Запомните значение: оно нужно для создания ключей.

## 5. Деплой

```bash
wrangler deploy
```

В консоли будет адрес вида `https://zapret-license.<поддомен>.workers.dev`.

## 6. Загрузка пакетов платных аддонов

Платные аддоны живут в закрытом репозитории `CurnMen/Zapret-tools-Avalon`.
Соберите пакет там командой `python scripts/package-addons.py` и загрузите zip
скриптом (он режет пакет на части по 20 МБ и кладёт их в KV `TOKENS`):

```bash
cd cloudflare/license-worker
node scripts/upload-package.mjs ../../../../<путь>/dist/addons/avalon-addon-1.0.0.zip avalon
```

Имя файла на сервере по умолчанию — `avalon-addon.zip` (то, что просит хаб).
Можно задать своё третьим аргументом.

## 7. Создание ключа

```bash
curl -X POST https://zapret-license.<поддомен>.workers.dev/admin/keys \
  -H "Authorization: Bearer <ADMIN_TOKEN>" \
  -H "Content-Type: application/json" \
  -d '{"addon":"avalon","max_devices":1,"expires_in_days":365,"count":1}'
```

Ответ содержит ключ вида `XXXX-XXXX-XXXX-XXXX`.

Отзыв ключа:

```bash
curl -X POST https://zapret-license.<поддомен>.workers.dev/admin/revoke \
  -H "Authorization: Bearer <ADMIN_TOKEN>" \
  -H "Content-Type: application/json" \
  -d '{"key":"XXXX-XXXX-XXXX-XXXX"}'
```

Сброс привязки к устройству (например, после переустановки Windows):

```bash
curl -X POST https://zapret-license.<поддомен>.workers.dev/admin/reset-devices \
  -H "Authorization: Bearer <ADMIN_TOKEN>" \
  -H "Content-Type: application/json" \
  -d '{"key":"XXXX-XXXX-XXXX-XXXX"}'
```

## 8. Подключение к хабу

1. В `src-tauri/src/licenses.rs` замените `DEFAULT_LICENSE_API` на адрес вашего Worker.
2. Соберите и переустановите хаб: `npm run redeploy`.
3. В манифесте платного аддона (`addons/<id>/manifest.json`) должно стоять `"paid": true`.
4. Пользователь вводит ключ на вкладке «Аддоны» → «Активировать». Ключ привязывается
   к этому компьютеру.
5. После активации кнопка «Скачать <id>» в блоке «Лицензия» запрашивает `/download`
   с токеном и отпечатком устройства, а хаб ставит скачанный zip своим установщиком.

## 9. Локальная проверка

```bash
node --test cloudflare/license-worker/test/worker.test.mjs
```
