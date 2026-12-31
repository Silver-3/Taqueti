---
name: subagents
description: Delegation via background subagents — when to hand off big reads, codebase/web search, and shell diagnostics instead of doing them inline. Use when facing whole-file reads, multi-file surveys, or builds/tests.
---

# Subagents

Subagents are child sessions launched with the `subagent` tool. They run in the background with fresh context (they cannot see your conversation), report back as background messages, and are permission-scoped — typically read-only or diagnostics-only. The parent owns every edit and every commit.

## Roster

Defined globally in `~/.config/opencode/agents/`:

| Agent | Use for | Permissions |
| --- | --- | --- |
| `summarise` | "Summarise these files/modules" — purpose, key types/functions, patterns | read / glob / grep |
| `locate` | Find definitions, usages, configs (file:line), or web sources (URLs) | read + web |
| `inspect` | Run and interpret commands: builds, tests, git/docker status, logs, processes | shell + read tools |

The harness also offers `general` and `explore` types for ad-hoc multi-step work.

## When to delegate

- **Big reads** — whole files, multi-file surveys, "how does area X work?" → `summarise` / `locate`, never inline reads. Read a file directly only for a small section, or when you need verbatim text for an edit.
- **Search** — definitions, usages, configuration, or web information → `locate`.
- **Shell work** — builds, test runs, git state, container/process checks → `inspect`.

## Prompting rules

- Every launch starts fresh: include all relevant paths, constraints, what you know, and what you already tried. Never assume the child saw anything.
- Ask for a concrete deliverable — a summary shape, a file:line list, a verdict with evidence — not "look into it".
- Launch independent tasks in parallel, ~3 at a time.
- To continue one specific child, pass its sessionID back to the tool.
- Never poll for results — background messages arrive on their own. Keep working on non-overlapping tasks meanwhile.

## Boundaries

- Children don't edit files (permission-denied by design). If a child proposes a fix, the parent applies it.
- `inspect` may run shell commands, but only for diagnostics and state reading — never for changes unless explicitly asked.
- A child's report is input: verify anything load-bearing before acting on it destructively.