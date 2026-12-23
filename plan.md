# Task Reminder Bot Implementation Plan

## Goal

Evolve the reminder-only bot into a task reminder bot. A task is the durable
unit of work; reminders notify its assignee, while task completion and reminder
snoozing are separate actions.

## Confirmed product decisions

- Replace `/remind`, `/show`, and `/cancel` with `/new`, `/tasks`, `/template`,
  `/reschedule`, and `/reoccur`. Keep `/start`. `/manage` becomes a
  private-chat-only user settings menu. Do not retain aliases for the old
  commands.
- A task has a description and may show the short name of its source template
  or recurring definition. Directly created tasks need no separate short name.
  The creation confirmation is a summary, not another task field.
- In a group, `/new` creates a task for that group, assigned to everyone or one
  group member. In a private chat, it creates a personal task. Group `/tasks`
  shows every task created in that group only; private `/tasks` aggregates the
  current user's personal tasks and tasks assigned to them across groups, with
  the group identified and no assignee label.
- `/new` starts with a choice that determines whether a reminder is enabled.
  A task made without a reminder has no scheduled reminder. Templates are
  scoped to the chat where they are managed. They contain a short name,
  description, optional default assignee, and optional suggested reminder
  settings. The user can choose a suggested setting or another time.
- Tasks are open or completed. Done (including a text reply of `OK`) completes
  the task. Completed tasks remain visible and can be reopened until cleanup.
  Snooze changes only the selected task's reminder; it does not complete the
  task. Snoozing starts a new reminder cycle. There is no separate reminder
  acknowledgment action.
- Reminder messages have Done and Snooze buttons. Snooze offers the user's
  predefined rescheduling settings and a custom time. `/reschedule` operates
  on a selected task's reminder only; it does not change task details or
  recurring-task definitions.
- After the due time, reminders retry five times at one-minute intervals, then
  use increasing delays up to 30 minutes (5, 10, 15, 20, then 30 minutes,
  repeating every 30 minutes) until Done, Snooze, or task completion.
- A recurring-task definition is separate from generated tasks. It stores the
  short name, description, recurrence settings, and assignee. `/reoccur`
  creates definitions by asking for those fields, then opens an edit menu for
  changing the short name, description, time specification, and assignee.
  Generated task instances behave like ordinary tasks and use the recurring
  definition's short name. Recurrence supports time-of-day daily, weekday
  weekly, day-of-month monthly, and day-and-month yearly rules. It is
  interpreted in the definition owner's time zone. The occurrence time is the
  task's scheduled time. At startup, skip missed instances and schedule the
  next future occurrence; prevent duplicate instances for an occurrence.
- Each user has a configurable IANA time zone, defaulting to UTC. Resolve
  entered absolute times in the creator's configured zone and save the zone
  with the task; retain the local-time description/rule as well as computed UTC
  instants. Use the assignee's zone for assigned-person reminders and their
  silent spans; use the creator's zone for group/everyone reminders. Render
  displayed times for the viewer. Keep recurring rules in local wall time and
  convert their next occurrence to UTC for scheduling. For daylight-saving
  gaps, advance to the next valid time; for repeated local times, choose the
  earlier occurrence.
- Silent time spans are weekly local-time ranges per user. Overnight ranges
  are anchored to their start weekday; overlapping ranges form a union.
  Delayed reminders are re-evaluated immediately when settings change and sent
  at the first instant outside all applicable spans.
- Completed tasks are deleted by the periodic cleanup at each user's
  configured local cleanup time, defaulting to 00:00. Group tasks use the
  creator's cleanup time and zone; private tasks use the owner's. The cleanup
  time is configurable in `/manage`.
- Migrate no existing data. Old presets, reminders, and other pre-task data
  are intentionally ignored when the new schema is introduced.
- Whitespace-only input cancels the active dialog. Descriptions are required
  and nonblank. Interactive prompts should offer Cancel where practical;
  invalid input should allow retry or cancellation. Custom values can be
  entered directly without first selecting a Custom menu button.

## Current implementation baseline

The app currently stores chat-scoped reminder presets, active reminders, and
seen participants. It supports `/remind`, `/manage`, `/show`, and `/cancel`,
relative minute/hour/day durations, group or private reminder delivery,
acknowledgment, and a periodic reminder scheduler. It does not yet have task
records, task templates, time zones, silent spans, task lists, rescheduling,
or recurring-task definitions. Treat the new task schema as a fresh dataset;
do not convert the current reminder data.

## Proposed data model

- **User settings:** time-zone identifier (default UTC), cleanup local time
  (default 00:00), weekly silent spans, and predefined rescheduling settings.
- **Template:** chat-scoped ID, short name, description, suggested reminder
  settings, and optional default group participant.
- **Task:** origin chat, optional template reference/short name, description,
  creator, assignee (`Everyone` or a user), open/completed state, creation and
  completion instants, optional source display short name (from a template or
  recurring definition), saved time-zone context, and optional reminder
  schedule/delivery state.
- **Recurring definition:** recurrence rule in local time, owner/time zone,
  short name, task description, assignee, and a key for the last generated
  occurrence. The recurrence time supplies each generated task's scheduled
  time. Generated tasks reference their definition and occurrence key for
  deduplication but otherwise have normal task lifecycle.
- Store event instants in UTC. Retain the local time/rule and zone needed to
  render or calculate future occurrences. Add schema versioning or an
  equivalent explicit fresh-schema boundary; do not migrate old records.

## Time interpretation

- Continue to accept durations in minutes, hours, and days with common
  abbreviations and singular/plural forms.
- Support local absolute forms: `HH:MM`; weekday plus time; day-of-month plus
  time; and day-and-month plus time. Normalize case before parsing.
- For one-off task/template reminders, resolve the input to the next matching
  local date/time; a bare time means today if still future, otherwise tomorrow.
  A missing year resolves to the next future matching date. `24:00` means
  midnight at the end of the specified day.
- For recurring definitions, interpret a time-only rule daily, a weekday rule
  weekly, a day-of-month rule monthly, and a day-and-month rule yearly.
  Minutes and hours are not recurrence rules.
- Use a dedicated local-time/time-zone representation to resolve the next
  occurrence and convert it to UTC. Scheduling decisions operate on UTC
  instants; displays convert back to the viewer's time zone.

## Implementation phases

1. **Domain model and persistence**
   - Introduce the new task, template, recurrence, reminder-state, and user
     settings records.
   - Establish the fresh-schema behavior and deliberately ignore old
     reminder-only data.
   - Add focused model and serialization tests.
2. **Time and user settings**
   - Implement duration and absolute-time parsing, local-time resolution,
     time-zone conversion, and DST behavior.
   - Implement private `/manage` for time zone, cleanup time, rescheduling
     settings, and silent spans.
   - Test formats, recurrence calculations, DST edges, and silent-span
     overlaps/overnight ranges and immediate setting changes.
3. **Templates and task creation**
   - Implement chat-scoped `/template` create/edit/delete flows, suggested
     reminder settings, and default assignee selection.
   - Implement `/new` with the initial reminder-enabled choice, template or
     direct creation, group/private assignee handling, custom times, and a
     concise creation summary.
   - Add cancellation and retry behavior for interactive text inputs.
4. **Task lists and lifecycle**
   - Implement `/tasks` for group-scoped and private aggregated views.
   - Show assignees in groups, group origin in private chats, reminder status
     and local time/remaining duration, and completed tasks with a reopen
     action.
   - Add the final `Cancel` button to close the task-list menu; it does not
     cancel a task or reminder.
   - Add Done/reopen behavior and cleanup after each applicable local cleanup
     time.
5. **Reminder scheduling and rescheduling**
   - Replace reminder-only scheduling with task-based delivery and persisted
     retry state.
   - Add Done and Snooze buttons; map a reply of `OK` to Done.
   - Apply recipient delivery rules, private-delivery failure feedback, silent
     spans, and the agreed retry cadence.
   - Implement `/reschedule` and the Snooze custom/predefined time flow;
     rescheduling resets only that task's reminder cycle.
6. **Recurring task generation**
   - Implement `/reoccur` to list definitions by short name, create new ones,
     and enter an edit menu after creation or selection. Support changing the
     short name, description, local time specification, and assignee.
   - Add recurring-definition storage and periodic generation of ordinary
     task instances, including startup reconciliation, future-only behavior
     after downtime, and occurrence deduplication.
7. **Command and end-to-end verification**
   - Register `/start`, `/new`, `/tasks`, `/template`, `/reschedule`,
     `/reoccur`, and `/manage`.
   - Verify behavior in group and private chats, multiple groups, assigned and
     everyone tasks, snoozing, text `OK`, time zones, silent periods, cleanup,
     and restart/reconciliation.

## Deferred or intentionally out of scope

- Any independent command to delete active tasks/reminders. Completion and
  snoozing cover the normal lifecycle; a delete operation can be specified
  later.
