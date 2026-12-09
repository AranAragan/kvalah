# Kvalah

[Русская документация](README.ru.md)

Kvalah brings local chat, Agent and device participation to a desktop workspace. **Rust Workspace 0.10.0 is a release candidate.** It uses Dioxus Desktop with the system WebView and a separate Hyper and Tokio service.

## Install the candidate

| Platform | Package | Requirement |
| --- | --- | --- |
| Windows x64 | `UNSIGNED` portable ZIP with `Kvalah.exe` | Microsoft Edge WebView2 Runtime |
| macOS ARM64 | ZIP with `Kvalah Workspace.app` | Apple Silicon and WKWebView |

Verify the approved download and SHA-256 against its delivery manifest, then extract it to a new folder. Windows SmartScreen or organizational policy may block the unsigned portable build. It uses manual, checksum-verified updates. Public macOS distribution requires Developer ID Application, notarization and a stapled ticket. The macOS preview bundle is for laboratory testing. The update feed and package-manager channels require separate acceptance. See [release and signing](docs/WORKSPACE-RELEASE.md) and [role acceptance](docs/FUNCTION_PARITY_AND_RELEASE_GATES.md).

Settings can inspect a registered Native Storage profile and explicitly confirm access to its system key. Devices shows the last heartbeat, admission and durable transfer progress. Node Compute v2 continues to use its compatibility shell.

Launch the app and open Settings. Select an available Ollama or OpenAI-compatible provider and a model. Local history opens offline. Generation connects to the selected provider. You can point the compatible endpoint at a locally running llama.cpp server.

## Chat and Agent

Chats retain drafts, responses, attachments and archive state in the workspace profile. Long responses and the model's reasoning can be read in sections, copied in full, or exported to JSON. Pending saves show a recovery action. Keep the application open until the save is confirmed or the pending response is available for recovery.

Open a project folder to work with its files. Review each proposed write or command in the Agent confirmation. The action belongs to the displayed chat, run and folder. Managed projects support checkpoint operations. External projects support confined file operations, a diff and undo for the recorded write. See [Workspace](docs/WORKSPACE.md) for role and project limits.

## Models, devices and research

The Models screen lists the configured provider's models and discovers GGUF files from the configured Ollama store. For an existing Windows Compute v2 profile, the matching migration companion provides one-time access to the saved key from Rust Workspace Settings. Devices shows the registered Coordinator, role consent and the last confirmed transfer. Training, Fusion, device administration and Offload retain their existing compatibility workflows. See the [Workspace release and profile guide](docs/WORKSPACE-RELEASE.md).

Role admission uses measured host activity, quotas and resource limits. A device can be available for allowed Storage while memory or accelerator preflight blocks Evaluation or Training. Paused participation and consent revocation apply to the assigned roles. The Ustar panel uses the current Rust task state and confirmed result events.

## Upgrade and troubleshoot

Keep the existing installation and profile when testing this candidate. Windows uses `%LOCALAPPDATA%/KvalahRustWorkspace` and macOS uses `~/Library/Application Support/KvalahRustWorkspace`. Leave registrations, keys, receipts, pending assignments, model files and SQLite databases with their existing installation until profile cutover is accepted. A profile has one writer. See [profile and release gates](docs/WORKSPACE-RELEASE.md).

If the provider is unavailable, check the selected URL, model and provider process in that order. Check available disk space and the save status before retrying a failed write. Keep the diagnostic code and your build manifest to identify an issue. The signed peer transport retains existing Coordinator pin and Worker signatures. See [network and diagnostics](docs/WORKSPACE.md#сеть-и-диагностика).

## Build

Build the service at `rust/Cargo.toml` and the interface at `rust/ui/Cargo.toml` with **Rust 1.100.1** and both lockfiles. The internal crate API version remains independent of the desktop product version. See [build and verification](docs/WORKSPACE.md#сборка-и-проверка) and [changelog](CHANGELOG.md).

## License

Kvalah's original code uses the **Kvalah Source Available License 1.0**, copyright Enver Abdullaev. Previously granted permissions and separately licensed components retain their terms. [License](LICENSE) · [Transition and notices](docs/LICENSING.md).
