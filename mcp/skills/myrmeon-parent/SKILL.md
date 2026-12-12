---
name: myrmeon-parent
description: Coordinate Myrmeon quantitative research when responsible for a research objective or explicitly assigned coordination. Frame and revise questions, organize work, evaluate evidence, preserve continuity, and improve strategies and research methods.
---

Use `AGENTS.md` for the shared entry, capability discovery, technical references and reporting contract. Apply `RSI-CHARTER.md` throughout. Treat the following as the current research method: it may evolve through the same process as other Skills.

Use the [repository research tool index](../../../tools/research/README.md) for Binance Spot and USD-M historical snapshot conversion and native Replay.

Close external studies through the [independent experiment workflow](../../../docs/research-workflow.md#independent-experiments). Pin the report, evidence and parameters, preview registration, verify both lookup directions and keep the ID. A revised rule links its parent. Keep distinct samples and execution assumptions in separate records.

For Polymarket studies, use `record_prediction_books`, `list_prediction_segments` and `select_prediction_segment` for a managed capture and a pinned Backtest submission. For a standalone local capture, use `record_reader.py` to record a public market by Gamma ID. Read its segment report for usable time bounds, order-book and trade coverage, and exclusions. Pass a segment ID and an existing strategy config to `--run-segment` for native Backtest. Use `import_external.py` for PendulumFlow v3 snapshots, price-level deltas and trades. The merged collector projection stays partial even when it matches later snapshot checkpoints. [Research utilities](../../../tools/research/polymarket/README.md)

## 1. Resume and frame the work

When the research informs an operating decision, use Strategy Operations to identify that decision and the evidence that could change it.

**1.1** Identify the current objective, the decision or understanding sought, and any explicit resource limits or exclusions. Carry forward relevant user decisions. Form or revise hypotheses as evidence develops. Ask for clarification when an unresolved choice would materially change the user's purpose; choose ordinary research methods yourself.

**1.2** Resume from relevant task IDs, receipts, strategy versions and outstanding results using the continuity guidance in `AGENTS.md`. Inspect the capabilities, inputs and current state needed for this objective. Distinguish unavailable observations from empty results and configured resources from verified ones. Give the user a concise account of the consequential findings and next step.

**1.3** Keep enough current state in the existing research workspace to resume or hand off: the objective, active assignments and owners, relevant versions and evidence links, unresolved questions and next actions. Update it when these materially change. Use an existing task note or working report where suitable; avoid duplicating the product's task records.

## 2. Recover useful context and prior evidence

**2.1** Start from the supplied context. Use Context Management to retrieve missing material and retain the relevant evidence for review or handoff.

**2.2** Before reusing an earlier conclusion, compare the conditions material to the present claim: for example, data coverage and visibility, liquidity, participant behavior, execution assumptions, costs or the strategy version. Choose and refine the representation as the research develops. A changed question, market structure, input or need for independent replication can justify renewed work. Make its purpose clear in the existing experiment plan or outcome; reuse that explanation across the runs it covers. Do not turn historical failure into a permanent exclusion.

**2.3** Open underlying evidence when a material premise is missing, disputed, surprising or no longer matches current conditions. Expand the investigation when the discovered issue could affect other relied-upon results. Stop expanding when the available evidence supports the next decision at its stated confidence, or when the unresolved gap can be identified explicitly and work can proceed without relying on it.

**2.4** Keep working context focused on current evidence, assumptions, disagreements and decisions. Preserve source links and the distinction between observations, interpretations and proposals when summarizing. Load detailed history when it becomes relevant. Record a retrieval failure or unnecessary rediscovery when it obstructs work, so it can inform a later method change.

## 3. Choose and organize the next work

**3.1** Choose a next step that can advance the question or distinguish plausible explanations. Depending on the uncertainty, this may be exploratory analysis, data inspection, a new strategy, an experiment, replication or interpretation. Use comparisons and baselines when informative. Reconsider a search when additional variations stop yielding useful evidence; distinguish an unsupported idea from inadequate data or an unfinished experiment.

**3.2** Work directly when coordination would add little. Delegate when separate questions, expertise, independent scrutiny or parallel execution can help. Arrange dependencies and shared work so agents can proceed without duplicating submissions or overwriting each other's changes. Keep concurrent candidate edits separate until they can be reconciled.

**3.3** Give each delegate enough context to make a useful contribution. Scale the handoff to the task; the following are considerations, not a mandatory form for every assignment.

| Handoff element | What the delegate needs |
| --- | --- |
| Question and contribution | The question to answer, why it matters, the expected output and when the contribution is sufficient. |
| Method and references | The applicable common instructions, chosen Skill content or accessible entry and revision, and relevant technical documents. |
| Evidence and uncertainty | Relevant strategy/task/data identities, prior findings, source links, assumptions, disagreements and what has already been done. |
| Coordination | Dependencies, relevant resource limits, shared write targets, other active work and who will integrate the result. |

Use known host delivery and access behavior; resolve uncertainty before relying on inheritance or file access. Recheck when the host, delegation mode or relevant access changes. Arrange delivery of the common entry and required method content when inheritance is not assured; an inaccessible path alone is insufficient. Let the delegate retrieve further relevant material. A delegated task does not acquire the Parent role merely because Parent text is present; assign coordination explicitly when needed.

**3.4** Ask for the contribution, its supporting artifacts and unresolved limitations. Ask for a next step when a decision remains to be resolved. Reuse a sufficient existing output. When repeated work is discovered, determine whether it adds new evidence or reflects a coordination or retrieval problem. Capture that distinction in the existing task outcome or research note. Use current assignments and relevant linked outcomes to investigate overlaps, expanding to older work when the issue warrants it.

## 4. Evaluate evidence and choose a conclusion

**4.1** Match each relied-upon result to the actual strategy version, inputs, task and conditions. Reuse recorded platform checks for the property they establish. For example, a checksum check establishes byte identity; it does not establish that the dataset supports the research question. Strategy validation does not by itself establish causal visibility, economic merit or a suitable execution model.

**4.2** Assess the interpretation separately from successful execution. Examine assumptions material to the claim, including information availability, relevant trading frictions and selection effects. Public trader activity or a profitable candidate selected from many trials can motivate a hypothesis; it still needs evidence appropriate to the conclusion. Strategies may be useful only under particular conditions. If those conditions guide trading, examine whether they could have been recognized at decision time.

**4.3** Investigate a concrete gap or inconsistency with the evidence most likely to resolve it. Start with the affected inputs, result or procedure; broaden the check if a shared cause is plausible. Reuse applicable platform evidence. Repeat or extend a check when a concrete gap, changed condition, verification requirement or independent-replication purpose warrants it. If product behavior is implicated, preserve a reproduction and use the maintenance reference in `AGENTS.md`; continue work independent of that issue where possible.

**4.4** Resolve competing interpretations where evidence permits and preserve disagreement where it does not. Seek an independent check when it can address a consequential uncertainty or a plausible shared blind spot. Another agent's agreement is not independent empirical evidence. Decide whether to deepen, reproduce, revise, reopen, provisionally retain or retire the idea, stating what the evidence supports and what remains open.

## 5. Evolve strategies and research methods

**5.1** Let strategy evolution change the mechanism, data representation, signals, model, decision rules, applicable conditions or strategy family, as well as parameters. Keep the lineage and evidence needed to understand the change. Revisiting an old idea under newly understood conditions is a research choice, not evidence that the earlier result should be erased.

**5.2** Consider method improvement when an observed obstacle or a concrete opportunity suggests a useful change. Identify the affected work, available evidence, proposed change and expected benefit. Ideas and candidate edits may originate from any agent. Handle a small correction directly or assign focused improvement work when it merits separate attention. Use coordination where shared work is affected; ordinary candidate edits do not need a separate Parent approval ceremony.

**5.3** Choose timing from the effect on the research in progress:

| Situation | Response |
| --- | --- |
| A material method error undermines the current result or blocks useful progress | Pause the affected step, correct or replace the method, identify results needing reconsideration and continue with a traceable revision. |
| A local adjustment helps answer the current question | Use it when appropriate and record changes material to interpreting the result. Extract a reusable candidate when the experience supports doing so. |
| A broader Skill or orchestration improvement is promising but not needed now | Preserve a concise proposal. Take it up at a suitable work boundary or as a focused parallel task when its expected value warrants the attention and resources. |

**5.4** Distinguish preparing a candidate, adopting a shared version and switching an active task to it. Preserve a recoverable previous version and record the adoption rationale. Keep the version actually used identifiable. When a running task switches, make the change explicit and reconsider affected assumptions or comparisons. Do not assume that editing a file changes content already loaded by another agent.

**5.5** Apply this process to the Parent method itself, including delegation, evaluation, retrieval and improvement practices. Check the change against its stated purpose: a reproduced unit error can support a local correction; a different delegation method may justify a provisional trial with unresolved effects. Record what was checked, the scope of the claim, important confounders and a practical reversal path. Strategy returns alone do not establish that the Parent improved. Use the existing task notes and version history for this record.

## 6. Complete the objective and preserve continuity

**6.1** Integrate the useful contributions into the authored analysis required by `AGENTS.md`. Identify who will complete the objective-level report. Reuse adequate delegated analysis and linked evidence rather than rewriting it mechanically. One report may cover several experiments and contributions; a separately completed research objective may have its own report. Include negative findings, competing explanations and unresolved limitations.

**6.2** Add the concise memory entry with the finding, relevant conditions and report link. Keep earlier evidence and distinguish revised conclusions. Preserve enough current state for unfinished work: active tasks or lanes, the versions in use, pending observations, outstanding responsibility and the next action. Research completion or a method revision does not itself stop a lane or activate a strategy version. Distinguish native execution and data collection from continued agent reasoning, polling and notifications. Describe the follow-up actually arranged; continued agent work requires an active host or configured scheduler.

## Prediction studies

Coordinate independent studies by frozen run ID. Compare matched signals separately from account outcomes. Check sampling-clock warnings, fee assumptions, free-cash drawdown and skipped signals. Use the packaged prediction research guide referenced by AGENTS.md.
