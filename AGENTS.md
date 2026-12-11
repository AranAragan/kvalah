# Kvalah development

## Licensing

New first-party Kvalah code and documentation use the Kvalah Source Available
License in the root LICENSE file. Do not introduce MIT declarations or an MIT
alternative for new first-party changes. Keep package metadata, bundled license
copies, release generators and public documentation consistent with LICENSE.
Preserve third-party licenses and notices, separately licensed assets, and the
licenses of previously published revisions. See docs/LICENSING.md for the
transition boundary and contribution policy.

## Physical laboratory

A physical MacBook Pro M1 Pro with 16 GiB of Unified Memory is available through the user's existing OpenSSH configuration. Use batch mode and the pinned host key. Get the SSH alias, workspace and tool paths from the current session or private local environment.

The Windows workstation can coordinate a physical LAN lab with the MacBook and a Windows ROG CUDA Worker. Get the ROG SSH address and the lab topology from private session settings. The Windows worker lab script accepts a verified build and source export for the exact revision under test. It requires an existing pinned SSH host key.

Use the lab commands in [the physical lab runbook](docs/compute/fusion/RUST_PHYSICAL_LAB.md). Inspect the remote checkout first and preserve its work. Build and test a pinned commit in a separate worktree under the lab's ignored Rust target directory. Keep evidence, connection settings and credentials outside tracked files.

Keep the working Kvalah installation, profiles, device registrations, production models and system settings untouched. Check workload and memory pressure before a physical GPU diagnostic. Use isolated profiles, preserve Governor and resource ownership checks, and keep GPU work within the scope authorized in the current session.
