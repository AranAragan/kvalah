# Каналы выпуска Kvalah

| Канал | Ревизия, теги и упаковка | Доставка пользователю |
| --- | --- | --- |
| Rust Workspace | `v0.10.0` закреплён на `75c391fc7863e7a18d19ade2aeca9edfd0f277ab`. Дистрибутив собирается из `rust/Cargo.toml` и `rust/ui/Cargo.toml` и выпускается после отдельной подписи, проверки и согласия. | Публичный ZIP Apple Silicon по точному адресу версии. Установку и обновление выполняют вручную с SHA-256. [Релиз](https://github.com/AranAragan/kvalah/releases/tag/v0.10.0) |
| Electron, стабильный | Исторические версии `v0.0.x–v0.9.x`, версия `package.json` совпадает с тегом. Упаковка через Electron Builder. | `/releases/latest` указывает на `v0.9.1` с `latest.yml`, `latest-mac.yml` и `latest-linux.yml`. [Стабильный Electron](https://github.com/AranAragan/kvalah/releases/tag/v0.9.1) |
| Electron, Compute/Fusion | Именованные prerelease-теги `v…-compute.*` и `v…-fusion.*` продолжают проходить проверки Electron. | Явная страница prerelease. Рабочие регистрации остаются в текущей оболочке до явного переноса. [Исторические prerelease](https://github.com/AranAragan/kvalah/releases) |

## Защита публикации

- `release.yml` запускается по тегам. Фильтр исключает `v0.10.0` и его RC. Проверка `scripts/release-channel.mjs` из ревизии workflow проверяет канал перед зависимостями и сборкой. Затем проверяются версия и лицензия конкретного commit.
- Ручной запуск выполняется с `main` и проходит те же проверки тега. Перед публикацией workflow повторно сверяет commit тега и сохраняет существующий релиз с вложениями.
- `macos-package.yml` создаёт Actions artifacts для выделенных совместимых веток. Ручной запуск ограничен теми же двумя ветками.
- `ci.yml` и `workspace-cutover.yml` выполняют сборку и тесты с правами чтения. Тестовые Electron-пакеты не используют публикацию и не поступают в каналы обновления.
- Установочные пакеты каждой линии сохраняют собственный порядок подписи, версию и формат установки. Для Rust Workspace используется отдельное назначение архива и профиля. [Подпись и профили](../WORKSPACE-RELEASE.md) · [Исторические лицензии](../LICENSING.md)

Проверки правил воспроизводятся командой `node --test test/release-channel.test.mjs`. Проверки старого обновлятора находятся в `test/mac-updater.test.mjs`, `test/updater.test.mjs` и задании macOS packaging smoke. GitHub Actions для интеграции используют новый commit, а публичный ZIP подтверждается по SHA исходного RC24.
