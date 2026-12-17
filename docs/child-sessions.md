# Child sessions

Sessions may have children, which can create further children without a fixed nesting-depth limit. Parentage is immutable and independent of copied context, workspace, model selection, and execution authority.

## Create and discover

```sh
bcode session create "API implementation" --parent <parent-id> --child-id <retained-child-id> --cwd <absolute-checkout> --json
bcode session children <parent-id> --limit 32 --json
bcode session children <parent-id> --after <next-after-id> --limit 32 --json
bcode session activity <session-id> --children --limit 32 --json
```

Retain `--child-id` to reconcile an identical creation request after a lost response. Conflicting retries fail closed. Creating an ordinary child does not submit work, copy the parent's conversation, change permissions, or create a worktree.

Children remain independently openable at their session-ID-derived canonical paths in the parent's verified state location. Parent lifecycle actions do not implicitly cancel or delete descendants, except that a child delegated with `cancel_with_turn` is interrupted with its delegating turn (see [native delegation](native-delegation.md)). There is no adoption or reparenting operation.

Discovery uses bounded parent-local pages, not a full-tree replay or a global catalog scan. Follow `next_after`, including across sparse pages. `complete` and `issues` express discovery trust independently of pagination. Pending publication, missing or inconsistent child storage, and stale or damaged checkpoints are surfaced rather than treated as an empty tree.

For historical or damaged relationship projections, explicit maintenance is available:

```sh
bcode session reconcile-children <parent-id> --apply --yes --json
```

Maintenance requires exclusive verified ownership, preserves canonical history, and may scan the session location. Ordinary discovery, opening, and activity observation never invoke it automatically.

## Parent experience

Confirmed child publication creates a durable parent transcript card with a stable child identity and a verified title snapshot. Its link opens the child through normal session navigation, not an external browser. Publication intent is not presented as successful creation. Child transcripts are not copied into the parent; refresh does not append history.

### Session monitor

Press `Ctrl+G` in the composer or use `/monitor` to open or refocus the session monitor.
Press `Esc` to return to the composer without changing your draft. The monitor hides
unless you pin it with `p`. Press `p` again to unpin it.

The default **Activity** view groups sessions by status: **Attention**, **Running**,
**Queued**, **Failed**, **Settled**, **Idle**, and **Unavailable**. Only Idle and Unavailable start collapsed.
The list uses the available height. When it overflows, the scrollbar represents
the loaded, filtered list, not sessions that have yet to be discovered.
Rows show the session title first. Unavailable activity means the monitor lacks a
reliable observation, not that the session is idle.

| Key | Action while the monitor has focus |
| --- | --- |
| `n` | Jump to the next session needing attention. |
| `/` | Filter the list by text. |
| `f` | Cycle through quick filters. |
| `r` | Refresh the monitor. |
| `t` | Switch between Activity and Tree. |
| `Up` / `Down` | Move the selection. |
| `Right` | Toggle expansion in Tree. |
| `Enter` | Open the selected session. |
| `Left` | Open the attached session's parent, if available. |

Clicking a session row selects it and focuses the monitor without opening the session.
In **Tree**, click a branch's chevron to expand or collapse it. Collapsed branches
show known descendant activity as partial. Selection follows session identity across
refreshes. Child navigation preserves the parent's position. The footer shows the
current keybindings.

The inspector shows details such as the selected session's identity, parent,
observation age, and own-session evidence. Wide panels show it beside the list.
Narrow or short panels prioritize titles and statuses over secondary details.
Counts are not subtree totals. Stale observations, incomplete coverage, and
monitoring failures do not erase accepted evidence.

Hierarchy is explored incrementally, including loaded collapsed coordinators. Continuation cursors and incomplete coverage remain visible; a bounded resident view does not impose a limit on durable tree depth or size.

## Activity and authority

Running, queued, permission wait, input wait, idle, failed, interrupted, and unknown are normalized observations; multiple facts may coexist. Idle does not mean accepted or completed, and an idle coordinator can have active descendants. Assignment acceptance remains orchestration-owned.

**Settled** means the latest recorded turn completed with no newer pending work. It is not assignment acceptance. A later turn, queue entry, or request for input takes precedence. A released scheduler alone is neither evidence of failure nor proof of completion.

Own-session evidence counts do not claim subtree totals. A recorded outcome may remain available even when live counts are incomplete. Missing evidence, event gaps and unobserved descendants can still cause partial coverage; a degraded child does not invalidate healthy siblings. Activity pages are timestamped observations, not durable subscriptions or reconnect checkpoints. Monitoring installs no scheduler and acquires no execution authority.

## Activity watches

Portable clients can open a non-owning activity watch through `SessionApplication`.
A scope selects bounded activity queries and loaded direct-child windows; it does
not recursively subscribe to an entire descendant tree. Existing one-shot CLI
queries remain available.

The first delivery is a bounded snapshot. Later deliveries replace that scope's
state after semantic changes. Every delivery carries its watch identity, fresh
epoch, and contiguous subscription-local sequence. These are not canonical event
sequences or durable resume tokens. A reset explicitly invalidates the previous
view after observation gaps or skipped revisions. Query failures remain explicit;
unavailable activity is never inferred to be idle.

Healthy idle watches do not periodically query storage. Identical scopes share a
server projection. Scope changes close the old watch and open a new one; transport
loss requires a fresh watch and snapshot, not replay of mutations. Closing a watch
or disconnecting releases observation resources without cancelling execution.
Admission, candidate counts, replacement bytes, and pending delivery are bounded.
Large trees remain accessible through incremental windows.

## Persistence and compatibility

The child's canonical `ChildSessionCreated` request records immutable parentage. Parent `SessionChildLinked` intent and `SessionChildPublished` acknowledgment fence publication; `SessionChildrenReconciled` records explicit maintenance coverage. The parent-local relationship projection advances atomically with canonical event checkpoints. Session summaries and catalogs remain derived.

Session event schema 50 and writer epoch 14 protect this representation; historical classification and upgrade policy belong to session migration. IPC protocol 44 adds typed explicit reconciliation alongside creation, relationship pages, metadata, and activity operations. Portable session contracts contain no terminal layout or daemon implementation types.
