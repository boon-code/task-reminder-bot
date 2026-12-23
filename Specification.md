

# Spec

## Definitions

- Task
  - Has a description and may show the short name of its source template
  - Is open (pending) or completed
  - Completed tasks can be reopened and are removed from the database at the user's configured cleanup time
  - Either created manually in /new or automatically (see Recurring task)
  - It can be either assigned to a single person (in the group chat) or the group chat (everybody)
    - In a direct chat with the bot, the task is personal and assigned to that user (skip the assignee step).

- Recurring task
  - A separate definition automatically creates ordinary task instances at a specific local time:
    - Every day for a time-only rule
    - Every week for a weekday and time
    - Every month for a day-of-month and time
    - Every year for a day-and-month and time
  - Recurrence rules use the definition owner's time zone and daylight-saving settings.
  - Generated tasks behave like manually created tasks. After downtime, skip missed occurrences and create the next future occurrence; do not create duplicates.
  - The user-facing menu/command to create or edit recurring definitions is deferred.

- Silent time spans (STS)
  - During these time spans, reminders are delayed until the user is not in any configured STS
    - If the user changes the STS, it shall be effective immediately:
      - if the STS blocked e.g. a reminder until 8:00 with a reminder pending since 7:00 (and delayed due to the STS), and the user redefines the STS
        to 7:30, the reminder shall trigger immediately if the current time is past 7:30.
  - Every user can configure multiple time spans (e.g. from evening 22:00 until 07:00 in the morning)
    - the union of all these spans is the STS
  - If the current time is in the STS, reminder messages must not be sent to the user.
    - The bot shall still reply to messages sent to it, this only concerns reminders, where the chat is initiated by the bot without prior interaction
      started by the user.
  - Allow all defined time formats (f.e. weekday based ranges can be used to allow longer silent time span on Sunday for example).

- Reminder
  - After the time span expired / current time exceeded the set time, reminder messages shall be sent
    - either to a specific person in the direct chat with the chat bot
    - or to the group
  - Reminder messages have `Done` and `Snooze` buttons. `Done` completes the task; `Snooze` reschedules only its reminder.
  - A text reply of `OK` to a reminder is equivalent to `Done`.
  - Repeat five times at one-minute intervals, then at 5, 10, 15, 20, and 30-minute intervals, repeating every 30 minutes until Done, Snooze, or task completion.
  - Snooze offers predefined rescheduling settings or a custom time, and starts a new reminder cycle.

- Time formats:
  - Allow to enter time spans in minutes, hours and days (all converted to lowercase):
    - minutes: 1m, 1 minute, 1 min, ...
    - hours: 1h, 1 hour, 1 h, ...
    - days: 1d, 1 d, 1 day, 2 days, ...
  - Absolute time (all text is converted to lower case)
    - For a one-off reminder, a simple time 8:30 is treated as 8:30 this day if the current time < simple time, or the next day otherwise.
    - For a one-off reminder, weekday + time (e.g. mo, 8:30) means the next matching weekday and time. For a recurring definition, it means every matching weekday at that time.
      - Also allow `mondays, 8:30`, `monday, 08:30`, `tuesday, 22:30`, `wednesday, 24:00`, `friday, 00:00`
    - For a one-off reminder, day of the month + time (22, 8:30) means the next matching day of this or the next month. For a recurring definition, it means that day every month:
      - 22, 8:30 on the 22.10. at 8:30 means 22.11 at 8:30
      - 22, 8:30 on the 22.10. at 8:29 means 22.10 at 8:30
    - For a one-off reminder, day and month + time (22.10, 8:30) means the next matching date. For a recurring definition, it means that date every year.
    - A recurring definition cannot use minute or hour durations.
  - Each user has a configurable IANA time zone, defaulting to UTC. Resolve entered absolute times in the creator's time zone and retain that local time and zone; convert instants to UTC for scheduling. Use the assignee's zone for assigned-person reminders and silent spans, and the creator's zone for group/everyone reminders. Display times in the viewer's zone.
  - For a daylight-saving gap, advance to the next valid time; for a repeated local time, choose the earlier occurrence.

- Template
  - Short name (displayed)
  - Description: Will be mentioned in reminder messages and the tasks list
  - Optional list of suggested reminder time settings; the user may choose a different time when creating a task
  - Optional: a predefined user that will automatically selected in /new without asking
  - Templates belong to the chat where they are managed.

## Commands

### /new

Show a menu to allow to create a new task:
- The first menu choice determines whether the task has a reminder.
- from a template with reminders enabled
  1. Choose a template from a menu (show the short name)
  2. Select an assignee for the task: 
     - everybody (group) or
     - one of the users of the group
  3. Allow to choose a pre-defined reminder time or enter a /custom value/.
  4. Write a summary of the created task

- from a template without reminder
  1. Choose a template from a menu (show the short name)
  2. Select an assignee for the task
  3. Write a summary of the created task

- directly with reminders enabled
  1. Enter a description
  2. Select an assignee for the task
  3. Allow to enter a reminder time string
  4. Write a summary of the created task

- directly without reminder
  1. Enter a description
  2. Select an assignee for the task
  3. Write a summary of the created task

- Cancel

Tasks with a reminder shall have the emoji ⏰ appended

### /tasks

Show a list of all tasks of:
- The group in the group chat
- assigned to the user in the direct chat

Tasks can be ticked off by pressing the button with the description and potentially the assignee.
Indicate tasks with a reminder using the emoji ⏰ (and write the time and duration until it expires).
Also show the short name if it was set (template), otherwise only show the description.

In a group, show only tasks created in that group, including tasks assigned to any person or everyone. In a private chat, show the user's personal tasks and tasks assigned to them across all groups, indicating the group and omitting the assignee.

Completed tasks shall remain visible so they can be reopened until cleanup at the configured local cleanup time.

The last button shall be `Cancel`.

### /template

Show all existing templates (short name), and a button to add new templates.
Templates with reminder presets shall have the emoji ⏰ appended.
Templates, with a pre-selected user shall have the emoji 👤 appended

When creating a new template, the user is asked:
1. A short name
2. The description of the task
3. The template is created and we shall enter the "edit" menu as if the template short name was clicked on.

Otherwise, if a template entry is selected, go to the "edit" menu.

"edit" menu:
- Allow to change the short name (+ Cancel button)
- Allow to change the description (+ Cancel button)
- Allow to add reminder presets
  - Receive messages with one of the predefined time formats and add those
  - Provide a Cancel button to go back to the "edit" menu for the current template
- Allow to delete reminder presets (show a list with a button for each setting and a Cancel button)
- Allow to assign a user per default or change this setting
  - Show all users in the chat
  - "No predefined user"

### /reschedule

Allow to adjust only the reminder of a task:
- Show all active tasks with a reminder
- Allow to select a predefined rescheduling time or enter a custom relative or absolute time
- Rescheduling starts a new reminder cycle and does not change the task or a recurring-task definition.

### /manage

Manage user settings (only in the direct chat with the bot).

Menu:
- Add predefined rescheduling times
- Delete predefined rescheduling times
- Manage STS:
  - Show current time-spans
  - Add time spans for STS (first ask "from" and then "until").
  - Remove STS
- Configure the user's IANA time zone (default UTC) and daylight-saving behavior
- Configure the local cleanup time for completed tasks (default 00:00)

### /reoccur

Shows a menu with a list of re-occurring tasks (short name) and a button to create a reoccurring task.

Create:
1. Enter short name
2. Enter a description
3. Enter a time specification, one of:
   - Time, f.e. 8:00 -> every day at 8:00
   - weekday, time -> f.e. every Monday at 8:00
   - day of the month, time -> f.e. 21, 8:00, every month on the 21st day.
   - day, month and time -> f.e. 21.10, 8:00 -> every year on the 21 October
4. Assign a user
5. Enter the "edit" menu for reoccurring tasks

Afterwards enter the "edit" menu for reoccurring tasks, which is also entered when selecting an existing re-occurring task.

"edit" reoccurring tasks:
- Change the short name
- Change the description
- Change the time specification
- Change the assignee

## Cross-cutting concerns

- Allow to cancel most inputs via a button. Whitespace-only input cancels the active dialog.

- Invalid inputs:
  - Let the user repeat the input or cancel (e.g. via a button if possible)

- Custom value:
  - In every menu that allows to provide a custom value for something (e.g. the reminder times), add a menu entry for this.
  - In addition, also allow to simply send a message with the custom value instead of pressing the button for entering a custom value first

- Time representation
  - Store event instants in UTC and retain the local-time description/rule and time zone needed for recurrence and display.
  - Each user's time zone is configurable and defaults to UTC.

- Absolute time is interpreted in the creator's configured time zone, considering daylight saving.

- A user can manage all topics that concern him in a direct chat with the bot
  - If the /tasks task list is opened, it shall show the user's personal tasks and tasks assigned to them from all group chats.
  - In the group chat, /tasks shall only show tasks created by this group, for all assignees, indicating the assignee.
  - In the direct chat:
    - The group shall be indicated for tasks that belong to a group.
    - No assignee indication is needed.

Task list:
- Completed items shall be visible to allow reopening them.
- They shall be removed at the configured local cleanup time (default 00:00): use the creator's setting for group tasks and the owner's setting for private tasks.
  - in the periodic handler
- Tasks can be assigned to a specific person in the chat or the entire group
  - Indicate next to the task who is responsible for it in the group chat.
  - Tasks can be ticked of in an interactive menu /tasks

Reminders:
- Can be specific to the group chat or a specific person
  - group: Send the reminder messages to the group
  - person: Send the reminder messages only to the chat with the person
    - Provide feedback if the person needs to start a chat with the bot manually (e.g. if no message can be sent)

Periodic handler
- Run the handler after start-up
- Run the handler periodically
- Clean up completed tasks at each user's configured local cleanup time.
- Generate only the next future recurring occurrence after downtime; do not create missed occurrences.
