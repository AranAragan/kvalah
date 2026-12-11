# Control-plane security

`PublicIdentity` imports an enrolled Ed25519 SPKI and verifies with ed25519-dalek. Trust decisions use the entire DER SHA-256 or verifying key. The 16-hex-digit grouped fingerprint is for display. `SecretStore` exposes request signing, Worker record signing and public identity. Its only supplied implementation accepts synthetic PKCS#8 in memory for isolated tests. The desktop retains ownership of safeStorage and its enrolled identities.

The HTTP caller passes actual request bytes, timestamp, nonce, method and target to `Kc2Request::authenticate`, together with the registered device/key and an independent clock. `Kc2Headers::parse` accepts the v2 HTTP header fields. The server must retain duplicate fields through this boundary or reject them earlier. After authentication a route which requires a session calls `check_session` for a JSON body or `check_query_session` for a binary upload. Only the authenticated bytes supply the session. The HTTP layer enforces individual route body limits and registration/revocation policy before protected work.

`IsolatedReplayStore` makes claims under a single lock, with the oracle's global nonce namespace, inclusive expiry boundary and 241,000 ms retention. Capacity exhaustion fails closed. A backward wall-clock jump behind a sweep that removed claims fails with `CLOCK_SKEW`. Production migration needs durable transactional claims across restarts.

`verify_envelope` distinguishes Coordinator manifests and Worker records. A valid signature attests to the canonical payload. Evaluation and storage grant checks bind the caller's trusted scope and verify deadlines. The domain validators for tensors, artifacts, calibration measurements, consent and resource admission still apply.

## Wire observations

Production Node emits canonical Base64. The synthetic interoperability test compares both signing directions, both same-language controls, DER identifiers, canonical bytes, a damaged record and the legacy `INVALID_SCHEMA` mapping for a damaged Fusion manifest. It also measures the deliberate input validation difference `STRICT-BASE64-01`. Node accepts trailing whitespace in a public Base64 field. Rust rejects that representation. Existing canonical keys and all nine tested historical signatures verify. For a future protocol revision specify canonical standard Base64 at the boundary and retain the enrolled DER and its fingerprint when upgrading. No change to the Node oracle is required for this stage.

## Reproduction

From the checkout, using the pinned Rust and Node toolchains:

```shell
cargo test --manifest-path rust/Cargo.toml -p kvalah-security --locked
cargo build --manifest-path rust/Cargo.toml -p kvalah-security --example security_probe --locked
node rust/crates/kvalah-security/tests/interop.mjs rust/target/debug/examples/security_probe
```

Append `.exe` on Windows. The optional local historical replay takes the private archive root, the built probe and the accepted RUST-01 history manifest as arguments. It opens approved evidence ZIPs read-only, checks each archive SHA-256 before and after, verifies the nine detached envelopes using the recorded public keys and emits identifiers and hashes. Run this command only where these archives are locally available.

```shell
python rust/crates/kvalah-security/tests/historical.py <archive-root> <security_probe> <RUST-01-history-results.json>
```
