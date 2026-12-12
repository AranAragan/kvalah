# RUST-NEXT-04 — AST and graph cache

The opt-in memory-only cache belongs to a held workspace directory and its immutable SecretFilter. Every lookup follows the existing capability-based read, validates the current regular file and checks secret policy on its actual bytes. The AST key hashes file identity, path, contents and the parser, grammar and analysis format domain. The graph key includes request parameters and the ordered snapshot of verified source and config digests and read failures. A truncated scan skips graph memoization. Existing incomplete results and reasons remain identical across a warm hit.

AST entries have 16 MiB of accounted capacity and a limit of 1,024 entries. Graph results are stored as encoded JSON with 8 MiB of accounted capacity and a limit of 16 entries. Both use two-minute TTL with LRU eviction. Oversized entries are left uncached. Clearing memory also invalidates writes from before the clear. New grants have independent caches. Stats track hits, misses, entries and accounted bytes. No files are written by the cache.

Regression coverage includes the same-mtime mutation, changed mtime with equal content, replace, rename, secret content, policy isolation, hardlinks, Unix symlinks, cancellation, concurrent cold calls, eviction and expiry. LLM caching and disk-mode crash recovery remain outside this checkpoint.
