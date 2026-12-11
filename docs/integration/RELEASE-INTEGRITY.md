# Целостность опубликованного v0.10.0

Исходный выпуск Rust Workspace для macOS ARM64 остаётся привязан к commit `75c391fc7863e7a18d19ade2aeca9edfd0f277ab` и tree `e9e2a4a8b36beac51a4c070ea459753276214eb4`. GitHub Release ID `477561233`, опубликован `2026-12-11T01:53:07Z`. Apple приняла отправку `6374d2ad-bd97-4ebe-bb9d-47256186999f`. [Исходный релиз](https://github.com/AranAragan/kvalah/releases/tag/v0.10.0)

| Публичный файл | Asset ID | Байты | SHA-256 перед объединением |
| --- | --- | --- | --- |
| `Kvalah-0.10.0-mac-arm64.zip` | 863229600 | 19 028 982 | `988c7cbe13236c324db358f3ae4b0b63627f26519766e2741501fe1fc38d5ef8` |
| `SHA256SUMS.txt` | 863229976 | 94 | `27288b183107fca12a436ac7aeacbb9f35d47ea47483b5f1006494e64e5e513c` |
| `INSTALLATION.md` | 863230115 | 3 964 | `45a8bc4fba9ea56fdc9f5d24f2501d1eab4c1b38df370ab795dafbe2b43c5707` |

До исторического слияния каждый файл скачан по публичному адресу и совпал побайтно с локальной утверждённой копией. Проверены объект тега, метаданные релиза, ID файлов, GitHub Latest и три прежних манифеста обновления Electron.

## Как повторить сверку

1. Получить `refs/tags/v0.10.0` через `git ls-remote --refs` и сравнить с точным release commit.
2. Скачать файлы с публичной страницы версии и проверить размер и SHA-256. Для ZIP подходит `shasum -a 256 -c SHA256SUMS.txt`.
3. Проверить ID релиза, ID файлов и `/releases/latest`. Старый updater использует `v0.9.1`. Новый SHA интеграции имеет отдельные доказательства и историю. [Действующий Electron Latest](https://github.com/AranAragan/kvalah/releases/tag/v0.9.1)

## Сверка после создания черновика PR

После создания [Draft PR №6](https://github.com/AranAragan/kvalah/pull/6) повторно скачаны все три публичных файла. Совпали release ID, дата публикации, ID и SHA-256 каждого файла, commit тега, Latest и три манифеста старого обновлятора. Выпуски обслуживаются по прежним адресам.

## Действующие манифесты Electron

| Файл | Версия | SHA-256, совпадение Latest и закреплённой версии |
| --- | --- | --- |
| `latest.yml` | `0.9.1` | `a7bd9af0e965e27d0527fc6411e0215a8d9caf1f7e829916729297b4d590d203` |
| `latest-mac.yml` | `0.9.1` | `4a8c41897b4985e6a89c38ec2c6c8091b24689ecdb8b833a3216864b4ba5ea25` |
| `latest-linux.yml` | `0.9.1` | `fd102f9898fb76e7bdd7b2542af27026370f6efd6cc56e49c68f11c16a9c988b` |
