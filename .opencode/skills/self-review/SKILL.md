---
name: self-review
description: Review your own work before committing — read the full diff, check scope, leftovers, secrets, docs, and green build/tests. Use before every git commit in this repo.
---

# Self-review before committing

Never commit work you haven't re-read as a diff. The review is part of the change, not a separate step.

## Procedure

1. **Read the whole diff.** `git diff`, and `git diff --staged` after `git add`. Read every hunk — don't trust memory of what you changed.
2. **Scope check.** The diff contains only what the task required. Revert unrelated edits, stray files, build artifacts (`target/`, `reference/`).
3. **No leftovers.** No commented-out code, no `dbg!`/debug `println!`, no unused imports or dependencies, no TODOs without context.
4. **Comments.** Per AGENTS.md: why, not what/when; no history, decision logs, dates, or version lineage.
5. **No secrets or personal paths.** No tokens, keys, credentials, or `/home/<user>`-style absolute paths in committed files.
6. **Verify fresh.** After the last edit: `cargo build` and `cargo build --release` warning-free, `cargo test` green (AGENTS.md).
7. **Docs in the same commit.** Behaviour change → `docs/` and `README.md` updated together (AGENTS.md).
8. **Commit message.** Gitmoji style, imperative, under ~60 chars, right emoji priority, `Co-Authored-By` trailer when AI-assisted.

## Abort signals

- A hunk you can't explain
- Tests "passing" only because they were skipped or ignored
- The diff touches files outside the task's area
- "I'll fix it in the next commit" — fix it now; every commit must leave the tree buildable and green