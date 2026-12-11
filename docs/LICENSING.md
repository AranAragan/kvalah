# Kvalah licensing

The original Kvalah application, Rust workspace, Offload package and Offload
skill use the **Kvalah Source Available License 1.0** in [LICENSE](../LICENSE).
Copyright (c) 2026 Enver Abdullaev.

This is a source-available license with restrictions on distribution and
providing the software to third parties. It is not an OSI-approved open-source
license. This document explains the policy; the applicable license text governs.

## Permitted without a fee

- Personal use and internal use within an organization, including paid work,
  consulting, research and commercial development.
- Inspecting the source, making private modifications and maintaining backups.
- Using and selling your own work product, subject to any independently applicable
  model, dataset or third-party rights.
- Voluntary direct connections between users with authorized copies, including
  sharing devices for permitted personal or internal work.
- Source forks, patches and contribution test builds within Section 3 of LICENSE.

Redistribution, resale, white-label products, embedding the software in a product
distributed to third parties, and hosted or managed access to its functionality
require a separate written license from the rightsholder. The free peer connection
permission does not include selling compute capacity. A paid computing network
would require separate operator terms.

## Transition boundary and earlier copies

The transition is the first commit that replaces the root MIT license with the
Kvalah Source Available License and adds this document. It applies to that source
snapshot and subsequent first-party changes distributed under the new license.

The parent of the transition on the Rust migration line is
[`3878028b995476bfda7b95dc3ba54752dbb4b27f`](https://github.com/AranAragan/kvalah/tree/3878028b995476bfda7b95dc3ba54752dbb4b27f).
The public application line at
[`7f76c2500f83f09894b0d6ee8249398d352f718a`](https://github.com/AranAragan/kvalah/tree/7f76c2500f83f09894b0d6ee8249398d352f718a)
also carries MIT. The previously granted terms cover the corresponding
published revisions, including development builds and publicly available
Rust commits. Both lines use [the same MIT notice](../LICENSE-MIT).

New original changes are not additionally offered under MIT. This does not
remove rights that recipients already have in previously licensed material.
Do not rewrite old tags or replace files in previously published releases to
suggest a retroactive change.

## Third-party material

Dependencies, engines, fonts, datasets, model weights and other separately
licensed material retain their respective licenses. Keep their copyright,
attribution and license notices, including MIT notices where applicable.
A package-level license declaration describes Kvalah's own material; it does not
relicense a dependency.

The dependency allowlist in `rust/deny.toml` still includes MIT and other
approved dependency licenses. Only unpublished first-party workspace members
are excluded from that third-party license check. This policy is not a complete
license inventory for an installer or a model bundle.

## Contributions

[CONTRIBUTING.md](../CONTRIBUTING.md) contains prospective contribution terms.
Contributors keep ownership of their original work and must affirm the grant
that allows Kvalah to distribute it under this license or a separate commercial
license. Earlier contributions are not retroactively assigned or relicensed.
Identify third-party material and preserve its separate terms.

## Release integration

- Keep the root, `offload/LICENSE` and `offload/skill/LICENSE` copies identical.
- npm packages use `SEE LICENSE IN LICENSE`; Cargo packages inherit
  `license-file` from the workspace. Neither is an MIT alternative.
- Include LICENSE and the inherited LICENSE-MIT notice in each application,
  Offload, skill and native Desktop archive alongside applicable third-party notices.
- Resolve the release tag to a commit before building. Use that snapshot for
  WinGet and Scoop policy, including when regenerating earlier configurations.
  The links in historical manifests refer to their own tags.
- Carry the license transition into the branch used to create future release
  tags and the branch that supplies the release workflow. Record the transition
  commit, parent and branch in the release evidence.
- Verify third-party notice bytes inside each final archive. The locked review records the Apache-2.0 distribution choice for warnings and warnings-macro. Unresolved upstream MIT attribution keeps public distribution blocked unless the strict package audit accepts an independently pinned owner decision for the exact archive and scope. See the notice provenance registry and package audit.
- New release notes must announce the transition before distribution.
- SignPath Foundation's free OSS program requires an OSI-approved license.
  These source-available versions must use a signing arrangement that permits
  them; see [SIGNING.md](SIGNING.md).
- Before a commercial release, obtain qualified review of the custom terms,
  contribution rights and notices in the actual distributed artifacts.

The owner decision for the published macOS ARM64 0.10.0 ZIP applies to that exact archive and review scope. Other archive hashes require their own distribution checks.
