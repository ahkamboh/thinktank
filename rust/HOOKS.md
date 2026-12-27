# Hooks: agents never forget thinktank

MCP instructions and rule files ask agents to use thinktank. Hooks make it automatic in Claude Code. They run as plain commands, read Claude Code's hook JSON on stdin, and fail open: on any error a hook prints nothing and exits 0, so it can never block a session.

## What each hook does

| Claude Code event | Command | Effect |
|---|---|---|
| `SessionStart` (startup, resume, clear, and after compaction) | `thinktank hook session-start` | Injects the project's resume as context, within `THINKTANK_HOOK_BUDGET` tokens (default 500). It holds self-audit flags, tasks in progress with progress and ETA, open approvals that aren't live yet, open asks, declined ideas, the live board, then the most important memories. The project is the cwd's folder name, with worktrees mapped to their repo. |
| `PreCompact` | `thinktank hook pre-compact` | A one-line reminder, shown to the user, to save new decisions, approvals, asks and progress before compaction. The context comes back through `SessionStart` after compaction. |
| `Stop` | `thinktank hook stop` | At most once every 30 minutes per session, and only if the session made no thinktank write in the last 15 minutes, it asks the agent once to record any new decision, approval, ask, status, progress or ETA. Claude Code's `stop_hook_active` flag prevents loops. |
| `UserPromptSubmit` (optional, `--with-prompt`) | `thinktank hook prompt` | On the first prompt of a session only, it adds the project's open items, up to 250 tokens. |

## Installing

```
thinktank setup --hooks              # adds the three hooks to ~/.claude/settings.json
thinktank setup --hooks --with-prompt
thinktank setup --hooks --dry-run    # shows the result, writes nothing
thinktank setup --remove-hooks       # takes thinktank's hooks out again
```

`setup` backs up `settings.json` first (`settings.json.bak-thinktank-<ms>`) and writes the new file atomically. It never rewrites the hooks the user already has: thinktank's entry is appended after them as text, and `--remove-hooks` cuts out only that text (and the event key, if thinktank's hook was the only thing in it). Running it twice changes nothing, and remove after install gives the file back byte for byte, whatever its formatting. This was tested on a copy of a real `settings.json` with 11 existing hook events.

Hooks touch every session, so install them deliberately.

## Other clients

- **Cursor:** v1's `thinktank setup --cursor` writes the auto-use rule (`.cursor/rules/thinktank-memory.mdc`). Cursor's hook system isn't wired here: I haven't verified that its session-start equivalent can inject context.
- **Codex:** v1's `setup --codex` writes the auto-use section into `~/.codex/AGENTS.md`. Codex has no lifecycle hooks to attach to.
- **Claude Desktop:** reads no rule files and has no hooks. The MCP server instructions, which every client gets during `initialize`, carry the same policy.

## Tests

- `hooks::tests::fit_keeps_budget`: the injected text never exceeds its token budget.
- `setup::tests::hooks_edit_keeps_other_hooks`: add, re-add and remove keep the user's hooks.
- On a copy of the 18k-memory store with the 895-row approval tracker imported, `session-start` used 462 of 500 tokens and 197 of 200.
