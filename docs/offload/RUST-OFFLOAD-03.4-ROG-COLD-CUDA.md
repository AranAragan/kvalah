# Cold CUDA on the secondary Windows lab host

Product source d69825142b9d2f7e94cebb443f628db239e345c4. Qwen2.5 0.5B Q4_K_M, pinned llama.cpp b12651. Two pairs used separate empty lab caches for cold tests and a copied warm cache. No training ran concurrently. The initial missing lab modules and public resource directory were restored from the same Git tree before any pair.

| Pair | First failure sample ms | Warmup log receipt ms | Later healthy ms | Warm readiness ms |
|---|---:|---:|---:|---:|
| 1 | 27108 | 2492 | 42037.9 | 1187 |
| 2 | 25295 | 916 | 40222.6 | 1190 |

Both cold tests failed the historical 25 s gate. No generation was authorized after those failures. Warm health passed in both pairs. The delay is concentrated between the warmup log and serving health. Driver initialization, runtime initialization and kernel compilation were not separately traced. Cache size cannot establish the cause.

The earlier harness performed a synchronous version check after spawning the provider, delaying event delivery and the start of its timer. New measurements report enumeration-process wall time, version-query time, spawn-event latency, placement, KV, warmup, health, and case times separately. The 25 s interval starts at provider launch. A response received after the limit cannot authorize generation. A separate finite observation window records late health only.

The existing model_loading permit governs load and warmup until device placement and health. Execution requires an admitted request. Cancellation and release require a terminal provider outcome and quiescence. An uncertain owner stays fenced through recovery. No new state machine or longer product deadline was introduced.
