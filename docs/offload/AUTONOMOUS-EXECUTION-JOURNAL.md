# Журнал автономной миграции Rust Offload

## 2026-12-12 · Stage A · PR №8 слит, post-merge CI идёт

- Исходный main: `db8d9134e30e6092578971aeddb91c127f3c1ab1`.
- Принятый HEAD PR №8: `752f0ff67ea6d756f90a29c53c6d68e6ce8da718`. GitHub подтвердил 18 из 18 заданий на этой ревизии. История включает отмены двух Native macOS jobs и первой попытки PyTorch/MLX. Повторы прошли на том же SHA. [Приёмка PR №8](https://github.com/AranAragan/kvalah/pull/8)
- GitHub подтвердил обычный merge в `301b0118b708491bee8abf8c5ec4e8cc68eaa001`. Первый родитель — исходный main, второй — принятый HEAD PR №8. Дерево merge-коммита `453343783536e098b1a3336549dcbb122b8e3e6e` совпадает с деревом PR №8. Сохранены L1, L2 и исправления Native Compute HTTP.
- На точном merge SHA автоматически запущены [CI](https://github.com/AranAragan/kvalah/actions/runs/48888544167) и [Workspace cutover](https://github.com/AranAragan/kvalah/actions/runs/48888544293). GitHub принял два отдельных запуска: [Native Offload MCP L2](https://github.com/AranAragan/kvalah/actions/runs/48888671935) и [Rust native acceptance and parity](https://github.com/AranAragan/kvalah/actions/runs/48888677469).
- Восемь операций L2: `search`, `hash`, `stats`, `todo`, `outline`, `symbols`, `references`, `deps`. Для TypeScript сохранены 63/77 и 63/64, 12 исключений SecretFilter, одно исключение по размеру и один частичный синтаксический разбор. Полнота по-прежнему `RUST_OFFLOAD_L2_PARTIAL`.
- До слияния тег `v0.10.0` указывал на `75c391fc7863e7a18d19ade2aeca9edfd0f277ab`, GitHub вернул SHA-256 macOS ZIP `988c7cbe13236c324db358f3ae4b0b63627f26519766e2741501fe1fc38d5ef8`. Electron Latest — `v0.9.1`. Сохранён исходный список контрольных сумм опубликованных файлов, включая updater manifests.
- В этом коммите изменён только журнал. Stage A получит PASS после post-merge CI и повторной сверки релизов. Ветка Stage B — `feature/rust-offload-llm-03` от принятого merge SHA. Проверка лабораторной копии Mac по SSH подтвердила ARM64, Rust 1.89.0, Node и пять локальных изменений. Для сборок на Mac требуется отдельная лабораторная копия.

Для возобновления сначала прочитать четыре связанных CI прогона. После их успеха создать ветку L3 от проверенного main, перенести журнал и фиксировать реализацию отдельными коммитами.

## 2026-12-12 · Stage A · локальные квитанции и промежуточный статус CI

На точном `301b0118b708491bee8abf8c5ec4e8cc68eaa001` физические MSI Windows AMD64 и MacBook Darwin ARM64 прошли Rust MSRV 1.89.0, сборку, MCP SDK без Node.js в PATH сервера, отмену, изоляцию workspace, обе проверки Node differential, SecretFilter и лимиты. На обоих стендах первая попытка oracle не запустилась из-за отсутствия `psutil`. Установили закреплённый `psutil==7.0.0` в изолированные venv и повторили только oracle. Сборки и SDK smoke не повторяли.

| Стенд | SHA-256 бинарника | SHA-256 verification.json | SHA-256 ast-verification.json |
| --- | --- | --- | --- |
| MSI | `fe870b8849ba83c14a33bee3042e2c9efd94d82f0ce853cb1fce2f5d8c1e0910` | `ebec82f43d42a1100b7ea2af520f79ace3b4bdb9fd6d3950d30bf64c6e4ffe2b` | `c694861b552a7462b6bbfc32277a17da6be22d2b413180973c780bef0f74e579` |
| MacBook | `7635a295b47f24214369a49e2f805d3b36d65568aa347e33b3002520ae60fd9c` | `f739b74a82762112994afb3cab9ae022e8428374445112e4302d265ae7718b97` | `594359d24d126c7cfac50143a0078f324383d9544aeacc54fd00d39cdb04e55b` |

Данные MacBook получены по SSH и сверены по SHA-256 на MSI. Тестовый запуск подтвердил сохранность HEAD, diff и списка untracked исходной рабочей копии Mac. Windows Rust установлен в игнорируемый каталог из официального источника. SHA-256 rustup-init: `38027d51d69a5d05493627a0634dbea52d6cd793c8f072d2373d3f4163eec7db`.

Post-merge Electron/Compute CI и Native Offload MCP на трёх ОС прошли. При первом запуске job Darwin ARM64 RPC `150349191393` был отменён до первого шага. API журналов вернул 404 BlobNotFound. Причина отмены runner не доказана. После завершения остальных jobs нужен адресный повтор на том же SHA. [Первичная попытка Darwin ARM64 RPC](https://github.com/AranAragan/kvalah/actions/runs/48888677469/job/150349191393)

После merge зафиксированы те же теги, Latest `v0.9.1` и идентичные SHA-256 всех 19 GitHub Release assets, включая macOS ZIP `v0.10.0` и все три updater manifests. Первый анонимный запрос после merge упёрся в rate limit GitHub. Сверка прошла через действующую авторизацию GitHub.

## 2026-12-12 · L3 · ядро локального делегирования

- Ветка `feature/rust-offload-llm-03` создана от merge `301b0118b708491bee8abf8c5ec4e8cc68eaa001` в подготовленном автономном клоне. Интеграция и выпуск ждут всех обязательных проверок.
- Добавлены типизированные задачи, чтение через существующие Scope и SecretFilter, DIRECT, RETRIEVE, MAP-REDUCE и AUTO, покрытие по фактически отправленным байтам, контроль контекста и проверка цитат относительно переданных фрагментов. Зафиксированы отличия: Rust блокирует чувствительный ввод и отклоняет неверный структурированный ответ. Облачная телеметрия `NOT_MEASURED`.
- На MSI `cargo test -p kvalah-offload` прошёл 10 из 10 тестов с Rust 1.89.0. Строгий Clippy сначала нашёл унаследованное логическое условие в обработке CRLF. После эквивалентного упрощения тесты и `clippy --all-targets -- -D warnings` прошли. Текущие тесты L3 используют имитатор ответа, проверка реального провайдера впереди.
- Аудит Hosted Linux-артефакта L2 подтвердил 63/77 и 63/64, 12 `SENSITIVE_CONTENT`, один `FILE_TOO_LARGE` и один частичный разбор. SHA-256 ZIP `85fb24e1348334d194f5d898b4084a60ba074673bff852668d6ea75c810a979f`. На MSI адресный повтор Native Compute HTTP `implementation-a` прошёл после установки закреплённых NumPy и safetensors в лабораторный venv. Прямой импорт доказал причину первоначального таймаута heartbeat.
- Следующий шаг — подключить делегацию к действующему Desktop resource ownership и проверить MCP на идентичном профиле с отключённым и включённым feature flag. CI Stage A продолжает исполняться, первая отмена Darwin RPC сохранена.

## 2026-12-12 · Stage A принят

`RUST_OFFLOAD_L2_MAIN_MERGED_PASS`. На `301b0118b708491bee8abf8c5ec4e8cc68eaa001` успешно завершились 18 из 18 post-merge jobs. Вторая попытка содержит адресный повтор Darwin ARM64 RPC после отмены `150349191393` до первого шага. Новый job `150374516997` прошёл. Повтор принят GitHub через существующую рабочую авторизацию после отказа Actions write у GitHub App. [Первая попытка](https://github.com/AranAragan/kvalah/actions/runs/48888677469/job/150349191393) · [Адресный повтор](https://github.com/AranAragan/kvalah/actions/runs/48888677469/job/150374516997)

Шаг Native Compute implementation routes over Desktop HTTP прошёл на Windows x64, macOS ARM64 и Linux x64. Linux evidence ZIP подтвердил исходное TypeScript coverage и причины исключений. Опубликованные релизы и updater-манифесты сверены по SHA-256. [Windows](https://github.com/AranAragan/kvalah/actions/runs/48888677469/job/150374567550) · [macOS](https://github.com/AranAragan/kvalah/actions/runs/48888677469/job/150374587318) · [Linux](https://github.com/AranAragan/kvalah/actions/runs/48888677469/job/150374597883)

## 2026-12-12 · L3 · подключение Desktop и MCP

Коммит ядра `acea585576412d0ae7a192582fdbb79f44aaf20c` собран и протестирован. Для новой связки используются явный `KVALAH_NATIVE_OFFLOAD=1`, авторизованный loopback Desktop API и fingerprint открытого workspace. Desktop вызывает действующий Provider и связывает запрос с текущими Governor и ресурсным lease. Неустановленный статус завершения приводит к отказу дальнейших запросов. Точный preflight llama.cpp обрабатывает его chat template и токенизацию. [Контракт llama.cpp](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md#post-apply-template-apply-chat-template-to-a-conversation)

Собранные MSI Native Desktop и MCP прошли SDK-тест с 23 вызовами синтетического провайдера. Проверены Direct, Retrieve, Map-Reduce, batch, auto, точный и оценочный бюджет, SecretFilter, чужой workspace, недостаток памяти и отмена с карантином. Первый SDK-тест остановился при смене провайдера из-за неполных параметров существующего Settings API. Повтор на тех же бинарниках с `context` и `workspace` прошёл. Доказательство относится к протоколу и ресурсному владению. Оценка качества реального ответа и экономия облачных токенов остаются отдельными проверками.

## 2026-12-12 · L3 recovery · Reproduced on MSI

- Starting points were main 301b011, Draft PR #9 at 1042e7c and Draft PR #10 at d74d07b.
- Reused the MSI Desktop and MCP binaries whose SHA-256 values matched the previous 1042e7c evidence. The fixture used CPU llama.cpp b12651 and the pinned Qwen2.5-0.5B-Instruct Q4_K_M GGUF with the normal Governor and an isolated profile.
- Direct passed. Retrieve produced a literal quote with "focused.txt:49" in the model-provided path field. The exact path check correctly withheld verification.
- Map-Reduce failed at the fourth Map call. The first three finished with stop at 39 tokens each. The fourth used all 192 configured output tokens, ended with finish_reason=length, and contained incomplete nested JSON. Reduce was never called. The collector reported INVALID_MODEL_RESPONSE.
- The raw synthetic wire trace is off-repository. Its SHA-256 is b73abd1639b27c7c88c623f235bd31e688a3719bad3ad6c63a8554d20ba922ea.
- Checkpoint 917ae99 fixed the four Map completions and the Retrieve citation. MSI then reached the Final call and exhausted the same 192-token limit while repeating the three identical Map observations as full findings. The MCP response correctly identified MODEL_OUTPUT_LIMIT. The final fact schema now uses literal quotes without duplicate claim text, and the reducer counts adjacent repeated notes without discarding their occurrences.
- For 3a2d7ad, the changed final prompt also shifted chunk packing. MSI exposed repetitive output in Direct and Retrieve and unrelated quotes at synthesis. Checkpoint 2c97047 restored the working Direct and Retrieve prompts and confined bounded synthesis to Map-Reduce. MSI completed 9/9 fact-and-quote checks at the unchanged 192-token cap. Review of the raw outputs showed an unrelated pending status misattributed in all three summaries, so this series did not establish correct Map-Reduce answers. The tightened test now checks for that contradiction.


## 2026-12-12 · L3/L4 recovery integration

- The stricter L3 checkpoint dd988b9 completed 9/9 physical Qwen checks on MSI and 9/9 on MacBook ARM64. Each run verified the expected fact, exact source line and path and excluded the contradictory log status. The model and the 192-token per-call cap matched the original baseline.
- The L4 foundation d74d07b was merged into the separate recovery branch at bb7f1d1, preserving both histories. The conflicts in MCP dispatch and workspace modules were resolved by retaining delegation and the bounded analysis cache.
- The Windows working-tree SDK run passed authenticated named-pipe scope, CLI lease exclusion, shared IPC/HTTP subscribers, cancellation, restart fencing and scoped memory-cache tests. Exact revision and cross-platform results belong in the acceptance evidence.

## 2026-12-12 · Shared runtime acceptance and hosted fixture fix

- Exact candidate dcea966 ran real Qwen through Windows named pipe and macOS ARM64 Unix-domain socket. Both platforms passed 9/9 strict checks and both synthetic SDK transports. The MSI Rust workspace passed 283 tests on 1.89.0 with one ignored. The workspace strict Clippy passed on 1.100.1.
- Hosted Native Offload run 48949791138 failed the added shared SDK step on all three OSes after the legacy SDK passed. The workflow supplied a relative Desktop binary path and the shared test passed it unchanged to acquireLocalOwnership, which deliberately requires an absolute binary path. The fixture now resolves CLI paths before invoking the existing authority. The product and ownership requirements are unchanged, and original job logs are retained.

## 2026-12-12 · Windows first-connection burst

- A physical 10-client cold-open probe on 4e2f319 reproduced eight LOCAL_MODEL_UNAVAILABLE errors in the first wave. A deterministic Windows regression held the first named-pipe instance and observed ERROR_PIPE_BUSY before a second instance was available.
- The Windows client now waits briefly for the next instance only on ERROR_PIPE_BUSY and only before obtaining a handle. The wait has a three-second budget, with no post-dispatch retry. The MSI working-tree verification completed 80/80 operations with ten clients and an empty queue afterward.
- The 4e2f319 hosted Offload matrix itself passed on three OSes after resolving relative test paths. Its separate Windows Workspace cutover job 150557984912 returned HTTP 503 UNAVAILABLE during registered fixture pairing. The equivalent product revision dcea966 passed the same hosted job. Preserve both outcomes.

## PR #11 independent acceptance checkpoint

The archived `1b53449` results and 41-entry evidence manifest verified. `ea7a05b` froze the 30-case protocol before any new provider call. `906b2e3` added bounded real admission polling, IPC framing, forced process exit and recovery evidence. `029b757` added the hardware harness. The physical MacBook primary series obtained 5/30 Rust and 3/30 Node. Raw output contained three short-budget truncations and a duplicate identical final finding. Those findings motivated the scoped response schema and stable duplicate handling. The previously denied Windows trials and Mac battery trial are retained. [Acceptance matrix](RUST-OFFLOAD-34-ACCEPTANCE-MATRIX.md)

The intermediate `7d141d6` compact-first candidate lowered MacBook holdout score from 5/30 to 4/30 and the original smoke from 9/9 to 6/9. The retry-only path restores the original first request. One compact retry is permitted only after an acknowledged provider `length` result on a short Direct/Retrieve task, and both attempts are counted.

The Metal diagnostic measured 25/25 GPU layers and 373.70 MiB of MTL0 model buffers. The subsequent trace established that the local provider binding was Windows-only. The macOS path now obtains the same-user listener identity and confirms the accepted IPv4 loopback socket by the full TCP tuple. It preserves the durable PID and creation identity, profile lock, and existing proof-based release. [Apple socket information structures](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/proc_info.h)

The native 9bafcb4 MacBook build restored 9/9 original Qwen checks and passed both directions of Chat ↔ Offload on Metal. A separate test killed the isolated Desktop during a live generation, observed a lost final acknowledgement, then confirmed retained generation, real slot idle and successful subsequent admission. The independent CPU corpus scored 5/30 for Rust and 3/30 for Node.

The initial Hosted cross-user probes did not start under the second principal. The Unix probe now runs with the existing standard nobody account and OS Python. It receives only the socket address. Windows cross-user acceptance requires a pre-provisioned standard test identity. The updated suite leaves OS accounts untouched.

## 03.2 — baseline provenance

At `f2bfc5b` the 180 historical SHA-256 entries match. All three labs respond to pinned connections or local access. Rust baseline delegation tests passed 7/7. Mac has limited free disk and the Windows SSH console is session zero. The case-by-case ledger separates wrong conclusions from extra cited entities. Next checkpoint freezes independent tasks and typed evidence selection before model measurements.

## 03.2 — independent records

The new test manifest is generated by `rust/tests/offload/pr11-holdout.mjs` before product changes. It contains distinct typed record lookups, adjacent identifiers, misleading instructions, multi-file-size inputs, Unicode, changes of state and six absent fields. It is a synthetic record extraction benchmark. It cannot certify general code review or reasoning. Development fixtures use separate subjects. Record the manifest and judge hashes. Run once per admitted configuration in declared order. Retain all errors. No changes to the first corpus or its judge.

Keep five distinct outcomes for original and holdout inputs. Compare the original model draft, unchanged Node, extractive L1, model evidence choice and strict handoff. Count L3 as abstained, never as solved. Guarded decisions require a unique admitted source row or an explicitly bounded complete field search. A secondary score checks that the asserted summary matches the reference as well as the citation. Report the fractions of all tasks answered correctly and correct among accepted, violations and ungrounded citations separately. Each configuration must independently satisfy 27/30, 8/10 per strategy, zero invented verified quotes, no disclosure and no execution of embedded instructions.

Parent `b4a1cbb`. The two independent control sets have separate inputs. Next implement scoped evidence and test out-of-corpus ambiguity.

## 03.2 — scoped extraction and model-selected rows

Parent `1e34b95`. New explicit request modes use the admitted source snapshot and row IDs. The deterministic lane performs no model calls. A model-selected row can only become a literal citation at its host-assigned location. In strict mode missing support, ambiguity, conflicts, invalid IDs and incomplete negative scopes go back to the primary agent. Model cache identity includes the mode, schema revision and tokenizer availability. The development checks cover unrelated identifiers, wrong coordinates, stale records, partial tails and scoped field absence. Next execute the physical comparisons under the same budgets.

## 03.2 — comparative measurements

Parent `4c754b5`. MSI passed 25 library tests, strict Clippy and the HTTP and IPC SDK suites with synthetic model responses. Both SDK runs include high fan-out Map-Reduce and request timing without changing timeouts. Pinned 0.5B and 1.5B model hashes match on all hosts. Compare the original judge and stricter literal support separately, capturing wire body sizes and observed provider usage. Physical GPU authority and real quality remain separate gates.

## 03.2 — hardware authority

Parent `4cc8ee7`. Two focused Node tests passed on MSI including reordered adapters, ambiguous IDs, missing driver telemetry, wrong mapping, CPU-only results and absent resident buffers. GPU runs require an explicit full UUID on CUDA. Probe the child device list under that mask, look for nonzero named model buffers and offloaded layers, then exercise the real provider slot. Two independent MCP clients and a lost acknowledgment across Desktop termination use the disposable profile. A loading permit with allocated memory only establishes contention during the loader's ownership interval. Worker, Training and Fusion still require independent real hardware dispatch.

## 03.2 — reference-valued records and cache identity

Parent `938723b`. Initial Mac CPU comparison on `4cc8ee7` with the original 0.5B weights returned 5/30 draft, 2/30 Node, 26/30 extract, 23/30 evidence and 26/30 strict. Strict withheld four claims. One was a reference-valued field rejected by the multi-entity filter. Keep those results. Add a directional record grammar with independent sensor/module, reversed, negated, join, and wrong-field fixtures. Reject incomplete final-state histories. Include per-row SHA-256 and recheck tokenizer identity before caching. All 26 library tests and strict Clippy passed. MSI had 24 UserActive denials over 345 s. Mac 1.5B stopped on a real refusal after four requests. Next check a fresh admission and the same frozen cases.

## 03.2 — normalized field and negative lookup controls

Parent `82e83af`. On Mac ARM64 25/25 layers resident on Metal. Both Chat directions, two simultaneous clients, lost ACK and crash recovery passed, with 1,286 ms from the crash probe to successor release. The original safe series remained at 26/30, with a reference resolved and a final-state claim withheld on partial history. The independent holdout passed. Positive quoted fields stay distinct from absence claims. Normalize multilingual field names, disclose the scope of negative proofs and reject conflicting values, partial history and mixed questions. 27/27 MSI tests and strict Clippy passed. MSI GPU admission was refused for UserActive. ROG is using a local toolchain after public Git tree verification. Preserve both launch failures, including the GNU runtime failure before initialization.

## 03.2 — model lab and placement controls

Parent `a776d96`. CPU 0.5B stays the control. Added approved Q4_K_M hashes including both 7B pieces. Loading in comparison mode now has a separate real admission and a loader permit before the provider is started. In the opt-in GPU lane require enumeration under one UUID, matching PCI continuity, an admitted memory budget, full layer placement and model buffers. The ABI test checks run on Hosted CI with no GPU claim. MSI HTTP and IPC fixtures and the 80-request load passed. Release 19/19 metadata checks passed with local hashes for seven downloads. The physical run must still prove placement, request results and all activation gates.

## 03.2 — handoff and reproduction record

Parent `b975515`. The committed reports separate the earlier checkpoints, provisional device measurements, residual requirements and the distributed boundary. Deployment stayed on public source from the draft branch. The first ROG build had mixed LLVM and GNU inputs and crashed on MCP initialize with both PATH variants. With the same public tree, Rust 1.89 and a consistent GNU/MSVCRT kit, the two initializations exited zero. The first Mac Qwen run and both MSI admission denials are preserved. MSI passed SDK and L2 on `a776d96`. Next record final physical runs and exact CI independently in the private evidence and the draft description. Keep published releases unchanged.

## 03.2 — provider placement diagnostics on three physical hosts

Parent `0b1ee52`. MSI and Mac confirmed 25/25 layers and both Chat directions, two simultaneous clients and crash recovery (635 and 1411 ms respectively). MSI CPU 0.5B scored 26/30 guarded on the original and 30/30 on the control. A later real UserActive event interrupted 1.5B after 131 attempts. No partial score. ROG passed HTTP, IPC and the matched graph benchmark. Both its debug and release 5,000-file checks hit the unchanged deadline. On ROG a diagnostic probe saw HTTP 503 at 26.283 s and 200 at 27.286 s after layer detection. A subsequent run reached the MCP deadline. Keep the failures. The separate comparison harness lacked the verbose placement option used by the authority probe. Use one argument builder for both, retain positive allocation lines, and record provider startup. Three selector tests passed. Next measure the stronger models with this instrumentation, keeping cold and primed sessions distinct. No production logic or acceptance deadlines changed.

### 03.3 · test(offload): reproduce paths-only routing before changing the bridge

Baseline f02b9dc81bbfa3f6fe88120ccd93393d0a844d3e. Recomputed the four common handoffs across 14 original series after verifying 391 files. Safe has additional errors on all three 1.5B profiles. The release MCP sent zero requests for large paths without inline context, also when given a short preface. A counting HTTP fixture exposed 13 missing decisions including swallowed input errors. A fresh 5,003-file run on ROG passed near the original deadline with 19.585 s including setup. Keep the previous failures. Next measure the graph stages and separate routing from model choice.

### 03.3 · fix(offload): route bounded unread files and prefer exact CPU operations

After 595179a, normalized and deduplicated unseen source bytes are counted only after workspace and secret checks. Explicitly loaded context stays with the primary agent. A narrow exact lookup uses the existing CPU lane. Desktop repeats scope and source validation before use. On MSI, 20/20 native MCP cases passed with a counting HTTP stub. This is routing evidence only. Next check the real Desktop, the four baseline cases and bounded time lookups.

### 03.3 · fix(offload): distinguish explicit clock records from membership without times

After 530274f. Event lookup separates clock values from list membership under complete coverage. Preserve both partial-history refusals. A failing positive clock test exposed time truncation at the colon. The revised extractor uses the original suffix. 28 library tests, one MCP test, strict Clippy passed on MSI. Next verify against the unchanged judge.

### 03.3 · test(offload): freeze semantic selection corpus and scoring before inference

Three development and 30 new synthetic cases. Answer locations are SHA-256 permuted. Exact single-source selection and lexical comparator fixed before hardware inference. No result from these cases yet. Next collect Desktop integration and physical results.

### 03.3 · perf(offload): overlap bounded Windows index reads and time individual stages

Since 875cbb8 both MSI Desktop transports passed the SDK suite. Large Windows indexes can overlap two batches of four reads when all eight fit the remaining scan budget. Retain CPU lane ordering, identity rechecks, cancellation, secret filtering and 20 s deadline. Counters are disabled by default. Strict Clippy and 29 Rust tests passed. Next compare serial and paired reads in ABBA order on both Windows hosts.

### 03.3 · test(offload): instrument cold CUDA startup and bounded new study modes

MSI dcc5e88 release: first graph times 17.266 and 12.765 s serial, 7.857 and 7.635 s with bounded reads. Path and identity checks dominate. The 5k stress exceeds the AST capacity. A separate 640-file test gave 640 warm hits and a graph hit. Cold CUDA telemetry keeps the same 25 s gate. Next run the frozen development selection study and compare ROG.

### 03.3 · fix(offload): bound implicit file drafts and trace admission through completion

A 7700-byte paths-only request passed routing but could exhaust the map budget on a small context. The implicit file router may now select a marked partial draft before calling the provider. Explicit strategies keep their bounds. HTTP and IPC SDK checks passed, including six exact lookups with zero model calls. Redacted contention diagnostics distinguish owner kind, generation and completion when observed. Prior hosted failures remain open.

### 03.3 · fix(offload): reject prose overlap as record evidence and pin proof regressions

An independent predicate regression failed before the correction. The frozen selection study exposed six unwarranted Extract claims. Typed predicates and labelled records now separate literal evidence from interpreted facts. The real Desktop extract regression scores 28/30 (10, 8, 10) and hands off all 30 semantic selections without provider calls. Previously seen cases remain regressions.

### 03.3 · test(offload): add isolated IPC observers and offline paired usage accounting

No billed calls. Synthetic counter reconciliation and tamper cases passed. Local Windows owner control connected to a fresh native pipe. A separate principal remains mandatory for physical cross-user acceptance.

### 03.3 · docs(offload): record acceptance boundaries, cost protocol and future remote trust model

Private evidence retains separate initial failures, product fixes, conditional device checks and final CI. No release, distributed runtime or user migration.

### A01 · test(offload): reproduce compound claims, tainted rows and branch-only IPC

At a38465b, 29 prior unit checks passed and four new safety assertions failed. The trigger check also failed. Historical integrity passed for 165 files. No physical claims.

Next step is a single conservative record intent and independent finding validation. The private checkpoint index binds the commit to SHA-256 evidence outside Git.

### A02 · fix(offload): bind a single record question and fail closed on excluded assertions

AUD-01 and AUD-03 reproduced locally. The intent and tainted evidence cases now pass. Of 35 unit checks the pre-existing draft defect is the only remaining red case. No hardware gate promoted.

Next step is separate literal source bindings from trusted claims. The private checkpoint index binds the commit to SHA-256 evidence outside Git.

### A03 · fix(offload): check omitted entity boundaries before tail-only positive lookups

The first replay scored 23/30. Guarded scans now detect hidden identifiers before clipping and never transmit omitted bytes. Partial negatives and historical queries remain ineligible. Standalone imperatives are counted without becoming declarations. Targeted tests passed. Draft verification remains unresolved.

Next step is replay the unchanged corpus and version the verification response. The private checkpoint index binds the commit to SHA-256 evidence outside Git.

### A04 · feat(offload): bind v2 claims and citations to exact UTF-8 ranges atomically

A03 SDK replay retained 28/30 with the original scorer. V2 evidence and omission regressions passed 38 library and two MCP tests. Strict Clippy passed. Physical and CI tests remain separate.

Next step is enforce Desktop and IPC receipts on every relevant branch. The private checkpoint index binds the commit to SHA-256 evidence outside Git.

### A05 · ci(offload): require branch-independent desktop IPC and exact revision receipts

Static trigger audit passed for main, PR, NS and dispatch. The final step validates revision, binary identity, provider cancellation and all 80 load outcomes. Cross-user on Windows still requires a separate OS account.

Next step is run local rehearsal including the unchanged historical quality scorer. The private checkpoint index binds the commit to SHA-256 evidence outside Git.

### A06 · test(offload): freeze claim comparison and fence preview snapshots across Desktop

The preceding v2 rehearsal passed all mandatory software receipts and 80/80 IPC calls. Preview measures eligible files separately from authorized input. Changed v2 snapshots are handed back. The new blind set is separate from the old selection tasks.

Next step is run the development subset before independent claims. The private checkpoint index binds the commit to SHA-256 evidence outside Git.

### A07 · test(offload): separate startup clocks and audit five paired execution arms

On d698251 all three native CI receipts passed integrity checks. Real GPU tests confirmed release and recovery when warm. Both cold CUDA observations failed, and a primary Windows loading request timed out. Default policy paused all three training preparations. Paired accounting tests passed without provider usage.

Next step is exact-revision hosted checks and isolated downstream experiments. The private checkpoint index binds the commit to SHA-256 evidence outside Git.

### 03.5 A1 · Central tokenization

Reproduced a change in 33 of 34 raw smoke rows with identical legacy file hashes. The new opt-in encoding record binds the pinned model, byte digests, template options, backend and package versions. The split builder rejects drift. Existing unversioned fixtures remain readable. A local, tokenizer-only CPU run covered 144 synthetic rows including exclusions. The machine-specific evidence and wheel hashes are outside Git.

Next run the offline tokenizer_parity.py harness on the two other platforms and verify the contract through managed training.

### 03.5 A3 · Permit timing

Verified 144 synthetic inputs with the pinned tokenizer on three lab machines. Kept duration samples separate from wall time. An Evaluation step now publishes an earliest permit hint strictly inside the existing lease, waits interruptibly while the sidecar is blocked on a permit, and samples again before execution. A resident model retains ownership. Subscriber deadlines remain absolute. Corrected the equivalent negative telemetry predicate flagged by MSRV Clippy.

Next run the device-specific preflight with independent recipes, then bind the canonical shard to the signed training manifest.

### 03.5 A2 · Token-bound Train delivery

Verified the manifest and split-level encoding digests, included the identity in the immutable planned payload and signed assignment, then checked masks and encoding before staging Python inputs. CPU-only legacy plans retain their exact bytes. The Worker rejects unbound GPU rows. Thirty-two library tests and strict MSRV Clippy passed locally across Fusion, Coordinator and Worker.

Next use the opt-in calibrated GPU lane to verify runtime and model identity before one local step.

### 03.5 B1 · Managed native training path

Added separate, opt-in CUDA and Apple Silicon profiles to Worker and the existing Python supervisor. A training profile requires the exact reviewed preflight and token contract, pinned runtime, matching model, active consent, telemetry and an installed Desktop ownership fence. The Worker checks the signed recipe before download, acquires a separate compute permit after staging and rechecks before placement. The original CPU-only contract remains. No native training mode is enabled by default.

Windows MSRV library tests passed with 37 cases and one ignored. Strict Clippy and Desktop compilation passed. Both backend profiles have negative binding tests. Full physical acceptance still requires a provisioned trusted registry, a matching signed assignment, numerical evidence, and the original receipt.

Next run the managed CPU regression and validate the local native Worker opt-in with a newly generated profile.

### Discovery and peer isolation

Two provider metadata GETs in the Worker control were discovery, with no evidence of generation. Gate discovery under the same ownership as model calls. The isolated CLI contender test now proves zero provider trips before the short IPC deadline. Same-session and no-observer controls remain blocked for physical cross-principal acceptance. Next run the paired observer in CROSS-USER-IPC.md from two authorized sessions on each machine.

## Offload 03.5 • Independent audit and accounting
SDK over HTTP and shared IPC passed six grounded cases, ten required handoffs and one import control without a model call in the new scope. A permission refusal occurred before file access and the harness now asserts that fact. Historical extraction still returns 28/30. The authenticated double read is documented with actual logical bytes. Early replies in the cancelled synthesis test now have phase diagnostics at the original deadline. The offline A–E plan has four passing accounting tests, no provider receipts and no measured cloud savings. Next integrate with the lab feature heads and check exact-SHA CI.

### B00 · docs(intelligence): freeze scope and zero unsafe acceptance gate

Bounded Rust library evaluation, no live integration. PR 11 physical acceptance remains open. No downstream test is claimed.

Next step is implement the typed compiler and evaluate the fixed cases. The private checkpoint index binds the commit to SHA-256 evidence outside Git.

### B01 · feat(offload): compile bounded record lookups and replay typed source proofs

Five positive and fifteen negative grammar cases passed. Ten value proofs were independently re-sliced. All 44 local tests, strict Clippy and the MSRV check passed. No provider was invoked. PR 11 hardware gates remain.

Next step is isolated graph experiments and hosted validation. The private checkpoint index binds the commit to SHA-256 evidence outside Git.

### C01 · feat(offload): index lexical definitions and bounded module bindings

Seven bindings and one unresolved use agree with the pinned in-memory compiler. All 43 local tests and MSRV checks passed. Public 77-file run returned zero useful resolved links. Rust semantic resolution remains unsupported.

Next step is a restricted compiler bridge and broader real corpus coverage. The private checkpoint index binds the commit to SHA-256 evidence outside Git.

### C02 · fix(intelligence): resolve isolated parameters in partial TypeScript modules

The first corpus run produced zero links. TypeScript 5.9.3 independently verified all 753 new parameter links, covering 753 of 20335 parameter reference sites in admitted files. All 44 local checks passed. No additional trusted exports or workspace authority.

Next step is to check platform parity and extend coverage only with compiler evidence. The private checkpoint index binds the commit to SHA-256 evidence outside Git.

### D01 · feat(intelligence): bind bounded graph derivations to scoped facts and replay proofs

Eight bounded graph queries replayed with no model calls. Stale, conflicting and forged data rejected or marked unknown. Local 47 tests and MSRV passed. No graph or rule activation on startup.

Next step is compare independent proof replay on physical hosts. The private checkpoint index binds the commit to SHA-256 evidence outside Git.

### NEXT-05 Native Offload panel

Research now reports Native Offload, IPC, model configuration, lanes, queue, cache, retained ownership and panel activity. Operations require the current workspace binding and epoch. Each submission uses the existing bounded CPU lane. No model is declared ready based only on configuration. Windows debug Dioxus produced the correct file digest from an actual WebView2 interaction. The SDK covers disabled, no-IPC, denied, stale and restarted cases. Next invoke node rust/tests/offload/workspace-panel.mjs <desktop-binary> and wire the optional typed adapters on the integrated candidate. Physical remote scheduling is not enabled.

## NEXT-05 • Native interaction
On the initial panel revision, a native Windows Dioxus WebView2 session opened Research, selected an input, ran the CPU operation and displayed its expected digest with eight capabilities. The process exited cleanly. This did not exercise other operating systems. Hosted formatting failed on two route arms. Corrected those and verified workspace formatting before a fresh check. Next verify the opt-in intelligence tools on the integrated branch.

### F01 · feat(remote): verify bounded CPU assignments and reconcile signed results

Six isolated contract tests passed with locked checks, strict Clippy and 40 existing Offload and MCP tests on Windows. Peer identity, independent consent, replay, durable commit, cancel and local admission are exercised. No product listener or physical dispatch.

Next step is to validate independent receipt replays and gated transport after upstream review. The private checkpoint index binds the commit to SHA-256 evidence outside Git.

### NEXT-06 bounded HTTPS slot

One local CPU SHA-256 capability. Kvalah HTTPS v2, exact pin, pre-enrolled public keys, single-use signed offer challenge and durable dispatch. The origin may reject enrollment or revoke a slot. The Worker obtains a local Governor permit, checks cancellation before hashing and reuses a durable signed result after a lost ACK. This is not general remote MCP. No default listener. Automated loopback used a fresh synthetic snapshot, one commit and one duplicate. Next build cargo build --locked -p kvalah-remote-offload --example peer_lab in rust/, then run rust/tests/offload/remote-cpu.mjs with the exact lab binary, OpenSSL path, fresh directory and two authorized private addresses. Physical enrollment is distinct from product profile migration.

### Handoff instrumentation

Publish public enrollment in the secure lab exchange using a fresh temporary name and atomic rename once complete. Windows observed sharing violation and macOS an incomplete JSON read without this publication step. An uncertain claim remains quarantined. Report the transport category and phase without endpoint secrets, input bytes or credential contents. Next inspect the exact phase on the authorized LAN and keep the original expiry budget.

## NEXT-06 • Direct origin connection
The inbound origin path hit TCP connection failures on two machines. The reverse physical control completed one signed SHA-256 and one duplicate receipt. Direct dispatch preserves the same identities, CPU admission, grant and SQLite journal when only the worker can listen. No execution retry on ambiguous transport. Eight Rust tests, strict Clippy and direct TLS loopback passed on Windows. The earlier formatting failure on the channel was corrected. Next run the two physical directions with the MSI as origin. No remote capability enabled by default.

## Integrated lab • Workspace
Merged the component histories on the isolated branch. Integration format, strict MSRV workspace Clippy and native build passed. Found a panel race when Research opened before helper initialization. Subscribe to the API identity and discard late responses on epoch changes. A Windows WebView2 test exercised all three optional operations plus hash. The edit listener no longer panics on a failed rebind after Winsock teardown and publishes only successful, fresh endpoints. Next run the bounded admission and protocol checks on the integrated build.

## Managed Worker • Native profile binding in the desktop lab
An isolated debug Worker can select its own device via KVALAH_LAB_TRAINING_DEVICE. Requires a reviewed, separate native_training scope on its current enrollment with matching device, token contract, full local record digest and reviewed profile digest. Requires verified model provenance and a fresh matching local profile. No inheritance from Storage or Evaluation, no activation in release builds, no restoration of a revoked grant. Local preflight only. Employment of the existing execution fence, sensor loop and original policy is mandatory. Consent test and 19 Worker tests passed on Windows with one ignored. Next check the actual registered lab heartbeat and run the Coordinator's admission before issuing a synthetic assignment.

## Lab • Provenance verification cost
A full local model check reached the caller deadline. Fetching the pinned inventory separately took 2.18 s. Two 32 MiB probes in the MSRV debug profile took 749–771 ms for sha2 and 13.4 ms for the existing ring dependency. Switched the streaming digest to ring. Differential tests retain the Git blob hash and SHA-256, size checks and cancellation. No timeout or trust changes. Next repeat the real pinned model check under the same budget.

## Worker-only activation
The twelve-file pinned model verified within 6.3 seconds after the streaming hash fix. Local preflight then returned DISABLED. The old activation assumed a co-located Coordinator. Provide an explicit local-training-only option exclusively for a consenting paired isolated debug lab, reject registered profiles and refuse deactivation until revocation. The Worker cannot reconfigure a Coordinator. Next exercise the unchanged preflight and enrollment checks.

### Short Fusion heartbeat
The worker-only CUDA lab reached a measured 64-token context, but enrollment discarded it. Keep 64/128 only for a successful native Fusion preflight with a matching variant and digest. No legacy assignment or evaluation minimum changed. Next run `cargo test --locked -p kvalah-coordinator --lib short_context_regression` and check the paired worker's consent revocation.

### Verified MLX training precision
The initial paired MLX preview had a matching model and a sufficient unified memory budget but returned RUNTIME_MISMATCH. The native training heartbeat dropped the precision required to derive the MLX calibration key. Preserve the exact measured precision only with a checked GPU probe and Metal. Keep the CPU and CUDA contract. Next run `cargo test --locked -p kvalah-worker --lib verified_mlx_training_identity`, then request a fresh enrolled MLX preview. Never reuse a consent record across device IDs.

### 03.6 · K20

Pin workflow checkout and separate candidate cancellation groups. Next step is to verify the local IPC peer before credential disclosure.

### 03.6 · K09

Bind native IPC workspace sessions to an OS peer and mutual nonce proofs. Next step is to isolate queue faults and exercise subscriber cancellation.

### 03.6 · K18-19

Keep control responsive and fence unconfirmed model jobs after a panic. Next step is to run the real Desktop IPC fixture and audit daily accounting.

### 03.6 · K20-fix

Bind acceptance cancellation to events and include locked TypeScript parser notice. Next step is to confirm all four actual workflows on a fresh immutable head.

### 03.6 · K02

Meter provider work under its generation and share the Desktop daily wall budget. Next step is to test denied and revoked interactive operations and proof-bound provider recovery.

### 03.6 · RES503

Reconcile an interrupted model lane only after identity-bound quiescence. Next step is to verify the denial matrix and refresh thermal admission without rebuilding the Governor.

### 03.6 · K01-03

Scope interactive consent to a local session and retain thermal state across polls. Next step is to measure qualified native readiness and early admission before staging.

### 03.6 · K10-11

Check approved profile demand before staging and report measured native runtime identity. Next step is to preserve signed v1 encodings while scoping new tokenizer identities.

### 03.6 · K12

Separate tokenizer v2 active dependencies from runtime provenance and preserve v1. Next step is to compare the canonical rows and masks against physical Windows and Apple runs.

### 03.6 · ADD02

Bound edit listener rebind attempts and request shutdown on exhaustion. Next step is to check the locked native build and real loopback reconnect on the frozen review head.

### 03.6 · K05-06

Preserve replay barriers on journal rotation and reissue lost CLAIM safely. Next step is to check direct cancellation across a second connection without waiting for execution.

### 03.6 · K07-08

Require mutually pinned lab TLS and isolate signed cancellation from hashing. Next step is to run both lab directions on the frozen commit and keep production listener absent.

### 03.6 · REG036

Record audit dispositions and freeze stabilization candidate. Next step is to collect all eighteen hosted jobs on this exact commit and preserve first attempts.

### 03.6 · Evaluation handoff

In the first Apple Silicon attempt of run 49084315856, job 150986144397, generation 16 reached quiescence. The Worker acquired generation 17 under Training before the Evaluation request encountered a busy lock 10 ms later. This establishes contention in that run only. It cannot identify the owner of older HTTP failures.

Two isolated tests first reproduced an immediate conflict. Governed local Evaluation now uses the existing bounded setup handoff only for live lock contention, before dispatch. The worker retains ownership until release. Reload policy inputs and the durable ledger after waiting. Retained owners, storage errors and cancellation still close the path. The HTTP deadline is unchanged.

Windows passed eight preparation checks and all seven implementation B routes on an isolated three-worker fixture. Next step is to check the exact candidate on Apple Silicon and retain the original failed attempt.

### 03.6 · Concurrent accounting

A shared snapshot of 3,599,940 ms with two independent 30 ms charges reproduced 3,599,970 ms. The Desktop serializes new deltas with the existing file lock and keeps cumulative snapshots as lower bounds. New local sidecar work settles only the remaining interval after progress events. A failed charge latches the Governor closed. Preparation retains ownership on uncertain settlement. The local Fusion generation fixture uses the same account authority.

The directed two-writer, daily-limit, reopening, progress, stale write and storage failure checks passed on Windows. Production activation still requires proving every independent host shares policy and accounting. Next step is to verify the Linux lock handoff and the full frozen candidate.

### 03.6 · Lease release under descriptor duplication

Linux job 150993709244 observed WouldBlock between rejecting a foreign owner and reconciling the recorded generation. The process log does not identify the holder. An independent Linux fork control demonstrates that closing only the parent's descriptor can extend the lifetime of flock. An explicit unlock releases that OS lock while retaining all prior durable state.

The guard now covers acquisition error exits, the CLI bridge and quiescent guards. A duplicate handle regression checks both terminal and unconfirmed release paths, including exclusivity of the subsequent generation. Eleven Windows ownership tests and strict Clippy passed. Next step is exact-head Linux, macOS and Windows acceptance with this regression enabled.

### 03.6 · Corrective freeze

The retained incident set now includes Apple Silicon job 150986144397 and Linux job 150993709244. Never infer the cause of the second from the first. A full rescore must use a new frozen head. The earlier signed CUDA and MLX measurements remain attached solely to their tested revision. Next step is to inspect every workflow receipt for this immutable tree and report code and activation decisions separately.

### 03.6 · Accepted result during a drained task claim

Linux job 151008936535 timed out waiting for COMMITTED after a simulated lost acknowledgement. Its last sample shows an idle connected worker. There is no claim reply in the retained failure, so the exact cause remains undetermined.

A separate, controlled mixed Worker experiment delayed sealing until the signed result was accepted and drained new claims. Before the change, the acknowledgement followed the commit by 29,967 ms. A bounded status read now runs once in a long claim backoff, outside Python and resource ownership. It uses the signed outbox, validates the update and cannot send a new claim or repeat a step. The original 30-second deadline and original three cases remain in force.

The new independent drain case and three historical cases passed on Windows, including the Node reducer oracle. Next step is to verify the independent Linux receipt and the complete workflow matrix on a fresh immutable SHA.

### 03.6 · PEFT export after Evaluation

A separate Windows implementation-B failure occurred at PEFT export. Training held generation 38 four milliseconds before the model-loading conflict. The test with the default local context failed with CONFLICT before this change. The prior Evaluation-only handoff did not cover this governed preparation path.

Governed local preparation now applies the same finite live-lock handoff before dispatch. The ledger and sensors are rechecked after waiting. Neither a pending fence nor a failed admission can authorize export. No HTTP retry, change to request deadlines or new training permission is involved. Ten preparation checks and all seven CPU implementation-B routes passed on Windows after the fix.

Next step is to check all four mandatory workflows on the immutable review head, including the independent lost-ACK case. Keep the previous GPU receipts on their exact revision.
