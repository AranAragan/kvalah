# Expert Fusion · приёмка P0

## Stability & Apple Silicon

| Пункт | Проверка | Статус |
| --- | --- | --- |
| A · математика | FP32 PyTorch CPU, физическая RTX 5070 и MLX CPU на ARM64. Передача измеренного loss. | `TESTED_CPU` · `TESTED_CUDA`. Новые измерения на Metal `BLOCKED`. |
| B · история | API, CLI и GUI для истории, сравнения, Validation, экспорта и независимой ветви. Регрессии исходного хеша, восстановления и собственного Train cursor. | `IMPLEMENTED` · `TESTED_CPU` |
| C · память | Один бюджет, измерение `TASK_VM_INFO`, отдельные cold/warm baseline и пики, срок измерений. | `IMPLEMENTED` · `TESTED_CPU`. Физическая `MEMORY_ACCEPTANCE` `BLOCKED`. |
| D · калибровка | Отчёт по подписанному Worker-протоколу с явным доверием, проверкой схемы, версий runtime, срока и модели. | `IMPLEMENTED` · `TESTED_CPU`. Mac → MSI с новым отчётом `BLOCKED`. |
| E · остановка | Инъекция warning во время renew, очистка кеша, аварийное завершение sidecar без outbox, повтор того же Train shard после восстановления. | `TESTED_CPU`. Физическое восстановление MLX `BLOCKED`. |
| F · Ministral | PARITY‑02 на 5070. Переоценены v2, старые MLX и CUDA и новый кандидат. | `TESTED_CUDA`. Новый PARITY‑01 и PARITY‑03…05 `BLOCKED`. |
| G · Apple Silicon | M1 Pro, 16 ГиБ, rank 4, context 64, поздний слой, пять раундов. | `MEMORY_ACCEPTANCE` и `EXECUTION_ACCEPTANCE` `BLOCKED`. `QUALITY_ACCEPTANCE` `NOT_TESTED`. |
| H · GUI | Диагностика единого бюджета, причина отказа, принятая позиция и история checkpoint. | `IMPLEMENTED` · `TESTED_CPU` |

Упакованный Windows x64 Electron прошёл проверку создания эксперта, планирования, обучения и Validation с изолированной CPU-фикстурой. В той же сборке проверены сравнение Frozen A, отдельная оценка сохранённой версии и создание ветви с изменённым learning rate. [История checkpoint](p0-evidence/fusion-checkpoint-history.png) · [Ветвление](p0-evidence/fusion-checkpoint-branch.png)

Результаты и инструкции воспроизведения в [MLX_CUDA_PARITY_REPORT.md](MLX_CUDA_PARITY_REPORT.md) и [MAC_MEMORY_FIX_REPORT.md](MAC_MEMORY_FIX_REPORT.md). Срез прежнего ТЗ dev.5 и открытые разделы Engram, full mHC, Pipeline на физических узлах и замер 10% перечислены в [NEXT_ACCEPTANCE_MATRIX.md](NEXT_ACCEPTANCE_MATRIX.md).

Проверка текущей разработки основана на read-only выгрузке Language Expert v2–v5. Отдельный реестр использован для тестовых ветвей и миграций. Контроль Frozen A подтверждён для всех четырёх исторических версий и нового кандидата RTX 5070. Исторические R60, Fusion-01/02/03 и MAC-01/02/03/04 сохраняются на рабочих устройствах. SHA-256 архива R60 повторно сверён с `002386a390b7b86171e21e9f167edd1b7b5e5a2885d3f9271547611508a8be25`. Результаты исходного аудита R60 записаны в [отчёте dev.5](DEV5_BUILD_AND_EVIDENCE.md).

Команды CLI для отдельного каталога Fusion и существующего каталога Compute:

```text
node compute/fusion/cli.mjs history <fusion-dir> <expert-id>
node compute/fusion/cli.mjs compare <fusion-dir> <expert-id> 2 5
node compute/fusion/cli.mjs branch <fusion-dir> <expert-id> 2 <settings.json>
node compute/fusion/cli.mjs export-expert <fusion-dir> <expert-id> 2 <new-export-dir>
npm run compute -- fusion-evaluate --dir <compute-state> --expert <expert-id> --version 2
```

`settings.json` задаёт новый `key`, отображаемое `name` и поля `training`. `branch` по умолчанию продолжает с сохранённой позиции исходной версии. Для версий без подтверждённого cursor необходим явный `cursor_mode: "restart"`. Вычисления выполняются с текущей политикой Governor. Ручная оценка использует закреплённый Validation; её метрика хранится отдельно от автоматического принятия и публикации.

## Предыдущий аудит d5a49d0

This report records the first audit follow-up at `d5a49d0`. The next acceptance and current component status are in [REACCEPTANCE.md](REACCEPTANCE.md).

This branch extends the independent-expert CPU reference with supported Compute Worker entry points. The 3B GPU smoke, two-worker integration, transport stress test and Electron review are separate experiments. Their results do not establish three-device acceptance.

| Audit items | Status | Evidence and remaining work |
| --- | --- | --- |
| 1–3, 6–8 | IMPLEMENTED · MEASURED | The Compute Worker negotiates Fusion leases, uses the shared sidecar lock, applies the Resource and Traffic Governors, and stores file-based outbox records. CUDA NF4 executed one step each for FFA-LoRA, LoRA and FFN on installed Ministral 3B. The resident model was reused twice. |
| 4–5 | PARTIAL · MEASURED on CUDA | The independent expert MLX backend and conversion eligibility are implemented. Apple Silicon execution and numerical parity were not tested. A real Torch NF4 MoE + Loop probe verified nonzero Router and Loop-gate gradients and an optimizer step on a pinned Train row. The automatic production jobs still train independent experts only. |
| 9–14 | IMPLEMENTED · MEASURED | Pinned HTTPS carried 4,300,000 B, 100,000,000 B, 324 MiB and 1 GiB through an interrupted TCP relay. Each transfer resumed with one verified chunk reused and passed final SHA-256. Production has a quota-bound file mode with a 4 GiB expert payload limit, chunk-indexed versions and a 256 KiB block FedAvg reducer. A mathematical test reduced a 324 MiB FFN checkpoint and obtained the independently calculated SHA-256. Two local workers exercised the file-backed production path with a smaller model. |
| 15–18, 20–21 | IMPLEMENTED · MEASURED | The production Compute Worker requests signed assignments, renews leases and uploads from its outbox. Automatic selection incorporates existing device heartbeat, policy, traffic and device metrics. A two-worker CPU test verifies idempotent result recovery, distinct devices, FedAvg, frozen A and trusted Validation. The independent run currently executes one round. |
| 19, 22 | PARTIAL | Expert and Train artifacts are delivered automatically to the configured production Worker. Base models and runtime use the existing Compute onboarding path. Trusted local composed-model evaluation uses uniform routing and checks selected experts against their pinned Validation data. Fusion-specific bootstrap from a clean GPU installation and the composed trial on the physical fleet remain open. |
| 23–30 | IMPLEMENTED · MEASURED | The builder reads local model headers and tokenizer fingerprints, displays layer placement and accepts normal forms. The GUI can submit, pause, resume and stop a run, change participation and choose an approved device or automatic assignment. The app test used a CPU fixture and a real coordinator. |
| 31–34 | PARTIAL | The models tab can create and validate a uniform-routing Torch composition with an optional uncached Loop span, then run local generation from the published version. CPU tests cover evaluation and generation. A learned production Router with exported weights and independently scheduled Router/Loop optimization remain open. |
| 35–44 | OPEN | Existing reference backward runs over local subprocess pipes. Cross-host CUDA/MLX forward/backward, regional coordinators, peer discovery, peer serving and multi-peer physical measurements remain open. The existing coordinator remains the source for authenticated transfers. |
| Three-device Fusion‑01 | NOT RUN | The measured device is MSI RTX 5070. ROG RTX 2070 and MacBook M1 Pro did not execute these builds. The GPU smoke uses one pinned archived Train row. It did not retrain R60, include a new specialized corpus, tune with Test or measure conversation quality. |

## Measurements

On the MSI, the cold CUDA NF4 job took 28.76 s including a verified base load of 27.38 s. The subsequent LoRA and FFN commands took 0.578 s and 0.545 s with the base resident. Each job had 150 supervised tokens. The runtime checked frozen tensors and reported a peak CUDA reservation of 3,745,513,472 bytes. These are smoke timings. All three initialized experts begin close to the baseline, so the initial loss is not a measure of domain gains. [Raw CUDA measurements](measurements/p0-cuda.jsonl)

In a second isolated run, a repeated two-layer span executed two passes over the same 150 supervised tokens, with the three fitted expert modules resident. The sparse Router gradient norm was 0.014519 and damping-gate gradient norm was 0.008356. SGD changed both parameter sets. The step took 0.286 s, with peak CUDA reservation of 3,825,205,248 bytes. This validates the real-model gradient path, rather than measuring quality improvement. [Raw Router and Loop measurements](measurements/p0-cuda-loop.jsonl)

The 1 GiB transport case transferred 256 chunks after indexing the fixture. It completed in 12.77 s from first request to verified output, including interruption and resume, with 125,530,112 bytes peak process RSS measured at part boundaries. The sender, relay and receiver ran in the same process. Fixtures are synthetic bytes, and this is a loopback throughput result. [Raw transfer measurements](measurements/p0-stream.jsonl)

The file reducer combined a synthetic FFN of 3 × 3,072 × 9,216 FP32 weights, with two trainable updates and a 1:3 token budget. The result matched the independent expected weights and the frozen-tensor hash. Reduction took 2.714 s, with process RSS samples of 95.5 MB before and 91.6 MB after. These RSS samples do not establish peak process memory. [Raw reducer measurements](measurements/p0-file-aggregate.json)

## Reproduction

Use a scratch state root and the existing Compute Python runtime. Full stream testing needs two to three GiB temporary space. For CUDA Smoke, supply the local verified model, the archived R60 CAS directory, and the original coordinator DB as a read-only guard. Keep Inference, Hybrid and other Compute work idle. The script checks leases, RAM, temperature, VRAM, mains and active connections on local inference workers.

```powershell
node scripts/fusion-stream-smoke.mjs research/fusion-stream.jsonl full
node scripts/fusion-shard-smoke.mjs research/fusion-ffn-checkpoint.json full
node --test test/fusion-production.test.mjs
node scripts/fusion-desktop-smoke.mjs path/to/electron.exe research/fusion-desktop .
& $python scripts/fusion-cuda-smoke.py --archive $archive --model $model --coordinator-db $db --out research/fusion-cuda.jsonl --loop-probe
```

This remains a draft review branch. Clean-install acceptance, physical multi-device acceptance and the release are pending.
