# Fusion Storage-only peer

Storage-only узел отдаёт неизменяемые checkpoint экспертов. Он запускается отдельно от Worker и не использует Python или GPU. Coordinator присылает Worker список зарегистрированных узлов только для того checkpoint, который указан в его lease. Train и результаты обучения идут по существующим маршрутам Coordinator.

Каждое разрешение подписано ключом Fusion Coordinator и привязано к checkpoint, устройству Worker, его публичному ключу и закреплённому TLS-сертификату узла хранения. Разрешение действует до двух минут и завершается не позже исходного lease. Worker подписывает запрос каждого блока. Узел проверяет подпись, срок, nonce, хеш артефакта, размер и SHA‑256 блока. Worker повторно проверяет блок и весь собранный файл перед использованием.

## Настройка

На Coordinator экспортируйте нужную версию эксперта. Команда возвращает SHA‑256 артефакта и публичный ключ Fusion.

```powershell
node compute/fusion/cli.mjs storage-export "<fusion-dir>" "<expert-id>" 6 "<new-bundle-dir>"
```

Передайте на узлы хранения каталог с `weights.safetensors` и `storage-manifest.json`. Для каждого узла создайте собственный конфигурационный файл. Адрес указывает на частный IPv4-интерфейс устройства. `maxBytesPerDay` задаётся в байтах, счётчик сохраняется в SQLite и сбрасывается при смене дня UTC. Оператор узла явно разрешает раздачу через `consent`.

```json
{
  "id": "storage-mac",
  "bindIp": "192.168.1.40",
  "port": 8870,
  "publicKey": "<public Fusion Coordinator key>",
  "consent": true,
  "maxBytesPerDay": 1073741824,
  "artifactDirs": ["<local-replica-directory>"]
}
```

```powershell
node compute/fusion/cli.mjs storage-serve "<node-state-dir>" "<storage-config.json>"
```

Команда выводит дескриптор узла в JSON. Сверьте его TLS-отпечаток на узле, затем зарегистрируйте дескриптор на Coordinator. Worker разрешает загрузку через узлы в разделе **Expert Fusion → Устройства**. Для нового родительского checkpoint экспортируйте и зарегистрируйте нужную реплику.

```powershell
node compute/fusion/cli.mjs storage-register "<fusion-dir>" "<peer-descriptor.json>"
node compute/fusion/cli.mjs storage-revoke "<fusion-dir>" storage-mac
```

Worker распределяет блоки между доступными узлами и возвращается к Coordinator при недоступности источников или исчерпании их лимитов. Валидные блоки сохраняются для возобновления передачи. Удаление записи о peer прекращает выдачу новых разрешений. Остановка узла завершает раздачу сразу.

## Приёмка

В `test/fusion-storage-peer.test.mjs` три отдельных TLS-сервера передают разные блоки одного артефакта. Сценарий проверяет ограничение трафика, запрет доступа постороннему Worker, сохранение контрольных сумм и возврат к основному источнику. Производственный E2E дополнительно проводит checkpoint через новый путь до обучения, восстановления upload и включения результата в агрегат.

Каталог и реплики сейчас настраивает оператор. Автоматическая репликация новых checkpoint, обнаружение произвольных узлов и замеры на MSI, ROG и MacBook остаются открытыми.
