# Интеграция Native Offload L2 в PR №8

PR №8 направлен из `codex/rust-offload-02` в `main` для отдельного рассмотрения. Вершина L2 до интеграции `8c6c1319159ec7bc8fde5203aa31993de0436132`. Второй родитель merge-коммита `ccfd992c651dc57736c6b3e18c2e95ff8eccb847` — новый `main` `db8d9134e30e6092578971aeddb91c127f3c1ab1`. В истории обеих веток присутствует исходная реализация L1 `e09ad6ae9f01aecc179c9ad11fa7868c93bd10e8`. [PR №8](https://github.com/AranAragan/kvalah/pull/8) · [Слияние PR №7](https://github.com/AranAragan/kvalah/commit/db8d9134e30e6092578971aeddb91c127f3c1ab1)

Сравнение `1b51149..8c6c131` с `main..ccfd992` даёт те же 22 изменённых файла L2. В объединённом дереве присутствуют принятые изменения onboarding, сохранения настроек и CI PR №7. Повторный запуск Governor после ожидания и возврат lease при отказе проверяются адресным Rust-тестом.

| Область | Проверяемый контракт |
| --- | --- |
| Native MCP L1 | `search`, `hash`, `stats`, `todo` |
| Native MCP L2 | `outline`, `symbols`, `references`, `deps` |
| Runtime | MCP stdio, восемь объявленных операций, запуск без Node.js в PATH |
| Совместимость | Дифференциальная проверка с неизменённым Node Offload v0.4 |
| Scope | Действующие workspace-ограничения и SecretFilter |
| Compute | Эксклюзивное владение, ожидание до пяти секунд для `WouldBlock`, отмена, проверка Governor, `DESKTOP_STORE_FAILED` и повтор подготовки |
| CI | Native Compute HTTP зависит от сборки Desktop и выполняется независимо от результатов workspace unit tests |

Релизная база `v0.10.0` указывает на `75c391fc7863e7a18d19ade2aeca9edfd0f277ab`. SHA-256 опубликованного macOS ZIP `988c7cbe13236c324db358f3ae4b0b63627f26519766e2741501fe1fc38d5ef8`. GitHub Latest — `v0.9.1`. При интеграции сравниваются теги, идентификаторы и опубликованные digest артефактов. [v0.10.0](https://github.com/AranAragan/kvalah/releases/tag/v0.10.0) · [Latest](https://github.com/AranAragan/kvalah/releases/latest)
