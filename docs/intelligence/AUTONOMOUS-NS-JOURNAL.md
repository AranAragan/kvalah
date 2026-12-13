
### NS-02 · Parameter reference extension

Frozen 77-file protocol, compiler 5.9.3, immutable denominator 20,335. Local MSI matched 14,573 parameter references, 0 incorrect links and 0 lost legacy pairs. 63/77 inputs were admitted. The first nested implementation lost one file to a budget error. Avoiding duplicate searches through leaves and type-only subtrees restored coverage under the same bounds. Existing filters and the incomplete result marker remain.

Next add a disjoint bounded Rust adapter and compare generated cases with rustc metadata.

### Rust scope adapter

The explicit .rs category accepts only complete modules of single-parameter scalar identity functions. No macros, traits, associated types, build scripts, conditional compilation or mixed modules. Every result is partial. Rustc is used only by the independent oracle, never by the product. The oracle removes 96 bindings and compares compiler diagnostics at the use bytes. Re-run cargo build --release -p kvalah-offload --example lexical_probe under rust/, then python -I rust/tests/offload/rust_scalar_oracle.py <absolute-probe>. Next qualify an independent category without treating unsupported modules as empty.
