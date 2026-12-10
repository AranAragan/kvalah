# Kvalah QA Runner

The runner validates the signed macOS Workspace in the local console. The QA account is the standard local user `kvalahqa`. The runner is a separate ad-hoc-signed app with one Accessibility grant. The driver uses Accessibility and Core Graphics, so it sends no Apple Events and requires no Automation or Full Disk Access.

## Bootstrap and queue

Run `Bootstrap.command` from a local kit while signed in as `kvalahqa`. The kit contains `runtime/qa.py`, `runtime/QAUI.swift`, `candidate.zip`, `artifact.sha256` and a local receipts directory. The exact ZIP must match the approved SHA-256. Bootstrap stores the verified bytes read-only, installs the runner under that account and loads its Aqua LaunchAgent. The only input during the GUI test comes from the runner.

The queue and test profiles live in `~/Library/Application Support/Kvalah QA`. Files shuttled between the orchestrator and its driver are private to the QA account. Each action consumes one sequence number. The driver activates only the process it opened from the verified test bundle and checks the running executable hash. It records the Composer AXValue hash before and after a real quit, before retyping, and checks confirmed persistence with the journal and provider observations.

From the QA login use these commands with Python 3.

| Command | Result |
| --- | --- |
| `qa.py preflight` | Console, cached artifact, driver permissions, and offline precondition |
| `qa.py bootstrap --archive ZIP --sha256 SHA` | Imports the image, installs the runner and queues the GUI case |
| `qa.py run --sha256 SHA --case gui` | Runs the one bounded GUI case |
| `qa.py run --sha256 SHA --case offline` | Runs the quarantined signed app in an isolated no-route session |
| `qa.py resume --sha256 SHA --case gui` | Continues after a permission or interrupted executor condition |
| `qa.py cleanup --sha256 SHA --case gui` | Removes only work recorded in the owned job manifest |
| `qa.py report` | Emits the saved case reports |

The offline case observes both default routes. Establish the isolated offline session with a local operator and a recovery path before enqueueing it. The runner keeps the network configuration unchanged.

## Windows draft regression

`run-windows-draft-fault.ps1` opens the exact Windows ZIP in a disposable directory and invokes `windows-draft-no-backend.ps1` in the interactive session. The latter temporarily withholds the helper in that copy, sets and verifies synthetic Unicode in the actual WebView2 via UI Automation, and requests window close. The checked behavior is that the window and its draft remain available. Use `-Candidate` and `-ArchiveSha256` to bind the result to the candidate. `-ExpectedOutcome PRODUCT_DEFECT` records historical reproduction on RC22.

## Fixture tests

`python3 -B -m unittest discover -s scripts/lab/macos-qa -p test_qa.py` verifies artifact hashing, CAS reuse, and unsafe archive paths. Builds and fixture tests do not verify macOS GUI state. Physical acceptance uses the evidence produced by the Aqua runner.
