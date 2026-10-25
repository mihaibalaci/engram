# Diagrams

Mermaid sources. Each diagram is embedded inline in the section it explains, as the source minus
its front matter, and that section names the code it was drawn from. No rendered SVG or PNG is
kept: renders drift from their sources.

| Source | Shows | Embedded in |
|---|---|---|
| [`architecture.mmd`](architecture.mmd) | crates, process roles and external surfaces | README, Layout · DESIGN-PHASE1 §12 |
| [`snapshot-restore-lifecycle.mmd`](snapshot-restore-lifecycle.mmd) | capture through restore and undo | DESIGN §4.2 · DESIGN-PHASE1 §6 |
| [`blast-radius-tiers.mmd`](blast-radius-tiers.mmd) | the three blast-radius tiers | DESIGN §4.3 · DESIGN-PHASE1 §6 |
| [`schema-er.mmd`](schema-er.mmd) | the index schema at version 5 | DESIGN-PHASE1 §3 |
| [`restore-decision.mmd`](restore-decision.mmd) | which restore to run | USER-GUIDE §5 · DESIGN-PHASE1 §13 |
| [`codemap-views.mmd`](codemap-views.mmd) | where every number in the three views comes from | not embedded |
| [`undo-redo-sequence.mmd`](undo-redo-sequence.mmd) | restore, undo and redo, and the paths each touches | USER-GUIDE §6 |
| [`view-request-sequence.mmd`](view-request-sequence.mmd) | how one view request runs, under its budget | DESIGN-PHASE1 §13b |
| [`derivation-ledger-states.mmd`](derivation-ledger-states.mmd) | measured, absent, incomplete, and how each is shown | DESIGN-PHASE1 §13b |
| [`mcp-notice-loop.mmd`](mcp-notice-loop.mmd) | telling an agent the tree moved | USER-GUIDE §12 |
| [`scan-memo-fence.mmd`](scan-memo-fence.mmd) | the scan memo after an upgrade, and the full-pass fence | DESIGN-PHASE1 §13b · CASE-STUDIES 2 |
| [`engramd-startup.mmd`](engramd-startup.mmd) | what `engramd` does at start, in order | USER-GUIDE §0 · CASE-STUDIES 1 |
| [`ui-ssh-tunnel.mmd`](ui-ssh-tunnel.mmd) | reaching the loopback-only web UI over SSH | USER-GUIDE §11 |
| [`retention-gc.mmd`](retention-gc.mmd) | what one GC pass keeps and drops | USER-GUIDE §14 |
| [`graph-zoom-levels.mmd`](graph-zoom-levels.mmd) | Knowledge Graph levels and canvas zoom | USER-GUIDE §10 |
| [`deploy-incident-timeline.mmd`](deploy-incident-timeline.mmd) | case study 7 as a timeline | CASE-STUDIES 7 |

`view-request-sequence` draws the intended design. The review of `801bc5f` found places where the
code does not yet match it; see
[README, Known gaps in the views](../../README.md#known-gaps-in-the-views-review-of-801bc5f).
`derivation-ledger-states` draws what the code does today, except the `NotDerived` box, which is
marked "design only": no production path reaches it (G7 in
[README, Known gaps](../../README.md#known-gaps)).

To render one locally: `npx -y @mermaid-js/mermaid-cli -i <name>.mmd -o /tmp/<name>.svg`.
