# RUST-NEXT-04 — analysis cache benchmark

Run `rust/tests/offload/bench_analysis_cache.py` with an exact built MCP, its source SHA, `--real` and an evidence output path outside Git. The script tests the dense 384-file graph with 2,304 edges and the 63-file matched set from the pinned TypeScript compiler with 127 edges. It rotates warm request order and measures first requests in fresh processes. A warm Rust cache result must match uncached Rust field for field after dropping elapsed time. Node runs the unmodified oracle, with its internal AST cache cold on first request and warm during steady state.

For each series the JSON retains timing samples, median, p95, process CPU, sampled RSS, actual file and byte counts, graph edges and cache counters. The cache is memory-only. No p99 estimate is asserted at this sample count. These measurements test the standalone cache through real MCP processes. Service throughput, queue latency, and restart recovery need an integrated service.
