# Kvalah development

## Physical ARM64 lab

A physical MacBook Pro M1 Pro with 16 GiB of Unified Memory is available through the user's existing OpenSSH configuration. Use batch mode and the pinned host key. Get the SSH alias, workspace and tool paths from the current session or private local environment.

Use the lab commands in [the physical lab runbook](docs/compute/fusion/RUST_PHYSICAL_LAB.md). Inspect the remote checkout first and preserve its work. Build and test a pinned commit in a separate worktree under the lab's ignored Rust target directory. Keep evidence, connection settings and credentials outside tracked files.

Keep the working Kvalah installation, profiles, device registrations, production models and system settings untouched. Check workload and memory pressure before a physical GPU diagnostic. Use isolated profiles, preserve Governor and resource ownership checks, and keep GPU work within the scope authorized in the current session.
