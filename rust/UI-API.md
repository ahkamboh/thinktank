# Read-only UI API (for the thinktank app)

The thinktank app is view only: it never writes. It talks to the daemon over the same socket as agents (`~/.thinktank/daemon.sock`, mode 0600, so only your user can connect; on Windows, 127.0.0.1 with the per-user token in `daemon.port`). Every message is one JSON object per line. The daemon does all the counting, sorting and paging, so the app only draws. This page is the contract agreed with the app session, with the three amendments noted.

## Connection

- The first line is `{"op":"hello","role":"ui","id":1}`, and the reply has `"role":"ui"`.
- A `ui` connection accepts only `ui.*` and `status`. Everything else, including `call`, `ident`, `warm` and `shutdown`, gets `{"id":n,"ok":false,"error":"read-only"}`. There is no write route: state changes only through the MCP tools agents use, with their identity recorded. This is tested in `parity/ui_test.py`, which also checks that the database is unchanged after the attempts.
- Requests carry `id`, and replies echo it as `{"id":n,"ok":true,"data":{...}}` or `{"id":n,"ok":false,"error":"..."}`.
- Lists are paged: `limit` at most 200, and `cursor` is the opaque `next_cursor` from the last reply. A reply is at most 256 KB.

## Requests

| Op | Args | Data |
|---|---|---|
| `ui.summary` | none | `working, needs, stuck, idle, done_today, planned_today, top [Task ≤3], projects [{project, live}], updated_ms` |
| `ui.projects` | none | `projects [ProjectTile], attention [Agent ≤8]` (needs, then stuck, then stalled) |
| `ui.room` | `project? (every session when left out), states, limit, cursor` | `project, counts, agents [Agent], idle_count, next [Task ≤6], next_cursor` |
| `ui.tasks` | `project?, limit, cursor` | `tasks [Task], total, next_cursor`, ordered late, then stalled, then soonest ETA |
| `ui.timeline` | `project?, from_ms, to_ms` | `lanes [{project, items [{id, title, kind, status, start_ms, eta_ms, done_ms, progress, old_eta_ms []} or {milestone, id, title, at_ms}]}]` |
| `ui.approvals` | `project?, area?, areas? [..], owner?, statuses? [..], per_status` | `flags {notlive, stuck, noowner, waiting {n, oldest_h}}, totals {status: n}, lanes {status: [DecisionMini]}, today {live, verified}` (with the same project, owner and area filters). `lanes` has one list per status in `statuses` (any decision status, for example `["live", "verified"]`), and defaults to suggested, approved, building and in_release. `areas` keeps items in any of those areas, for lanes and totals alike. |
| `ui.decision` | **`item`** (for example `"D12"`) | `decision {...DecisionMini, title, detail, evidence, source, kind, reason}, steps_done, events [{ts, kind, agent, text}], linked [DecisionMini]` |
| `ui.accounts` | none | `apps [{app, label, connected, live, sessions_today, events_today, last_seen_ms, per_hour [{h, by_project}]}]` |
| `ui.search` | `q, project?, limit, include_replaced?` | `memories [{id, kind, text, project, saved_by, saved_ms, seen}], decisions [DecisionMini], took_ms`. Replaced (superseded) decisions only with `include_replaced: true`. |
| `ui.captures` | `project?, status? (to_confirm by default, confirmed or dismissed), confidence? (high, medium, low, or a list), guess? [..], limit, cursor` | `captures [Capture], total, next_cursor`: decisions picked up from conversations, newest first. `total` counts every match of the filters, not just the page. |
| `ui.done` | `day? (YYYY-MM-DD, local; today by default), project?, area?, areas? [..]` | `day, projects [{project, items [{id, kind, short, title, status, area, owner, release, status_ms}]}], total`: decisions that went live or were verified, tasks done and asks answered that day |
| `ui.report` | `day?` | `day, generated_ms, late [DecisionMini], to_confirm [Capture], to_confirm_total, done {project: n}, done_prev {project: n}`: the daily report's data (`done_prev` is the day before) |

Shapes:
- **Agent:** `{session, parent, name, app, project, kind (session, sub-agent or app), state (working, needs, stuck or idle), progress, task, started_ms, eta_ms, eta_prev_ms, eta_reason, heartbeat_ms, stalled, helpers, from_project, step, step_ms, tool}`. `step` is the session's latest step from the step hook (one safe line, at most 80 characters) and `step_ms` when it happened; a step in the last 2 minutes makes the session working.
- **Task:** `{id, title, project, owner {session, name}, progress, started_ms, eta_ms, eta_prev_ms, eta_reason, last_progress_ms, late, stalled, status}`
- **DecisionMini:** `{id, short, title, status, owner, release, project, area, age_h, status_ms, flags [...], progress, eta_ms}`. `short` is cut to 40 characters and `title` to 80 (`ui.decision` gives the whole title). `status_ms` is when the item reached its current status, so for a live item it is the time it went live. `links` are `[{kind (mockup, file, url or commit), href, label}]`, `replaces` the decisions it replaced and `replaced_by` the one that replaced it. `reason` is the first 60 characters of why (waiting, parked, declined), `sha` the commit in `release`, and `area` the owning team.
- **Capture:** `{id, statement, quote (at most 200 characters), guess (approval, decline, rule, decision, peer or voice-record), confidence (high: the user's own yes or no to a proposal; medium: rules and decisions picked out of their words, and teammates' messages; low: voice call records), status, project, session, from, at_ms, may_replace, confirmed_as}`. Secrets, emails, phone numbers and account numbers are masked before a capture is stored.
- **ProjectTile:** `{project, total, working, needs, stuck, idle, done_today, planned_today, top_active [Agent ≤5], more_active, next}`

## Push stream

`{"op":"ui.subscribe","topics":["now","task","decision","audit","summary"],"id":n}` replies ok. After that the connection receives `{"push":"<type>","ts":ms,"project":p,"data":{...}}` lines:
- `now.session` (Agent), `now.gone` (`{session}`) and `now.step` (`{session, name, project, step, step_ms}`, the full session id, at most once every 2 s a session) under the `now` topic;
- `task.update` (Task) under `task`;
- `decision.status` (DecisionMini, plus `prev_status` when the status changed), `ask.update` (DecisionMini), `capture.new` and `capture.update` (Capture) under `decision`;
- `audit.flag` (`{item, flag}`) under `audit`;
- `summary` (`ui.summary` data, at most once a second, and only when it changed) under `summary`.

Every 250 ms the daemon reads what changed in the event log and on the board, including writes by other processes such as the Node edition. It keeps only the latest message per subject, so each subject gets at most 4 pushes a second.

## Amendments to the first proposal

1. `ui.decision` takes the item in `item`, because `id` is the request id on this socket.
2. **Stalled** means no tool call or progress for `tt_meta.ui_stalled_secs`, default 300 s rather than 90 s, because agents often think or run builds for minutes. The thin client also keeps its link open, so presence doesn't depend on agents sending heartbeats.
3. **Tasks are items** (kind `task`) in the same table as decisions and asks. `brain_post` status with title, progress and ETA creates or updates the session's current task, and `item_update` updates any item, so the timeline and history come from the event log.

## Measured (parity/ui_test.py, parity/load_test.py)

On a copy of the 18k-memory store with the 895-row approval tracker imported:
- cold ops: `ui.summary` 6 ms, `ui.approvals` 6 ms, `ui.timeline` 4 ms, `ui.decision` 1 ms;
- `ui.search` 103 ms, including the query embedding;
- push from an agent's change to the UI in about 100 ms.

With 500 simulated agents posting every 10 s:
- push latency p50 141 ms, p95 259 ms;
- board queries 4 to 14 ms;
- see BENCH.md for memory and CPU.
