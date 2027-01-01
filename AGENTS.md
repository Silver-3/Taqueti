# AGENTS.md

Instructions for AI coding agents working on Taqueti.

## Start here

Read this file first. New work starts fresh from here — don't redo existing work.
Use the routing table to pull in the right `docs/` file before touching an area.

## Routing table

| Area | Read first |
| --- | --- |
| Roadmap, phases, milestones | `PLAN.md` |
| User-facing features and setup | `README.md` |
| Architecture and stack decisions | `docs/architecture.md` — decided in Phase 0; change decisions there first |
| Real-server smoke runs, expected log noise | `docs/smoke-tests.md` — record findings here, never identifiers |
| How Element does X (parity reference) | `reference/` — element-web clone, git-ignored |

New reference material goes in `docs/`, not in this file. Add a row here when a new `docs/` file matters for an area.

## Workflow

- Commit after every change. One fix/feature → build, test, commit → next.
- Multiple tasks: do the first, commit, then the second.
- Never batch unrelated changes; never leave a finished change uncommitted.
- Each commit leaves the tree buildable with green tests.

## Build & test

- Zero warnings: `cargo build` and `cargo build --release` must stay warning-free.
- Run `cargo test` before finishing any change and keep it green.
- Add unit tests for new logic.
- CI also gates on `cargo fmt --all --check` (plus `taqueti-ui`'s manifest) and `cargo clippy --workspace --all-targets -- -D warnings` (plus `taqueti-ui` on wasm32) — run all four before committing.
- Live smoke tests: `cargo test -- --ignored --nocapture`.

## Docs

- `PLAN.md` is a checklist: only tick the `[x]` boxes as work ships — never rewrite its bullets, append notes, or restructure it. Implementation detail goes in `docs/`.
- Keep the docs current when you change behavior, add endpoints, or make decisions future agents would need to know — this file for the core rules, the relevant `docs/` file for the detail — and auto-commit those doc updates as part of the change.
- Keep AGENTS.md thin: new reference material goes in `docs/`, not here.
- Keep `README.md` current — it's the user-facing face (features, setup). Update it in the same commit whenever user-visible behavior changes.

## Commits

Gitmoji style: `<emoji> [scope?][:?] <brief message>` + optional short body.
Emoji + imperative mood, under ~60 chars. Priority when several apply: 💥 breaking > ✨ features > 🐛 fixes > ♻️ refactors.
Add a `Co-Authored-By: Qwen4` trailer (no email) for AI-assisted changes.
Full list: https://gitmoji.dev/api/gitmojis

## Reading & delegation

- Always run the `general` subagent alongside the main agent: they work concurrently, so keep it busy whenever possible while the main agent works its own task — never idle waiting on a report.
- Keep at least one subagent running whenever you can — even if there is no urgent task for it: have it plan the next agent's work, scout the next phase's reference code, or pre-research an upcoming decision. When one finishes, launch the next before returning to your own task.
- `general` writes to files only when the main agent isn't touching anything in that area; otherwise it reports the changes that should be made and the main agent applies them.
- Use the specialists for their jobs: `summarise` to read/report whole files and multi-file surveys, `locate` to find definitions/usages, `explore` for broad read-only searches, `inspect` for shell diagnostics (builds, tests, git state). Read a file directly only for a small section or when you need verbatim text for an edit.
- Launch independent reads in parallel, ~3 at a time.
- Confirm images visually — you have vision.

## Comments

Comments explain why, not what or when. Code reads as if it was written that way from the start: no history ("ported from v1", "used to", "no longer", "formerly"), no decision logs or dates ("(decided 2026-12-24)"), no version lineage ("v1's X", "like v1").

- Drop comments that paraphrase the code they sit on; keep the ones that capture non-obvious constraints — site markup quirks, protocol details, placeholder traps, warnings about what breaks if a choice changes.
- Config section markers (`# -- search`) are fine for grouping fields; version tags on them (`(v1 SEARCH)`) are not.
- When historical framing wraps useful information, rewrite the comment to state the current behaviour only — never lose the useful part with it.