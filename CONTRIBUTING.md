# Contributing to kvalah

Thanks for helping! kvalah is a small, dependency-light project; please keep it that way.

## Setup

```bash
npm ci
npm test          # node:test, includes end-to-end runs against a mock model server
npm run check     # node --check on every source file
npm run desktop   # start the Electron app
```

Node.js 22+ is required. No build step: the app runs straight from the sources.

## Layout

| Path | What |
|---|---|
| `desktop.cjs`, `preload.cjs`, `updater.cjs` | Electron shell: window, menu, IPC, auto-update |
| `server.mjs` | local HTTP backend and the agent loop (runs as a separate Node process) |
| `providers.mjs` | Ollama and OpenAI-compatible clients |
| `toolcalls.mjs`, `agent-state.mjs`, `workflow.mjs` | tool-call parsing/repair, context compaction, inspect → plan → edit → verify contract |
| `patch.mjs`, `search.mjs`, `git.mjs`, `command-policy.mjs` | edits and diffs, code search, Git and checkpoints, command approval policy |
| `public/` | UI (plain HTML/CSS/JS) and `public/i18n/<lang>.json` dictionaries |
| `test/` | tests |
| `electron-builder.cjs`, `packaging/`, `bucket/`, `.github/workflows/` | packaging, signing, package managers, CI/release |

## Contribution licensing

These terms apply only to original contributions that you explicitly submit
for inclusion in Kvalah under these terms after their publication. They do
not change the terms of earlier contributions.

You retain ownership of your original contribution. By submitting a
contribution and affirming the contribution notice, you grant Enver Abdullaev
a perpetual, worldwide, non-exclusive, irrevocable, royalty-free license to
use, reproduce, modify, prepare derivative works from, distribute and
sublicense your contribution under any license, including proprietary and
commercial licenses.

You represent that you have authority to grant these permissions. If your
employer or another party owns relevant rights, obtain its authorization
before submitting. Identify included third-party material and its applicable
license. Do not submit third-party material under this grant unless you have
authority to do so; its existing license remains applicable.

Affirm the contribution notice in the pull request template, or include the
same affirmation with a patch submitted through another channel. Maintainers
must obtain that affirmation before accepting a new external contribution.
Submitting a contribution does not guarantee acceptance. See
[LICENSE](LICENSE) and [the licensing policy](docs/LICENSING.md).

## Pull requests

- One topic per PR; describe what changed and how you tested it (model + server if it is agent behaviour).
- `npm test` must pass. Add a test for bug fixes where practical.
- **UI strings** go into `public/i18n/en.json` *and every other locale* (the i18n test checks keys, placeholders and plural forms). If you cannot translate, copy the English text and say so in the PR.
- No new runtime dependencies without discussion; no network calls except to the user-configured model server and the update check.
- Changes to `.github/workflows/`, `electron-builder.cjs`, `packaging/` and `scripts/` affect signed releases and get extra review.
- Add a line to `CHANGELOG.md` under *Unreleased*.

## Reporting bugs

Use the issue templates. Include OS, kvalah version (Settings, bottom-left), the model server and the model, and the relevant part of `logs/desktop.log` from the data folder (Help → Data folder). Remove anything private first.
