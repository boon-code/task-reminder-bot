use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use clap::Parser;
use data::{
    Assignee, ChatData, Database, DeliveredMessage, Participant, RecurringDefinition, Reminder,
    SilentSpan, Store, Task, TaskStatus, Template,
};
use log::{debug, error, info, warn};
use teloxide::{
    dispatching::UpdateFilterExt,
    prelude::*,
    types::{
        CallbackQuery, ChatId, ForceReply, InlineKeyboardButton, InlineKeyboardMarkup, Message,
        MessageId, ParseMode, ReplyParameters, UserId,
    },
    utils::command::BotCommands,
};
use tokio::{
    sync::{Mutex, watch},
    time::{Duration, sleep},
};

mod data;
mod time;

type SharedStore = Arc<Mutex<Store>>;
type SessionKey = (i64, u64);
type SharedSessions = Arc<Mutex<HashMap<SessionKey, Session>>>;

const PERIODIC_INTERVAL_SECONDS: u64 = 10;

const MAX_COMMAND_REGISTRATION_ATTEMPTS: u32 = 100;
const COMMAND_REGISTRATION_RETRY_DELAY: Duration = Duration::from_secs(10);
const DISPATCHER_RETRY_INITIAL_DELAY: Duration = Duration::from_secs(1);
const DISPATCHER_RETRY_MAX_DELAY: Duration = Duration::from_secs(60);

#[cfg(git_build_info)]
pub const LONG_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("GIT_DETAILS"), ")");

#[cfg(not(git_build_info))]
pub const LONG_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Parser, Debug)]
#[command(name = "remind-bot", about = "Task reminder bot", version = env!("CARGO_PKG_VERSION"), long_version = LONG_VERSION)]
struct Args {
    /// Telegram bot token, or a path to a file containing the token.
    token: String,

    /// Path to the task database.
    #[arg(long, default_value = "reminders.json")]
    database: PathBuf,

    /// Enable debug logging.
    #[arg(long)]
    verbose: bool,
}

#[derive(Clone, Debug, BotCommands)]
#[command(rename_rule = "lowercase", description = "Task Reminder Bot")]
enum Command {
    #[command(description = "Create a task")]
    New,
    #[command(description = "Show tasks")]
    Tasks,
    #[command(description = "Revive a completed task")]
    Revive,
    #[command(description = "Remove completed tasks past cleanup time")]
    Cleanup,
    #[command(description = "Manage task templates")]
    Template,
    #[command(description = "Reschedule a task reminder")]
    Reschedule,
    #[command(description = "Manage recurring tasks")]
    Reoccur,
    #[command(description = "Manage your settings")]
    Manage,
    #[command(description = "Show this help")]
    Help,
    #[command(description = "Start using the bot")]
    Start,
}

#[derive(Clone)]
struct Session {
    message_id: MessageId,
    reply_to_message_id: Option<MessageId>,
    owner: UserId,
    mode: Mode,
}

#[derive(Clone)]
struct TaskDraft {
    creator_id: u64,
    description: String,
    display_name: Option<String>,
    reminder_suggestions: Vec<String>,
    assignee: Option<Assignee>,
}

#[derive(Clone)]
struct RecurringDraft {
    name: String,
    description: String,
    time_spec: String,
    assignee: Option<Assignee>,
}

#[derive(Clone)]
enum Mode {
    NewStart,
    NewTemplates {
        with_reminder: bool,
    },
    NewDescription {
        with_reminder: bool,
    },
    NewAssign {
        draft: TaskDraft,
        with_reminder: bool,
    },
    NewTime {
        draft: TaskDraft,
        choices: Vec<String>,
    },
    TemplateHome,
    TemplateNewName,
    TemplateNewDescription {
        name: String,
    },
    TemplateEdit {
        id: u64,
    },
    TemplateRename {
        id: u64,
    },
    TemplateDescription {
        id: u64,
    },
    TemplateAddSuggestion {
        id: u64,
    },
    TemplateDefaultAssignee {
        id: u64,
    },
    TemplateDeleteConfirm {
        id: u64,
    },
    ManageHome,
    ManageAddReschedule,
    ManageRemoveReschedule,
    ManageSilentFrom,
    ManageSilentUntil {
        from: String,
    },
    ManageRemoveSilent,
    ManageTimeZone,
    ManageCleanupTime,
    TaskList,
    ReviveList,
    RescheduleSelection,
    SnoozeSelect {
        origin_chat_id: i64,
        task_id: u64,
        return_to_tasks: bool,
    },
    SnoozeCustom {
        origin_chat_id: i64,
        task_id: u64,
        return_to_tasks: bool,
    },
    ReoccurHome,
    ReoccurName,
    ReoccurDescription {
        name: String,
    },
    ReoccurTime {
        draft: RecurringDraft,
    },
    ReoccurAssignee {
        draft: RecurringDraft,
    },
    ReoccurEdit {
        id: u64,
    },
    ReoccurRename {
        id: u64,
    },
    ReoccurEditDescription {
        id: u64,
    },
    ReoccurEditTime {
        id: u64,
    },
    ReoccurEditAssignee {
        id: u64,
    },
}

async fn register_commands(bot: Bot, mut shutdown_rx: watch::Receiver<bool>) {
    let mut retries = MAX_COMMAND_REGISTRATION_ATTEMPTS;
    while retries > 0 {
        let result = bot.set_my_commands(Command::bot_commands()).await;
        match result {
            Ok(_) => {
                info!("Bot commands registered");
                return;
            }
            Err(err) => {
                let mut retry_delay = COMMAND_REGISTRATION_RETRY_DELAY;

                match err {
                    teloxide::RequestError::RetryAfter(seconds) => {
                        let retry_after = seconds.duration();
                        if retry_after > retry_delay {
                            retry_delay = retry_after;
                        }
                    }
                    teloxide::RequestError::Network(error) => {
                        info!(
                            "Network error: {}, retry in {} seconds",
                            error,
                            retry_delay.as_secs()
                        );
                    }
                    _ => {
                        error!(
                            "Failed to register bot commands (remaining retries: {retries}): {err}"
                        );
                        retries -= 1;
                    }
                }
                if retries > 0_u32 {
                    let running = sleep_interruptible(retry_delay, &mut shutdown_rx).await;
                    if !running {
                        info!("command registration stopped for shutdown");
                        return;
                    }
                }
            }
        }
    }

    warn!("Skip updating bot commands: Failed {MAX_COMMAND_REGISTRATION_ATTEMPTS} times.");
}

fn dispatcher_retry_delay(failed_attempts: u32) -> Duration {
    let exponent = failed_attempts.saturating_sub(1).min(u32::BITS - 1);
    let multiplier = 1u64.checked_shl(exponent).unwrap_or(u64::MAX);
    let delay = DISPATCHER_RETRY_INITIAL_DELAY
        .as_secs()
        .checked_mul(multiplier)
        .unwrap_or(u64::MAX)
        .min(DISPATCHER_RETRY_MAX_DELAY.as_secs());

    Duration::from_secs(delay)
}

async fn dispatch(bot: Bot, store: SharedStore, sessions: SharedSessions) -> Result<()> {
    let handler = dptree::entry()
        .branch(
            Update::filter_message()
                .branch(teloxide::filter_command::<Command, _>().endpoint(command_handler))
                .branch(dptree::endpoint(text_handler)),
        )
        .branch(Update::filter_callback_query().endpoint(callback_handler));

    let mut dispatcher = Dispatcher::builder(bot.clone(), handler)
        .dependencies(dptree::deps![store, sessions])
        .enable_ctrlc_handler()
        .default_handler(|update| async move {
            debug!("Unhandled update: {update:?}");
        })
        .error_handler(LoggingErrorHandler::with_custom_text(
            "An error occurred while processing an update",
        ))
        .build();

    let mut dispatcher_failed_attempts: u32 = 0;
    loop {
        let listener = teloxide::update_listeners::polling_default(bot.clone()).await;
        let listener_error_handler =
            LoggingErrorHandler::with_custom_text("An error from the update listener");

        match dispatcher
            .try_dispatch_with_listener(listener, listener_error_handler)
            .await
        {
            Ok(()) => break,
            Err(teloxide::RequestError::Network(error)) => {
                dispatcher_failed_attempts = dispatcher_failed_attempts.saturating_add(1);
                let retry_delay = dispatcher_retry_delay(dispatcher_failed_attempts);
                warn!(
                    "Dispatcher could not connect to Telegram: {error}; retry in {} seconds",
                    retry_delay.as_secs()
                );
                tokio::select! {
                    signal = tokio::signal::ctrl_c() => {
                        signal.context("failed to listen for Ctrl-C")?;
                        info!("Ctrl-C received while waiting to retry the dispatcher");
                        break;
                    }
                    _ = sleep(retry_delay) => {
                        debug!("Retry after {} second(s)", retry_delay.as_secs_f32());
                    }
                }
            }
            Err(error) => return Err(error).context("dispatcher failed to initialize"),
        }
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    init_logging(args.verbose);
    let token = load_token(&args.token).await?;
    let store = Arc::new(Mutex::new(Store::load(&args.database).await.with_context(
        || format!("failed to load database {}", args.database.display()),
    )?));
    let sessions: SharedSessions = Arc::new(Mutex::new(HashMap::new()));
    let bot = Bot::new(token);

    if let Err(error) = bot.set_my_commands(Command::bot_commands()).await {
        warn!("could not register Telegram commands: {error}");
    }

    reconcile_recurring_after_startup(&store).await?;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let command_registration = tokio::spawn(register_commands(bot.clone(), shutdown_rx.clone()));
    let scheduler = tokio::spawn(periodic_handler(bot.clone(), store.clone(), shutdown_rx));
    info!("Task reminder bot started");

    let result = dispatch(bot, store, sessions).await;
    if let Err(e) = result {
        warn!("dispatch returned an error: {e}");
    }

    let result = shutdown_tx.send(true);
    if result.is_err() {
        if shutdown_tx.is_closed() {
            debug!("Command registration is already closed");
        } else {
            result?;
        }
    }

    tokio::try_join!(scheduler, command_registration)?;

    info!("Cleanly shut down");

    Ok(())
}

async fn command_handler(
    bot: Bot,
    msg: Message,
    command: Command,
    store: SharedStore,
    sessions: SharedSessions,
) -> Result<()> {
    let chat_id = msg.chat.id;
    let Some(user) = msg.from.as_ref() else {
        return Ok(());
    };
    record_chat_participant(&bot, &store, chat_id, user, msg.chat.title()).await?;
    let key = session_key(chat_id, user.id);
    close_session(&bot, &sessions, key).await;

    match command {
        Command::New => start_new(&bot, &sessions, chat_id, user.id).await?,
        Command::Tasks => {
            sync_group_membership(&bot, &store, chat_id, user.id).await;
            show_task_list(&bot, &store, &sessions, chat_id, user.id, None).await?;
        }
        Command::Revive => {
            sync_group_membership(&bot, &store, chat_id, user.id).await;
            show_revive_list(&bot, &store, &sessions, chat_id, user.id, None).await?;
        }
        Command::Cleanup => {
            let removed = cleanup_completed_tasks(&store, CleanupMode::Manual).await?;
            bot.send_message(chat_id, format!("Removed {removed} completed task(s)."))
                .await?;
        }
        Command::Template => start_template_menu(&bot, &store, &sessions, chat_id, user.id).await?,
        Command::Reschedule => {
            sync_group_membership(&bot, &store, chat_id, user.id).await;
            start_reschedule(&bot, &store, &sessions, chat_id, user.id).await?;
        }
        Command::Reoccur => start_recurring_menu(&bot, &store, &sessions, chat_id, user.id).await?,
        Command::Manage => {
            if chat_id.0 > 0 {
                show_manage_home(&bot, &store, &sessions, key, user.id, None).await?;
            } else {
                bot.send_message(chat_id, "Use /manage in a private chat with me.")
                    .await?;
            }
        }
        Command::Help | Command::Start => {
            bot.send_message(chat_id, help_text()).await?;
        }
    }
    Ok(())
}

async fn text_handler(
    bot: Bot,
    msg: Message,
    store: SharedStore,
    sessions: SharedSessions,
) -> Result<()> {
    let Some(user) = msg.from.as_ref() else {
        return Ok(());
    };
    let Some(text) = msg.text() else {
        return Ok(());
    };
    let chat_id = msg.chat.id;
    record_chat_participant(&bot, &store, chat_id, user, msg.chat.title()).await?;
    if is_ok_reply(text) && handle_ok_reply(&bot, &store, &msg, user.id).await? {
        return Ok(());
    }
    let key = session_key(chat_id, user.id);
    let session = sessions.lock().await.get(&key).cloned();
    let Some(mut session) = session else {
        return Ok(());
    };
    session.reply_to_message_id = Some(msg.id);
    if text.trim().is_empty() {
        finish_session(&bot, &sessions, key, session).await?;
        bot.send_message(chat_id, "Cancelled.").await?;
        return Ok(());
    }

    match session.mode.clone() {
        Mode::NewDescription { with_reminder } => {
            let Some(description) = accept_input(&bot, chat_id, checked_description(text)).await?
            else {
                return Ok(());
            };
            let draft = TaskDraft {
                creator_id: user.id.0,
                description,
                display_name: None,
                reminder_suggestions: Vec::new(),
                assignee: None,
            };
            continue_task_creation(&bot, &store, &sessions, key, session, draft, with_reminder)
                .await?;
        }
        Mode::NewTime { draft, .. } => {
            let Some(spec) = accept_input(&bot, chat_id, checked_time_spec(text, false)).await?
            else {
                return Ok(());
            };
            create_task(&bot, &store, &sessions, key, session, draft, Some(&spec)).await?;
        }
        Mode::TemplateNewName => {
            let Some(name) = accept_input(&bot, chat_id, checked_name(text)).await? else {
                return Ok(());
            };
            prompt(
                &bot,
                &sessions,
                key,
                session,
                "Enter a description for this template:".into(),
                Mode::TemplateNewDescription { name },
            )
            .await?;
        }
        Mode::TemplateNewDescription { name } => {
            let Some(description) = accept_input(&bot, chat_id, checked_description(text)).await?
            else {
                return Ok(());
            };
            let id = create_template(&store, chat_id, name, description).await?;
            show_template_edit(&bot, &store, &sessions, key, session, id).await?;
        }
        Mode::TemplateRename { id } => {
            let Some(name) = accept_input(&bot, chat_id, checked_name(text)).await? else {
                return Ok(());
            };
            {
                let mut db = store.lock().await;
                let chat = db.chat_mut(chat_id);
                let template =
                    find_template_mut(chat, id).context("template disappeared during rename")?;
                template.name = name;
                db.save().await?;
            }
            show_template_edit(&bot, &store, &sessions, key, session, id).await?;
        }
        Mode::TemplateDescription { id } => {
            let Some(description) = accept_input(&bot, chat_id, checked_description(text)).await?
            else {
                return Ok(());
            };
            {
                let mut db = store.lock().await;
                let template = find_template_mut(db.chat_mut(chat_id), id)
                    .context("template disappeared during edit")?;
                template.description = description;
                db.save().await?;
            }
            show_template_edit(&bot, &store, &sessions, key, session, id).await?;
        }
        Mode::TemplateAddSuggestion { id } => {
            let Some(value) = accept_input(&bot, chat_id, checked_time_spec(text, false)).await?
            else {
                return Ok(());
            };
            {
                let mut db = store.lock().await;
                let template = find_template_mut(db.chat_mut(chat_id), id)
                    .context("template disappeared while adding a reminder suggestion")?;
                if !template.reminder_suggestions.contains(&value) {
                    template.reminder_suggestions.push(value);
                }
                db.save().await?;
            }
            show_template_edit(&bot, &store, &sessions, key, session, id).await?;
        }
        Mode::ManageAddReschedule => {
            let Some(value) = accept_input(&bot, chat_id, checked_time_spec(text, false)).await?
            else {
                return Ok(());
            };
            {
                let mut db = store.lock().await;
                let settings = db.settings_mut(user.id.0);
                if !settings.reschedule_presets.contains(&value) {
                    settings.reschedule_presets.push(value);
                }
                db.save().await?;
            }
            show_manage_home(&bot, &store, &sessions, key, user.id, Some(session)).await?;
        }
        Mode::ManageSilentFrom => {
            if let Err(error) = time::parse_local_rule(text) {
                bot.send_message(chat_id, error.to_string()).await?;
                return Ok(());
            }
            prompt(
                &bot,
                &sessions,
                key,
                session,
                "Enter the end of the silent time span:".into(),
                Mode::ManageSilentUntil {
                    from: text.trim().to_ascii_lowercase(),
                },
            )
            .await?;
        }
        Mode::ManageSilentUntil { from } => {
            if let Err(error) = time::parse_local_rule(text) {
                bot.send_message(chat_id, error.to_string()).await?;
                return Ok(());
            }
            {
                let mut db = store.lock().await;
                db.settings_mut(user.id.0).silent_spans.push(SilentSpan {
                    from,
                    until: text.trim().to_ascii_lowercase(),
                });
                db.save().await?;
            }
            show_manage_home(&bot, &store, &sessions, key, user.id, Some(session)).await?;
        }
        Mode::ManageTimeZone => {
            let Some(zone) = accept_input(&bot, chat_id, time::parse_zone(text)).await? else {
                return Ok(());
            };
            {
                let mut db = store.lock().await;
                db.settings_mut(user.id.0).time_zone = zone.name().to_string();
                for chat in db.data.chats.values_mut() {
                    for definition in chat
                        .recurring
                        .iter_mut()
                        .filter(|definition| definition.creator_id == user.id.0)
                    {
                        let rule = match time::TimeSpec::parse(&definition.time_spec)? {
                            time::TimeSpec::Absolute(rule) => rule,
                            time::TimeSpec::Duration(_) => {
                                anyhow::bail!("recurring definition has a relative time")
                            }
                        };
                        definition.time_zone = zone.name().to_string();
                        definition.next_at = time::next_occurrence(&rule, unix_now(), zone)
                            .context("could not update a recurring task's time zone")?
                            .timestamp() as u64;
                    }
                }
                db.save().await?;
            }
            show_manage_home(&bot, &store, &sessions, key, user.id, Some(session)).await?;
        }
        Mode::ManageCleanupTime => {
            let Some(cleanup) = accept_input(&bot, chat_id, time::parse_clock(text)).await? else {
                return Ok(());
            };
            let cleanup = cleanup.format("%H:%M").to_string();
            {
                let mut db = store.lock().await;
                db.settings_mut(user.id.0).cleanup_time = cleanup;
                db.save().await?;
            }
            show_manage_home(&bot, &store, &sessions, key, user.id, Some(session)).await?;
        }
        Mode::SnoozeCustom {
            origin_chat_id,
            task_id,
            return_to_tasks,
        } => {
            let Some(spec) = accept_input(&bot, chat_id, checked_time_spec(text, false)).await?
            else {
                return Ok(());
            };
            reschedule_task(
                &bot,
                &store,
                &sessions,
                key,
                session,
                origin_chat_id,
                task_id,
                user.id,
                &spec,
                return_to_tasks,
            )
            .await?;
        }
        Mode::SnoozeSelect {
            origin_chat_id,
            task_id,
            return_to_tasks,
        } => {
            let Some(spec) = accept_input(&bot, chat_id, checked_time_spec(text, false)).await?
            else {
                return Ok(());
            };
            reschedule_task(
                &bot,
                &store,
                &sessions,
                key,
                session,
                origin_chat_id,
                task_id,
                user.id,
                &spec,
                return_to_tasks,
            )
            .await?;
        }
        Mode::ReoccurName => {
            let Some(name) = accept_input(&bot, chat_id, checked_name(text)).await? else {
                return Ok(());
            };
            prompt(
                &bot,
                &sessions,
                key,
                session,
                "Enter a description for this recurring task:".into(),
                Mode::ReoccurDescription { name },
            )
            .await?;
        }
        Mode::ReoccurDescription { name } => {
            let Some(description) = accept_input(&bot, chat_id, checked_description(text)).await?
            else {
                return Ok(());
            };
            let draft = RecurringDraft {
                name,
                description,
                time_spec: String::new(),
                assignee: None,
            };
            prompt(
                &bot,
                &sessions,
                key,
                session,
                "Enter a recurring time, such as 8:00, monday, 8:00, 21, 8:00, or 21.10, 8:00:"
                    .into(),
                Mode::ReoccurTime { draft },
            )
            .await?;
        }
        Mode::ReoccurTime { mut draft } => {
            let Some(spec) = accept_input(&bot, chat_id, checked_time_spec(text, true)).await?
            else {
                return Ok(());
            };
            draft.time_spec = spec;
            continue_recurring_creation(&bot, &store, &sessions, key, session, draft).await?;
        }
        Mode::ReoccurRename { id } => {
            let Some(name) = accept_input(&bot, chat_id, checked_name(text)).await? else {
                return Ok(());
            };
            {
                let mut db = store.lock().await;
                let recurring = find_recurring_mut(db.chat_mut(chat_id), id)
                    .context("recurring task disappeared during rename")?;
                recurring.name = name;
                db.save().await?;
            }
            show_recurring_edit(&bot, &store, &sessions, key, session, id).await?;
        }
        Mode::ReoccurEditDescription { id } => {
            let Some(description) = accept_input(&bot, chat_id, checked_description(text)).await?
            else {
                return Ok(());
            };
            {
                let mut db = store.lock().await;
                let recurring = find_recurring_mut(db.chat_mut(chat_id), id)
                    .context("recurring task disappeared during edit")?;
                recurring.description = description;
                db.save().await?;
            }
            show_recurring_edit(&bot, &store, &sessions, key, session, id).await?;
        }
        Mode::ReoccurEditTime { id } => {
            let Some(spec) = accept_input(&bot, chat_id, checked_time_spec(text, true)).await?
            else {
                return Ok(());
            };
            let creator_id = session.owner.0;
            let zone = {
                let db = store.lock().await;
                time::parse_zone(&db.settings(creator_id).time_zone)?
            };
            let next_at = time::TimeSpec::parse(&spec)?.resolve(unix_now(), zone)?;
            {
                let mut db = store.lock().await;
                let recurring = find_recurring_mut(db.chat_mut(chat_id), id)
                    .context("recurring task disappeared during schedule edit")?;
                recurring.time_spec = spec;
                recurring.time_zone = zone.name().to_string();
                recurring.next_at = next_at;
                db.save().await?;
            }
            show_recurring_edit(&bot, &store, &sessions, key, session, id).await?;
        }
        Mode::ManageHome => {
            if let Ok(value) = checked_time_spec(text, false) {
                let mut db = store.lock().await;
                let presets = &mut db.settings_mut(user.id.0).reschedule_presets;
                if !presets.contains(&value) {
                    presets.push(value);
                }
                db.save().await?;
                drop(db);
                show_manage_home(&bot, &store, &sessions, key, user.id, Some(session)).await?;
            } else {
                bot.send_message(
                    chat_id,
                    "Choose a settings button or send a valid rescheduling time.",
                )
                .await?;
            }
        }
        Mode::TemplateEdit { id } => {
            if let Ok(value) = checked_time_spec(text, false) {
                {
                    let mut db = store.lock().await;
                    let template = find_template_mut(db.chat_mut(chat_id), id)
                        .context("template disappeared while adding a reminder suggestion")?;
                    if !template.reminder_suggestions.contains(&value) {
                        template.reminder_suggestions.push(value);
                    }
                    db.save().await?;
                }
                show_template_edit(&bot, &store, &sessions, key, session, id).await?;
            } else {
                bot.send_message(
                    chat_id,
                    "Use the template buttons or send a valid reminder time to add a suggestion.",
                )
                .await?;
            }
        }
        Mode::ReoccurEdit { id } => {
            if let Ok(spec) = checked_time_spec(text, true) {
                let zone = {
                    let db = store.lock().await;
                    time::parse_zone(&db.settings(session.owner.0).time_zone)?
                };
                let next_at = time::TimeSpec::parse(&spec)?.resolve(unix_now(), zone)?;
                {
                    let mut db = store.lock().await;
                    let recurring = find_recurring_mut(db.chat_mut(chat_id), id)
                        .context("recurring task disappeared while changing its time")?;
                    recurring.time_spec = spec;
                    recurring.time_zone = zone.name().to_string();
                    recurring.next_at = next_at;
                    db.save().await?;
                }
                show_recurring_edit(&bot, &store, &sessions, key, session, id).await?;
            } else {
                bot.send_message(
                    chat_id,
                    "Use the recurring-task buttons or send a valid absolute time rule.",
                )
                .await?;
            }
        }
        Mode::ManageRemoveReschedule
        | Mode::ManageRemoveSilent
        | Mode::TaskList
        | Mode::ReviveList
        | Mode::RescheduleSelection
        | Mode::NewStart
        | Mode::NewTemplates { .. }
        | Mode::NewAssign { .. }
        | Mode::TemplateHome
        | Mode::TemplateDefaultAssignee { .. }
        | Mode::TemplateDeleteConfirm { .. }
        | Mode::ReoccurHome
        | Mode::ReoccurAssignee { .. }
        | Mode::ReoccurEditAssignee { .. } => {
            bot.send_message(
                chat_id,
                "Use the menu buttons or send a valid custom value.",
            )
            .await?;
        }
    }
    Ok(())
}

async fn callback_handler(
    bot: Bot,
    query: CallbackQuery,
    store: SharedStore,
    sessions: SharedSessions,
) -> Result<()> {
    let Some(message) = query.message.as_ref() else {
        bot.answer_callback_query(query.id.clone())
            .text("This menu is no longer available")
            .await?;
        return Ok(());
    };
    let chat_id = message.chat().id;
    let message_id = message.id();
    let data = query.data.as_deref().unwrap_or_default();
    let key = session_key(chat_id, query.from.id);
    record_chat_participant(&bot, &store, chat_id, &query.from, message.chat().title()).await?;

    if let Some((action, origin, task_id)) = parse_task_action(data) {
        if origin < 0 && origin != chat_id.0 {
            verify_and_record_group_member(&bot, &store, ChatId(origin), &query.from, None)
                .await?;
        }
        match action {
            "done" | "reopen" => {
                let status = if action == "done" {
                    TaskStatus::Completed
                } else {
                    TaskStatus::Open
                };
                let changed =
                    set_task_status(&store, origin, task_id, query.from.id, chat_id, status)
                        .await?;
                bot.answer_callback_query(query.id.clone())
                    .text(if changed {
                        if action == "done" {
                            "Task completed"
                        } else {
                            "Task reopened"
                        }
                    } else {
                        "This task is no longer available"
                    })
                    .await?;
                let session = sessions.lock().await.get(&key).cloned();
                let refresh_tasks = session.as_ref().is_some_and(|session| {
                    session.message_id == message_id && matches!(&session.mode, Mode::TaskList)
                });
                let refresh_revive = session.as_ref().is_some_and(|session| {
                    session.message_id == message_id && matches!(&session.mode, Mode::ReviveList)
                });
                if changed && refresh_tasks {
                    show_task_list(&bot, &store, &sessions, chat_id, query.from.id, session)
                        .await?;
                } else if changed && refresh_revive {
                    show_revive_list(&bot, &store, &sessions, chat_id, query.from.id, session)
                        .await?;
                } else if changed {
                    bot.edit_message_text(chat_id, message_id, "Task status updated.")
                        .reply_markup(InlineKeyboardMarkup::default())
                        .await?;
                }
            }
            "snooze" => {
                let (task, can_manage) =
                    get_task_with_permission(&store, origin, task_id, chat_id, query.from.id).await;
                let Some(task) = task else {
                    bot.answer_callback_query(query.id)
                        .text("This task is no longer available")
                        .await?;
                    return Ok(());
                };
                if task.status != TaskStatus::Open || !can_manage || task.reminder.is_none() {
                    bot.answer_callback_query(query.id)
                        .text("This reminder is not available to you")
                        .await?;
                    return Ok(());
                }
                bot.answer_callback_query(query.id).await?;
                let return_to_tasks = sessions.lock().await.get(&key).is_some_and(|session| {
                    session.message_id == message_id
                        && matches!(&session.mode, Mode::TaskList | Mode::RescheduleSelection)
                });
                show_snooze_menu(
                    &bot,
                    &store,
                    &sessions,
                    key,
                    query.from.id,
                    origin,
                    task_id,
                    return_to_tasks,
                    message_id,
                    chat_id,
                )
                .await?;
            }
            _ => {
                bot.answer_callback_query(query.id.clone())
                    .text("That action is not available")
                    .await?;
            }
        }
        return Ok(());
    }

    let session = sessions.lock().await.get(&key).cloned();
    let Some(session) = session else {
        bot.answer_callback_query(query.id.clone())
            .text("This menu has expired")
            .await?;
        return Ok(());
    };
    if session.message_id != message_id {
        bot.answer_callback_query(query.id.clone())
            .text("This menu is out of date")
            .await?;
        return Ok(());
    }

    match (session.mode.clone(), data) {
        (Mode::NewStart, "new:template:yes") => {
            bot.answer_callback_query(query.id).await?;
            show_new_templates(&bot, &store, &sessions, key, session, true).await?;
        }
        (Mode::NewStart, "new:template:no") => {
            bot.answer_callback_query(query.id).await?;
            show_new_templates(&bot, &store, &sessions, key, session, false).await?;
        }
        (Mode::NewStart, "new:direct:yes") => {
            bot.answer_callback_query(query.id).await?;
            prompt(
                &bot,
                &sessions,
                key,
                session,
                "Enter a description for the task:".into(),
                Mode::NewDescription {
                    with_reminder: true,
                },
            )
            .await?;
        }
        (Mode::NewStart, "new:direct:no") => {
            bot.answer_callback_query(query.id).await?;
            prompt(
                &bot,
                &sessions,
                key,
                session,
                "Enter a description for the task:".into(),
                Mode::NewDescription {
                    with_reminder: false,
                },
            )
            .await?;
        }
        (Mode::NewStart, "new:cancel") | (Mode::NewTemplates { .. }, "new:cancel") => {
            bot.answer_callback_query(query.id).await?;
            finish_session(&bot, &sessions, key, session).await?;
        }
        (Mode::NewTemplates { with_reminder }, _) if data.starts_with("new:tpl:") => {
            let Some(template_id) = parse_id(data, "new:tpl:") else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            let template = store
                .lock()
                .await
                .chat(chat_id)
                .templates
                .into_iter()
                .find(|template| template.id == template_id);
            let Some(template) = template else {
                bot.answer_callback_query(query.id)
                    .text("That template is no longer available")
                    .await?;
                return Ok(());
            };
            bot.answer_callback_query(query.id).await?;
            let draft = TaskDraft {
                creator_id: query.from.id.0,
                description: template.description,
                display_name: Some(template.name),
                reminder_suggestions: template.reminder_suggestions,
                assignee: template.default_assignee,
            };
            continue_task_creation(&bot, &store, &sessions, key, session, draft, with_reminder)
                .await?;
        }
        (
            Mode::NewAssign {
                mut draft,
                with_reminder,
            },
            "new:assign:everyone",
        ) => {
            draft.assignee = Some(Assignee::Everyone);
            bot.answer_callback_query(query.id).await?;
            continue_task_creation(&bot, &store, &sessions, key, session, draft, with_reminder)
                .await?;
        }
        (
            Mode::NewAssign {
                mut draft,
                with_reminder,
            },
            _,
        ) if data.starts_with("new:assign:user:") => {
            let Some(user_id) = parse_id(data, "new:assign:user:") else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            let participant = store
                .lock()
                .await
                .chat(chat_id)
                .participants
                .into_iter()
                .find(|participant| participant.id == user_id);
            let Some(participant) = participant else {
                bot.answer_callback_query(query.id)
                    .text("That person is no longer available")
                    .await?;
                return Ok(());
            };
            draft.assignee = Some(Assignee::User {
                id: participant.id,
                name: participant.name,
            });
            bot.answer_callback_query(query.id).await?;
            continue_task_creation(&bot, &store, &sessions, key, session, draft, with_reminder)
                .await?;
        }
        (Mode::NewAssign { .. }, "new:cancel") | (Mode::NewTime { .. }, "new:cancel") => {
            bot.answer_callback_query(query.id).await?;
            finish_session(&bot, &sessions, key, session).await?;
        }
        (Mode::NewTime { draft, choices }, _) if data.starts_with("new:time:") => {
            let Some(index) = parse_id(data, "new:time:").and_then(|i| usize::try_from(i).ok())
            else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            let Some(spec) = choices.get(index) else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            bot.answer_callback_query(query.id).await?;
            create_task(&bot, &store, &sessions, key, session, draft, Some(spec)).await?;
        }
        (Mode::NewTime { draft, .. }, "new:custom") => {
            bot.answer_callback_query(query.id).await?;
            prompt(
                &bot,
                &sessions,
                key,
                session,
                "Enter a reminder time, such as 3h, 8:30, or monday, 8:30:".into(),
                Mode::NewTime {
                    draft,
                    choices: Vec::new(),
                },
            )
            .await?;
        }
        (Mode::NewTime { draft, .. }, "new:no-reminder") => {
            bot.answer_callback_query(query.id).await?;
            create_task(&bot, &store, &sessions, key, session, draft, None).await?;
        }
        (Mode::TemplateHome, "tpl:add") => {
            bot.answer_callback_query(query.id).await?;
            prompt(
                &bot,
                &sessions,
                key,
                session,
                "Enter a short name for the template:".into(),
                Mode::TemplateNewName,
            )
            .await?;
        }
        (Mode::TemplateHome, "tpl:close") => {
            bot.answer_callback_query(query.id).await?;
            finish_session(&bot, &sessions, key, session).await?;
        }
        (Mode::TemplateHome, _) if data.starts_with("tpl:edit:") => {
            let Some(id) = parse_id(data, "tpl:edit:") else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            bot.answer_callback_query(query.id).await?;
            show_template_edit(&bot, &store, &sessions, key, session, id).await?;
        }
        (Mode::TemplateEdit { id }, "tpl:rename") => {
            bot.answer_callback_query(query.id).await?;
            prompt(
                &bot,
                &sessions,
                key,
                session,
                "Enter the new short name:".into(),
                Mode::TemplateRename { id },
            )
            .await?;
        }
        (Mode::TemplateEdit { id }, "tpl:description") => {
            bot.answer_callback_query(query.id).await?;
            prompt(
                &bot,
                &sessions,
                key,
                session,
                "Enter the new description:".into(),
                Mode::TemplateDescription { id },
            )
            .await?;
        }
        (Mode::TemplateEdit { id }, "tpl:add-time") => {
            bot.answer_callback_query(query.id).await?;
            prompt(
                &bot,
                &sessions,
                key,
                session,
                "Enter a suggested reminder time, such as 3h or 8:30:".into(),
                Mode::TemplateAddSuggestion { id },
            )
            .await?;
        }
        (Mode::TemplateEdit { id }, "tpl:default") => {
            bot.answer_callback_query(query.id).await?;
            show_template_default_menu(&bot, &store, &sessions, key, session, id).await?;
        }
        (Mode::TemplateEdit { id }, "tpl:delete") => {
            bot.answer_callback_query(query.id).await?;
            update_session(
                &bot,
                &sessions,
                key,
                session,
                "Delete this template?".into(),
                InlineKeyboardMarkup::new(vec![vec![
                    button("Delete", "tpl:confirm-delete"),
                    button("Keep", "tpl:keep-delete"),
                ]]),
                Mode::TemplateDeleteConfirm { id },
            )
            .await?;
        }
        (Mode::TemplateEdit { .. }, "tpl:back") => {
            bot.answer_callback_query(query.id).await?;
            show_template_home(&bot, &store, &sessions, key, session.owner, Some(session)).await?;
        }
        (Mode::TemplateEdit { id }, _) if data.starts_with("tpl:remove-time:") => {
            let Some(index) =
                parse_id(data, "tpl:remove-time:").and_then(|n| usize::try_from(n).ok())
            else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            {
                let mut db = store.lock().await;
                let template = find_template_mut(db.chat_mut(chat_id), id)
                    .context("template disappeared while removing a suggestion")?;
                if index < template.reminder_suggestions.len() {
                    template.reminder_suggestions.remove(index);
                }
                db.save().await?;
            }
            bot.answer_callback_query(query.id).await?;
            show_template_edit(&bot, &store, &sessions, key, session, id).await?;
        }
        (Mode::TemplateDeleteConfirm { id }, "tpl:confirm-delete") => {
            {
                let mut db = store.lock().await;
                db.chat_mut(chat_id)
                    .templates
                    .retain(|template| template.id != id);
                db.save().await?;
            }
            bot.answer_callback_query(query.id)
                .text("Template deleted")
                .await?;
            show_template_home(&bot, &store, &sessions, key, session.owner, Some(session)).await?;
        }
        (Mode::TemplateDeleteConfirm { id }, "tpl:keep-delete") => {
            bot.answer_callback_query(query.id).await?;
            show_template_edit(&bot, &store, &sessions, key, session, id).await?;
        }
        (Mode::TemplateDefaultAssignee { id }, "tpl:no-default") => {
            {
                let mut db = store.lock().await;
                find_template_mut(db.chat_mut(chat_id), id)
                    .context("template disappeared while changing default assignee")?
                    .default_assignee = None;
                db.save().await?;
            }
            bot.answer_callback_query(query.id).await?;
            show_template_edit(&bot, &store, &sessions, key, session, id).await?;
        }
        (Mode::TemplateDefaultAssignee { id }, _) if data.starts_with("tpl:user:") => {
            let Some(user_id) = parse_id(data, "tpl:user:") else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            let participant = store
                .lock()
                .await
                .chat(chat_id)
                .participants
                .into_iter()
                .find(|participant| participant.id == user_id);
            let Some(participant) = participant else {
                bot.answer_callback_query(query.id)
                    .text("That person is no longer available")
                    .await?;
                return Ok(());
            };
            {
                let mut db = store.lock().await;
                find_template_mut(db.chat_mut(chat_id), id)
                    .context("template disappeared while changing default assignee")?
                    .default_assignee = Some(Assignee::User {
                    id: participant.id,
                    name: participant.name,
                });
                db.save().await?;
            }
            bot.answer_callback_query(query.id).await?;
            show_template_edit(&bot, &store, &sessions, key, session, id).await?;
        }
        (Mode::TemplateDefaultAssignee { id }, "tpl:back") => {
            bot.answer_callback_query(query.id).await?;
            show_template_edit(&bot, &store, &sessions, key, session, id).await?;
        }
        (Mode::ManageHome, "mg:add-reminder") => {
            bot.answer_callback_query(query.id).await?;
            prompt(
                &bot,
                &sessions,
                key,
                session,
                "Enter a predefined rescheduling time:".into(),
                Mode::ManageAddReschedule,
            )
            .await?;
        }
        (Mode::ManageHome, "mg:remove-reminder") => {
            bot.answer_callback_query(query.id).await?;
            show_remove_reschedule(&bot, &store, &sessions, key, session).await?;
        }
        (Mode::ManageHome, "mg:add-silent") => {
            bot.answer_callback_query(query.id).await?;
            prompt(
                &bot,
                &sessions,
                key,
                session,
                "Enter the start of the silent time span:".into(),
                Mode::ManageSilentFrom,
            )
            .await?;
        }
        (Mode::ManageHome, "mg:remove-silent") => {
            bot.answer_callback_query(query.id).await?;
            show_remove_silent(&bot, &store, &sessions, key, session).await?;
        }
        (Mode::ManageHome, "mg:timezone") => {
            bot.answer_callback_query(query.id).await?;
            prompt(
                &bot,
                &sessions,
                key,
                session,
                "Enter an IANA time zone, such as Europe/London or UTC:".into(),
                Mode::ManageTimeZone,
            )
            .await?;
        }
        (Mode::ManageHome, "mg:cleanup") => {
            bot.answer_callback_query(query.id).await?;
            prompt(
                &bot,
                &sessions,
                key,
                session,
                "Enter the local cleanup time, such as 00:00:".into(),
                Mode::ManageCleanupTime,
            )
            .await?;
        }
        (Mode::ManageHome, "mg:close") => {
            bot.answer_callback_query(query.id).await?;
            finish_session(&bot, &sessions, key, session).await?;
        }
        (Mode::ManageRemoveReschedule, _) if data.starts_with("mg:rr:") => {
            let Some(index) = parse_id(data, "mg:rr:").and_then(|n| usize::try_from(n).ok()) else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            {
                let mut db = store.lock().await;
                let values = &mut db.settings_mut(query.from.id.0).reschedule_presets;
                if index < values.len() {
                    values.remove(index);
                }
                db.save().await?;
            }
            bot.answer_callback_query(query.id).await?;
            show_remove_reschedule(&bot, &store, &sessions, key, session).await?;
        }
        (Mode::ManageRemoveReschedule, "mg:back") => {
            bot.answer_callback_query(query.id).await?;
            show_manage_home(&bot, &store, &sessions, key, query.from.id, Some(session)).await?;
        }
        (Mode::ManageRemoveSilent, _) if data.starts_with("mg:rs:") => {
            let Some(index) = parse_id(data, "mg:rs:").and_then(|n| usize::try_from(n).ok()) else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            {
                let mut db = store.lock().await;
                let values = &mut db.settings_mut(query.from.id.0).silent_spans;
                if index < values.len() {
                    values.remove(index);
                }
                db.save().await?;
            }
            bot.answer_callback_query(query.id).await?;
            show_remove_silent(&bot, &store, &sessions, key, session).await?;
        }
        (Mode::ManageRemoveSilent, "mg:back") => {
            bot.answer_callback_query(query.id).await?;
            show_manage_home(&bot, &store, &sessions, key, query.from.id, Some(session)).await?;
        }
        (Mode::TaskList | Mode::ReviveList, "tasks:close") => {
            bot.answer_callback_query(query.id).await?;
            finish_session(&bot, &sessions, key, session).await?;
        }
        (Mode::TaskList, "tasks:reschedule") => {
            bot.answer_callback_query(query.id).await?;
            start_reschedule_with_session(&bot, &store, &sessions, key, session).await?;
        }
        (Mode::TaskList | Mode::RescheduleSelection, _) if data.starts_with("rs:select:") => {
            let Some((origin, task_id)) = parse_origin_task(data, "rs:select:") else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            bot.answer_callback_query(query.id).await?;
            show_snooze_menu(
                &bot,
                &store,
                &sessions,
                key,
                query.from.id,
                origin,
                task_id,
                true,
                message_id,
                chat_id,
            )
            .await?;
        }
        (Mode::RescheduleSelection, "rs:cancel") => {
            bot.answer_callback_query(query.id).await?;
            finish_session(&bot, &sessions, key, session).await?;
        }
        (
            Mode::SnoozeSelect {
                origin_chat_id,
                task_id,
                return_to_tasks,
            },
            "snz:custom",
        ) => {
            bot.answer_callback_query(query.id).await?;
            prompt(
                &bot,
                &sessions,
                key,
                session,
                "Enter a time to snooze, such as 3h or tomorrow's time:".into(),
                Mode::SnoozeCustom {
                    origin_chat_id,
                    task_id,
                    return_to_tasks,
                },
            )
            .await?;
        }
        (
            Mode::SnoozeSelect {
                return_to_tasks: true,
                ..
            },
            "snz:cancel",
        ) => {
            bot.answer_callback_query(query.id).await?;
            show_task_list(
                &bot,
                &store,
                &sessions,
                chat_id,
                query.from.id,
                Some(session),
            )
            .await?;
        }
        (Mode::SnoozeSelect { .. }, "snz:cancel") => {
            bot.answer_callback_query(query.id).await?;
            finish_session(&bot, &sessions, key, session).await?;
        }
        (
            Mode::SnoozeSelect {
                origin_chat_id,
                task_id,
                return_to_tasks,
            },
            _,
        ) if data.starts_with("snz:preset:") => {
            let Some(index) = parse_id(data, "snz:preset:").and_then(|n| usize::try_from(n).ok())
            else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            let spec = store
                .lock()
                .await
                .settings(query.from.id.0)
                .reschedule_presets
                .get(index)
                .cloned();
            let Some(spec) = spec else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            bot.answer_callback_query(query.id).await?;
            reschedule_task(
                &bot,
                &store,
                &sessions,
                key,
                session,
                origin_chat_id,
                task_id,
                query.from.id,
                &spec,
                return_to_tasks,
            )
            .await?;
        }
        (Mode::ReoccurHome, "rec:add") => {
            bot.answer_callback_query(query.id).await?;
            prompt(
                &bot,
                &sessions,
                key,
                session,
                "Enter a short name for the recurring task:".into(),
                Mode::ReoccurName,
            )
            .await?;
        }
        (Mode::ReoccurHome, "rec:close") => {
            bot.answer_callback_query(query.id).await?;
            finish_session(&bot, &sessions, key, session).await?;
        }
        (Mode::ReoccurHome, _) if data.starts_with("rec:edit:") => {
            let Some(id) = parse_id(data, "rec:edit:") else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            bot.answer_callback_query(query.id).await?;
            show_recurring_edit(&bot, &store, &sessions, key, session, id).await?;
        }
        (Mode::ReoccurAssignee { mut draft }, "rec:assign:everyone") => {
            draft.assignee = Some(Assignee::Everyone);
            bot.answer_callback_query(query.id).await?;
            create_recurring_definition(&bot, &store, &sessions, key, session, draft).await?;
        }
        (Mode::ReoccurAssignee { mut draft }, _) if data.starts_with("rec:assign:user:") => {
            let Some(user_id) = parse_id(data, "rec:assign:user:") else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            let participant = store
                .lock()
                .await
                .chat(chat_id)
                .participants
                .into_iter()
                .find(|participant| participant.id == user_id);
            let Some(participant) = participant else {
                bot.answer_callback_query(query.id)
                    .text("That person is no longer available")
                    .await?;
                return Ok(());
            };
            draft.assignee = Some(Assignee::User {
                id: participant.id,
                name: participant.name,
            });
            bot.answer_callback_query(query.id).await?;
            create_recurring_definition(&bot, &store, &sessions, key, session, draft).await?;
        }
        (Mode::ReoccurAssignee { .. }, "rec:cancel") => {
            bot.answer_callback_query(query.id).await?;
            finish_session(&bot, &sessions, key, session).await?;
        }
        (Mode::ReoccurEdit { id }, "rec:rename") => {
            bot.answer_callback_query(query.id).await?;
            prompt(
                &bot,
                &sessions,
                key,
                session,
                "Enter a new short name:".into(),
                Mode::ReoccurRename { id },
            )
            .await?;
        }
        (Mode::ReoccurEdit { id }, "rec:description") => {
            bot.answer_callback_query(query.id).await?;
            prompt(
                &bot,
                &sessions,
                key,
                session,
                "Enter a new description:".into(),
                Mode::ReoccurEditDescription { id },
            )
            .await?;
        }
        (Mode::ReoccurEdit { id }, "rec:time") => {
            bot.answer_callback_query(query.id).await?;
            prompt(
                &bot,
                &sessions,
                key,
                session,
                "Enter a recurring time specification:".into(),
                Mode::ReoccurEditTime { id },
            )
            .await?;
        }
        (Mode::ReoccurEdit { id }, "rec:assignee") => {
            bot.answer_callback_query(query.id).await?;
            show_recurring_assignee_menu(&bot, &store, &sessions, key, session, id).await?;
        }
        (Mode::ReoccurEdit { .. } | Mode::ReoccurEditAssignee { .. }, "rec:back") => {
            bot.answer_callback_query(query.id).await?;
            show_recurring_home(&bot, &store, &sessions, key, session.owner, Some(session)).await?;
        }
        (Mode::ReoccurEditAssignee { id }, "rec:no-assignee") => {
            let owner = session.owner;
            {
                let mut db = store.lock().await;
                find_recurring_mut(db.chat_mut(chat_id), id)
                    .context("recurring task disappeared while changing assignee")?
                    .assignee = Assignee::User {
                    id: owner.0,
                    name: "you".into(),
                };
                db.save().await?;
            }
            bot.answer_callback_query(query.id).await?;
            show_recurring_edit(&bot, &store, &sessions, key, session, id).await?;
        }
        (Mode::ReoccurEditAssignee { id }, "rec:assign:everyone") => {
            {
                let mut db = store.lock().await;
                find_recurring_mut(db.chat_mut(chat_id), id)
                    .context("recurring task disappeared while changing assignee")?
                    .assignee = Assignee::Everyone;
                db.save().await?;
            }
            bot.answer_callback_query(query.id).await?;
            show_recurring_edit(&bot, &store, &sessions, key, session, id).await?;
        }
        (Mode::ReoccurEditAssignee { id }, _) if data.starts_with("rec:assign:user:") => {
            let Some(user_id) = parse_id(data, "rec:assign:user:") else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            let participant = store
                .lock()
                .await
                .chat(chat_id)
                .participants
                .into_iter()
                .find(|participant| participant.id == user_id);
            let Some(participant) = participant else {
                bot.answer_callback_query(query.id)
                    .text("That person is no longer available")
                    .await?;
                return Ok(());
            };
            {
                let mut db = store.lock().await;
                find_recurring_mut(db.chat_mut(chat_id), id)
                    .context("recurring task disappeared while changing assignee")?
                    .assignee = Assignee::User {
                    id: participant.id,
                    name: participant.name,
                };
                db.save().await?;
            }
            bot.answer_callback_query(query.id).await?;
            show_recurring_edit(&bot, &store, &sessions, key, session, id).await?;
        }
        _ => answer_invalid(&bot, &query).await?,
    }
    Ok(())
}

async fn start_new(
    bot: &Bot,
    sessions: &SharedSessions,
    chat_id: ChatId,
    user_id: UserId,
) -> Result<()> {
    let markup = InlineKeyboardMarkup::new(vec![
        vec![button("From template · reminder", "new:template:yes")],
        vec![button("From template · no reminder", "new:template:no")],
        vec![button("Direct task · reminder", "new:direct:yes")],
        vec![button("Direct task · no reminder", "new:direct:no")],
        vec![button("Cancel", "new:cancel")],
    ]);
    let sent = bot
        .send_message(chat_id, "Choose how to create the task:")
        .reply_markup(markup)
        .await?;
    insert_session(
        sessions,
        session_key(chat_id, user_id),
        user_id,
        sent.id,
        Mode::NewStart,
    )
    .await;
    Ok(())
}

async fn show_new_templates(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
    with_reminder: bool,
) -> Result<()> {
    let templates = store.lock().await.chat(ChatId(key.0)).templates;
    if templates.is_empty() {
        bot.send_message(
            ChatId(key.0),
            "No templates are available. Choose Direct task from /new.",
        )
        .await?;
        finish_session(bot, sessions, key, session).await?;
        return Ok(());
    }
    let mut rows = templates
        .iter()
        .map(|template| {
            let reminder_icon = if template.reminder_suggestions.is_empty() {
                ""
            } else {
                " ⏰"
            };
            let user_icon = if template.default_assignee.is_some() {
                " 👤"
            } else {
                ""
            };
            vec![button(
                shorten(
                    &format!("{}{}{}", template.name, reminder_icon, user_icon),
                    60,
                ),
                format!("new:tpl:{}", template.id),
            )]
        })
        .collect::<Vec<_>>();
    rows.push(vec![button("Cancel", "new:cancel")]);
    update_session(
        bot,
        sessions,
        key,
        session,
        "Choose a task template:".into(),
        InlineKeyboardMarkup::new(rows),
        Mode::NewTemplates { with_reminder },
    )
    .await
}

async fn continue_task_creation(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
    mut draft: TaskDraft,
    with_reminder: bool,
) -> Result<()> {
    let chat_id = ChatId(key.0);
    if chat_id.0 > 0 {
        draft.assignee = Some(Assignee::User {
            id: session.owner.0,
            name: "you".into(),
        });
    } else if draft.assignee.is_none() {
        show_assignee_menu(bot, store, sessions, key, session, draft, with_reminder).await?;
        return Ok(());
    }
    after_task_assignee(bot, store, sessions, key, session, draft, with_reminder).await
}

async fn show_assignee_menu(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
    draft: TaskDraft,
    with_reminder: bool,
) -> Result<()> {
    let participants = store.lock().await.chat(ChatId(key.0)).participants;
    let mut rows = vec![vec![button(
        "Everyone in this group",
        "new:assign:everyone",
    )]];
    for participant in participants {
        rows.push(vec![button(
            shorten(&participant_label(&participant), 60),
            format!("new:assign:user:{}", participant.id),
        )]);
    }
    rows.push(vec![button("Cancel", "new:cancel")]);
    update_session(
        bot,
        sessions,
        key,
        session,
        "Choose who is responsible for this task:".into(),
        InlineKeyboardMarkup::new(rows),
        Mode::NewAssign {
            draft,
            with_reminder,
        },
    )
    .await
}

async fn after_task_assignee(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
    draft: TaskDraft,
    with_reminder: bool,
) -> Result<()> {
    if !with_reminder {
        create_task(bot, store, sessions, key, session, draft, None).await
    } else {
        let suggestions = draft.reminder_suggestions.clone();
        if suggestions.is_empty() {
            prompt(
                bot,
                sessions,
                key,
                session,
                "Enter a reminder time, such as 3h, 8:30, or monday, 8:30:".into(),
                Mode::NewTime {
                    draft,
                    choices: Vec::new(),
                },
            )
            .await
        } else {
            let mut rows = suggestions
                .iter()
                .enumerate()
                .map(|(index, suggestion)| {
                    vec![button(suggestion.clone(), format!("new:time:{index}"))]
                })
                .collect::<Vec<_>>();
            rows.push(vec![button("Enter a different time", "new:custom")]);
            rows.push(vec![button("Cancel", "new:cancel")]);
            update_session(
                bot,
                sessions,
                key,
                session,
                "Choose a suggested reminder time or enter another:".into(),
                InlineKeyboardMarkup::new(rows),
                Mode::NewTime {
                    draft,
                    choices: suggestions,
                },
            )
            .await
        }
    }
}

async fn create_task(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
    draft: TaskDraft,
    reminder_spec: Option<&str>,
) -> Result<()> {
    let chat_id = ChatId(key.0);
    let settings = store.lock().await.settings(draft.creator_id);
    let zone = time::parse_zone(&settings.time_zone)?;
    let reminder = match reminder_spec {
        Some(spec) => {
            let parsed = time::TimeSpec::parse(spec)?;
            let due_at = parsed.resolve(unix_now(), zone)?;
            Some(Reminder {
                due_at,
                local_spec: spec.trim().to_ascii_lowercase(),
                time_zone: zone.name().to_string(),
                next_notification_at: Some(due_at),
                sent_count: 0,
                delivery_failed: false,
                notifications: Vec::new(),
            })
        }
        None => None,
    };
    let assignee = draft.assignee.context("task assignee was not selected")?;
    let task_id = {
        let mut db = store.lock().await;
        let chat = db.chat_mut(chat_id);
        let id = chat
            .tasks
            .iter()
            .map(|task| task.id)
            .max()
            .unwrap_or(0)
            .max(chat.next_task_id)
            .checked_add(1)
            .context("task id space exhausted")?;
        chat.next_task_id = id;
        chat.tasks.push(Task {
            id,
            origin_chat_id: chat_id.0,
            creator_id: draft.creator_id,
            assignee: assignee.clone(),
            description: draft.description.clone(),
            display_name: draft.display_name.clone(),
            status: TaskStatus::Open,
            created_at: unix_now(),
            completed_at: None,
            time_zone: zone.name().to_string(),
            reminder: reminder.clone(),
            recurring_id: None,
            occurrence_key: None,
        });
        db.save().await?;
        id
    };
    let mut summary = format!(
        "Task #{} created: {}",
        task_id,
        task_title(draft.display_name.as_deref(), &draft.description)
    );
    if let Some(reminder) = reminder {
        let local_due = time::format_local(reminder.due_at, zone)?;
        summary.push_str(&format!(
            "\n⏰ {} ({})",
            local_due,
            remaining(reminder.due_at.saturating_sub(unix_now()))
        ));
    }
    summary.push_str(&format!("\nAssigned to {}.", assignee_label(&assignee)));
    finish_with_text(bot, sessions, key, session, &summary).await
}

async fn start_template_menu(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    chat_id: ChatId,
    user_id: UserId,
) -> Result<()> {
    show_template_home(
        bot,
        store,
        sessions,
        session_key(chat_id, user_id),
        user_id,
        None,
    )
    .await
}

async fn show_template_home(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    owner: UserId,
    session: Option<Session>,
) -> Result<()> {
    let chat = store.lock().await.chat(ChatId(key.0));
    let mut rows = vec![vec![button("Add template", "tpl:add")]];
    for template in &chat.templates {
        let mut label = template.name.clone();
        if !template.reminder_suggestions.is_empty() {
            label.push_str(" ⏰");
        }
        if template.default_assignee.is_some() {
            label.push_str(" 👤");
        }
        rows.push(vec![button(
            shorten(&label, 60),
            format!("tpl:edit:{}", template.id),
        )]);
    }
    rows.push(vec![button("Close", "tpl:close")]);
    let text = if chat.templates.is_empty() {
        "No templates yet. Add one to make it available in /new.".into()
    } else {
        format!(
            "Templates:\n{}",
            chat.templates
                .iter()
                .map(|template| format!("• {}", template.name))
                .collect::<Vec<_>>()
                .join("\n")
        )
    };
    render_or_send(
        bot,
        sessions,
        key,
        owner,
        session,
        text,
        InlineKeyboardMarkup::new(rows),
        Mode::TemplateHome,
    )
    .await
}

async fn show_template_edit(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
    id: u64,
) -> Result<()> {
    let template = store
        .lock()
        .await
        .chat(ChatId(key.0))
        .templates
        .into_iter()
        .find(|template| template.id == id);
    let Some(template) = template else {
        return finish_with_text(
            bot,
            sessions,
            key,
            session,
            "That template no longer exists.",
        )
        .await;
    };
    let mut rows = vec![
        vec![button("Change short name", "tpl:rename")],
        vec![button("Change description", "tpl:description")],
        vec![button("Add reminder suggestion", "tpl:add-time")],
    ];
    for (index, suggestion) in template.reminder_suggestions.iter().enumerate() {
        rows.push(vec![button(
            format!("Remove {suggestion}"),
            format!("tpl:remove-time:{index}"),
        )]);
    }
    rows.push(vec![button("Default assignee", "tpl:default")]);
    rows.push(vec![button("Delete template", "tpl:delete")]);
    rows.push(vec![button("Back", "tpl:back")]);
    let default = template
        .default_assignee
        .as_ref()
        .map(assignee_label)
        .unwrap_or_else(|| "none".into());
    update_session(
        bot,
        sessions,
        key,
        session,
        format!(
            "Editing {}\n\n{}\n\nReminder suggestions: {}\nDefault assignee: {}",
            template.name,
            template.description,
            template
                .reminder_suggestions
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
                .if_empty("none"),
            default
        ),
        InlineKeyboardMarkup::new(rows),
        Mode::TemplateEdit { id },
    )
    .await
}

async fn show_template_default_menu(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
    id: u64,
) -> Result<()> {
    let mut rows = Vec::new();
    for participant in store.lock().await.chat(ChatId(key.0)).participants {
        rows.push(vec![button(
            participant_label(&participant),
            format!("tpl:user:{}", participant.id),
        )]);
    }
    rows.push(vec![button("No predefined user", "tpl:no-default")]);
    rows.push(vec![button("Back", "tpl:back")]);
    update_session(
        bot,
        sessions,
        key,
        session,
        "Choose the default assignee:".into(),
        InlineKeyboardMarkup::new(rows),
        Mode::TemplateDefaultAssignee { id },
    )
    .await
}

async fn create_template(
    store: &SharedStore,
    chat_id: ChatId,
    name: String,
    description: String,
) -> Result<u64> {
    let mut db = store.lock().await;
    let chat = db.chat_mut(chat_id);
    let id = chat
        .templates
        .iter()
        .map(|template| template.id)
        .max()
        .unwrap_or(0)
        .max(chat.next_template_id)
        .checked_add(1)
        .context("template id space exhausted")?;
    chat.next_template_id = id;
    chat.templates.push(Template {
        id,
        name,
        description,
        reminder_suggestions: Vec::new(),
        default_assignee: None,
    });
    db.save().await?;
    Ok(id)
}

fn find_template_mut(chat: &mut ChatData, id: u64) -> Option<&mut Template> {
    chat.templates.iter_mut().find(|template| template.id == id)
}

async fn show_manage_home(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    owner: UserId,
    session: Option<Session>,
) -> Result<()> {
    let settings = store.lock().await.settings(owner.0);
    let text = format!(
        "Your settings\nTime zone: {}\nCleanup time: {}\nReschedule times: {}\nSilent spans: {}",
        settings.time_zone,
        settings.cleanup_time,
        settings.reschedule_presets.join(", ").if_empty("none"),
        settings
            .silent_spans
            .iter()
            .map(|span| format!("{} - {}", span.from, span.until))
            .collect::<Vec<_>>()
            .join("\n")
            .if_empty("none")
    );
    let markup = InlineKeyboardMarkup::new(vec![
        vec![button("Add rescheduling time", "mg:add-reminder")],
        vec![button("Remove rescheduling time", "mg:remove-reminder")],
        vec![button("Add silent time span", "mg:add-silent")],
        vec![button("Remove silent time span", "mg:remove-silent")],
        vec![button("Set time zone", "mg:timezone")],
        vec![button("Set cleanup time", "mg:cleanup")],
        vec![button("Close", "mg:close")],
    ]);
    render_or_send(
        bot,
        sessions,
        key,
        owner,
        session,
        text,
        markup,
        Mode::ManageHome,
    )
    .await
}

async fn show_remove_reschedule(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
) -> Result<()> {
    let settings = store.lock().await.settings(session.owner.0);
    let mut rows = settings
        .reschedule_presets
        .iter()
        .enumerate()
        .map(|(index, value)| vec![button(format!("Remove {value}"), format!("mg:rr:{index}"))])
        .collect::<Vec<_>>();
    rows.push(vec![button("Back", "mg:back")]);
    update_session(
        bot,
        sessions,
        key,
        session,
        "Choose a rescheduling time to remove:".into(),
        InlineKeyboardMarkup::new(rows),
        Mode::ManageRemoveReschedule,
    )
    .await
}

async fn show_remove_silent(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
) -> Result<()> {
    let settings = store.lock().await.settings(session.owner.0);
    let mut rows = settings
        .silent_spans
        .iter()
        .enumerate()
        .map(|(index, span)| {
            vec![button(
                format!("Remove {} - {}", span.from, span.until),
                format!("mg:rs:{index}"),
            )]
        })
        .collect::<Vec<_>>();
    rows.push(vec![button("Back", "mg:back")]);
    update_session(
        bot,
        sessions,
        key,
        session,
        "Choose a silent time span to remove:".into(),
        InlineKeyboardMarkup::new(rows),
        Mode::ManageRemoveSilent,
    )
    .await
}

async fn show_task_list(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    chat_id: ChatId,
    user_id: UserId,
    session: Option<Session>,
) -> Result<()> {
    let (mut tasks, group_titles) = {
        let db = store.lock().await;
        let tasks = visible_tasks(&db.data, chat_id, user_id);
        let group_titles = tasks
            .iter()
            .filter(|task| task.origin_chat_id < 0)
            .map(|task| {
                let title = db
                    .chat(ChatId(task.origin_chat_id))
                    .title
                    .unwrap_or_else(|| format!("group {}", task.origin_chat_id));
                (task.origin_chat_id, title)
            })
            .collect::<HashMap<_, _>>();
        (tasks, group_titles)
    };
    sort_completed_first(&mut tasks);
    if tasks.is_empty() {
        return send_or_finish_text(
            bot,
            sessions,
            session_key(chat_id, user_id),
            session,
            "There are no tasks here.",
        )
        .await;
    }

    let settings = store.lock().await.settings(user_id.0);
    let zone = time::parse_zone(&settings.time_zone)?;
    let now = unix_now();
    let mut rows = Vec::new();
    let mut completed_details = Vec::new();
    let mut active_details = Vec::new();
    for task in tasks {
        let short_name = task.display_name.as_deref().filter(|name| !name.is_empty());
        let assignee = task_list_assignee(chat_id, &task.assignee);
        let reminder = if task.status == TaskStatus::Open {
            if let Some(reminder) = &task.reminder {
                Some(format!(
                    "⏰ {} ({} remaining)",
                    time::format_local(reminder.due_at, zone)?,
                    remaining(reminder.due_at.saturating_sub(now))
                ))
            } else {
                None
            }
        } else {
            None
        };
        let (prefix, action) = match task.status {
            TaskStatus::Open => ("☐", "done"),
            TaskStatus::Completed => ("☑", "reopen"),
        };
        if task.status == TaskStatus::Open {
            rows.push(vec![button(
                shorten(&format!("{prefix} {}{assignee}", task.description), 60),
                format!("task:{action}:{}:{}", task.origin_chat_id, task.id),
            )]);
        }
        let origin = if chat_id.0 > 0 && task.origin_chat_id < 0 {
            format!(
                " [{}]",
                group_titles
                    .get(&task.origin_chat_id)
                    .expect("group title was collected for every group task")
            )
        } else {
            String::new()
        };
        let detail = task_list_entry(
            prefix,
            short_name,
            &task.description,
            &assignee,
            &origin,
            reminder.as_deref(),
        );
        if task.status == TaskStatus::Completed {
            completed_details.push(detail);
        } else {
            active_details.push(detail);
        }
    }
    let mut sections = Vec::new();
    if !completed_details.is_empty() {
        sections.push(format!("Completed:\n{}", completed_details.join("\n")));
    }
    if !active_details.is_empty() {
        sections.push(format!("Active:\n{}", active_details.join("\n")));
    }
    let text = format!("Tasks:\n{}", sections.join("\n\n"));
    let key = session_key(chat_id, user_id);
    if rows.is_empty() {
        return send_or_finish_text(bot, sessions, key, session, &text).await;
    }
    if chat_id.0 < 0 {
        rows.push(vec![button("Reschedule a reminder", "tasks:reschedule")]);
    }
    rows.push(vec![button("Close", "tasks:close")]);
    if let Some(session) = session {
        update_session(
            bot,
            sessions,
            key,
            session,
            text,
            InlineKeyboardMarkup::new(rows),
            Mode::TaskList,
        )
        .await
    } else {
        let sent = bot
            .send_message(chat_id, text)
            .reply_markup(InlineKeyboardMarkup::new(rows))
            .await?;
        insert_session(sessions, key, user_id, sent.id, Mode::TaskList).await;
        Ok(())
    }
}

async fn show_revive_list(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    chat_id: ChatId,
    user_id: UserId,
    session: Option<Session>,
) -> Result<()> {
    let (tasks, group_titles) = {
        let db = store.lock().await;
        let tasks = visible_tasks(&db.data, chat_id, user_id)
            .into_iter()
            .filter(|task| task.status == TaskStatus::Completed)
            .collect::<Vec<_>>();
        let group_titles = tasks
            .iter()
            .filter(|task| task.origin_chat_id < 0)
            .map(|task| {
                let title = db
                    .chat(ChatId(task.origin_chat_id))
                    .title
                    .unwrap_or_else(|| format!("group {}", task.origin_chat_id));
                (task.origin_chat_id, title)
            })
            .collect::<HashMap<_, _>>();
        (tasks, group_titles)
    };

    if tasks.is_empty() {
        return send_or_finish_text(
            bot,
            sessions,
            session_key(chat_id, user_id),
            session,
            "There are no completed tasks here.",
        )
        .await;
    }

    let mut rows = Vec::new();
    let mut details = Vec::new();
    for task in tasks {
        let assignee = task_list_assignee(chat_id, &task.assignee);
        let origin = if chat_id.0 > 0 && task.origin_chat_id < 0 {
            format!(
                " [{}]",
                group_titles
                    .get(&task.origin_chat_id)
                    .expect("group title was collected for every group task")
            )
        } else {
            String::new()
        };
        rows.push(vec![button(
            shorten(&format!("{}{}", task.description, assignee), 60),
            format!("task:reopen:{}:{}", task.origin_chat_id, task.id),
        )]);
        details.push(task_list_entry(
            "☑",
            task.display_name.as_deref(),
            &task.description,
            &assignee,
            &origin,
            None,
        ));
    }
    rows.push(vec![button("Close", "tasks:close")]);
    let text = format!("Completed tasks:\n{}", details.join("\n"));
    let key = session_key(chat_id, user_id);
    if let Some(session) = session {
        update_session(
            bot,
            sessions,
            key,
            session,
            text,
            InlineKeyboardMarkup::new(rows),
            Mode::ReviveList,
        )
        .await
    } else {
        let sent = bot
            .send_message(chat_id, text)
            .reply_markup(InlineKeyboardMarkup::new(rows))
            .await?;
        insert_session(sessions, key, user_id, sent.id, Mode::ReviveList).await;
        Ok(())
    }
}

async fn start_reschedule(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    chat_id: ChatId,
    user_id: UserId,
) -> Result<()> {
    let tasks = {
        let db = store.lock().await;
        visible_tasks(&db.data, chat_id, user_id)
            .into_iter()
            .filter(|task| {
                task.status == TaskStatus::Open
                    && task.reminder.is_some()
                    && task_can_be_managed(&db.data, task, chat_id, user_id)
            })
            .collect::<Vec<_>>()
    };
    if tasks.is_empty() {
        bot.send_message(chat_id, "There are no active task reminders to reschedule.")
            .await?;
        return Ok(());
    }
    let rows = tasks
        .iter()
        .map(|task| {
            vec![button(
                shorten(
                    &task_title(task.display_name.as_deref(), &task.description),
                    60,
                ),
                format!("rs:select:{}:{}", task.origin_chat_id, task.id),
            )]
        })
        .chain(std::iter::once(vec![button("Cancel", "rs:cancel")]))
        .collect::<Vec<_>>();
    let sent = bot
        .send_message(chat_id, "Choose a task whose reminder to reschedule:")
        .reply_markup(InlineKeyboardMarkup::new(rows))
        .await?;
    insert_session(
        sessions,
        session_key(chat_id, user_id),
        user_id,
        sent.id,
        Mode::RescheduleSelection,
    )
    .await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn show_snooze_menu(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    user_id: UserId,
    origin_chat_id: i64,
    task_id: u64,
    return_to_tasks: bool,
    message_id: teloxide::types::MessageId,
    message_chat_id: ChatId,
) -> Result<()> {
    let task = get_task(store, origin_chat_id, task_id).await;
    let Some(task) = task else {
        bot.send_message(message_chat_id, "This task is no longer available.")
            .await?;
        return Ok(());
    };
    let presets = store.lock().await.settings(user_id.0).reschedule_presets;
    let mut rows = presets
        .iter()
        .enumerate()
        .map(|(index, value)| vec![button(value.clone(), format!("snz:preset:{index}"))])
        .collect::<Vec<_>>();
    rows.push(vec![button("Enter a custom time", "snz:custom")]);
    rows.push(vec![button("Cancel", "snz:cancel")]);
    let owner = user_id;
    let sent_or_edit = bot
        .edit_message_reply_markup(message_chat_id, message_id)
        .reply_markup(InlineKeyboardMarkup::new(rows))
        .await;
    if let Err(error) = sent_or_edit {
        debug!("could not replace task reminder buttons with snooze choices: {error}");
        let sent = bot
            .send_message(message_chat_id, "Choose a snooze time:")
            .reply_markup(InlineKeyboardMarkup::new(vec![vec![button(
                "Enter a custom time",
                "snz:custom",
            )]]))
            .await?;
        insert_session(
            sessions,
            key,
            owner,
            sent.id,
            Mode::SnoozeSelect {
                origin_chat_id,
                task_id,
                return_to_tasks,
            },
        )
        .await;
        return Ok(());
    }
    sessions.lock().await.insert(
        key,
        Session {
            message_id,
            reply_to_message_id: None,
            owner,
            mode: Mode::SnoozeSelect {
                origin_chat_id,
                task_id,
                return_to_tasks,
            },
        },
    );
    let _ = task;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn reschedule_task(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
    origin_chat_id: i64,
    task_id: u64,
    user_id: UserId,
    spec: &str,
    return_to_tasks: bool,
) -> Result<()> {
    let (task, can_manage) =
        get_task_with_permission(store, origin_chat_id, task_id, ChatId(key.0), user_id).await;
    let Some(task) = task else {
        bot.send_message(ChatId(key.0), "This task is no longer available.")
            .await?;
        return Ok(());
    };
    if task.status != TaskStatus::Open || !can_manage {
        bot.send_message(ChatId(key.0), "You cannot reschedule this task.")
            .await?;
        return Ok(());
    }
    let reminder = task
        .reminder
        .as_ref()
        .context("task has no reminder to reschedule")?;
    let zone = time::parse_zone(&reminder.time_zone)?;
    let due_at = time::TimeSpec::parse(spec)?.resolve(unix_now(), zone)?;
    {
        let mut db = store.lock().await;
        let task = find_task_mut(db.chat_mut(ChatId(origin_chat_id)), task_id)
            .context("task disappeared while rescheduling")?;
        let reminder = task
            .reminder
            .as_mut()
            .context("task reminder disappeared while rescheduling")?;
        reminder.due_at = due_at;
        reminder.local_spec = spec.to_ascii_lowercase();
        reminder.next_notification_at = Some(due_at);
        reminder.sent_count = 0;
        reminder.delivery_failed = false;
        reminder.notifications.clear();
        task.status = TaskStatus::Open;
        task.completed_at = None;
        db.save().await?;
    }
    if return_to_tasks {
        show_task_list(bot, store, sessions, ChatId(key.0), user_id, Some(session)).await?;
    } else {
        let display_zone = time::parse_zone(&store.lock().await.settings(user_id.0).time_zone)?;
        let display = time::format_local(due_at, display_zone)?;
        if let Some(reply_to_message_id) = session.reply_to_message_id {
            bot.send_message(ChatId(key.0), format!("Reminder snoozed until {display}."))
                .reply_parameters(ReplyParameters::new(reply_to_message_id))
                .await?;
        } else {
            bot.edit_message_text(
                ChatId(key.0),
                session.message_id,
                format!("Reminder snoozed until {display}."),
            )
            .reply_markup(InlineKeyboardMarkup::default())
            .await?;
        }
        sessions.lock().await.remove(&key);
    }
    Ok(())
}

async fn handle_ok_reply(
    bot: &Bot,
    store: &SharedStore,
    message: &Message,
    user_id: UserId,
) -> Result<bool> {
    let candidates = {
        let db = store.lock().await;
        db.data
            .chats
            .values()
            .flat_map(|chat| chat.tasks.iter())
            .filter(|task| {
                task.status == TaskStatus::Open
                    && task.reminder.is_some()
                    && task_can_be_managed(&db.data, task, message.chat.id, user_id)
            })
            .filter_map(|task| {
                let reminder = task.reminder.as_ref()?;
                let matches_delivery = reminder.notifications.iter().any(|sent| {
                    sent.chat_id == message.chat.id.0
                        && message
                            .reply_to_message()
                            .is_some_and(|reply| reply.id.0 == sent.message_id)
                });
                let sent_here = reminder
                    .notifications
                    .iter()
                    .any(|sent| sent.chat_id == message.chat.id.0);
                (matches_delivery || (message.reply_to_message().is_none() && sent_here))
                    .then_some((task.origin_chat_id, task.id))
            })
            .collect::<Vec<_>>()
    };
    match candidates.as_slice() {
        [] => Ok(false),
        [(origin, id)] => {
            set_task_status(
                store,
                *origin,
                *id,
                user_id,
                message.chat.id,
                TaskStatus::Completed,
            )
            .await?;
            bot.send_message(message.chat.id, "Task completed.").await?;
            Ok(true)
        }
        _ => {
            bot.send_message(
                message.chat.id,
                "More than one reminder is active here. Reply `OK` to the specific reminder.",
            )
            .await?;
            Ok(true)
        }
    }
}

fn is_ok_reply(text: &str) -> bool {
    text.trim().eq_ignore_ascii_case("OK")
}

fn parse_task_action(data: &str) -> Option<(&str, i64, u64)> {
    let mut parts = data.split(':');
    if parts.next()? != "task" {
        return None;
    }
    let action = parts.next()?;
    let origin = parts.next()?.parse().ok()?;
    let task_id = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((action, origin, task_id))
}

fn parse_origin_task(data: &str, prefix: &str) -> Option<(i64, u64)> {
    let rest = data.strip_prefix(prefix)?;
    let (origin, task_id) = rest.split_once(':')?;
    Some((origin.parse().ok()?, task_id.parse().ok()?))
}

fn user_in_chat(data: &Database, origin_chat_id: i64, user_id: UserId) -> bool {
    data.chats
        .get(&origin_chat_id.to_string())
        .is_some_and(|chat| chat.participants.iter().any(|p| p.id == user_id.0))
}

fn task_list_assignee(chat_id: ChatId, assignee: &Assignee) -> String {
    if chat_id.0 < 0 || matches!(assignee, Assignee::Everyone) {
        format!(" — {}", assignee_label(assignee))
    } else {
        String::new()
    }
}

fn visible_tasks(data: &Database, chat_id: ChatId, user_id: UserId) -> Vec<Task> {
    let mut tasks = data
        .chats
        .values()
        .flat_map(|chat| chat.tasks.iter())
        .filter(|task| {
            if chat_id.0 < 0 {
                task.origin_chat_id == chat_id.0
            } else {
                (task.origin_chat_id == chat_id.0 && task.creator_id == user_id.0)
                    || matches!(&task.assignee, Assignee::User { id, .. } if *id == user_id.0)
                    || (chat_id.0 == user_id.0 as i64
                        && task.origin_chat_id < 0
                        && matches!(&task.assignee, Assignee::Everyone)
                        && user_in_chat(data, task.origin_chat_id, user_id))
            }
        })
        .cloned()
        .collect::<Vec<_>>();
    tasks.sort_by_key(|task| {
        (
            task.status == TaskStatus::Completed,
            task.reminder.is_none(),
            task.id,
        )
    });
    tasks
}

fn sort_completed_first(tasks: &mut [Task]) {
    tasks.sort_by_key(|task| {
        (
            task.status != TaskStatus::Completed,
            task.reminder.is_none(),
            task.id,
        )
    });
}

async fn get_task(store: &SharedStore, origin_chat_id: i64, task_id: u64) -> Option<Task> {
    store
        .lock()
        .await
        .chat(ChatId(origin_chat_id))
        .tasks
        .into_iter()
        .find(|task| task.id == task_id)
}

async fn get_task_with_permission(
    store: &SharedStore,
    origin_chat_id: i64,
    task_id: u64,
    current_chat_id: ChatId,
    user_id: UserId,
) -> (Option<Task>, bool) {
    let db = store.lock().await;
    let task = db
        .chat(ChatId(origin_chat_id))
        .tasks
        .into_iter()
        .find(|task| task.id == task_id);
    let can_manage = task
        .as_ref()
        .is_some_and(|task| task_can_be_managed(&db.data, task, current_chat_id, user_id));
    (task, can_manage)
}

fn find_task_mut(chat: &mut ChatData, task_id: u64) -> Option<&mut Task> {
    chat.tasks.iter_mut().find(|task| task.id == task_id)
}

fn task_can_be_managed(
    data: &Database,
    task: &Task,
    current_chat_id: ChatId,
    user_id: UserId,
) -> bool {
    if task.origin_chat_id < 0 && current_chat_id.0 == task.origin_chat_id {
        return user_in_chat(data, task.origin_chat_id, user_id);
    }
    match &task.assignee {
        Assignee::Everyone => {
            current_chat_id.0 > 0
                && current_chat_id.0 == user_id.0 as i64
                && task.origin_chat_id < 0
                && user_in_chat(data, task.origin_chat_id, user_id)
        }
        Assignee::User { id, .. } => {
            *id == user_id.0
                && (task.origin_chat_id == current_chat_id.0 || *id as i64 == current_chat_id.0)
        }
    }
}

async fn set_task_status(
    store: &SharedStore,
    origin_chat_id: i64,
    task_id: u64,
    user_id: UserId,
    current_chat_id: ChatId,
    status: TaskStatus,
) -> Result<bool> {
    let now = unix_now();
    let mut db = store.lock().await;
    let can_manage = {
        let Some(task) = db
            .chat(ChatId(origin_chat_id))
            .tasks
            .into_iter()
            .find(|task| task.id == task_id)
        else {
            return Ok(false);
        };
        task_can_be_managed(&db.data, &task, current_chat_id, user_id)
    };
    if !can_manage {
        return Ok(false);
    }
    let Some(task) = find_task_mut(db.chat_mut(ChatId(origin_chat_id)), task_id) else {
        return Ok(false);
    };
    if task.status == status {
        return Ok(false);
    }
    task.status = status.clone();
    match status {
        TaskStatus::Completed => {
            task.completed_at = Some(now);
            if let Some(reminder) = task.reminder.as_mut() {
                reminder.next_notification_at = None;
            }
        }
        TaskStatus::Open => {
            task.completed_at = None;
            if let Some(reminder) = task.reminder.as_mut() {
                reminder.next_notification_at = Some(reminder.due_at.max(now));
                reminder.sent_count = 0;
                reminder.delivery_failed = false;
                reminder.notifications.clear();
            }
        }
    }
    db.save().await?;
    Ok(true)
}

fn help_text() -> String {
    let header = format!("Task Reminder Bot {LONG_VERSION}");
    format!(
        "Create tasks, set reminders, and manage templates.\n\n{}",
        Command::descriptions().global_description(&header)
    )
}

fn task_title(display_name: Option<&str>, description: &str) -> String {
    match display_name.filter(|name| !name.is_empty()) {
        Some(name) => format!("{name}: {description}"),
        None => description.to_string(),
    }
}

fn task_list_entry(
    prefix: &str,
    display_name: Option<&str>,
    description: &str,
    assignee: &str,
    origin: &str,
    reminder: Option<&str>,
) -> String {
    let display_name = display_name.filter(|name| !name.is_empty());
    let mut lines = vec![format!(
        "{prefix} {}{assignee}{origin}",
        display_name.unwrap_or(description)
    )];
    if display_name.is_some() {
        lines.push(format!("   {description}"));
    }
    if let Some(reminder) = reminder {
        lines.push(format!("   {reminder}"));
    }
    lines.join("\n")
}

fn assignee_label(assignee: &Assignee) -> String {
    match assignee {
        Assignee::Everyone => "everyone".into(),
        Assignee::User { name, .. } => name.clone(),
    }
}

async fn start_recurring_menu(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    chat_id: ChatId,
    user_id: UserId,
) -> Result<()> {
    show_recurring_home(
        bot,
        store,
        sessions,
        session_key(chat_id, user_id),
        user_id,
        None,
    )
    .await
}

async fn show_recurring_home(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    owner: UserId,
    session: Option<Session>,
) -> Result<()> {
    let recurring = store.lock().await.chat(ChatId(key.0)).recurring;
    let mut rows = vec![vec![button("Create recurring task", "rec:add")]];
    rows.extend(recurring.iter().map(|item| {
        vec![button(
            shorten(&item.name, 60),
            format!("rec:edit:{}", item.id),
        )]
    }));
    rows.push(vec![button("Close", "rec:close")]);
    let text = if recurring.is_empty() {
        "No recurring tasks yet. Create one to add tasks automatically.".into()
    } else {
        format!(
            "Recurring tasks:\n{}",
            recurring
                .iter()
                .map(|item| format!(
                    "• {} — {} — {}",
                    item.name,
                    item.time_spec,
                    assignee_label(&item.assignee)
                ))
                .collect::<Vec<_>>()
                .join("\n")
        )
    };
    render_or_send(
        bot,
        sessions,
        key,
        owner,
        session,
        text,
        InlineKeyboardMarkup::new(rows),
        Mode::ReoccurHome,
    )
    .await
}

async fn continue_recurring_creation(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
    mut draft: RecurringDraft,
) -> Result<()> {
    if key.0 > 0 {
        draft.assignee = Some(Assignee::User {
            id: session.owner.0,
            name: "you".into(),
        });
        create_recurring_definition(bot, store, sessions, key, session, draft).await
    } else {
        let participants = store.lock().await.chat(ChatId(key.0)).participants;
        let mut rows = Vec::new();
        if key.0 < 0 {
            rows.push(vec![button(
                "Everyone in this group",
                "rec:assign:everyone",
            )]);
        }
        rows.extend(participants.into_iter().map(|participant| {
            vec![button(
                participant_label(&participant),
                format!("rec:assign:user:{}", participant.id),
            )]
        }));
        rows.push(vec![button("Cancel", "rec:cancel")]);
        update_session(
            bot,
            sessions,
            key,
            session,
            "Assign this recurring task to:".into(),
            InlineKeyboardMarkup::new(rows),
            Mode::ReoccurAssignee { draft },
        )
        .await
    }
}

async fn create_recurring_definition(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
    draft: RecurringDraft,
) -> Result<()> {
    let settings = store.lock().await.settings(session.owner.0);
    let zone = time::parse_zone(&settings.time_zone)?;
    let rule = match time::TimeSpec::parse(&draft.time_spec)? {
        time::TimeSpec::Absolute(rule) => rule,
        time::TimeSpec::Duration(_) => {
            anyhow::bail!("Recurring tasks require an absolute local-time rule.")
        }
    };
    let next_at = time::next_occurrence(&rule, unix_now(), zone)
        .context("could not calculate the next recurring occurrence")?
        .timestamp() as u64;
    let assignee = draft
        .assignee
        .context("recurring-task assignee was not selected")?;
    let id = {
        let mut db = store.lock().await;
        let chat = db.chat_mut(ChatId(key.0));
        let id = chat
            .recurring
            .iter()
            .map(|item| item.id)
            .max()
            .unwrap_or(0)
            .max(chat.next_recurring_id)
            .checked_add(1)
            .context("recurring-task id space exhausted")?;
        chat.next_recurring_id = id;
        chat.recurring.push(RecurringDefinition {
            id,
            name: draft.name,
            description: draft.description,
            time_spec: draft.time_spec,
            assignee,
            creator_id: session.owner.0,
            time_zone: zone.name().to_string(),
            next_at,
            enabled: true,
        });
        db.save().await?;
        id
    };
    show_recurring_edit(bot, store, sessions, key, session, id).await
}

async fn show_recurring_edit(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
    id: u64,
) -> Result<()> {
    let recurring = store
        .lock()
        .await
        .chat(ChatId(key.0))
        .recurring
        .into_iter()
        .find(|item| item.id == id);
    let Some(recurring) = recurring else {
        return finish_with_text(
            bot,
            sessions,
            key,
            session,
            "That recurring task no longer exists.",
        )
        .await;
    };
    let zone = time::parse_zone(&recurring.time_zone)?;
    let next_at = time::format_local(recurring.next_at, zone)?;
    let rows = vec![
        vec![button("Change short name", "rec:rename")],
        vec![button("Change description", "rec:description")],
        vec![button("Change time specification", "rec:time")],
        vec![button("Change assignee", "rec:assignee")],
        vec![button("Back", "rec:back")],
    ];
    update_session(
        bot,
        sessions,
        key,
        session,
        format!(
            "Editing recurring task {}\n\n{}\nTime: {}\nNext occurrence: {}\nAssignee: {}",
            recurring.name,
            recurring.description,
            recurring.time_spec,
            next_at,
            assignee_label(&recurring.assignee)
        ),
        InlineKeyboardMarkup::new(rows),
        Mode::ReoccurEdit { id },
    )
    .await
}

async fn show_recurring_assignee_menu(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
    id: u64,
) -> Result<()> {
    let participants = store.lock().await.chat(ChatId(key.0)).participants;
    let mut rows = vec![vec![button(
        "Everyone in this group",
        "rec:assign:everyone",
    )]];
    rows.extend(participants.into_iter().map(|participant| {
        vec![button(
            participant_label(&participant),
            format!("rec:assign:user:{}", participant.id),
        )]
    }));
    if key.0 > 0 {
        rows.push(vec![button("Assign to me", "rec:no-assignee")]);
    }
    rows.push(vec![button("Back", "rec:back")]);
    update_session(
        bot,
        sessions,
        key,
        session,
        "Choose the assignee:".into(),
        InlineKeyboardMarkup::new(rows),
        Mode::ReoccurEditAssignee { id },
    )
    .await
}

fn find_recurring_mut(chat: &mut ChatData, id: u64) -> Option<&mut RecurringDefinition> {
    chat.recurring.iter_mut().find(|item| item.id == id)
}

async fn show_task_list_for_reschedule(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
) -> Result<()> {
    let tasks = {
        let db = store.lock().await;
        visible_tasks(&db.data, ChatId(key.0), session.owner)
            .into_iter()
            .filter(|task| {
                task.status == TaskStatus::Open
                    && task.reminder.is_some()
                    && task_can_be_managed(&db.data, task, ChatId(key.0), session.owner)
            })
            .collect::<Vec<_>>()
    };
    if tasks.is_empty() {
        return finish_with_text(
            bot,
            sessions,
            key,
            session,
            "There are no reminders to reschedule.",
        )
        .await;
    }
    let mut rows = tasks
        .iter()
        .map(|task| {
            vec![button(
                shorten(
                    &task_title(task.display_name.as_deref(), &task.description),
                    60,
                ),
                format!("rs:select:{}:{}", task.origin_chat_id, task.id),
            )]
        })
        .collect::<Vec<_>>();
    rows.push(vec![button("Cancel", "rs:cancel")]);
    update_session(
        bot,
        sessions,
        key,
        session,
        "Choose a reminder to reschedule:".into(),
        InlineKeyboardMarkup::new(rows),
        Mode::RescheduleSelection,
    )
    .await
}

async fn start_reschedule_with_session(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
) -> Result<()> {
    show_task_list_for_reschedule(bot, store, sessions, key, session).await
}

// Returns false if interrupted (ctrl-c), else true.
async fn sleep_interruptible(delay: Duration, shutdown_rx: &mut watch::Receiver<bool>) -> bool {
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    return false;
                }
            }
            _ = sleep(delay) => {
                debug!("Retry after {} second(s)", delay.as_secs_f32());
                return true;
            }
        }
    }
}

async fn periodic_handler(bot: Bot, store: SharedStore, mut shutdown_rx: watch::Receiver<bool>) {
    debug!(
        "periodic task handler started with a {} second interval",
        PERIODIC_INTERVAL_SECONDS
    );
    let mut running = true;
    while running {
        debug!("starting periodic task tick");
        if let Err(error) = periodic_tick(&bot, &store).await {
            error!("periodic task handler failed: {error:#}");
        }
        running = sleep_interruptible(
            Duration::from_secs(PERIODIC_INTERVAL_SECONDS),
            &mut shutdown_rx,
        )
        .await;
    }

    info!("Shutting down periodic handler");
}

async fn reconcile_recurring_after_startup(store: &SharedStore) -> Result<()> {
    let now = unix_now();
    let mut db = store.lock().await;
    let mut changed = false;
    for chat in db.data.chats.values_mut() {
        for definition in &mut chat.recurring {
            if definition.next_at > now {
                continue;
            }
            let zone = time::parse_zone(&definition.time_zone)?;
            let rule = match time::TimeSpec::parse(&definition.time_spec)? {
                time::TimeSpec::Absolute(rule) => rule,
                time::TimeSpec::Duration(_) => {
                    anyhow::bail!("recurring definition {} has a relative time", definition.id)
                }
            };
            definition.next_at = time::next_occurrence(&rule, now, zone)
                .context("could not reconcile the next recurring occurrence")?
                .timestamp() as u64;
            changed = true;
        }
    }
    if changed {
        db.save().await?;
    }
    Ok(())
}

async fn periodic_tick(bot: &Bot, store: &SharedStore) -> Result<()> {
    debug!("periodic tick: generating recurring tasks");
    generate_recurring_tasks(store).await?;
    debug!("periodic tick: cleaning completed tasks");
    cleanup_completed_tasks(store, CleanupMode::Scheduled).await?;
    debug!("periodic tick: delivering due reminders");
    deliver_due_reminders(bot, store).await
}

async fn generate_recurring_tasks(store: &SharedStore) -> Result<()> {
    let now = unix_now();
    let mut db = store.lock().await;
    let chat_ids = db.data.chats.keys().cloned().collect::<Vec<_>>();
    let mut changed = false;
    for key in chat_ids {
        let Ok(origin_chat_id) = key.parse::<i64>() else {
            continue;
        };
        let chat = db.chat_mut(ChatId(origin_chat_id));
        let due = chat
            .recurring
            .iter()
            .filter(|definition| definition.enabled && definition.next_at <= now)
            .cloned()
            .collect::<Vec<_>>();
        for definition in due {
            let zone = time::parse_zone(&definition.time_zone)?;
            let rule = match time::TimeSpec::parse(&definition.time_spec)? {
                time::TimeSpec::Absolute(rule) => rule,
                time::TimeSpec::Duration(_) => {
                    anyhow::bail!("recurring definition {} has a relative time", definition.id)
                }
            };
            let occurrence_at = definition.next_at;
            let occurrence_key = occurrence_at.to_string();
            if !chat.tasks.iter().any(|task| {
                task.recurring_id == Some(definition.id)
                    && task.occurrence_key.as_deref() == Some(occurrence_key.as_str())
            }) {
                let id = chat
                    .tasks
                    .iter()
                    .map(|task| task.id)
                    .max()
                    .unwrap_or(0)
                    .max(chat.next_task_id)
                    .checked_add(1)
                    .context("task id space exhausted")?;
                chat.next_task_id = id;
                chat.tasks.push(Task {
                    id,
                    origin_chat_id,
                    creator_id: definition.creator_id,
                    assignee: definition.assignee.clone(),
                    description: definition.description.clone(),
                    display_name: Some(definition.name.clone()),
                    status: TaskStatus::Open,
                    created_at: now,
                    completed_at: None,
                    time_zone: definition.time_zone.clone(),
                    reminder: Some(Reminder {
                        due_at: occurrence_at,
                        local_spec: definition.time_spec.clone(),
                        time_zone: definition.time_zone.clone(),
                        next_notification_at: Some(now),
                        sent_count: 0,
                        delivery_failed: false,
                        notifications: Vec::new(),
                    }),
                    recurring_id: Some(definition.id),
                    occurrence_key: Some(occurrence_key),
                });
            }
            let next_at = time::next_occurrence(&rule, now, zone)
                .context("could not calculate the next recurring occurrence")?
                .timestamp() as u64;
            if let Some(active) = chat
                .recurring
                .iter_mut()
                .find(|item| item.id == definition.id)
            {
                active.next_at = next_at;
            }
            changed = true;
        }
    }
    if changed {
        db.save().await?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CleanupMode {
    Scheduled,
    Manual,
}

async fn cleanup_completed_tasks(store: &SharedStore, mode: CleanupMode) -> Result<usize> {
    let now = unix_now();
    let mut db = store.lock().await;
    let user_settings = db.data.users.clone();
    let mut changed = false;
    let mut removed = 0;
    for chat in db.data.chats.values_mut() {
        let mut keep = Vec::with_capacity(chat.tasks.len());
        for task in chat.tasks.drain(..) {
            let Some(completed_at) = task
                .completed_at
                .filter(|_| task.status == TaskStatus::Completed)
            else {
                keep.push(task);
                continue;
            };
            let should_keep = match mode {
                CleanupMode::Manual => false,
                CleanupMode::Scheduled => {
                    let settings = user_settings
                        .get(&task.creator_id.to_string())
                        .cloned()
                        .unwrap_or_default();
                    let zone = time::parse_zone(&settings.time_zone)?;
                    let cleanup_time = time::parse_clock(&settings.cleanup_time)?;
                    let local_today = time::local_today(now, zone)?;
                    let today_cutoff = time::at_local_time(local_today, cleanup_time, zone);
                    let cutoff = if now >= today_cutoff {
                        today_cutoff
                    } else {
                        let yesterday = local_today
                            .pred_opt()
                            .context("date underflow while cleaning completed tasks")?;
                        time::at_local_time(yesterday, cleanup_time, zone)
                    };
                    completed_at >= cutoff
                }
            };
            if should_keep {
                keep.push(task);
            } else {
                changed = true;
                removed += 1;
            }
        }
        chat.tasks = keep;
    }
    if changed {
        db.save().await?;
    }
    Ok(removed)
}

async fn deliver_due_reminders(bot: &Bot, store: &SharedStore) -> Result<()> {
    let now = unix_now();
    debug!("checking for due reminders at {now}");
    let due = {
        let db = store.lock().await;
        db.data
            .chats
            .values()
            .flat_map(|chat| chat.tasks.iter())
            .filter_map(|task| {
                let reminder = task.reminder.as_ref()?;
                (task.status == TaskStatus::Open
                    && reminder
                        .next_notification_at
                        .is_some_and(|next| next <= now))
                .then(|| task.clone())
            })
            .collect::<Vec<_>>()
    };
    debug!("found {} due reminder(s)", due.len());
    for task in due {
        if is_task_silent(store, &task, now).await? {
            debug!(
                "deferring reminder for task {} because the assignee is in silent time",
                task.id
            );
            continue;
        }
        let reminder = task.reminder.as_ref().expect("reminder was filtered");
        let group_title = if task.origin_chat_id < 0 {
            store.lock().await.chat(ChatId(task.origin_chat_id)).title
        } else {
            None
        };
        let (delivered, permanent_dm_failure) =
            deliver_task_reminder(bot, store, &task, reminder, group_title.as_deref()).await?;

        let mut db = store.lock().await;
        let Some(active) = find_task_mut(db.chat_mut(ChatId(task.origin_chat_id)), task.id) else {
            debug!(
                "task {} was removed before its reminder delivery could be recorded",
                task.id
            );
            continue;
        };
        if active.status != TaskStatus::Open {
            debug!(
                "task {} is no longer open; not recording its reminder delivery",
                task.id
            );
            continue;
        }
        let Some(active_reminder) = active.reminder.as_mut() else {
            debug!(
                "task {} no longer has a reminder; not recording its delivery",
                task.id
            );
            continue;
        };

        if !delivered.is_empty() {
            active_reminder.sent_count = active_reminder.sent_count.saturating_add(1);
            active_reminder.delivery_failed = false;
            active_reminder.notifications.extend(delivered);
            if active_reminder.notifications.len() > 60 {
                let excess = active_reminder.notifications.len() - 60;
                active_reminder.notifications.drain(..excess);
            }
            active_reminder.next_notification_at =
                Some(unix_now().saturating_add(retry_delay(active_reminder.sent_count)));
            debug!(
                "delivered reminder for task {}; next attempt at {:?}",
                task.id, active_reminder.next_notification_at
            );
        } else if permanent_dm_failure {
            active_reminder.next_notification_at = None;
            active_reminder.delivery_failed = true;
            debug!(
                "reminder delivery permanently failed for personal task {}",
                task.id
            );
        } else {
            active_reminder.next_notification_at = Some(unix_now().saturating_add(60));
            debug!(
                "reminder delivery failed for task {}; retrying at {:?}",
                task.id, active_reminder.next_notification_at
            );
        }
        db.save().await?;
    }
    Ok(())
}

/// Delivers a due reminder to direct chats first, falling back to the group chat when needed.
async fn deliver_task_reminder(
    bot: &Bot,
    store: &SharedStore,
    task: &Task,
    reminder: &Reminder,
    group_title: Option<&str>,
) -> Result<(Vec<DeliveredMessage>, bool)> {
    match &task.assignee {
        Assignee::User { id, .. } => {
            let Ok(user_chat_id) = i64::try_from(*id) else {
                error!(
                    "assignee id does not fit Telegram chat id for task {}",
                    task.id
                );
                return Ok((Vec::new(), false));
            };
            match send_reminder_to_chat(
                bot,
                store,
                task,
                reminder,
                ChatId(user_chat_id),
                group_title,
            )
            .await
            {
                Ok(message) => Ok((vec![message], false)),
                Err(error) => {
                    warn!(
                        "failed to deliver direct reminder for task {} to user {}: {error}",
                        task.id, user_chat_id
                    );
                    if task.origin_chat_id >= 0 {
                        return Ok((Vec::new(), true));
                    }
                    match send_reminder_to_chat(
                        bot,
                        store,
                        task,
                        reminder,
                        ChatId(task.origin_chat_id),
                        group_title,
                    )
                    .await
                    {
                        Ok(message) => Ok((vec![message], false)),
                        Err(group_error) => {
                            error!(
                                "failed to deliver fallback reminder for task {} to group {}: {group_error}",
                                task.id, task.origin_chat_id
                            );
                            Ok((Vec::new(), false))
                        }
                    }
                }
            }
        }
        Assignee::Everyone => {
            let (recipient_ids, has_unseen_members) =
                resolve_everyone_recipients(bot, store, ChatId(task.origin_chat_id), task.creator_id)
                    .await;
            let mut delivered = Vec::new();
            let mut dm_results = Vec::with_capacity(recipient_ids.len());
            for user_id in recipient_ids {
                let Ok(user_chat_id) = i64::try_from(user_id) else {
                    dm_results.push(false);
                    continue;
                };
                match send_reminder_to_chat(
                    bot,
                    store,
                    task,
                    reminder,
                    ChatId(user_chat_id),
                    group_title,
                )
                .await
                {
                    Ok(message) => {
                        delivered.push(message);
                        dm_results.push(true);
                    }
                    Err(error) => {
                        debug!(
                            "could not deliver everyone reminder for task {} to user {}: {error}",
                            task.id, user_id
                        );
                        dm_results.push(false);
                    }
                }
            }
            if should_fallback_to_group(&dm_results, has_unseen_members) {
                match send_reminder_to_chat(
                    bot,
                    store,
                    task,
                    reminder,
                    ChatId(task.origin_chat_id),
                    group_title,
                )
                .await
                {
                    Ok(message) => delivered.push(message),
                    Err(error) => {
                        error!(
                            "failed to deliver fallback reminder for task {} to group {}: {error}",
                            task.id, task.origin_chat_id
                        );
                    }
                }
            }
            Ok((delivered, false))
        }
    }
}

async fn send_reminder_to_chat(
    bot: &Bot,
    store: &SharedStore,
    task: &Task,
    reminder: &Reminder,
    destination: ChatId,
    group_title: Option<&str>,
) -> Result<DeliveredMessage> {
    let display_zone = reminder_display_zone(store, task, destination).await?;
    debug!(
        "attempting reminder delivery for task {} to chat {}",
        task.id, destination.0
    );
    let message = bot
        .send_message(
            destination,
            task_reminder_message(task, reminder, display_zone, destination, group_title)?,
        )
        .parse_mode(ParseMode::Html)
        .reply_markup(task_reminder_keyboard(task))
        .await?;
    Ok(DeliveredMessage {
        chat_id: destination.0,
        message_id: message.id.0,
    })
}

/// Resolves active group members for an `Everyone` reminder and reports whether unseen members may exist.
async fn resolve_everyone_recipients(
    bot: &Bot,
    store: &SharedStore,
    group_chat_id: ChatId,
    creator_id: u64,
) -> (Vec<u64>, bool) {
    let mut candidate_ids = store
        .lock()
        .await
        .chat(group_chat_id)
        .participants
        .into_iter()
        .map(|participant| participant.id)
        .collect::<Vec<_>>();
    if !candidate_ids.contains(&creator_id) {
        candidate_ids.push(creator_id);
    }

    let member_count = match bot.get_chat_member_count(group_chat_id).await {
        Ok(count) => Some(count),
        Err(error) => {
            debug!("could not fetch member count for group {}: {error}", group_chat_id.0);
            None
        }
    };

    let mut active_ids = Vec::new();
    let mut departed_ids = Vec::new();
    let mut uncertain = false;
    for id in candidate_ids {
        match bot.get_chat_member(group_chat_id, UserId(id)).await {
            Ok(member) if !member.kind.is_present() => {
                departed_ids.push(id);
            }
            Ok(member) if !member.user.is_bot => {
                if let Err(error) =
                    remember_participant(store, group_chat_id, &member.user, None).await
                {
                    debug!("could not update participant {id} in {}: {error}", group_chat_id.0);
                }
                active_ids.push(id);
            }
            Ok(_) => {}
            Err(error) => {
                debug!(
                    "could not verify membership of user {id} in group {}: {error}",
                    group_chat_id.0
                );
                uncertain = true;
                active_ids.push(id);
            }
        }
    }

    if !departed_ids.is_empty() {
        let mut db = store.lock().await;
        db.chat_mut(group_chat_id)
            .participants
            .retain(|participant| !departed_ids.contains(&participant.id));
        if let Err(error) = db.save().await {
            debug!("could not save pruned participants for {}: {error}", group_chat_id.0);
        }
    }

    if has_unseen_group_members(active_ids.len(), member_count, uncertain)
        && let Ok(admins) = bot.get_chat_administrators(group_chat_id).await
    {
        for admin in admins {
            if !admin.user.is_bot && admin.kind.is_present() && !active_ids.contains(&admin.user.id.0)
            {
                if let Err(error) =
                    remember_participant(store, group_chat_id, &admin.user, None).await
                {
                    debug!(
                        "could not record admin {} in {}: {error}",
                        admin.user.id.0, group_chat_id.0
                    );
                }
                active_ids.push(admin.user.id.0);
            }
        }
    }

    let has_unseen = has_unseen_group_members(active_ids.len(), member_count, uncertain);
    (active_ids, has_unseen)
}

fn has_unseen_group_members(
    known_human_count: usize,
    member_count: Option<u32>,
    uncertain: bool,
) -> bool {
    uncertain
        || match member_count {
            Some(count) => known_human_count < (count as usize).saturating_sub(1),
            None => true,
        }
}

fn should_fallback_to_group(dm_results: &[bool], has_unseen_members: bool) -> bool {
    has_unseen_members || dm_results.is_empty() || dm_results.iter().any(|delivered| !delivered)
}

/// Records a user as a participant in groups that have `Everyone` tasks when queried in a private chat.
async fn sync_group_membership(bot: &Bot, store: &SharedStore, chat_id: ChatId, user_id: UserId) {
    if chat_id.0 <= 0 {
        return;
    }
    let group_ids = {
        let db = store.lock().await;
        db.data
            .chats
            .iter()
            .filter_map(|(id, chat)| {
                let group_id = id.parse::<i64>().ok().filter(|id| *id < 0)?;
                let has_everyone_task = chat
                    .tasks
                    .iter()
                    .any(|task| matches!(task.assignee, Assignee::Everyone));
                let known_participant = chat
                    .participants
                    .iter()
                    .any(|participant| participant.id == user_id.0);
                (has_everyone_task && !known_participant).then_some(group_id)
            })
            .collect::<Vec<_>>()
    };
    for group_id in group_ids {
        match bot.get_chat_member(ChatId(group_id), user_id).await {
            Ok(member) if !member.user.is_bot && member.kind.is_present() => {
                if let Err(error) =
                    remember_participant(store, ChatId(group_id), &member.user, None).await
                {
                    debug!("could not record participant {user_id} in group {group_id}: {error}");
                }
            }
            Ok(_) => {}
            Err(error) => {
                debug!("could not check group {group_id} membership for {user_id}: {error}");
            }
        }
    }
}

/// Verifies group membership for group chats before updating `participants`.
async fn record_chat_participant(
    bot: &Bot,
    store: &SharedStore,
    chat_id: ChatId,
    user: &teloxide::types::User,
    chat_title: Option<&str>,
) -> Result<()> {
    if chat_id.0 < 0 {
        verify_and_record_group_member(bot, store, chat_id, user, chat_title).await?;
        Ok(())
    } else {
        remember_participant(store, chat_id, user, chat_title).await
    }
}

/// Checks whether a user is still present in a group and updates or prunes their participant entry.
async fn verify_and_record_group_member(
    bot: &Bot,
    store: &SharedStore,
    group_chat_id: ChatId,
    user: &teloxide::types::User,
    chat_title: Option<&str>,
) -> Result<bool> {
    if group_chat_id.0 >= 0 {
        return Ok(true);
    }
    match bot.get_chat_member(group_chat_id, user.id).await {
        Ok(member) if !member.user.is_bot && member.kind.is_present() => {
            remember_participant(store, group_chat_id, &member.user, chat_title).await?;
            Ok(true)
        }
        Ok(_) => {
            let mut db = store.lock().await;
            db.chat_mut(group_chat_id)
                .participants
                .retain(|participant| participant.id != user.id.0);
            db.save().await?;
            Ok(false)
        }
        Err(error) => {
            debug!(
                "could not verify membership of {} in group {}: {error}",
                user.id, group_chat_id.0
            );
            Ok(user_in_chat(
                &store.lock().await.data,
                group_chat_id.0,
                user.id,
            ))
        }
    }
}

async fn remember_participant(
    store: &SharedStore,
    chat_id: ChatId,
    user: &teloxide::types::User,
    chat_title: Option<&str>,
) -> Result<()> {
    let name = [
        user.first_name.as_str(),
        user.last_name.as_deref().unwrap_or(""),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" ");
    let mut db = store.lock().await;
    let chat = db.chat_mut(chat_id);
    if let Some(title) = chat_title {
        chat.title = Some(title.to_owned());
    }
    let participants = &mut chat.participants;
    if let Some(participant) = participants
        .iter_mut()
        .find(|participant| participant.id == user.id.0)
    {
        participant.name = name;
        participant.username = user.username.clone();
    } else {
        participants.push(Participant {
            id: user.id.0,
            name,
            username: user.username.clone(),
        });
    }
    db.save().await
}

async fn is_task_silent(store: &SharedStore, task: &Task, now: u64) -> Result<bool> {
    let user_id = match &task.assignee {
        Assignee::Everyone => task.creator_id,
        Assignee::User { id, .. } => *id,
    };
    let settings = store.lock().await.settings(user_id);
    let zone = time::parse_zone(&settings.time_zone)?;
    let spans = settings
        .silent_spans
        .iter()
        .map(|span| (span.from.clone(), span.until.clone()))
        .collect::<Vec<_>>();
    Ok(time::silent_until(now, &spans, zone)?.is_some())
}

fn retry_delay(sent_count: u8) -> u64 {
    match sent_count {
        0..=5 => 60,
        6 => 5 * 60,
        7 => 10 * 60,
        8 => 15 * 60,
        9 => 20 * 60,
        _ => 30 * 60,
    }
}

fn task_reminder_message(
    task: &Task,
    reminder: &Reminder,
    display_zone: chrono_tz::Tz,
    destination: ChatId,
    group_title: Option<&str>,
) -> Result<String> {
    let text = match &task.assignee {
        Assignee::Everyone => {
            if destination.0 == task.origin_chat_id {
                "everyone in this chat".to_string()
            } else if let Some(title) = group_title {
                format!("everyone in {}", escape_html(title))
            } else {
                "everyone".to_string()
            }
        }
        Assignee::User { name, .. } => {
            if destination.0 == task.origin_chat_id && task.origin_chat_id < 0 {
                escape_html(name)
            } else if task.origin_chat_id < 0 {
                if let Some(title) = group_title {
                    format!("you in {}", escape_html(title))
                } else {
                    "you".to_string()
                }
            } else {
                "you".to_string()
            }
        }
    };
    let title = escape_html(&task_title(task.display_name.as_deref(), &task.description));
    Ok(format!(
        "⏰ Reminder for {text}: <b>{title}</b>\nScheduled for {}.\nChoose Done or Snooze.",
        time::format_local(reminder.due_at, display_zone)?
    ))
}

async fn reminder_display_zone(
    store: &SharedStore,
    task: &Task,
    destination: ChatId,
) -> Result<chrono_tz::Tz> {
    if destination.0 > 0 {
        let settings = store.lock().await.settings(destination.0 as u64);
        Ok(time::parse_zone(&settings.time_zone)?)
    } else {
        Ok(time::parse_zone(&task.time_zone)?)
    }
}

fn task_reminder_keyboard(task: &Task) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![
        button(
            "Done",
            format!("task:done:{}:{}", task.origin_chat_id, task.id),
        ),
        button(
            "Snooze",
            format!("task:snooze:{}:{}", task.origin_chat_id, task.id),
        ),
    ]])
}

fn checked_name(input: &str) -> Result<String> {
    let value = input.trim();
    if value.is_empty() || value.chars().count() > 60 {
        anyhow::bail!("enter a name between 1 and 60 characters")
    } else {
        Ok(value.to_string())
    }
}

fn checked_description(input: &str) -> Result<String> {
    let value = input.trim();
    if value.is_empty() || value.chars().count() > 500 {
        anyhow::bail!("enter a description between 1 and 500 characters")
    } else {
        Ok(value.to_string())
    }
}

fn checked_time_spec(input: &str, recurring: bool) -> Result<String> {
    let value = input.trim().to_ascii_lowercase();
    match time::TimeSpec::parse(&value)? {
        time::TimeSpec::Duration(_) if recurring => {
            anyhow::bail!("recurring tasks require an absolute local-time specification")
        }
        _ => Ok(value),
    }
}

async fn accept_input<T>(bot: &Bot, chat_id: ChatId, input: Result<T>) -> Result<Option<T>> {
    match input {
        Ok(value) => Ok(Some(value)),
        Err(error) => {
            bot.send_message(chat_id, error.to_string()).await?;
            Ok(None)
        }
    }
}

fn shorten(value: &str, max_chars: usize) -> String {
    let mut result = value.chars().take(max_chars).collect::<String>();
    if value.chars().count() > max_chars {
        result.pop();
        result.push('…');
    }
    result
}

fn participant_label(participant: &Participant) -> String {
    participant
        .username
        .as_ref()
        .map(|username| format!("{} (@{username})", participant.name))
        .unwrap_or_else(|| participant.name.clone())
}

fn button(text: impl Into<String>, data: impl Into<String>) -> InlineKeyboardButton {
    InlineKeyboardButton::callback(text.into(), data.into())
}

fn parse_id(data: &str, prefix: &str) -> Option<u64> {
    data.strip_prefix(prefix)?.parse().ok()
}

fn remaining(seconds: u64) -> String {
    if seconds >= 86_400 {
        format!("{}d {}h", seconds / 86_400, seconds % 86_400 / 3_600)
    } else if seconds >= 3_600 {
        format!("{}h {}m", seconds / 3_600, seconds % 3_600 / 60)
    } else if seconds >= 60 {
        format!("{}m", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

trait EmptyFallback {
    fn if_empty(self, fallback: &str) -> String;
}

impl EmptyFallback for String {
    fn if_empty(self, fallback: &str) -> String {
        if self.is_empty() {
            fallback.into()
        } else {
            self
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn render_or_send(
    bot: &Bot,
    sessions: &SharedSessions,
    key: SessionKey,
    owner: UserId,
    session: Option<Session>,
    text: String,
    markup: InlineKeyboardMarkup,
    mode: Mode,
) -> Result<()> {
    if let Some(session) = session {
        update_session(bot, sessions, key, session, text, markup, mode).await
    } else {
        let sent = bot
            .send_message(ChatId(key.0), text)
            .reply_markup(markup)
            .await?;
        insert_session(sessions, key, owner, sent.id, mode).await;
        Ok(())
    }
}

async fn update_session(
    bot: &Bot,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
    text: String,
    markup: InlineKeyboardMarkup,
    mode: Mode,
) -> Result<()> {
    let message_id = if let Some(reply_to_message_id) = session.reply_to_message_id {
        let sent = bot
            .send_message(ChatId(key.0), text)
            .reply_parameters(ReplyParameters::new(reply_to_message_id))
            .reply_markup(markup)
            .await?;
        if let Err(error) = bot
            .edit_message_reply_markup(ChatId(key.0), session.message_id)
            .reply_markup(InlineKeyboardMarkup::default())
            .await
        {
            debug!("could not clear the previous menu: {error}");
        }
        sent.id
    } else {
        bot.edit_message_text(ChatId(key.0), session.message_id, text)
            .reply_markup(markup)
            .await?;
        session.message_id
    };
    sessions.lock().await.insert(
        key,
        Session {
            message_id,
            reply_to_message_id: None,
            mode,
            ..session
        },
    );
    Ok(())
}

async fn prompt(
    bot: &Bot,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
    text: String,
    mode: Mode,
) -> Result<()> {
    let old_message_id = session.message_id;
    let sent = if let Some(reply_to_message_id) = session.reply_to_message_id {
        bot.send_message(ChatId(key.0), text)
            .reply_parameters(ReplyParameters::new(reply_to_message_id))
            .reply_markup(ForceReply::new())
            .await?
    } else {
        bot.send_message(ChatId(key.0), text)
            .reply_markup(ForceReply::new())
            .await?
    };
    sessions.lock().await.insert(
        key,
        Session {
            message_id: sent.id,
            reply_to_message_id: None,
            owner: session.owner,
            mode,
        },
    );
    if let Err(error) = bot
        .edit_message_reply_markup(ChatId(key.0), old_message_id)
        .reply_markup(InlineKeyboardMarkup::default())
        .await
    {
        debug!("could not clear the previous menu: {error}");
    }
    Ok(())
}

async fn finish_session(
    bot: &Bot,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
) -> Result<()> {
    if let Err(error) = bot
        .edit_message_reply_markup(ChatId(key.0), session.message_id)
        .reply_markup(InlineKeyboardMarkup::default())
        .await
    {
        debug!("could not clear the menu: {error}");
    }
    sessions.lock().await.remove(&key);
    Ok(())
}

async fn finish_with_text(
    bot: &Bot,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
    text: &str,
) -> Result<()> {
    if let Some(reply_to_message_id) = session.reply_to_message_id {
        bot.send_message(ChatId(key.0), text)
            .reply_parameters(ReplyParameters::new(reply_to_message_id))
            .await?;
    } else {
        bot.edit_message_text(ChatId(key.0), session.message_id, text)
            .reply_markup(InlineKeyboardMarkup::default())
            .await?;
    }
    sessions.lock().await.remove(&key);
    Ok(())
}

/// Sends a plain status message or closes an active menu session with it.
async fn send_or_finish_text(
    bot: &Bot,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Option<Session>,
    text: &str,
) -> Result<()> {
    if let Some(session) = session {
        finish_with_text(bot, sessions, key, session, text).await
    } else {
        bot.send_message(ChatId(key.0), text).await?;
        Ok(())
    }
}

async fn insert_session(
    sessions: &SharedSessions,
    key: SessionKey,
    owner: UserId,
    message_id: teloxide::types::MessageId,
    mode: Mode,
) {
    sessions.lock().await.insert(
        key,
        Session {
            message_id,
            reply_to_message_id: None,
            owner,
            mode,
        },
    );
}

async fn close_session(bot: &Bot, sessions: &SharedSessions, key: SessionKey) {
    if let Some(session) = sessions.lock().await.remove(&key)
        && let Err(error) = bot
            .edit_message_reply_markup(ChatId(key.0), session.message_id)
            .reply_markup(InlineKeyboardMarkup::default())
            .await
    {
        debug!("could not clear an old menu: {error}");
    }
}

async fn answer_invalid(bot: &Bot, query: &CallbackQuery) -> Result<()> {
    bot.answer_callback_query(query.id.clone())
        .text("That button is no longer valid")
        .await?;
    Ok(())
}

fn session_key(chat_id: ChatId, user_id: UserId) -> SessionKey {
    (chat_id.0, user_id.0)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

async fn load_token(value: &str) -> Result<String> {
    let path = Path::new(value);
    if path.exists()
        && let Ok(token) = tokio::fs::read_to_string(path).await
    {
        let token = token.trim();
        if token.is_empty() {
            anyhow::bail!("token file is empty");
        }
        return Ok(token.to_string());
    }
    Ok(value.to_string())
}

fn init_logging(verbose: bool) {
    let level = if verbose { "debug" } else { "info" };
    let mut builder = pretty_env_logger::formatted_timed_builder();
    builder
        .filter_level(log::LevelFilter::Info)
        .parse_filters(level);
    let _ = builder.try_init();
}

#[cfg(test)]
mod tests {
    use super::{
        LONG_VERSION, has_unseen_group_members, help_text, retry_delay, should_fallback_to_group,
        sort_completed_first, task_can_be_managed, task_list_entry, task_reminder_message,
        task_title, visible_tasks,
    };
    use crate::data::{Assignee, ChatData, Database, Participant, Reminder, Task, TaskStatus};
    use teloxide::types::{ChatId, UserId};

    fn task(assignee: Assignee) -> Task {
        Task {
            id: 1,
            origin_chat_id: -100,
            creator_id: 7,
            assignee,
            description: "Wash dishes".into(),
            display_name: Some("Kitchen".into()),
            status: TaskStatus::Open,
            created_at: 1,
            completed_at: None,
            time_zone: "UTC".into(),
            reminder: None,
            recurring_id: None,
            occurrence_key: None,
        }
    }

    #[test]
    fn retry_intervals_follow_the_specification() {
        assert_eq!(retry_delay(1), 60);
        assert_eq!(retry_delay(5), 60);
        assert_eq!(retry_delay(6), 300);
        assert_eq!(retry_delay(7), 600);
        assert_eq!(retry_delay(9), 1_200);
        assert_eq!(retry_delay(10), 1_800);
        assert_eq!(retry_delay(200), 1_800);
    }

    #[test]
    fn task_permissions_follow_assignee_and_origin() {
        let mut data = Database::default();
        data.chats.insert(
            "-100".into(),
            ChatData {
                participants: vec![
                    Participant {
                        id: 42,
                        name: "Alex".into(),
                        username: None,
                    },
                    Participant {
                        id: 7,
                        name: "Sam".into(),
                        username: None,
                    },
                ],
                ..Default::default()
            },
        );
        let assigned = task(Assignee::User {
            id: 42,
            name: "Alex".into(),
        });
        assert!(task_can_be_managed(&data, &assigned, ChatId(42), UserId(42)));
        assert!(!task_can_be_managed(&data, &assigned, ChatId(7), UserId(7)));
        assert!(task_can_be_managed(
            &data,
            &assigned,
            ChatId(-100),
            UserId(7)
        ));
        assert!(!task_can_be_managed(
            &data,
            &assigned,
            ChatId(-100),
            UserId(99)
        ));
        let everyone = task(Assignee::Everyone);
        assert!(task_can_be_managed(
            &data,
            &everyone,
            ChatId(-100),
            UserId(42)
        ));
        assert!(!task_can_be_managed(
            &data,
            &everyone,
            ChatId(-100),
            UserId(99)
        ));
        assert!(!task_can_be_managed(
            &data,
            &everyone,
            ChatId(-200),
            UserId(42)
        ));
        assert!(task_can_be_managed(
            &data,
            &everyone,
            ChatId(42),
            UserId(42)
        ));
        assert!(!task_can_be_managed(
            &data,
            &everyone,
            ChatId(99),
            UserId(99)
        ));
    }

    #[test]
    fn visible_tasks_in_personal_chat_include_group_everyone_tasks_for_members() {
        let mut data = Database::default();
        let mut family_everyone = task(Assignee::Everyone);
        family_everyone.id = 1;
        family_everyone.origin_chat_id = -100;

        let mut family_assigned_to_alex = task(Assignee::User {
            id: 42,
            name: "Alex".into(),
        });
        family_assigned_to_alex.id = 2;
        family_assigned_to_alex.origin_chat_id = -100;

        let mut family_assigned_to_other = task(Assignee::User {
            id: 99,
            name: "Sam".into(),
        });
        family_assigned_to_other.id = 3;
        family_assigned_to_other.origin_chat_id = -100;

        data.chats.insert(
            "-100".into(),
            ChatData {
                participants: vec![Participant {
                    id: 42,
                    name: "Alex".into(),
                    username: None,
                }],
                tasks: vec![
                    family_everyone,
                    family_assigned_to_alex,
                    family_assigned_to_other,
                ],
                ..Default::default()
            },
        );

        let mut other_group_everyone = task(Assignee::Everyone);
        other_group_everyone.id = 4;
        other_group_everyone.origin_chat_id = -200;
        data.chats.insert(
            "-200".into(),
            ChatData {
                tasks: vec![other_group_everyone],
                ..Default::default()
            },
        );

        let mut personal = task(Assignee::User {
            id: 42,
            name: "you".into(),
        });
        personal.id = 5;
        personal.origin_chat_id = 42;
        personal.creator_id = 42;
        data.chats.insert(
            "42".into(),
            ChatData {
                tasks: vec![personal],
                ..Default::default()
            },
        );

        let visible_ids = visible_tasks(&data, ChatId(42), UserId(42))
            .into_iter()
            .map(|task| task.id)
            .collect::<Vec<_>>();
        assert_eq!(visible_ids, vec![1, 2, 5]);

        let sam_ids = visible_tasks(&data, ChatId(99), UserId(99))
            .into_iter()
            .map(|task| task.id)
            .collect::<Vec<_>>();
        assert_eq!(sam_ids, vec![3]);
    }

    #[test]
    fn group_fallback_triggers_when_any_dm_fails_or_members_are_unseen() {
        assert!(!should_fallback_to_group(&[true, true], false));
        assert!(should_fallback_to_group(&[true, false], false));
        assert!(should_fallback_to_group(&[], false));
        assert!(should_fallback_to_group(&[true], true));
        assert!(!has_unseen_group_members(2, Some(3), false));
        assert!(has_unseen_group_members(2, Some(4), false));
        assert!(has_unseen_group_members(2, None, false));
        assert!(has_unseen_group_members(2, Some(3), true));
    }

    #[test]
    fn reminder_message_formats_direct_and_group_fallback_recipients() {
        let reminder = Reminder {
            due_at: 1_700_000_000,
            local_spec: "8:00".into(),
            time_zone: "UTC".into(),
            next_notification_at: Some(1_700_000_000),
            sent_count: 0,
            delivery_failed: false,
            notifications: Vec::new(),
        };
        let zone = chrono_tz::UTC;

        let everyone_task = task(Assignee::Everyone);
        let group_msg = task_reminder_message(
            &everyone_task,
            &reminder,
            zone,
            ChatId(-100),
            Some("Family"),
        )
        .unwrap();
        assert!(group_msg.contains("Reminder for everyone in this chat:"));

        let dm_everyone_msg =
            task_reminder_message(&everyone_task, &reminder, zone, ChatId(42), Some("Family"))
                .unwrap();
        assert!(dm_everyone_msg.contains("Reminder for everyone in Family:"));

        let user_task = task(Assignee::User {
            id: 42,
            name: "Alex".into(),
        });
        let dm_user_msg =
            task_reminder_message(&user_task, &reminder, zone, ChatId(42), Some("Family"))
                .unwrap();
        assert!(dm_user_msg.contains("Reminder for you in Family:"));

        let group_fallback_user_msg =
            task_reminder_message(&user_task, &reminder, zone, ChatId(-100), Some("Family"))
                .unwrap();
        assert!(group_fallback_user_msg.contains("Reminder for Alex:"));
    }

    #[test]
    fn help_text_includes_bot_version() {
        let text = help_text();
        assert!(text.contains(&format!("Task Reminder Bot {LONG_VERSION}")));
        assert!(text.contains("/help"));
    }

    #[test]
    fn task_title_includes_optional_source_name() {
        assert_eq!(
            task_title(Some("Kitchen"), "Wash dishes"),
            "Kitchen: Wash dishes"
        );
        assert_eq!(task_title(None, "Wash dishes"), "Wash dishes");
    }

    #[test]
    fn task_list_details_put_description_and_reminder_on_separate_lines() {
        assert_eq!(
            task_list_entry(
                "☐",
                Some("Kitchen"),
                "Wash dishes",
                " — Alex",
                " [Family]",
                Some("⏰ 8:30 (2h remaining)")
            ),
            "☐ Kitchen — Alex [Family]\n   Wash dishes\n   ⏰ 8:30 (2h remaining)"
        );
        assert_eq!(
            task_list_entry("☑", None, "Wash dishes", "", "", None),
            "☑ Wash dishes"
        );
    }

    #[test]
    fn task_list_order_puts_completed_tasks_before_active_tasks() {
        let mut active = task(Assignee::Everyone);
        active.id = 1;
        let mut completed = task(Assignee::Everyone);
        completed.id = 2;
        completed.status = TaskStatus::Completed;
        let mut tasks = vec![active, completed];

        sort_completed_first(&mut tasks);

        assert_eq!(tasks[0].status, TaskStatus::Completed);
        assert_eq!(tasks[1].status, TaskStatus::Open);
    }
}
