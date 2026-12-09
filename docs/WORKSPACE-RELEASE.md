# Kvalah Workspace 0.10.0 candidate

## Product version and install path

| Scope | Version and installation |
| --- | --- |
| Rust Workspace | Product version 0.10.0, candidate channel. Portable Windows x64 ZIP and Apple Silicon application ZIP. The build manifest binds the release to a source tree and binary hashes. |
| Native service and libraries | Workspace crate version 0.1.0. This version identifies the internal packages. The Desktop UI and package metadata identify the product version. |
| Existing desktop release | Compatibility line 0.10.0-fusion.1.dev.8 and subsequent hotfixes on their original tags. Its installer, deep links, bundle ID and updater target its existing profile and channel. |
| Linux | Service and protocol checks have their own acceptance. GUI distribution depends on separate installation and WebView tests. |

Unpack the candidate into a new directory. Compare every digest in its manifest after extraction. The candidate uses a separate data directory and keeps the existing launcher and release channel available. The ported Workspace launches its own Rust service.

## Profile, authority and rollback

Local chat remains the default and keeps its separate profile. In Settings, select **Native Storage · Rust Worker** or **Electron · Compute v2** before inspecting a shared data directory. The profile inspector reads only the selected source. Workspace V10 supports a separate inspection for an existing local chat profile and the registered Native Storage handoff. Use the compatibility Electron shell to unlock the saved Node Compute key before registering the Rust owner. The portable history copy remains available as a separate procedure. Use the Node Compute handoff below to migrate an existing sealed Worker identity only after its assignments and outboxes have settled.

### Adopt a Native Storage profile

1. Close the prior shell normally and wait for its Worker and resource ownership to settle. The handoff refuses a live Desktop writer, a busy Worker database or unresolved local resource ownership.
2. Run the V10 compatibility shell with the existing Native Storage or Native Preview switch, the same profile root, and the additional `--prepare-rust-workspace` flag. Use the same user account. Review the device, project, Coordinator endpoint and pin in the native confirmation. Keep the enrollment and consent in their current state.
3. The compatibility shell opens the original key through its platform credential store. It passes the bounded credential frame to the Rust service through an anonymous pipe. The service checks the current plan, proves possession against the saved Ed25519 public key and verifies the saved Worker enrollment. It then verifies the DPAPI envelope or Keychain item before publishing `credentials/workspace-owner-v1.json`.
4. In Rust Workspace Settings, select the existing Native Storage profile. The read-only assessment shows whether the receipt exists and matches the current binding. Select **Check system key** to open the credential and prove possession. The operating system can ask for access. Open the profile after this check. Startup checks the binding and key again under the profile lock. The Worker reopens its persisted state in place.
5. Check the connection and last heartbeat under Devices. A Storage-only profile can grant the selected Coordinator permission to assign signed transfer jobs. Confirm the displayed endpoint and pin. The existing Governor policy still governs admission. Research shows the Storage, Evaluation and Delivery roles and the durable progress returned by the Worker.

The first credential preparation writes a durable transaction under the existing writer locks. An interrupted attempt can be retried with the same plan. To end an unfinished preparation, use the same compatibility shell and native mode with the additional --cancel-rust-workspace-preparation flag and approve its dialog. This action verifies possession against the original identity. If the receipt already exists, it keeps the published credential and retires only the corresponding transaction record. An interruption marker or recoverable Worker outbox keeps first-time handoff blocked until the previous authority can be reconciled.

The profile keeps its original SQLite data, WAL, checkpoint paths, receipts and outbox. A pending marker write only prepares the launcher. The existing Worker protocol still owns remote lease renewal and result recovery. Readiness of the system key confirms local access. Verification of a signed migration boundary remains a separate release requirement.

### Move an existing Node Compute Worker

1. In the previous shell, resolve pending deliveries and pause work. Close the shell and verify its Worker has exited. The Coordinator must provide a signed profile-boundary response. A busy assignment, unresolved outbox, unavailable authority or revoked device keeps the original profile closed to import.
2. On Windows, verify and unpack the matching **Node Compute bridge** archive alongside the portable candidate. In Rust Workspace Settings, expand **Open an existing profile**, select **Electron · Compute v2**, and choose the old user-data folder. Check the device, Coordinator, saved policy and reviewed TLS pin. Choose **Move registration**. The one-time bridge compares the reviewed plan before decrypting the key. It sends a bounded credential frame to the Rust service through an anonymous pipe and closes after the operation.
3. Choose **Check the imported profile** and finish the system key check before opening it. The imported profile uses the same Worker registration. Storage begins after a new consent prompt in Devices and Governor admission. On macOS, the equivalent Keychain handoff still needs a compatible Developer ID build and an approved bundle identity.

4. Keep the original Compute directory. Its histories, runtime and model references, and closed outbox files are retained there. The handoff does not download any models. An interrupted staged import can be repeated against the same approved source snapshot.

### Roll back

Before the migrated profile grants new native consent, close Rust Workspace and run the original compatibility shell with --rollback-node-compute-workspace. This requires the original system key and a fresh signed idle boundary from the same Coordinator. The Rust directory is retained under the transaction name before the Node fence is lifted. A native consent history requires reconciliation before returning ownership. Keep the native profile, its consent history, its ledger and any receipts on disk. Stop new work, settle all assignments on the Coordinator and reconcile the native outcomes and usage with the prior authority. The ordinary rollback command refuses this case. Keep earlier Node versions that predate the writer fence closed while Rust owns the registration.

Exit Rust Workspace after a confirmed save. If an operator still sees a pending save, retry it or export the record using Workspace before switching. Reopen the matching Native Storage or Native Preview shell with the same root. Both shells use the same Rust records and lock. A separate local-chat profile still requires its portable history migration to move records.

Changing the profile directory identity, device identity, enrollment or Coordinator pin invalidates the protected binding. Keep the original profile and key. Use the explicit pairing workflow in the existing shell for an authority change. Platform credentials and live profiles require acceptance on each supported OS.

## Signing and distribution

- Windows public distribution requires signed x64 binaries and installer. Verify the publisher, timestamp, installed launch and the update manifest on a clean Windows profile. WinGet and Scoop remain linked to the established published release until the candidate's installer and update path pass.
- macOS distribution uses Developer ID Application with Hardened Runtime and notarization. Before packaging stable, supply the approved production identifier in KVALAH_MAC_STABLE_BUNDLE_ID. Validate its Keychain access and LaunchServices behavior with the signed app. The candidate retains org.kvalah.workspace.preview. The report inside the signed bundle describes the pre-sign inputs. macos-binary-hygiene.json next to the ZIP scans the extracted signed executables and records the ZIP SHA-256. Verify the stapled ticket, architecture, Unix permissions, deep signature and Gatekeeper with the final ZIP.
- A stable package uses an immutable reviewed `v0.10.0` tag and source commit, both locked Cargo graphs, a signed file manifest and passing platform CI. Active profile migration, model lifecycle, role readiness and rollback are separate release gates.

See [license and distribution](LICENSING.md) and [code-signing setup](SIGNING.md). The signing setup for existing Electron packages belongs to their compatibility release.

## Toolchain

The build pin is Rust 1.100.1. The declared minimum in the current Rust manifests is 1.89. The build pin and MSRV have separate checks per workspace and target. Consult the candidate acceptance matrix for measured results. Neither a lockfile parse nor a build on the pinned version proves the minimum supported compiler.

## Локальные модели GGUF

В разделе «Модели» установите проверяемый движок llama.cpp. Выберите локальный файл
GGUF и при наличии укажите SHA-256 издателя. Workspace хранит проверенную копию в
текущем профиле. Операция «Проверить SHA-256» повторно читает содержимое.

Перед загрузкой Workspace проверяет доступную память и удерживает ресурсное
владение до завершения процесса llama.cpp. Выбранная модель работает в локальном
чате на CPU. В режиме чата с GGUF агентские инструменты недоступны. После выгрузки
можно удалить копию из профиля. Исходный файл сохраняется.

## Подключения в локальной сети

На принимающем устройстве откройте «Устройства» и создайте приглашение. Передайте
приглашение получателю по доверенному каналу. После сопряжения можно проверить
доступность устройства. Для смены адреса Workspace проверяет его подпись ранее
сохранённым ключом. Закройте приглашение после подключения или отзовите доступ
отдельного устройства в списке входящих подключений. Приглашения локальной сети
служат для подключения устройств без вычислительных разрешений. Регистрация
Compute Worker и согласия на Storage управляются в отдельном блоке координатора.
