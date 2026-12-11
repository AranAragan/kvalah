# Kvalah QA Runner

The runner validates the signed macOS Workspace in the local console. The QA account is the standard local user `kvalahqa`. The runner has its own Developer ID identity and uses Accessibility and Core Graphics. Opening it in Finder shows the permission status and can resume the Aqua queue. Job launches remain in the background.

## Bootstrap and queue

Open `Bootstrap.command` from the prepared kit while signed in as `kvalahqa`. The kit contains `runtime/qa.py`, `runtime/QAUI.swift` and the verified `Kvalah QA Runner.app`. It uses the pinned ZIP and receipt directory from the kit. The installer verifies the staged signature, the source hashes and the executable before replacing the existing Runner. The LaunchAgent stays in the QA Aqua session. After macOS reports permission for the installed binary, the queue runs automatically.

The queue and test profiles live in `~/Library/Application Support/Kvalah QA`. Files shuttled between the orchestrator and its driver are private to the QA account. Each action consumes one sequence number. The driver activates only the process it opened from the verified test bundle and checks the running executable hash. It records the Composer AXValue hash before and after a real quit, before retyping, and checks confirmed persistence with the journal and provider observations.

From the QA login use these commands with Python 3.

| Command | Result |
| --- | --- |
| `qa.py preflight` | Console, cached artifact, driver permissions, and offline precondition |
| `qa.py package-runner --runner-bundle APP --signing-fingerprint FINGERPRINT` | Builds a new arm64 Runner with the approved Developer ID in the signing session |
| `qa.py bootstrap --runner-bundle APP --archive ZIP --sha256 SHA --update-runner` | Verifies the Runner and product ZIP, then resumes the QA queue |
| `qa.py run --sha256 SHA --case gui` | Runs the one bounded GUI case |
| `qa.py run --sha256 SHA --case offline` | Runs the quarantined signed app in an isolated no-route session |
| `qa.py resume --sha256 SHA --case gui` | Continues after a permission or interrupted executor condition |
| `qa.py cleanup --sha256 SHA --case gui` | Removes only work recorded in the owned job manifest |
| `qa.py report` | Emits the saved case reports |

The offline case observes both default routes. Establish the isolated offline session with a local operator and a recovery path before enqueueing it. The runner keeps the network configuration unchanged.

## Windows draft regression

`run-windows-draft-fault.ps1` opens the exact Windows ZIP in a disposable directory and invokes `windows-draft-no-backend.ps1` in the interactive session. The latter temporarily withholds the helper in that copy, sets and verifies synthetic Unicode in the actual WebView2 via UI Automation, and requests window close. The checked behavior is that the window and its draft remain available. Use `-Candidate` and `-ArchiveSha256` to bind the result to the candidate. `-ExpectedOutcome PRODUCT_DEFECT` records historical reproduction on RC22.

## Fixture tests

`python3 -B -m unittest discover -s scripts/lab/macos-qa -p test_qa.py` verifies artifact hashing, CAS reuse, unsafe archive paths, rejection of an invalid update and permission receipt binding. On macOS CI, `package-runner` builds a staging bundle and runs the Swift launch-mode tests. The installer requires an Apple Developer ID Application signature with Hardened Runtime and a secure timestamp. Physical acceptance uses the evidence produced by the Aqua runner.

## Recover an owner-controlled notarization

The tracked `notary_resume.py` generates `Sign-RC24-Resume.command` in the
private signing stage. Supply the stage path, exact candidate commit and tree,
approved Team ID and certificate fingerprint. Generate the launcher with
Python 3.11 or later because the pinned product package auditor uses that
runtime. For a fresh signing step, supply
the approved Developer ID Application name with `--identity`. Start the
generated command in the local owner Terminal. It calls the existing signer
with its original terminal streams and preserves both the published legal
gate and the pinned signing identity.

An existing submission ID is retained across status queries. The default does
not upload a new package. An explicitly authorized first upload records
uncertainty before invoking Apple. After an ambiguous response, recover
the exact ID from the owner notary history and supply `--submission-id`.
Apple acceptance must match the signed input digest and both code directory
hashes. The `--verify-only` mode validates already accepted and stapled
artifacts without accessing the owner Keychain.

For an isolated QA retry after the driver changes, use the same test account
and staged production SHA. Bootstrap retains the old application and receipts.
It allows one retry of a failed fixture with a different driver. The first
upgrade from the ad hoc build can require a new grant in System Settings.
Offline status requires a known result for both routing tables before, during
and after each of the two launches.
