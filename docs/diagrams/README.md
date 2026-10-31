# Diagrams

Mermaid sources. Each diagram is embedded inline in the section it explains, as the source minus
its front matter, and that section names the code it was drawn from. No rendered SVG or PNG is
kept: renders drift from their sources.

| Source | Shows | Embedded in |
|---|---|---|
| [`architecture.mmd`](architecture.mmd) | all twelve crates, process roles, external surfaces, and the optional server tier with the one boundary crossing, labelled metadata only | README, Layout · DESIGN-PHASE1 §12 |
| [`snapshot-restore-lifecycle.mmd`](snapshot-restore-lifecycle.mmd) | capture through restore and undo | DESIGN §4.2 · DESIGN-PHASE1 §6 |
| [`blast-radius-tiers.mmd`](blast-radius-tiers.mmd) | the three blast-radius tiers | DESIGN §4.3 · DESIGN-PHASE1 §6 |
| [`schema-er.mmd`](schema-er.mmd) | the index schema at version 7, including the four sync tables and the `run` table | DESIGN-PHASE1 §3 |
| [`restore-decision.mmd`](restore-decision.mmd) | which restore to run, including a run and `engram rewind` | USER-GUIDE §5 · DESIGN-PHASE1 §13 |
| [`codemap-views.mmd`](codemap-views.mmd) | where every number in the three views comes from | not embedded |
| [`undo-redo-sequence.mmd`](undo-redo-sequence.mmd) | restore, undo and redo, and the paths each touches | USER-GUIDE §6 |
| [`view-request-sequence.mmd`](view-request-sequence.mmd) | how one view request runs, under its budget | DESIGN-PHASE1 §13b |
| [`derivation-ledger-states.mmd`](derivation-ledger-states.mmd) | measured, absent, incomplete, and how each is shown | DESIGN-PHASE1 §13b |
| [`mcp-notice-loop.mmd`](mcp-notice-loop.mmd) | telling an agent the tree moved | USER-GUIDE §12 |
| [`scan-memo-fence.mmd`](scan-memo-fence.mmd) | the scan memo after an upgrade, and the full-pass fence | DESIGN-PHASE1 §13b · CASE-STUDIES 2 |
| [`engramd-startup.mmd`](engramd-startup.mmd) | what `engramd` does at start, in order (migrations up to schema version 7) | USER-GUIDE §0 · CASE-STUDIES 1 |
| [`ui-ssh-tunnel.mmd`](ui-ssh-tunnel.mmd) | reaching the loopback-only web UI over SSH | USER-GUIDE §11 |
| [`retention-gc.mmd`](retention-gc.mmd) | what one GC pass keeps and drops | USER-GUIDE §14 |
| [`graph-zoom-levels.mmd`](graph-zoom-levels.mmd) | Knowledge Graph levels and canvas zoom | USER-GUIDE §10 |
| [`deploy-incident-timeline.mmd`](deploy-incident-timeline.mmd) | case study 7 as a timeline | CASE-STUDIES 7 |
| [`install-modes.mmd`](install-modes.mmd) | the three install modes (`local`, `client`, `server`) and what crosses the machine boundary | README, Install modes |
| [`run-attribution.mmd`](run-attribution.mmd) | how `engram run` decides which changes belong to a run: the two scans, the overlap window, contested paths, and where adapter prompts link in | USER-GUIDE §20 · DESIGN-PHASE1 §13d |
| [`rewind-flow.mmd`](rewind-flow.mmd) | `engram rewind` from the session list to the result: plan, confirmation, the conversation fork and the code restore, and the failure exits | USER-GUIDE §21 · DESIGN-PHASE1 §13d |
| [`central-tier.mmd`](central-tier.mmd) | the centralized tier: the laptop's outbox and sync thread, `engram-server`, Postgres, the identity providers, browsers, and the trust boundaries | README, The centralized tier · DESIGN-PHASE1 §13c |

Every diagram draws what the code on `main` does, except `run-attribution` and `rewind-flow`, which were drawn from the code on the branch `feature/run-rewind` (not merged when they were written). The review fixes redrew
six of them: `restore-decision` (an intent with no recorded paths is refused, G5),
`mcp-notice-loop` (an agent's own MCP restore records no notice, G6), `view-request-sequence` (a
parameter with no effect is refused, M4, and a late response is dropped by the UI, M6),
`derivation-ledger-states` (counts from a partial read are labelled lower bounds, and
`NotDerived` is the gate for values that are not counts, G7), `graph-zoom-levels` (the edge cap is
reported, H2) and `codemap-views` (the open ledger gaps are now L1 and L2).

To render one locally: `npx -y @mermaid-js/mermaid-cli -i <name>.mmd -o /tmp/<name>.svg`.
`architecture.mmd` was read for the `engram run` / `engram rewind` work. It names the CLI only as a thin JSON-RPC
client and no command, so only the schema version in the index node (v6 to v7) changed there and in `central-tier.mmd`.
