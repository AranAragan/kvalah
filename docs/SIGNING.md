# Подпись Kvalah Workspace 0.10.0

Native Rust Workspace выпускается как кандидат. Совместимая сборка Electron использует собственные теги, ключи подписи, обновления, bundle ID и профиль. Workflow прежнего Desktop исключает теги Native Rust Workspace 0.10.0 и 0.10.0-rc. Сборка кандидата и подготовка подписанных файлов не публикуют релиз.

## Windows x64 UNSIGNED portable

Текущий канал кандидата использует ZIP с пометкой UNSIGNED и номером rc. У приложения нет доверенного издателя Authenticode. SmartScreen или политика организации могут заблокировать запуск. Проверяйте утверждённое происхождение и SHA-256. Для обновления используйте новый каталог и сохраните старый профиль. [Windows distribution options](https://learn.microsoft.com/en-us/windows/apps/package-and-deploy/code-signing-options)

### Отдельный будущий канал с Authenticode

Для подписанного установщика используется доверенное рабочее место издателя. Этот процесс можно запустить после отдельного решения по Windows.

```powershell
pwsh -NoProfile -File scripts/sign-native-workspace-windows.ps1 -Action Preflight
```

Владелец утверждает точный Subject издателя, SHA-256 сертификата и публичного корневого CA, область хранилища сертификата и HTTPS endpoint RFC 3161. На этом рабочем месте задайте KVALAH_WINDOWS_PUBLISHER, KVALAH_WINDOWS_CERT_SHA256, KVALAH_WINDOWS_TRUST_ROOT_SHA256 и KVALAH_WINDOWS_TIMESTAMP_URL. KVALAH_WINDOWS_CERTIFICATE_SCOPE по умолчанию CurrentUser. Windows SDK предоставляет SignTool. Для установщика требуется NSIS 3.08 или новее. При необходимости укажите пути через KVALAH_WINDOWS_SIGNTOOL_PATH и KVALAH_MAKENSIS_PATH.

```powershell
pwsh -NoProfile -File scripts/sign-native-workspace-windows.ps1 -Action Stage -CandidateZip $CandidateZip -CandidateSha256 $VerifiedSha256 -OutputDirectory $NewStagingDirectory
```

Сценарий перепроверяет исходный архив и notices и подписывает PE перед упаковкой. NSIS подписывает собственный Uninstall.exe в !uninstfinalize. Затем подписывается установщик. Проверьте каждый исполняемый файл установки и сам установщик через SignTool с /pa /v /all /tw и Get-AuthenticodeSignature. Сверьте издателя, привязку к CA, timestamp, версии и итоговые SHA-256 после подписи с BUILD-MANIFEST.win-x64.json.

Установщик подготавливается для чистого каталога Program Files. До внедрения обновления и проверки отката доставляйте его только как подписанный кандидат. В чистой среде подтвердите первый и второй запуск, ярлык, deep links, сохранение профиля, удаление приложения без данных, Defender, Smart App Control и SmartScreen. Репутация SmartScreen проверяется отдельно от Authenticode.

CA с подходящим code-signing сертификатом или коммерческая настройка SignPath требуют проверки личности и права на подпись. Перед выбором Azure Artifact Signing проверьте доступность публичного доверия для региона и типа субъекта и наличие платной подписки. Эта реализация использует сертификат, доступный через хранилище Windows. Интеграция отдельного сервиса подписи требует отдельного теста. [SignTool](https://learn.microsoft.com/en-us/windows/win32/seccrypto/using-signtool-to-sign-a-file) · [NSIS](https://nsis.sourceforge.io/Docs/Chapter5.html) · [Azure Artifact Signing](https://learn.microsoft.com/en-us/azure/artifact-signing/quickstart) · [SignPath Foundation](https://signpath.org/)

## macOS ARM64

Владелец Apple Developer Program утверждает постоянный, уникальный bundle ID и команду Apple. До закрепления нового ID проверьте, как он открывает лабораторную копию Keychain-профиля. Установите Developer ID Application в доступный подписывающей команде Keychain. В Xcode настройте профиль notarytool. Для ZIP с приложением достаточно Developer ID Application. Отдельная Developer ID Installer нужна при распространении PKG. Для организации Apple может потребовать верификацию юридического лица и D‑U‑N‑S. [Apple Developer enrollment](https://developer.apple.com/help/account/membership/enrolling-in-the-app)

Проверка identity читает подходящие удостоверения из Keychain и сверяет точный отпечаток. Укажите утверждённые KVALAH_MAC_TEAM_ID, KVALAH_DEVELOPER_ID и KVALAH_MAC_CERTIFICATE_SHA1. Полный preflight также проверяет утверждённый KVALAH_MAC_STABLE_BUNDLE_ID и настройку имени KVALAH_NOTARY_PROFILE.

Профиль нотарификации на Mac можно создать локально интерактивной командой `xcrun notarytool store-credentials "kvalah-notary"`. Используйте данные учётной записи в диалоге инструмента. Для Apple Account требуется app-specific password. Профиль хранится в Keychain. Проверка `notary-access` обращается к Apple с параметром `--keychain-profile`. [Apple notarization workflow](https://developer.apple.com/documentation/security/customizing-the-notarization-workflow)

```bash
bash scripts/sign-native-workspace-mac.sh identity
bash scripts/sign-native-workspace-mac.sh preflight
bash scripts/sign-native-workspace-mac.sh notary-access
bash scripts/owner-sign-native-workspace-mac.sh test-sign "$commit" "$tree" "$candidate_zip" "$verified_sha256" "$new_staging_directory"
```

В Терминале владельца `test-sign` перепроверяет точные commit, tree и SHA-256 входного ZIP. `TECHNICAL_PACKAGE_GATE` допускает испытательную подпись при сохранении проверенного текста лицензий и обязательных notices. `REVIEW_REQUIRED` остаётся в отчёте. Сценарий собирает и перепроверяет подписанный `notarization-input.zip`. Отправка Apple выполняется отдельной процедурой. Режим `stage` использует `PUBLIC_DISTRIBUTION_GATE` и проверяет доступ к notarytool. Вложенные Mach-O подписываются раньше оболочки с Hardened Runtime и secure timestamp. Актуальный пакет использует Rust, WKWebView из системы и отдельный Rust helper. При появлении нового вложенного bundle проверьте его назначение и порядок подписи. Регулярная упаковка кандидата выполняется на Mac. Для подписанной поставки notarytool должен вернуть Accepted и журнал без нерешённых замечаний. Stapler прикрепляет билет к приложению. Из приложения формируется новый ZIP через ditto. После извлечения проверьте Team, identifier, entitlements, разрешения, arm64, codesign, stapler, Gatekeeper и BUILD-MANIFEST.mac-arm64.json. [Порядок Apple](https://developer.apple.com/documentation/security/customizing-the-notarization-workflow)

На другом Mac загрузите конечный архив с обычным quarantine. Откройте Finder с включённым Gatekeeper, в том числе без сети после загрузки. Подтвердите повторный запуск, изолированную миграцию Keychain, профиль, обновление и откат. Сохраняйте журналы только с лабораторной информацией.


## Аудит лицензионных материалов

`audit-native-workspace-package.py` формирует JSON с состоянием обоих gates. Используйте `--gate technical-package` для упаковки и `--gate public-distribution` для распространения. `--require-complete` выбирает публичный gate для существующих сценариев.

| Exit code | Результат |
| --- | --- |
| 0 | Выбранный gate пройден |
| 2 | `INTEGRITY_FAILURE`. Нарушена целостность входов, состава или доказательств |
| 3 | `REVIEW_REQUIRED`. Выбранный gate ожидает проверку материалов или решение по открытым вопросам |
| 4 | `NON_COMPLIANT`. Установлено конкретное нарушение применимого требования |

Публичное решение для пакета со статусом `REVIEW_REQUIRED` хранится отдельно от ZIP. Оно должно опираться на документированную оценку и аутентифицированное решение владельца. Передайте файл через `--public-decision` и утверждённый по независимому каналу отпечаток через `--expected-decision-sha256`. Формат `kvalah-workspace-public-decision/1` связывает `decision` (`approve-public-distribution`), `owner`, `assessment_reference`, `target`, `archive_sha256`, `candidate_commit`, `candidate_tree` и полный отсортированный список `reviewed_packages`. Одобрение действует только для этих байтов и сохраняет исходный статус `REVIEW_REQUIRED`.

## Release gate

Принимается точный commit, Cargo.lock обоих графов, SHA-256 исходного архива и конечных файлов. Для Windows UNSIGNED проверяются содержимое ZIP, обязательные notices и ручной путь установки. Для macOS дополнительно требуются доверенная подпись, билет нотарификации, чистая установка и откат с проверкой Keychain. Gate Authenticode действует для будущего доверенного Windows канала. Проверку изменённого ZIP и манифеста выполняют для обеих платформ. На macOS отдельно проверяют отказ чужому Team ID, bundle ID и неподписанному обновлению.

Храните закрытые ключи, пароли и токены в защищённом подписывающем окружении. Не отправляйте их в Git, в журнал или в сообщения. Stable tag и обновляющий канал требуют полной матрицы приёмки и отдельного решения владельца.
