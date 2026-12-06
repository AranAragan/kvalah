# RUST-01 fault injection

Run the protocol fault tests with cargo test --locked -p kvalah-protocol --test faults. The injected readers deliver short reads, EINTR and incomplete input, including truncation during the verification hash pass. The property suite and three fuzz targets exercise untrusted inputs with bounded limits.

The differential runner accepts causal order within each explicitly named stream. The Node comparison tests prove that an independent stream can interleave while same-stream reordering still fails. Future stateful replay should provide a virtual Clock and IdSource, plus an effect sink for committed writes. Fault points for storage publication, leases, ACK loss, nonce replay and process restart are specified by RUST-00 and require the actual component before concurrent testing. Loom is reserved for the synchronization primitives in those stages.
