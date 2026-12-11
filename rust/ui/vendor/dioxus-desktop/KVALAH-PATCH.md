# Dioxus Desktop release build

Source is the registry crate dioxus-desktop 0.7.10. Preserve the upstream
Apache-2.0 and MIT license texts included with this copy. [Dioxus 0.7.10](https://github.com/DioxusLabs/dioxus/releases/tag/v0.7.10)

The global menu handler called Wry's inspector methods unconditionally.
Wry compiles those methods when debug assertions or its devtools feature
are enabled. The same guard now covers the inspector action and its state
in `src/app.rs`. The toast is compiled with its debug caller. This lets the optimized candidate build with default
features disabled and keeps the inspector out of the release.
