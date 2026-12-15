# Windows cold-path measurement

Run rust/tests/offload/profile_graph.py with a release MCP, its exact source revision and a private output. Use independent 5000-file fixtures, serial and bounded parallel reads with reversed order, process restart and hot repeats. Record path and identity checks, traversal, read, filter, hash, parser, graph assembly, queue, serialization, flush and client elapsed. Aggregated worker time can exceed elapsed time. A fresh fixture and empty AST cache cannot prove an empty OS cache. Do not flush system caches.

Keep the same 20-second control deadline and file limits. On Windows overlap a bounded batch of validated inputs, preserving deterministic parse and error order, cancellation, path identity and secret checks. Verify the output digest and run the original graph stress unchanged. Match compiler and runtime imports within each build. A different platform toolchain precludes a pure hardware comparison.

## Provider startup

Run delegation-physical.mjs with an empty dedicated CUDA_CACHE_PATH and KVALAH_OFFLOAD_COLD_CUDA=1. Compare a separate lab cache copy. The 25-second readiness check is a harness gate. Late observations cannot convert a failure to success. Record spawn, placement, weights, KV, graph, warmup and the first healthy response when present. Cache growth alone cannot distinguish compiler time from initialization. Attribute JIT duration only with an independent trace. Retain the failed observation when no healthy response is observed.

Separate startup from the original request deadline. Record admission and queue residence before execution, charge them to the existing overall deadline, and keep execution bounded by the remaining budget. Never extend the deadline at dequeue. A future cold provisioning SLO would need a new protocol and repeated measurements under approved operating conditions.
