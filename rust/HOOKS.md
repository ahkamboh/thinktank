# Hooks: agents never forget thinktank

MCP instructions and rule files ask agents to use thinktank. Hooks make it automatic in Claude Code. They run as plain commands, read Claude Code's hook JSON on stdin, and fail open: on any error a hook prints nothing and exits 0, so it can never block a session.

## What each hook does

| Claude Code event | Command | Effect |
|---|---|---|
| `SessionStart` (startup, resume, clear, and after compaction) | `thinktank hook session-start` | Injects the project's resume as context, within `THINKTANK_HOOK_BUDGET` tokens (default 500). It holds self-audit flags, decisions waiting to be confirmed, tasks in progress with progress and ETA, open approvals that aren't live yet, open asks, declined ideas, the live board, then the most important memories. The project is the cwd's folder name, with worktrees mapped to their repo. |
| `PreCompact` | `thinktank hook pre-compact` | A one-line reminder, shown to the user, to save new decisions, approvals, asks and progress before compaction. The context comes back through `SessionStart` after compaction. |
| `Stop` | `thinktank hook stop` | Auto-capture: hands the turn's transcript to the running daemon and returns (it waits at most 150 ms and never starts a daemon). The daemon reads the new lines in the background and queues decisions nobody saved (see below). If the session leaves open items with no owner or captures to confirm, the hook shows the user a short warning with the list, once per change. It never blocks and never asks the agent for another turn. |
| `PostToolUse` (optional, `--with-steps`) | `thinktank hook step` | After every tool call, tells the running daemon what the session just did, in one line of at most 80 characters, for the live board: a command's own description, "Reading main.rs" or "Editing settings.json" (the file name only), "Searching", "Reading the web", a helper agent's description, plain words for the session tools ("Messaging another session", "Updating its task list", "Wrapping up", "Saving to thinktank" or "Reading thinktank", "Loading tools", "Using a skill", "Managing sessions"), or "server: tool" for other MCP tools. Never command text, file contents, prompts or URLs, and the line goes through the secret redactor and the capture scrubber. It never starts a daemon, gives up after 50 ms, prints nothing and exits 0, so a tool call carries on as if it weren't there. It costs about 14 ms a call (mostly starting the process). Steps stay in the daemon's memory; presence is written at most once a minute a session. |
| `UserPromptSubmit` (optional, `--with-prompt`) | `thinktank hook prompt` | On the first prompt of a session only, it adds the project's open items, up to 250 tokens. |

## Auto-capture

At the end of each turn the daemon reads only the transcript lines it hasn't seen (it keeps a byte offset per transcript; the first time, only the turn that just ended). It looks for:

- the user's answer to something the assistant asked: a "yes", "go ahead" or "no, because ..." (or a yes with a little more said, as long as it doesn't hedge), or a click on one of the buttons the assistant offered. The question is the wrap-up ask or AskUserQuestion if there was one, else the proposal in the assistant's last message. A scan also reads back up to 512 KB before its new lines, so a reply at the start of a turn finds the question that ended the turn before;
- the user's own rules and decisions: "from now on", "never", "always", "rule", "we decided", at most two from one message;
- decisions teammates relay between sessions (the host's relayed messages), at most two per message;
- decision sentences inside a voice call record (a `<VoiceCallRecord>` block), at most two per record.

Only the user's own words approve or set a rule, including what they say on a voice call. A relayed message is always `peer`, never an approval, and a voice call record is `voice-record` with low confidence. Each capture carries a confidence: high for the user's own yes or no to a proposal, medium for rules and decisions picked out of their words and for teammates' messages, low for voice call records. Tool results, file contents and other background blocks (system notes, task notices, hook output) are never a source.

Before anything is stored, the statement and the quote go through the shared secret redactor, then a second pass for captures that masks emails, phone numbers, card numbers (Luhn-checked), IBANs, account-like ids, long digit runs, long hex or base64 strings and "password is ..." values. Quotes are cut to 200 characters.

Each find is embedded with the search model. If it is close to a decision or memory that is already stored (cosine 0.85 or more), it is skipped, and if it says again what an earlier capture said (0.80 or more; 0.95 for approvals, whose questions can read alike) it merges into that capture. If it is related to an existing decision (0.6 to 0.85), it is queued with "may replace D12". Everything else becomes a capture, `C<n>` with status `to_confirm`, holding the statement, the redacted quote, who said it, the session and the time. Nothing leaves the machine: there is no API call, only local rules and the embedding model.

Captures show in `memory_resume` under "To confirm", in `item_list {kind: capture}`, in the UI's `ui.captures`, and in the daily report. To confirm one, call `decision_suggest {from_capture: "C7"}`: its words become the decision (approved, or declined for a decline) and the capture points at it. To drop one, call `item_update {id: "C7", status: "dismissed"}`.

`thinktank capture rescore [--dry-run]` re-applies these rules to the to-confirm queue: captures that are already a decision or repeat an earlier one, and rules past the second from one message, are dismissed with a reason. Nothing is deleted. Decisions the tracker importer wrote get their embeddings in the background (or with `thinktank backfill --items`), so these checks see them too.

`thinktank capture off` turns auto-capture and the warning off, and the Stop hook then does nothing. `thinktank capture on` turns it back on, and `thinktank capture` shows the state.

## Report

`thinktank report` prints a report on demand: approved decisions not live past their ETA (or 48 hours with no ETA), the to-confirm queue, and what reached its goal yesterday and today, per project. `--json` gives the counts and the text, and `--write` also saves it as `reports/<day>.md` next to the database and logs a `report.daily` event. The UI shows the same data live through `ui.report`. Nothing runs on a schedule.

## Installing

```
thinktank setup --hooks              # adds the three hooks to ~/.claude/settings.json
thinktank setup --hooks --with-prompt
thinktank setup --hooks --with-steps # also the PostToolUse step hook for the live board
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
- `setup::tests::hooks_edit_keeps_other_hooks` and `hooks_never_rerender_user_groups`: add, re-add and remove keep the user's hooks byte for byte.
- `capture::tests`: approvals, rules and relayed decisions are found in a synthetic transcript; who can approve (a dictated voice line can, a relayed "yes", a background block, a tool result and a voice call record can't); every kind of secret and personal detail is masked while dates and item ids stay; the warning text.
- `parity/e2e_capture.py` (on a scratch database and a synthetic transcript): the Stop hook answers in under 300 ms and never blocks; approval, rule, relayed and voice-record captures are queued, an already-saved decision is skipped, and background blocks and tool results are ignored; secrets, emails and phone numbers are masked; re-runs add nothing; a near-duplicate is skipped and a decline queued; confirm, decline and dismiss; the warning shows once per change; replaces, team, links, waiting and the release sha rule; the done feed and the report; capture off; no secret stored.
- On a copy of the 18k-memory store with the 895-row approval tracker imported, `session-start` used 462 of 500 tokens and 197 of 200.
