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

Use the candidate's separate profile until its registered-profile transition passes admission. A portable history migration uses its own plan, dry-run, copy verification and atomic publication to a new destination. Original records remain the recovery source. Native history recovery also checks the previous revision before restoring a pending write.

A registered-profile cutover needs explicit user consent, one writer, the original Worker identity and pin, and a signed heartbeat. Existing authority owns in-flight assignments. SQLite WAL, leases, approvals, calibration, outbox records and receipts need independent checks on reopen. Enrollment is ready only when real registered device roles have been verified. A code inventory and laboratory credentials cannot establish that gate.

To exit candidate testing, close the candidate after its latest confirmed save and reopen the existing desktop application. Use export to retain new candidate work. Apply a supported import or rollback plan before merging post-test writes. Keep both data directories until their contents are verified.

## Signing and distribution

- Windows public distribution requires signed x64 binaries and installer. Verify the publisher, timestamp, installed launch and the update manifest on a clean Windows profile. WinGet and Scoop remain linked to the established published release until the candidate's installer and update path pass.
- macOS distribution uses Developer ID Application with Hardened Runtime and notarization. Verify the stapled ticket, architecture, bundle executable, Unix permissions, deep signature and Gatekeeper against the unpacked ZIP. Laboratory builds may use ad-hoc signatures with a separate acceptance status.
- A stable package uses an immutable reviewed `v0.10.0` tag and source commit, both locked Cargo graphs, a signed file manifest and passing platform CI. Active profile migration, model lifecycle, role readiness and rollback are separate release gates.

See [license and distribution](LICENSING.md) and [code-signing setup](SIGNING.md). The signing setup for existing Electron packages belongs to their compatibility release.

## Toolchain

The build pin is Rust 1.100.1. The declared minimum in the current Rust manifests is 1.89. The build pin and MSRV have separate checks per workspace and target. Consult the candidate acceptance matrix for measured results. Neither a lockfile parse nor a build on the pinned version proves the minimum supported compiler.
