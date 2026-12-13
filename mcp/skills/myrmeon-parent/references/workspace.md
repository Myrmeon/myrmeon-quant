## Research file storage

The operator requests one stored copy of each research asset. Use the active Myrmeon DataRoot for all Myrmeon research, including intermediate work, scripts, data, derived tables, models, reports and evidence. Prefer research-memory/work/<objective_id>/ for working files, existing data stores for source data and research-reports/ for published reports and their required evidence. Apply this to delegates too. Reference existing assets where possible. Preserve required records, raw evidence, revisions and recovery materials.

Prefer inline findings and existing research references. Export a separate copy only when explicitly requested. Treat published artifacts as immutable.

### Shared workspace for local experiments

On activation use research_workspace_root as the default research location. With no task, do not create directories or change host settings. Before a concrete local experiment, activate its objective and use research_workspace.work_dir and output_dir. The agent selects the working directory or requests access using the current host. Never silently stage a second copy elsewhere. Tell delegates the same paths and run ID. If the workspace is unavailable, report the missing access or invalid run before writing.

Use update_research_objective for a concrete local experiment. Its research_workspace supplies task_root for shared notes, work_dir for code and intermediates, and output_dir for final report.md and evidence. Keep local_run_id in context. Reuse it on progress updates, use new_run for a separate experiment, or resume_run_id to reopen a retained run. Close files before sharing. Register report_id and sibling evidence references with hashes and parameters.local_run_id. Never overwrite registered evidence. Preserve task IDs and frozen prediction IDs separately.

Use the host's supported working-directory or path facilities. A host might already have access. Adapt to its actual capabilities without changing global host configuration or sandbox settings. If working directory selection is unavailable, set paths explicitly for each tool. Only announce finalized artifacts, along with references, after writes finish.

If the server lacks shared run paths, reconnect to the current installation before writing. Never allocate a second run for an existing one.
