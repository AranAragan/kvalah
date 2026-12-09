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

Local chat remains the default and keeps its separate profile. In Settings, select **Native Storage · Rust Worker** or **Electron · Compute v2** before inspecting a shared data directory. The profile inspector reads only the selected source. Workspace V9 can reuse a Native Storage registration. Keep the Electron shell for a Node Compute v2 profile. The portable history copy remains available as a separate procedure.

### Adopt a Native Storage profile

1. Close the prior shell normally and wait for its Worker and resource ownership to settle. The handoff refuses a live Desktop writer, a busy Worker database or unresolved local resource ownership.
2. Run the V9 compatibility shell with the existing Native Storage or Native Preview switch, the same profile root, and the additional `--prepare-rust-workspace` flag. Use the same user account. Review the device, project, Coordinator endpoint and pin in the native confirmation. Keep the enrollment and consent in their current state.
3. The compatibility shell opens the original key through its platform credential store. It passes the bounded credential frame to the Rust service through an anonymous pipe. The service checks the current plan, proves possession against the saved Ed25519 public key and verifies the saved Worker enrollment. It then verifies the DPAPI envelope or Keychain item before publishing `credentials/workspace-owner-v1.json`.
4. In Rust Workspace Settings, choose the prepared Native Storage profile and open it. The service checks the binding and key again after acquiring the existing profile writer lock. The Worker reopens its persisted state in place. Its runtime, policy, role-specific consent and admission still determine availability.
5. Check the connection and last heartbeat under Devices and inspect the Storage, Evaluation and Delivery roles under Research. The Native Storage mode supports Storage. Native Preview can additionally expose Evaluation and its Delivery lane when the existing runtime, model and calibration permit it. Managed Training and a change to the registered Coordinator authority remain in the compatibility workflow.

The profile keeps its original SQLite data, WAL, checkpoint paths, receipts and outbox. A pending marker write only prepares the launcher. The existing Worker protocol still owns remote lease renewal and result recovery. V9 has no independent Coordinator acknowledgement of a migration boundary.

### Roll back

Exit Rust Workspace after a confirmed save. If an operator still sees a pending save, retry it or export the record using Workspace before switching. Reopen the matching Native Storage or Native Preview shell with the same root. Both shells use the same Rust records and lock. A separate local-chat profile still requires its portable history migration to move records.

Changing the profile directory identity, device identity, enrollment or Coordinator pin invalidates the protected binding. Keep the original profile and key. Use the explicit pairing workflow in the existing shell for an authority change. Platform credentials and live profiles require acceptance on each supported OS.

## Signing and distribution

- Windows public distribution requires signed x64 binaries and installer. Verify the publisher, timestamp, installed launch and the update manifest on a clean Windows profile. WinGet and Scoop remain linked to the established published release until the candidate's installer and update path pass.
- macOS distribution uses Developer ID Application with Hardened Runtime and notarization. Verify the stapled ticket, architecture, bundle executable, Unix permissions, deep signature and Gatekeeper against the unpacked ZIP. Laboratory builds may use ad-hoc signatures with a separate acceptance status.
- A stable package uses an immutable reviewed `v0.10.0` tag and source commit, both locked Cargo graphs, a signed file manifest and passing platform CI. Active profile migration, model lifecycle, role readiness and rollback are separate release gates.

See [license and distribution](LICENSING.md) and [code-signing setup](SIGNING.md). The signing setup for existing Electron packages belongs to their compatibility release.

## Toolchain

The build pin is Rust 1.100.1. The declared minimum in the current Rust manifests is 1.89. The build pin and MSRV have separate checks per workspace and target. Consult the candidate acceptance matrix for measured results. Neither a lockfile parse nor a build on the pinned version proves the minimum supported compiler.
