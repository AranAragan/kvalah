# Подпись Kvalah Workspace 0.10.0

Native Rust Workspace выпускается как кандидат. Совместимая сборка Electron использует собственные теги, ключи подписи, обновления, bundle ID и профиль. Workflow прежнего Desktop отклоняет тег 0.10.0. Сборка кандидата и подготовка подписанных файлов не публикуют релиз.

## Windows x64

На доверенном рабочем месте издателя выполните предварительную проверку.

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

Штатный preflight читает только подходящие удостоверения. Укажите утверждённые KVALAH_MAC_STABLE_BUNDLE_ID, KVALAH_MAC_TEAM_ID, KVALAH_DEVELOPER_ID и имя уже настроенного KVALAH_NOTARY_PROFILE на Mac.

```bash
bash scripts/sign-native-workspace-mac.sh preflight
bash scripts/sign-native-workspace-mac.sh stage "$candidate_zip" "$verified_sha256" "$new_staging_directory"
```

Сценарий проверяет входной ZIP и полноту notices, удостоверение и доступ к notarytool. Вложенные Mach-O подписываются раньше оболочки с Hardened Runtime и secure timestamp. Актуальный пакет использует Rust, WKWebView из системы и отдельный Rust helper. При появлении нового вложенного bundle проверьте его назначение и порядок подписи. Регулярная упаковка кандидата выполняется на Mac. Для подписанной поставки notarytool должен вернуть Accepted и журнал без нерешённых замечаний. Stapler прикрепляет билет к приложению. Из приложения формируется новый ZIP через ditto. После извлечения проверьте Team, identifier, entitlements, разрешения, arm64, codesign, stapler, Gatekeeper и BUILD-MANIFEST.mac-arm64.json. [Порядок Apple](https://developer.apple.com/documentation/security/customizing-the-notarization-workflow)

На другом Mac загрузите конечный архив с обычным quarantine. Откройте Finder с включённым Gatekeeper, в том числе без сети после загрузки. Подтвердите повторный запуск, изолированную миграцию Keychain, профиль, обновление и откат. Сохраняйте журналы только с лабораторной информацией.

## Release gate

Принимается точный commit, Cargo.lock обоих графов, SHA-256 исходного архива и конечных файлов. Нужны положительные проверки обеих ОС и отрицательные проверки изменённого ZIP или манифеста, чужого издателя, неподписанного helper, подписи без timestamp, ad-hoc macOS, чужой команды или bundle ID, отклонённого нотариата и неподписанного обновления. Проверка подписи кандидата не заменяет проверку установленного обновления от утверждённого издателя.

Храните закрытые ключи, пароли и токены в защищённом подписывающем окружении. Не отправляйте их в Git, в журнал или в сообщения. Stable tag и обновляющий канал требуют полной матрицы приёмки и отдельного решения владельца.
