

# Spec

## Definitions

- Task
  - Has a short name and a description
  - Is open (pending) or ticked off
  - Can be cleaned up (removed) from the database
  - Either created manually in /new or automatically (see Reoccurring task)
  - It can be either assigned to a single person (in the group chat) or the group chat (everybody)
    - In the direct chat with the bot, these two options are the same (skip the step as the behavior is the same). Choose how to represent this in the
      database however it is easier to handle.

- Reoccurring task
  - Automatically rescheduled every day / week at a specific time (and weekday)
    - Mind users time zone and daylight saving settings
  - Automatically added / refreshed on the task list by the periodic handler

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
  - Messages shall be repeated starting with every minute (5 times) and then gradually larger delays up to a delay of 30 minutes until they are either
    approved or re-scheduled.
  - When rescheduling, either a predefined time span can be used or a custom one

- Time formats:
  - Allow to enter time spans in minutes, hours and days (all converted to lowercase):
    - minutes: 1m, 1 minute, 1 min, ...
    - hours: 1h, 1 hour, 1 h, ...
    - days: 1d, 1 d, 1 day, 2 days, ...
  - Absolute time (all text is converted to lower case)
    - A simple time 8:30 is treated as 8:30 this day, if the current time < simple time, or the next day otherwise.
    - weekday + time: e.g. mo, 8:30 means every Monday at 8:30
      - Also allow `mondays, 8:30`, `monday, 08:30`, `tuesday, 22:30`, `wednesday, 24:00`, `friday, 00:00`
    - day of the month + time, 22, 8:30 -> 22. of the current month (if it is in the future, otherwise the next month):
      - 22, 8:30 on the 22.10. at 8:30 means 22.11 at 8:30
      - 22, 8:30 on the 22.10. at 8:29 means 22.10 at 8:30
    - day and month + time: 22.10, 8:30
  - Interpret all entered time in the user defined time zone and internally convert it to UTC (when storing information in a database, etc.)

- Template
  - Short name (displayed)
  - Description: Will be mentioned in reminder messages and the tasks list
  - List of predefined reminder time settings
  - Optional: a predefined user that will automatically selected in /new without asking

## Commands

### /new

Show a menu to allow to create a new task:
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

Allow to adjust the reminder of a task:
- Show all active tasks with a reminder
- Allow to select a predefined rescheduling time or enter a custom value relative to the current time (time span / time)
- 

### /manage

Manage user settings (only in the direct chat with the bot).

Menu:
- Add predefined rescheduling times
- Delete predefined rescheduling times
- Manage STS:
  - Show current time-spans
  - Add time spans for STS (first ask "from" and then "until").
  - Remove STS
- timezone and daylight saving (if it can't be auto-detected)

## Cross-cutting concerns

- Allow to cancel most inputs via a button. Also cancel operations if an empty message "" is sent.

- Invalid inputs:
  - Let the user repeat the input or cancel (e.g. via a button if possible)

- Custom value:
  - In every menu that allows to provide a custom value for something (e.g. the reminder times), add a menu entry for this.
  - In addition, also allow to simply send a message with the custom value instead of pressing the button for entering a custom value first

- Time representation
  - Internally, all time information shall be stored in UTC
  - Time information shall be converted to the users settings (timezone, daylight saving) on the fly:
    - Either auto-detect the needed offset (e.g. timezone and daylight saving settings I assume)
    - Alternatively, allow the user to configure this

- Absolute time should be interpreted in the users time zone (consider daylight saving!) if possible.
  - check if this can be detected somehow
  - alternatively allow to configure this per user

- A user can manage all topics that concern him in a direct chat with the bot
  - If the /tasks task list is opened, it shall show all tasks from the direct chat and all group chats
  - If a task was created in a group chat, it shall be indicated in the /tasks list when chatting directly with the bot.
  - In the group chat, /tasks shall only show the tasks that have been created by this group (but for all people, indicating the assignee).
  - In the direct chat:
    - The group shall be indicated for tasks that belong to a group.
    - No indication of the assignee is needed here, as only tasks of the person directly chatting with the bot shall be shown here.

Task list:
- Ticked off items:
  - shall be visible to allow to "revive" them
  - shall be removed at night (everything that has been ticked off before 00:00 shall be removed afterwards)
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
