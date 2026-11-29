# Kvalah Benchmark Toolkit

Результаты исследования находятся в [EXECUTIVE_SUMMARY.md](reports/EXECUTIVE_SUMMARY.md). В `results/` одна строка JSONL соответствует одному результату, событию или пробе. CSV содержит те же поля. `summary.json` хранит агрегаты и SHA-256 каждого входного JSONL. `MEASURED` обозначает наблюдение в указанном режиме, `SIMULATED` модельный прогон, `ESTIMATED` расчёт по допущениям, `NOT TESTED` пропуск или блокировку. Нули означают наблюдаемое отсутствие события. Пустые значения означают отсутствие данных.

## Подготовка

- Обе платформы используют Node.js 24. Из корня репозитория запустите `npm ci --prefix offload --ignore-scripts`. Для графиков нужен Python с `matplotlib`.
- Локальные прогоны используют только существующий GGUF или установленный тег Ollama. Параметр `--model-file` принимает путь к GGUF. `--bin` задаёт путь к `llama-bench` или `llama-server`. Стандартные пути соответствуют сборкам, установленным Kvalah.
- Создайте уникальный префикс `--out` в доступной для записи папке. Существующий JSONL защищён от перезаписи. Результат с блокировкой тоже сохраняется, поэтому повторный запуск требует нового имени файла.
- На хосте с Compute запускайте тяжёлые прогоны по одному. Скрипты читают состояние локального координатора в режиме read-only, проверяют активные эксперименты и lease, останавливают собственный backend при свободной RAM ниже 4 ГиБ. На worker без локальной БД при включённом участии `--worker-idle` требует предварительной проверки координатора. При использовании удалённых узлов `--remote-idle` требует проверки их состояния перед запуском. Не запускайте матрицу при очереди заданий, которую нужно обслужить, и следите за удалённым состоянием в ходе измерений.

## Windows и macOS

Из PowerShell в корне репозитория.

```powershell
.\benchmarks\run.ps1 hybrid --mode plan --out benchmarks/results/win-plan
.\benchmarks\run.ps1 hybrid --mode deterministic --projection --out benchmarks/results/win-compute
.\benchmarks\run.ps1 hybrid --mode local --ollama-model ministral-3:3b --batch-size 8 --limit 73 --reps 3 --seconds 280 --max 80 --out benchmarks/results/win-local
.\benchmarks\run.ps1 ollama --placement gpu --contexts '128,512,2048,4096,8192' --outputs 128 --reps 3 --out benchmarks/results/win-gpu
.\benchmarks\run.ps1 ollama --placement cpu --contexts 128 --outputs 128 --out benchmarks/results/win-cpu
.\benchmarks\run.ps1 micro --model-file 'D:\models\matched.gguf' --device Vulkan0 --out benchmarks/results/win-micro
.\benchmarks\run.ps1 lan --targets 192.168.50.125 --local-ip 192.168.50.202 --broadcast 192.168.50.255 --out benchmarks/results/win-lan
```

Из shell на Mac. $GGUF содержит путь локальной копии того же проверенного файла. Сверьте имя устройства через `llama-server --list-devices`. Оно зависит от сборки.

```sh
sh benchmarks/run.sh lan --out benchmarks/results/mac-inventory
sh benchmarks/run.sh micro --model-file "$GGUF" --device Metal --worker-idle --out benchmarks/results/mac-micro
sh benchmarks/run.sh inference --model-file "$GGUF" --device Metal --worker-idle --parallel 1 --out benchmarks/results/mac-single
```

Для сравнения CPU/GPU используйте одинаковые варианты консолей и параметры. Флаг `--reuse-prefix` в `ollama` повторяет один запрос в пределах конфигурации. По умолчанию начало промпта меняется по тому же правилу для всех устройств. Контексты Ollama номинальные, фактические значения берутся из API. Для точных размеров используйте `inference` с совместимым GGUF.

## Фактический llama.cpp RPC

На контрольных узлах запустите `inference` с одинаковыми model SHA, llama.cpp build, матрицей и seed. Информация `--list-devices` и точная команда помогают проверить backend. На хосте укажите существующие сопряжённые узлы `--paired ROG,Mac`, точные имена из интерфейса, или заранее поднятые loopback-туннели `--rpc 127.0.0.1:PORT1,127.0.0.1:PORT2`. Рабочий RPC на удалённом узле должен быть включён заранее. Программа проверяет build для `--paired`, не запускает воркер и не пишет настройки. Через `--paired` дополнительно измеряются дельты байтов туннеля.

```powershell
.\benchmarks\run.ps1 inference --model-file $GGUF --device Vulkan0 --context '128,512' --gen 128 --parallel 1 --slots 1 --reps 3 --config msi-single --out benchmarks/results/rpc-control-msi
.\benchmarks\run.ps1 inference --model-file $GGUF --device 'Vulkan0,RPC0,RPC1' --paired 'ROG,Mac' --remote-idle --split '1,1,1' --context '128,512' --gen 128 --parallel 1 --slots 1 --reps 3 --config equal-triple --out benchmarks/results/rpc-equal-triple
.\benchmarks\run.ps1 compare --single benchmarks/results/rpc-control-msi.jsonl --distributed benchmarks/results/rpc-equal-triple.jsonl --out benchmarks/results/rpc-comparison-msi
```

Имена `RPC0,RPC1` в примере требуют сверки после подключения и по placement в backend log. Для пары оставьте два нужных устройства, для пары ROG + Mac исключите GPU MSI. `--split` принимает относительные веса в порядке устройств. Повторите запуск с весами свободной памяти после резервов и весами измеренной скорости отдельных устройств. Для CPU используйте `--cpu --device none`. По умолчанию `inference` перебирает 5 контекстов, 3 лимита ответа, 4 уровня параллелизма, 3 повтора и два состояния. `--slots 1` соответствует текущему приложению и проверяет очередь конкурирующих клиентов. `--slots 2`, `4`, `8` проверяют отдельные экспериментальные конфигурации с большим расходом KV. Начинайте с `--context 128 --gen 128 --parallel 1 --slots 1 --seconds 120`. Сравните итог каждого RPC-прогона с каждым одиночным контролем. `--logprobs` позволяет отдельно изучить численные расхождения с дополнительными накладными расходами.

## Облако и сеть

Cloud-пилот принимает `KVALAH_BENCH_CLOUD_URL`, `KVALAH_BENCH_CLOUD_MODEL` и `KVALAH_BENCH_CLOUD_KEY` из окружения. Указывайте HTTPS API, разрешённую модель, лимит расходов, максимальный контекст модели и действующие тарифы в USD за миллион. При отсутствии параметров скрипт завершается до запуска Ollama и API. Он резервирует стоимость запроса по верхней оценке контекста и ответа и прекращает ожидание через 120 секунд. Значения передайте из утверждённых бюджета и тарифа.

```powershell
.\benchmarks\run.ps1 hybrid --mode cloud-pair --seconds 120 --limit 3 --reps 3 --max 128 --budget-usd $Budget --cloud-context $Context --input-price $InputPrice --cached-price $CachedPrice --output-price $OutputPrice --out benchmarks/results/cloud-pilot
```

Этот пилот вызывает реальные операции Offload по заранее заданному маршруту, затем запрашивает итог у того же облачного провайдера в обеих конфигурациях. Для сравнения полного агентного цикла используйте инструментирование агента и существующий протокол [BENCH v0.4](../offload/bench/RESULTS-real.md). Повторный запрос сам по себе не подтверждает warm prefix cache. Используйте provider `cached_input_tokens`.

`network` без аргументов создаёт loopback endpoint. Для физической сети задайте одинаковый временный `KVALAH_BENCH_TOKEN` длиной ≥16 на двух машинах. На принимающей машине запустите `network --serve --bind <LAN_IP> --port 47419`. На клиенте запустите `network --target http://<LAN_IP>:47419 --link wifi --out <prefix>`. Оператор останавливает временный сервер после проверки. Повторите для уже доступных отдельных интерфейсов. Для замера TLS между машинами нужен отдельно настроенный endpoint. Совмещайте перенос данных с привязкой к адресам интерфейса и подтверждением маршрута. Тест на `127.0.0.1` измеряет стек хоста.

## Отчёт

```sh
node benchmarks/network/model.mjs --out benchmarks/results/scenario-grid
node benchmarks/analyze.mjs --verify
python benchmarks/plots.py
python benchmarks/verify.py
```

`analyze.mjs --results <directory>` анализирует другой каталог результатов. Форматы парных сравнений и формулы описаны в отчётах. p95 использует метод ближайшего ранга, разброс равен max − min. При трёх повторах p95 фактически равен максимуму. Независимая проверка качества всех ответов требует ручной оценки и исполняемых тестов задач, выходящих за пределы проверок подстрок.
