# RUST-NEXT-04 — native shared runtime

The independent Stage C branch starts at the accepted Stage A main 301b0118. Stage B's native model entry point stays in its own Draft PR. The Node v0.4 implementation remains the oracle for Compute Service behavior and is also the fallback for existing clients.

Two independent components are available. The Offload workspace exposes an opt-in analysis cache over the existing deterministic operations. A reusable in-process queue models CPU and model scheduling, cancellation and terminal acknowledgments. The queue introduces no GPU authority. The eventual service must acquire the existing Rust Desktop Governor and ownership lease before invoking a model and acknowledge completion through those same controls.

A stdio MCP holding an authorized workspace can opt in via `KVALAH_NATIVE_ANALYSIS_CACHE=1`. The use of the cache is visible as `analysisCache` in `kvalah_status`. Each MCP process owns its own cache. Shared service dispatch, native interprocess transport and persistent cache are listed as open acceptance work.
