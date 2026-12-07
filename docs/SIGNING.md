# Подпись кода kvalah

Windows-сборка поддерживает подпись через SignPath или Azure. Для публикации macOS-пакетов `release.yml` требует Developer ID Application, нотарификацию и проверку итогового приложения после распаковки. Ad hoc сборки доступны для разработки через отдельное задание CI.

| Вариант | Цена | Кому доступен | Статус в CI |
|---|---|---|---|
| **1. SignPath с подходящей подпиской и сертификатом** | по условиям провайдера | согласно условиям подписки и проверки издателя | готово, включается секретами |
| **2. Azure Artifact Signing** (бывш. Trusted Signing) | $9.99/мес | частные лица — **только США и Канада**; организации — США, Канада, ЕС, UK и др. | готово, включается секретами |
| 3. macOS: Apple Developer ID и нотарификация | $99/год | участники Apple Developer Program | требуется для публикации macOS |

> Важно про подпись и автообновление: подписанная версия запоминает издателя (`KVALAH_WIN_PUBLISHER`) и потом ставит только обновления, подписанные тем же издателем. Переход «неподписанная → подписанная» проходит без проблем; обратно — нет. Если подпись однажды включена, все следующие релизы тоже должны быть подписаны тем же сертификатом.

---

## 1. SignPath

Новые версии Kvalah используют собственную source-available лицензию.
[Условия SignPath Foundation](https://signpath.org/terms) требуют OSI-approved
лицензию и отсутствие проприетарных компонентов; бесплатная OSS-программа
Foundation для этих версий не подходит. Прежняя инструкция подавать заявку
как MIT-проект больше не применяется.

Для новых версий используйте подписку и сертификат, условия которых допускают
такое программное обеспечение. Наличие интеграции в CI не означает, что
подписка оформлена или сертификат выдан. Издатель в Windows и
`KVALAH_WIN_PUBLISHER` должны соответствовать фактическому сертификату.
Не подставляйте `SignPath Foundation` как имя издателя без соответствующего
действующего права.

Включите MFA у участников и настройте ручное подтверждение подписей. Сохраняйте
проверку происхождения артефактов из GitHub Actions и ссылки на политику подписи
и конфиденциальности в README и release notes.

### 1.1. Настройка в SignPath.io

В веб-интерфейсе <https://app.signpath.io>:

1. **Project** со slug `kvalah`, Repository URL `https://github.com/AranAragan/kvalah`.
2. **Trusted build system:** добавьте в организацию предопределённую систему **GitHub.com** и свяжите её с проектом (это включает проверку, что файлы собраны GitHub Actions из этого репозитория).
3. **Artifact configurations** — две, содержимое уже лежит в репозитории:
   - slug `win-unpacked` ← `packaging/signpath/win-unpacked.xml` (подписывает `kvalah.exe` внутри собранной папки);
   - slug `installer` ← `packaging/signpath/installer.xml` (подписывает `kvalah-<версия>-win-x64-setup.exe`).
   Оба файла проверяют метаданные (`product-name="kvalah"`, `product-version`). Значения сверены с локальной сборкой: у `kvalah.exe` ProductVersion = `0.7.0.0` (поэтому в XML `${version}.0`), у установщика — `0.7.0`.
4. **Signing policy** со slug `release-signing`: сертификат, разрешённый вашей подпиской для этой лицензии, **Approval required** (одобряющий — вы), Submitters — CI-пользователь из следующего пункта.
5. **CI user** (Users → Add CI user) с ролью Submitter в политике; создайте ему **API token**.

### 1.2. Секреты и переменные в GitHub

`Settings → Secrets and variables → Actions`:

| Тип | Имя | Значение |
|---|---|---|
| Secret | `SIGNPATH_API_TOKEN` | API-токен CI-пользователя SignPath |
| Variable | `SIGNPATH_ORGANIZATION_ID` | ID организации (SignPath → Organization → Settings) |
| Variable | `SIGNPATH_PROJECT_SLUG` | `kvalah` (необязательно, это значение по умолчанию) |
| Variable | `SIGNPATH_POLICY_SLUG` | `release-signing` (необязательно, по умолчанию) |
| Variable | `KVALAH_SIGNPATH_SOURCE_AVAILABLE` | `true` после подтверждения, что подписка и сертификат покрывают source-available выпуск |
| Variable | `KVALAH_WIN_PUBLISHER` | фактический CN вашего сертификата; electron-updater будет принимать только обновления от этого издателя |

### 1.3. Как проходит подписанный релиз

1. Тег `v*` → job `windows` собирает `release/win-unpacked` и отправляет его в SignPath (artifact configuration `win-unpacked`).
2. Вы получаете письмо/уведомление и **одобряете** запрос в SignPath (job ждёт до 2 часов).
3. Из подписанной папки собираются установщик NSIS и портативный zip, установщик отправляется на подпись (`installer`) — снова одобрение.
4. `scripts/refresh-latest-yml.mjs` пересчитывает SHA-512 в `latest.yml`, чтобы автообновление приняло подписанный файл.
5. Шаг «Show signatures» выводит статус подписи в лог.

Ограничение: деинсталлятор внутри установщика при этой схеме остаётся неподписанным (его генерирует NSIS во время сборки). На SmartScreen это не влияет — проверяется сам установщик. С Azure (вариант 2) подписываются все три файла.

---

## 2. Azure Artifact Signing (альтернатива, платно)

Подходит, только если у вас есть **организация** в США/Канаде/ЕС/UK (или другой поддерживаемой стране) либо вы — **частное лицо в США или Канаде**. Нужна платная подписка Azure (бесплатная/пробная не подходит), тариф Basic — $9.99 в месяц. Документация: <https://learn.microsoft.com/azure/artifact-signing/quickstart>.

1. Создайте ресурс **Artifact Signing account** в поддерживаемом регионе (например, North Europe → endpoint `https://neu.codesigning.azure.net`).
2. Пройдите **Identity validation** (Public) — несколько рабочих дней.
3. Создайте **Certificate profile** типа *Public Trust*.
4. Зарегистрируйте приложение в Microsoft Entra ID (App registration), создайте Client secret и выдайте приложению роль **Artifact Signing Certificate Profile Signer** на аккаунт.
5. Добавьте в GitHub:

| Тип | Имя | Значение |
|---|---|---|
| Secret | `AZURE_TENANT_ID` | ID тенанта Entra |
| Secret | `AZURE_CLIENT_ID` | Application (client) ID |
| Secret | `AZURE_CLIENT_SECRET` | секрет приложения |
| Variable | `AZURE_SIGNING_ENDPOINT` | например `https://neu.codesigning.azure.net` |
| Variable | `AZURE_SIGNING_ACCOUNT` | имя аккаунта Artifact Signing |
| Variable | `AZURE_SIGNING_PROFILE` | имя профиля сертификата |
| Variable | `KVALAH_WIN_PUBLISHER` | CN сертификата (ваше имя или название организации, как в профиле) |

Если заданы секреты SignPath, используется SignPath; иначе, если заданы секреты Azure, — Azure. electron-builder подписывает `kvalah.exe`, деинсталлятор и установщик сам (модуль PowerShell `TrustedSigning` ставится автоматически).

Ещё один вариант — сертификат подписи кода с условиями, допускающими source-available продукт. Доступность зависит от провайдера и проверки издателя; программы только для open source нельзя считать подходящими автоматически. Интеграция через `WIN_CSC_LINK` / `WIN_CSC_KEY_PASSWORD` и облачные токены требует отдельной проверки; она здесь не подтверждена.

---

## 3. macOS. Подпись, нотарификация и проверка архива

Собирайте пакеты штатным electron-builder на macOS. `npm run dist:mac -- arm64` создаёт ad hoc сборку для нативного теста на ARM64. `npm run dist:mac -- arm64 --distribution` собирает пакет для распространения с Developer ID и нотарификацией. Публичный workflow использует второй режим для macOS.

Нужна платная программа Apple Developer ($99/год). Затем:

1. Создайте сертификат **Developer ID Application**, экспортируйте его с ключом в `.p12`.
2. Создайте app-specific password на <https://account.apple.com> (для нотаризации).
3. Добавьте секреты:

| Secret | Значение |
|---|---|
| `MAC_CSC_LINK` | `.p12` в base64 (`base64 -i cert.p12`) |
| `MAC_CSC_KEY_PASSWORD` | пароль от `.p12` |
| `APPLE_ID` | Apple ID разработчика |
| `APPLE_APP_SPECIFIC_PASSWORD` | app-specific password |
| `APPLE_TEAM_ID` | Team ID (10 символов) |

`release.yml` останавливает публикацию, если подпись Developer ID, Hardened Runtime, stapled ticket или Gatekeeper проверка не прошли. Проверка распаковывает итоговый ZIP через `ditto`, сравнивает права, символические ссылки и содержимое, проверяет вложенные подписи. На ARM64 проверка запускает копию `kvalah 4.app` через LaunchServices с временным профилем. Хеши проверенных ZIP и DMG сверяются после передачи на узел публикации.

При передаче через Windows копируйте готовые файлы ZIP или DMG целиком. `Expand-Archive` превращает ссылки Electron Framework в текстовые файлы. После повторной упаковки из такого каталога приложение теряет структуру framework. Извлекайте macOS ZIP на Mac через Finder или `ditto -x -k`.

---

## Проверка

- Windows: свойства файла → «Цифровые подписи», или `Get-AuthenticodeSignature .\kvalah-0.7.0-win-x64-setup.exe`.
- macOS: `codesign -dv --verbose=2 /Applications/kvalah.app` и `spctl -a -vv /Applications/kvalah.app`.
- Репутация SmartScreen набирается со временем даже у подписанных файлов: первые недели предупреждение может появляться реже, но не исчезнуть сразу.
