# Goals, schedules and background work

Choose by who owns the work and when it should run.

| Request | Entry and result to check |
| --- | --- |
| Keep working toward a condition in this session | `/goal <condition>` sets a session Goal. `/goal` shows status. `/goal clear` removes it. |
| Manage a personal task across runs | Use the native **Scheduled** task center. Check its project or session, time zone, next trigger and run history. |
| Run as my personal Bot | Use the Bot's **Routines** tab. Its workspace, skills and permissions apply. |
| Ask a shared Bot to repeat work | In a Bot DM, send `/schedule` followed by the task and timing. In a channel, select the Bot with @ first, then write `/schedule` and the request. Check the receipt and **Schedules** in that conversation. |
| Enqueue a session prompt | `CronCreate` takes `prompt` and a five-field `cron` in the host's local time. Compare the user's time zone first. By default `recurring` is true and `durable` is false. For one run set `recurring: false`. Use `CronList` and `CronDelete` for existing jobs. |
| Wake this main interaction later | `ScheduleWakeup` requires a host wakeup queue. |
| Run a reusable procedure | Use the available Workflow tools and `workflow-authoring` skill. |
| Delegate independent work | Use the [agent](agents.md) or [Bot](bots.md) task service and its returned ID. |

Goals track a completion condition, with a limit of 4,000 UTF-16 code units.
Interactive setup can require workspace trust and may be blocked by hook
policy. Check the current Goal and pause reason before continuing. Clearing
the Goal does not cancel a separate job.

For chat schedules, check the time zone, next run, last run and any pause
reason. The available edit, pause, resume and cancellation actions depend
on the caller's rights. Reuse the original job and run IDs after a disconnect.
A saved schedule can still miss a run while the host is unavailable. A
running job can be waiting for approval. Check the final receipt.

## Where to look for missing work

- Desktop tracks controller scopes in `userData/scheduled-scopes.json`.
  Task definitions live in `<controller-cwd>/{{config_dir}}/scheduled_tasks.json`.
  Mobile resolves its own controller and guest paths.
- Durable session Cron uses
  `<session-cwd>/{{config_dir}}/session-cron/scheduled_tasks.json`.
  Session-only jobs stay in memory. An empty project may have neither file.
- For tasks without a selected Project or session, use the resolved brand
  workspace root (default `~/{{config_dir}}-workspaces`). The task directory
  is `cron/<sha256(taskId)>/`, with `memory.md` and
  `runs/<date>/<title>-<runId>/`. Each run puts intermediate files in
  `work/` and deliverables in `outputs/`. Selected project or session tasks
  keep their authorized cwd.

Check Harness `crates/command-api/src/builtins/goal.rs`, `crates/tools/cron`,
`crates/cron`, `crates/workflow` and product `docs/WORKSPACE_STORAGE.md`,
`apps/electron/src/main/{scheduled,scheduled-workspaces}.ts` and
`packages/teams/{ChatSchedulesDialog.tsx,messages.ts}`.
