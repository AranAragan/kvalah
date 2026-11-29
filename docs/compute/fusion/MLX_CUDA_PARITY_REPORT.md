# Fusion · паритет CUDA и MLX

## Что исправлено

CUDA использовала AdamW с коррекцией смещения, а production Fusion на MLX оставлял `bias_correction=False`, исходное значение MLX. Оба backend теперь явно используют β₁=0,9, β₂=0,999, ε=10⁻⁸, decoupled weight decay 0,01 и включённую коррекцию смещения. Локальная задача начинает с нового состояния оптимизатора. Матрица A фиксирована, B загружается из закреплённого checkpoint. Константы, соглашения A/B, `alpha/rank`, нормализация по целевым токенам, сдвиг меток, clipping и сохранение веса проверены отдельно от квантования модели. Heartbeat сохраняет последнее измеренное значение loss и номер шага. Пустое измерение имеет значение `null`.

## FP32

Четыре последовательных шага сверены с независимым NumPy-эталоном в FP64 при заранее заданных `atol=2e-7` и `rtol=2e-5`. Проверялись forward, loss, сырые и ограниченные градиенты, моменты AdamW, B и неизменность A. Тензоры совпали при повторном чтении сохранённых checkpoint. В JSON есть dtype, число нулей, NaN и Inf, нормы обновления и SHA-256 замороженных параметров.

| Выполнение | Результат |
| --- | --- |
| PyTorch CPU, Windows | `TESTED_CPU` · [FP32 JSON](p0-evidence/parity-torch-cpu-fp32.json) |
| PyTorch CUDA, физическая RTX 5070 Laptop | `TESTED_CUDA` · [FP32 JSON](p0-evidence/parity-rtx5070-fp32.json) |
| PyTorch и MLX с CPU-устройством, ARM64 macOS CI | `TESTED_CPU` · [FP32 JSON](p0-evidence/parity-macos-arm64-cpu-fp32.json) · [задача CI](https://github.com/AranAragan/kvalah/actions/runs/46308532612/job/141489361971) |
| Native MLX на M1 Pro | `BLOCKED` · физическое устройство без свежего heartbeat |

## Реальная Ministral

Исторические v2–v5 извлечены только на чтение. SHA-256 checkpoint и `Frozen A` независимо сверены. Шарды Train и Validation совпали во всех трёх записанных сравнениях от v2. Для каждого checkpoint в таблице Validation заново исполнена на физической RTX 5070. Использованы context 256, 425 Train-токенов, 46 231 Validation-токен, четыре шага AdamW и Train cursor `epoch=0, index=4`. В историческом v3/v4 одинаковы байты, происхождение запусков и номера версий сохранены отдельно.

| Checkpoint | NLL CUDA | Accuracy CUDA | NLL MLX с исправленным runtime |
| --- | ---: | ---: | --- |
| Language Expert v2 | 2,0555339182 | 53,35% | `BLOCKED` |
| Исторический Mac v3/v4 | 6,6587330903 | 15,24% | `BLOCKED` |
| Исторический RTX 2070 v5 | 1,9214996258 | 55,33% | `BLOCKED` |
| Новый RTX 5070, PARITY-02 | 1,9211348825 | 55,34% | `BLOCKED` |

Контроль без адаптера на том же CUDA-варианте дал NLL 2,1469252948. На 5070 четыре шага обучили 425 токенов. Пиковое резервирование CUDA во время обучения достигло 4 066 377 728 байт. Дельта и полный кандидат проверены на конечность, схему и неизменность Frozen A. Кандидат сохранён отдельно. Запуск Validation сначала остановился по `low_vram`. Повтор с отдельным Sidecar и освобождением неиспользуемого кеша завершился с прежним резервом 1,5 ГиБ. [JSON измерений](p0-evidence/parity-02-ministral.json) · [события](p0-evidence/parity-cuda-events.jsonl)

| Новое обучение | Learning rate | Результат |
| --- | ---: | --- |
| PARITY-01 · ROG RTX 2070 | 0,001 | `BLOCKED` · нужен свежий Worker. В таблице выше есть переоценка исторического кандидата на RTX 5070. |
| PARITY-02 · MSI RTX 5070 | 0,001 | `TESTED_CUDA` |
| PARITY-03 · Mac M1 Pro | 0,001 | `BLOCKED` |
| PARITY-04 · Mac M1 Pro | 0,0001 | `BLOCKED` |
| PARITY-05 · Mac M1 Pro | 0,00001 | `BLOCKED` |

CUDA уверенно воспроизводит деградацию старого MLX checkpoint. Это локализует проблему в сохранённых весах относительно того же CUDA-оценщика. Влияние исправленного AdamW на сходимость реальной MLX-модели и различия NF4 / MLX 4-bit требуют новых запусков и двустороннего Validation. Test не использовался в сравнении.

## Воспроизведение

Запустите в отдельном каталоге. `<compute-state>` указывает на существующее состояние с проверенной моделью. `export` собирает закреплённые артефакты из существующего реестра через read-only SQLite. Используйте локальный защищённый перенос набора на остальные ноутбуки. Ключи, исходные датасеты и исторические checkpoint в публичный аудит не входят.

```text
node scripts/fusion-p0-replay.mjs export <coordinator-state> <pinned-bundle>
node scripts/fusion-p0-replay.mjs run <device-state> <pinned-bundle> <new-output-dir> PARITY-02
node scripts/fusion-p0-replay.mjs evaluate <device-state> <pinned-bundle> <another-output-dir> <checkpoint-file> [<checkpoint-file> ...]
```

Для другой строки матрицы используйте её идентификатор. Результаты каждого запуска сохраняйте отдельно, сверяя SHA-256 всех входов. Скрипт применяет Resource Governor и прекращает запуск на активной очереди. GPU-эксперименты Inference, Hybrid и Compute проводятся последовательно.
