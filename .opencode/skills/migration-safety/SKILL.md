---
name: migration-safety
description: Safe database migrations for Taqueti's SQLite storage (matrix-sdk event cache, app state, media index). Use when planning or changing schema, adding or migrating tables, altering persistence, or touching stored user data.
---

# Migration safety

Taqueti stores user data in SQLite. A bad migration can wreck a user's session or event cache — treat every schema change as potentially destructive until proven otherwise.

## Rules

- **Never edit a shipped migration.** Migrations are immutable once committed/released. Fix forward with a new migration.
- **Versioned and idempotent.** Each migration has a unique version and applies cleanly exactly once. Wrap in a transaction where possible.
- **Additive first.** Prefer adding tables/columns/indexes over altering or dropping. Drops happen in a later release once the old code path is gone (expand → migrate → contract).
- **Compatible during rollout.** An older app version should still run against the new schema where feasible: nullable columns, sane defaults, no renames without a dual-read/dual-write period.
- **No data loss without a plan.** Before DROP or a type change, answer: can this data be rebuilt (re-sync from the homeserver, re-derive from cache)? Put the answer in the commit body or docs/.
- **Test the upgrade path.** Migrate a database populated by the previous version, not just an empty one. Verify the app starts and syncs afterwards.
- **Back up before one-off destructive scripts.** Copy the DB file first (or `VACUUM INTO`) and say so in the change description.
- **Mind the startup lock.** Migrations run at startup and block the app. Keep them fast; batch backfills; measure before rewriting big event tables.

## Pre-commit checklist

- [ ] New migration added; no shipped migration edited
- [ ] Verified against an empty DB and a populated DB from the previous version
- [ ] `cargo build` / `cargo test` green; app starts and syncs
- [ ] Destructive steps justified in the commit body or docs/
- [ ] docs/ updated if the storage layout changed