# Приёмка исходящей доставки Fusion

Сценарий `large-upload` использует синтетический CPU-эксперт, отдельные профили Coordinator и Worker и штатное назначение Fusion. Он проверяет перенос результата 6 МиБ с автоматическим pacing. На LAN контроллер выбирает части checkpoint по 512 КиБ до подписания первого назначения без истории измерений. Временная ошибка продления приходит после начала второй части скачивания. При первом PUT Coordinator сохраняет часть и возвращает ошибку до подтверждения. В финале сверяются последовательность частей, отсутствие release и подписи назначения и квитанции. Оценка качества сохраняется в качестве отдельного результата синтетического эксперимента.

## Один компьютер

Соберите `coordinator_lab` и `worker_lab` с признаками `kvalah-coordinator/local-cpu-validation,kvalah-worker/fault-injection`. Укажите Python с тестовыми зависимостями через `KVALAH_COMPUTE_PYTHON` и адрес действующего частного IPv4 интерфейса. Режим `large-upload` использует автоматический pacing с настройками Worker по умолчанию.

```text
node rust/tests/rust06/managed-workers.mjs <coordinator_lab> <worker_lab> Rust Rust <results.json> large-upload <private_ipv4>
```

## Физический Worker Windows

Подготовьте отдельный набор для `Invoke-KvalahWindowsLab.ps1 -Action Prepare`. В него входят `worker_lab.exe`, `physical-managed-worker.mjs`, `source-revision.txt`, а также `compute/python/kvalah_compute/*.py`, `compute/python/tests/tiny.py` и `compute/fixtures/smoke-sft-v1.jsonl` из той же ревизии. Модель строится на Worker из открытого синтетического набора. Рабочие веса и профили устройств для этой проверки не нужны.

Передайте тесту последний аргумент с путём к приватному JSON. В нём указываются SSH-адрес в `target`, новый идентификатор подготовленного каталога `run`, адрес Coordinator в `local_ip`, локальный путь к Python на Worker в `python`, порт Coordinator в `port`, SHA исходников в `source` и SHA-256 `worker_lab.exe` в `binary_sha256`. Храните этот JSON вне Git.

```text
node rust/tests/rust06/managed-workers.mjs <coordinator_lab> <worker_lab> Rust Rust <results.json> large-upload <private_ipv4> <private-config.json>
```

Запускатор один раз передаёт приглашение. Локальный `Win32_Process.Create` запускает скрытый процесс в лабораторном каталоге с правами текущего пользователя. Worker генерирует ключ на своём устройстве. Следующие обращения за назначением, частями и подтверждением идут через штатный HTTPS v2. Стенд записывает истечение вычислительной lease и до восьми минут от запуска раунда наблюдает доставку из outbox в рамках действующего задания. После потери подтверждения Worker заново открывает сохранённый профиль и завершает доставку. События запуска и восстановления доступны в `worker-observations.jsonl`. Журнал диагностики сохраняется отдельно. Оба журнала можно получить после завершения проверки.
