use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use clap::Parser;
use data::{ActiveReminder, ChatData, Participant, Preset, Recipient, Store, duration_label};
use log::{error, info, warn};
use teloxide::{
    dispatching::UpdateFilterExt,
    prelude::*,
    types::{
        CallbackQuery, ChatId, ForceReply, InlineKeyboardButton, InlineKeyboardMarkup, Message,
        ParseMode, UserId,
    },
    utils::command::BotCommands,
};
use tokio::{
    sync::Mutex,
    time::{Duration, sleep},
};

mod data;

type SharedStore = Arc<Mutex<Store>>;
type SessionKey = (i64, u64);
type SharedSessions = Arc<Mutex<HashMap<SessionKey, Session>>>;

const PARTICIPANTS_PER_PAGE: usize = 40;

#[derive(Parser, Debug)]
#[command(name = "remind-bot", about = "Telegram reminder bot")]
struct Args {
    /// Telegram bot token, or a path to a file containing the token.
    token: String,

    /// Path to the reminder database.
    #[arg(long, default_value = "reminders.json")]
    database: PathBuf,

    /// Enable debug logging.
    #[arg(long)]
    verbose: bool,
}

#[derive(Clone, Debug, BotCommands)]
#[command(rename_rule = "lowercase", description = "Reminder Bot")]
enum Command {
    #[command(description = "Schedule a reminder")]
    Remind,
    #[command(description = "Manage reminder presets")]
    Manage,
    #[command(description = "Show active reminders")]
    Show,
    #[command(description = "Cancel a running reminder")]
    Cancel,
    #[command(description = "Show this help")]
    Help,
    #[command(description = "Start using the reminder bot")]
    Start,
}

#[derive(Clone)]
struct Session {
    message_id: teloxide::types::MessageId,
    owner: UserId,
    mode: Mode,
}

#[derive(Clone)]
enum Mode {
    ManageHome,
    ManageDeleteConfirm {
        preset_id: u64,
    },
    AddName,
    AddDescription {
        name: String,
    },
    AddSpan {
        draft: Preset,
    },
    EditMenu {
        preset_id: u64,
    },
    EditName {
        preset_id: u64,
    },
    EditDescription {
        preset_id: u64,
    },
    EditAddSpan {
        preset_id: u64,
    },
    RemindPreset,
    RemindRecipient {
        preset_id: u64,
        offset: usize,
    },
    RemindSpan {
        preset_id: u64,
        recipient: Recipient,
    },
    RemindCustom {
        preset_id: u64,
        recipient: Recipient,
    },
    CancelSelection,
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

    let scheduler = tokio::spawn(reminder_scheduler(bot.clone(), store.clone()));
    let handler = dptree::entry()
        .branch(
            Update::filter_message()
                .branch(teloxide::filter_command::<Command, _>().endpoint(command_handler))
                .branch(dptree::endpoint(text_handler)),
        )
        .branch(Update::filter_callback_query().endpoint(callback_handler));

    info!("Reminder bot started");
    Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![store, sessions])
        .enable_ctrlc_handler()
        .default_handler(|update| async move {
            log::debug!("Unhandled update: {update:?}");
        })
        .error_handler(LoggingErrorHandler::with_custom_text(
            "An error occurred while processing an update",
        ))
        .build()
        .dispatch()
        .await;

    scheduler.abort();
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
    remember_participant(&store, chat_id, user).await?;
    let key = session_key(chat_id, user.id);
    close_session(&bot, &sessions, key).await;

    match command {
        Command::Remind => start_remind(&bot, &store, &sessions, chat_id, user.id).await?,
        Command::Manage => start_manage(&bot, &store, &sessions, chat_id, user.id).await?,
        Command::Show => show_active(&bot, &store, chat_id).await?,
        Command::Cancel => start_cancel(&bot, &store, &sessions, chat_id, user.id).await?,
        Command::Help | Command::Start => {
            bot.send_message(
                chat_id,
                format!(
                    "Create and manage reminders with the buttons below.\n\n{}",
                    Command::descriptions()
                ),
            )
            .await?;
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
    remember_participant(&store, chat_id, user).await?;
    if acknowledge_text_reply(&bot, &store, &msg, user.id, text).await? {
        return Ok(());
    }
    let key = session_key(chat_id, user.id);
    let session = sessions.lock().await.get(&key).cloned();
    let Some(session) = session else {
        log::debug!(
            "ignoring text from user {} in chat {} without an active dialog",
            user.id.0,
            chat_id.0
        );
        return Ok(());
    };
    log::debug!(
        "processing dialog text from user {} in chat {}",
        user.id.0,
        chat_id.0
    );

    match session.mode.clone() {
        Mode::AddName => {
            let name = text.trim();
            if name.is_empty() || name.chars().count() > 60 {
                bot.send_message(chat_id, "Enter a name between 1 and 60 characters.")
                    .await?;
                return Ok(());
            }
            send_force_reply_prompt(
                &bot,
                &sessions,
                key,
                session,
                "Reply to this message with a short description for this reminder preset:".into(),
                Mode::AddDescription {
                    name: name.to_string(),
                },
            )
            .await?;
        }
        Mode::AddDescription { name } => {
            let description = text.trim();
            if description.chars().count() > 500 {
                bot.send_message(chat_id, "Keep the description under 500 characters.")
                    .await?;
                return Ok(());
            }
            let id = allocate_preset_id(&store, chat_id).await?;
            let draft = Preset {
                id,
                name,
                description: description.to_string(),
                spans: Vec::new(),
            };
            send_session_prompt(
                &bot,
                &sessions,
                key,
                session,
                "Preset created. Add a suggested time span, or finish without one:".into(),
                add_span_keyboard(),
                Mode::AddSpan { draft },
            )
            .await?;
        }
        Mode::AddSpan { mut draft } => match data::parse_duration(text) {
            Ok(seconds) => {
                if draft.spans.contains(&seconds) {
                    bot.send_message(chat_id, "That time span is already in this preset.")
                        .await?;
                    return Ok(());
                }
                draft.spans.push(seconds);
                draft.spans.sort_unstable();
                send_session_prompt(
                    &bot,
                    &sessions,
                    key,
                    session,
                    format!(
                        "Suggested times: {}\nAdd another or finish.",
                        spans_text(&draft.spans)
                    ),
                    add_span_keyboard(),
                    Mode::AddSpan { draft },
                )
                .await?;
            }
            Err(error) => {
                bot.send_message(chat_id, error).await?;
            }
        },
        Mode::EditName { preset_id } => {
            let name = text.trim();
            if name.is_empty() || name.chars().count() > 60 {
                bot.send_message(chat_id, "Enter a name between 1 and 60 characters.")
                    .await?;
                return Ok(());
            }
            {
                let mut db = store.lock().await;
                let chat = db.chat_mut(chat_id);
                if let Some(preset) = chat.presets.iter_mut().find(|p| p.id == preset_id) {
                    preset.name = name.to_string();
                }
                db.save().await?;
            }
            show_edit_menu(&bot, &store, &sessions, key, session, preset_id).await?;
        }
        Mode::EditDescription { preset_id } => {
            let description = if text.trim() == "/empty" {
                ""
            } else {
                text.trim()
            };
            if description.chars().count() > 500 {
                bot.send_message(chat_id, "Keep the description under 500 characters.")
                    .await?;
                return Ok(());
            }
            {
                let mut db = store.lock().await;
                let chat = db.chat_mut(chat_id);
                if let Some(preset) = chat.presets.iter_mut().find(|p| p.id == preset_id) {
                    preset.description = description.to_string();
                }
                db.save().await?;
            }
            show_edit_menu(&bot, &store, &sessions, key, session, preset_id).await?;
        }
        Mode::EditAddSpan { preset_id } => match data::parse_duration(text) {
            Ok(seconds) => {
                {
                    let mut db = store.lock().await;
                    let chat = db.chat_mut(chat_id);
                    if let Some(preset) = chat.presets.iter_mut().find(|p| p.id == preset_id)
                        && !preset.spans.contains(&seconds)
                    {
                        preset.spans.push(seconds);
                        preset.spans.sort_unstable();
                    }
                    db.save().await?;
                }
                show_edit_menu(&bot, &store, &sessions, key, session, preset_id).await?;
            }
            Err(error) => {
                bot.send_message(chat_id, error).await?;
            }
        },
        Mode::RemindCustom {
            preset_id,
            recipient,
        } => match data::parse_duration(text) {
            Ok(seconds) => {
                create_reminder(
                    &bot, &store, &sessions, key, session, chat_id, preset_id, recipient, seconds,
                )
                .await?;
            }
            Err(error) => {
                bot.send_message(chat_id, error).await?;
            }
        },
        _ => {
            bot.send_message(chat_id, "Use the buttons on the reminder menu.")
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

    if let Some((origin_chat_id, id)) = parse_acknowledgment(data, chat_id) {
        acknowledge(
            &bot,
            &store,
            &query,
            origin_chat_id,
            chat_id,
            message_id,
            id,
        )
        .await?;
        return Ok(());
    }

    let key = session_key(chat_id, query.from.id);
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
        (Mode::ManageHome, "m:add") => {
            bot.answer_callback_query(query.id).await?;
            send_force_reply_prompt(
                &bot,
                &sessions,
                key,
                session,
                "Reply to this message with the name for the new reminder preset:".into(),
                Mode::AddName,
            )
            .await?;
        }
        (Mode::ManageHome, "m:done") | (Mode::CancelSelection, "c:done") => {
            bot.answer_callback_query(query.id).await?;
            finish_session(&bot, &sessions, key, session).await?
        }
        (
            Mode::RemindPreset
            | Mode::RemindRecipient { .. }
            | Mode::RemindSpan { .. }
            | Mode::RemindCustom { .. },
            "r:cancel",
        ) => {
            bot.answer_callback_query(query.id).await?;
            finish_session(&bot, &sessions, key, session).await?
        }
        (Mode::ManageHome, _) if data.starts_with("m:edit:") => {
            let Some(preset_id) = parse_id(data, "m:edit:") else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            bot.answer_callback_query(query.id).await?;
            show_edit_menu(&bot, &store, &sessions, key, session, preset_id).await?;
        }
        (Mode::ManageHome, _) if data.starts_with("m:delete:") => {
            let Some(preset_id) = parse_id(data, "m:delete:") else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            bot.answer_callback_query(query.id).await?;
            update_session(
                &bot,
                &sessions,
                key,
                session,
                "Remove this preset? Existing running reminders will not be affected.".into(),
                confirm_delete_keyboard(),
                Mode::ManageDeleteConfirm { preset_id },
            )
            .await?;
        }
        (Mode::ManageDeleteConfirm { preset_id }, "m:confirm-delete") => {
            {
                let mut db = store.lock().await;
                db.chat_mut(chat_id).presets.retain(|p| p.id != preset_id);
                db.save().await?;
            }
            bot.answer_callback_query(query.id.clone())
                .text("Preset removed")
                .await?;
            show_manage_home(
                &bot,
                &store,
                &sessions,
                key,
                session.owner,
                session.message_id,
            )
            .await?;
        }
        (Mode::ManageDeleteConfirm { .. }, "m:keep-delete") => {
            bot.answer_callback_query(query.id).await?;
            show_manage_home(
                &bot,
                &store,
                &sessions,
                key,
                session.owner,
                session.message_id,
            )
            .await?;
        }
        (Mode::AddSpan { draft }, "m:add-span") => {
            bot.answer_callback_query(query.id).await?;
            send_force_reply_prompt(
                &bot,
                &sessions,
                key,
                session,
                format!(
                    "Send a duration (for example 15m, 2 hours, or 1 day).\nCurrent: {}",
                    spans_text(&draft.spans)
                ),
                Mode::AddSpan { draft },
            )
            .await?;
        }
        (Mode::AddSpan { draft }, "m:finish-add") => {
            {
                let mut db = store.lock().await;
                db.chat_mut(chat_id).presets.push(draft);
                db.save().await?;
            }
            bot.answer_callback_query(query.id)
                .text("Preset saved")
                .await?;
            show_manage_home(
                &bot,
                &store,
                &sessions,
                key,
                session.owner,
                session.message_id,
            )
            .await?;
        }
        (Mode::EditMenu { preset_id }, "m:rename") => {
            bot.answer_callback_query(query.id).await?;
            send_force_reply_prompt(
                &bot,
                &sessions,
                key,
                session,
                "Reply to this message with the new preset name:".into(),
                Mode::EditName { preset_id },
            )
            .await?;
        }
        (Mode::EditMenu { preset_id }, "m:description") => {
            bot.answer_callback_query(query.id).await?;
            send_force_reply_prompt(
                &bot,
                &sessions,
                key,
                session,
                "Reply to this message with the new description (send /empty to clear it):".into(),
                Mode::EditDescription { preset_id },
            )
            .await?;
        }
        (Mode::EditMenu { preset_id }, "m:edit-add-span") => {
            bot.answer_callback_query(query.id).await?;
            send_force_reply_prompt(
                &bot,
                &sessions,
                key,
                session,
                "Reply to this message with a duration (for example 15m, 2 hours, or 1 day):"
                    .into(),
                Mode::EditAddSpan { preset_id },
            )
            .await?;
        }
        (Mode::EditMenu { .. }, "m:back") => {
            bot.answer_callback_query(query.id).await?;
            show_manage_home(
                &bot,
                &store,
                &sessions,
                key,
                session.owner,
                session.message_id,
            )
            .await?;
        }
        (Mode::EditMenu { preset_id }, _) if data.starts_with("m:rmspan:") => {
            let Some((id, span)) = data
                .strip_prefix("m:rmspan:")
                .and_then(|value| value.split_once(':'))
            else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            let Some(span) = id
                .parse::<u64>()
                .ok()
                .filter(|id| *id == preset_id)
                .and_then(|_| span.parse::<u64>().ok())
            else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            {
                let mut db = store.lock().await;
                if let Some(preset) = db
                    .chat_mut(chat_id)
                    .presets
                    .iter_mut()
                    .find(|p| p.id == preset_id)
                {
                    preset.spans.retain(|existing| *existing != span);
                }
                db.save().await?;
            }
            bot.answer_callback_query(query.id)
                .text("Time span removed")
                .await?;
            show_edit_menu(&bot, &store, &sessions, key, session, preset_id).await?;
        }
        (Mode::RemindPreset, _) if data.starts_with("r:preset:") => {
            let Some(preset_id) = parse_id(data, "r:preset:") else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            let chat = store.lock().await.chat(chat_id);
            if !chat.presets.iter().any(|preset| preset.id == preset_id) {
                bot.answer_callback_query(query.id)
                    .text("That preset no longer exists")
                    .await?;
                return Ok(());
            }
            bot.answer_callback_query(query.id).await?;
            show_recipient_menu(&bot, &store, &sessions, key, session, preset_id, 0, chat_id)
                .await?;
        }
        (
            Mode::RemindRecipient {
                preset_id,
                offset: current_offset,
            },
            _,
        ) if data.starts_with("r:page:") => {
            let Some(offset) =
                parse_id(data, "r:page:").and_then(|offset| usize::try_from(offset).ok())
            else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            if offset != current_offset.saturating_sub(PARTICIPANTS_PER_PAGE)
                && offset != current_offset.saturating_add(PARTICIPANTS_PER_PAGE)
            {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            }
            bot.answer_callback_query(query.id).await?;
            show_recipient_menu(
                &bot, &store, &sessions, key, session, preset_id, offset, chat_id,
            )
            .await?;
        }
        (Mode::RemindRecipient { preset_id, .. }, "r:target:all") => {
            bot.answer_callback_query(query.id).await?;
            show_span_menu(
                &bot,
                &store,
                &sessions,
                key,
                session,
                preset_id,
                Recipient::Everyone,
                chat_id,
            )
            .await?;
        }
        (Mode::RemindRecipient { preset_id, .. }, _) if data.starts_with("r:target:user:") => {
            let Some(user_id) = parse_id(data, "r:target:user:") else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            let chat = store.lock().await.chat(chat_id);
            let Some(participant) = chat.participants.iter().find(|p| p.id == user_id) else {
                bot.answer_callback_query(query.id)
                    .text("That person is no longer available")
                    .await?;
                return Ok(());
            };
            let recipient = Recipient::User {
                id: participant.id,
                name: participant.name.clone(),
            };
            bot.answer_callback_query(query.id).await?;
            show_span_menu(
                &bot, &store, &sessions, key, session, preset_id, recipient, chat_id,
            )
            .await?;
        }
        (
            Mode::RemindSpan {
                preset_id,
                recipient,
            },
            "r:custom",
        ) => {
            bot.answer_callback_query(query.id).await?;
            send_force_reply_prompt(
                &bot,
                &sessions,
                key,
                session,
                "Reply to this message with a custom duration, such as 15m, 2 hours, or 1 day:"
                    .into(),
                Mode::RemindCustom {
                    preset_id,
                    recipient,
                },
            )
            .await?;
        }
        (
            Mode::RemindSpan {
                preset_id,
                recipient,
            },
            _,
        ) if data.starts_with("r:span:") => {
            let Some(seconds) = parse_id(data, "r:span:") else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            create_reminder(
                &bot, &store, &sessions, key, session, chat_id, preset_id, recipient, seconds,
            )
            .await?;
            bot.answer_callback_query(query.id).await?;
        }
        (Mode::CancelSelection, _) if data.starts_with("c:cancel:") => {
            let Some(reminder_id) = parse_id(data, "c:cancel:") else {
                answer_invalid(&bot, &query).await?;
                return Ok(());
            };
            let removed = {
                let mut db = store.lock().await;
                let chat = db.chat_mut(chat_id);
                let before = chat.reminders.len();
                chat.reminders.retain(|reminder| reminder.id != reminder_id);
                let removed = chat.reminders.len() != before;
                if removed {
                    db.save().await?;
                }
                removed
            };
            bot.answer_callback_query(query.id)
                .text(if removed {
                    "Reminder cancelled"
                } else {
                    "Reminder already finished"
                })
                .await?;
            let message = if removed {
                "Reminder cancelled."
            } else {
                "That reminder is no longer active."
            };
            finish_with_text(&bot, &sessions, key, session, message).await?;
        }
        _ => answer_invalid(&bot, &query).await?,
    }
    Ok(())
}

async fn start_remind(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    chat_id: ChatId,
    user_id: UserId,
) -> Result<()> {
    let chat = store.lock().await.chat(chat_id);
    if chat.presets.is_empty() {
        bot.send_message(
            chat_id,
            "No reminder presets are set up yet. Use /manage to add one.",
        )
        .await?;
        return Ok(());
    }
    let mut rows = chat
        .presets
        .iter()
        .map(|preset| {
            vec![button(
                shorten(&preset.name, 60),
                format!("r:preset:{}", preset.id),
            )]
        })
        .collect::<Vec<_>>();
    rows.push(vec![button("Cancel", "r:cancel")]);
    let sent = bot
        .send_message(chat_id, "Choose the reminder to schedule:")
        .reply_markup(InlineKeyboardMarkup::new(rows))
        .await?;
    insert_session(
        sessions,
        session_key(chat_id, user_id),
        user_id,
        sent.id,
        Mode::RemindPreset,
    )
    .await;
    Ok(())
}

async fn start_manage(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    chat_id: ChatId,
    user_id: UserId,
) -> Result<()> {
    let sent = bot.send_message(chat_id, "Reminder presets:").await?;
    show_manage_home(
        bot,
        store,
        sessions,
        session_key(chat_id, user_id),
        user_id,
        sent.id,
    )
    .await
}

async fn start_cancel(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    chat_id: ChatId,
    user_id: UserId,
) -> Result<()> {
    let chat = store.lock().await.chat(chat_id);
    if chat.reminders.is_empty() {
        bot.send_message(chat_id, "There are no active reminders to cancel.")
            .await?;
        return Ok(());
    }
    let keyboard = cancel_keyboard(&chat);
    let sent = bot
        .send_message(chat_id, "Choose a running reminder to cancel:")
        .reply_markup(keyboard)
        .await?;
    insert_session(
        sessions,
        session_key(chat_id, user_id),
        user_id,
        sent.id,
        Mode::CancelSelection,
    )
    .await;
    Ok(())
}

async fn show_active(bot: &Bot, store: &SharedStore, chat_id: ChatId) -> Result<()> {
    let chat = store.lock().await.chat(chat_id);
    if chat.reminders.is_empty() {
        bot.send_message(chat_id, "There are no active reminders.")
            .await?;
        return Ok(());
    }
    let now = unix_now();
    let lines = chat
        .reminders
        .iter()
        .map(|reminder| {
            let recipient = recipient_label(&reminder.recipient);
            let expiry = if reminder.due_at <= now {
                format!("expired at {}", utc_timestamp(reminder.due_at))
            } else {
                format!(
                    "expires in {} ({})",
                    relative_time(reminder.due_at - now),
                    utc_timestamp(reminder.due_at)
                )
            };
            let delivery = if reminder.delivery_failed {
                "; private delivery failed; target must start the bot".to_string()
            } else if reminder.sent_count > 0 {
                format!(
                    "; notified {} time(s), {}",
                    reminder.sent_count,
                    if reminder.next_notification_at.is_some() {
                        "awaiting acknowledgment"
                    } else {
                        "retry limit reached"
                    }
                )
            } else {
                String::new()
            };
            format!(
                "• {} — {} — {}{}",
                reminder.preset_name, recipient, expiry, delivery
            )
        })
        .collect::<Vec<_>>();
    let mut text = "Active reminders:".to_string();
    for line in lines {
        if text.chars().count() + line.chars().count() + 1 > 3_500 {
            bot.send_message(chat_id, text).await?;
            text = "Active reminders (continued):".into();
        }
        text.push('\n');
        text.push_str(&line);
    }
    bot.send_message(chat_id, text).await?;
    Ok(())
}

async fn show_manage_home(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    owner: UserId,
    message_id: teloxide::types::MessageId,
) -> Result<()> {
    let chat_id = ChatId(key.0);
    let chat = store.lock().await.chat(chat_id);
    let mut rows = vec![vec![button("Add reminder preset", "m:add")]];
    for preset in &chat.presets {
        rows.push(vec![
            button(shorten(&preset.name, 48), format!("m:edit:{}", preset.id)),
            button("Remove", format!("m:delete:{}", preset.id)),
        ]);
    }
    rows.push(vec![button("Done", "m:done")]);
    let description = if chat.presets.is_empty() {
        "No presets yet. Add one to make it available in /remind.".to_string()
    } else {
        format!(
            "Manage reminder presets:\n{}",
            chat.presets
                .iter()
                .map(|preset| format!(
                    "• {} — {}",
                    preset.name,
                    if preset.spans.is_empty() {
                        "custom times only".to_string()
                    } else {
                        spans_text(&preset.spans)
                    }
                ))
                .collect::<Vec<_>>()
                .join("\n")
        )
    };
    bot.edit_message_text(chat_id, message_id, description)
        .reply_markup(InlineKeyboardMarkup::new(rows))
        .await?;
    sessions.lock().await.insert(
        key,
        Session {
            message_id,
            owner,
            mode: Mode::ManageHome,
        },
    );
    Ok(())
}

async fn show_edit_menu(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
    preset_id: u64,
) -> Result<()> {
    let chat = store.lock().await.chat(ChatId(key.0));
    let Some(preset) = chat.presets.iter().find(|preset| preset.id == preset_id) else {
        finish_with_text(bot, sessions, key, session, "That preset no longer exists.").await?;
        return Ok(());
    };
    let mut rows = vec![
        vec![button("Change name", "m:rename")],
        vec![button("Change description", "m:description")],
        vec![button("Add time span", "m:edit-add-span")],
    ];
    for span in &preset.spans {
        rows.push(vec![button(
            format!("Remove {}", duration_label(*span)),
            format!("m:rmspan:{}:{span}", preset.id),
        )]);
    }
    rows.push(vec![button("Back", "m:back")]);
    let text = format!(
        "Editing {}\n\n{}\n\nSuggested times: {}",
        preset.name,
        if preset.description.is_empty() {
            "(no description)"
        } else {
            &preset.description
        },
        spans_text(&preset.spans)
    );
    bot.edit_message_text(ChatId(key.0), session.message_id, text)
        .reply_markup(InlineKeyboardMarkup::new(rows))
        .await?;
    sessions.lock().await.insert(
        key,
        Session {
            mode: Mode::EditMenu { preset_id },
            ..session
        },
    );
    Ok(())
}

async fn show_recipient_menu(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
    preset_id: u64,
    offset: usize,
    chat_id: ChatId,
) -> Result<()> {
    let chat = store.lock().await.chat(chat_id);
    let mut rows = vec![vec![button("Everyone in this chat", "r:target:all")]];
    let offset = offset.min(
        chat.participants
            .len()
            .saturating_sub(1)
            .checked_div(PARTICIPANTS_PER_PAGE)
            .unwrap_or(0)
            * PARTICIPANTS_PER_PAGE,
    );
    for participant in chat
        .participants
        .iter()
        .skip(offset)
        .take(PARTICIPANTS_PER_PAGE)
    {
        rows.push(vec![button(
            shorten(&participant_label(participant), 60),
            format!("r:target:user:{}", participant.id),
        )]);
    }
    let mut page_buttons = Vec::new();
    if offset > 0 {
        page_buttons.push(button(
            "Previous",
            format!("r:page:{}", offset.saturating_sub(PARTICIPANTS_PER_PAGE)),
        ));
    }
    if offset + PARTICIPANTS_PER_PAGE < chat.participants.len() {
        page_buttons.push(button(
            "Next",
            format!("r:page:{}", offset + PARTICIPANTS_PER_PAGE),
        ));
    }
    if !page_buttons.is_empty() {
        rows.push(page_buttons);
    }
    rows.push(vec![button("Cancel", "r:cancel")]);
    let text = if chat_id.0 < 0 {
        "Who should be reminded? Choose everyone in this chat, or a specific person.\n\nThe bot can offer members it has seen in messages or commands."
    } else {
        "Who should be reminded?"
    };
    update_session(
        bot,
        sessions,
        key,
        session,
        text.into(),
        InlineKeyboardMarkup::new(rows),
        Mode::RemindRecipient { preset_id, offset },
    )
    .await
}

async fn show_span_menu(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
    preset_id: u64,
    recipient: Recipient,
    chat_id: ChatId,
) -> Result<()> {
    let chat = store.lock().await.chat(chat_id);
    let Some(preset) = chat.presets.iter().find(|preset| preset.id == preset_id) else {
        finish_with_text(bot, sessions, key, session, "That preset no longer exists.").await?;
        return Ok(());
    };
    let mut rows = preset
        .spans
        .iter()
        .map(|span| vec![button(duration_label(*span), format!("r:span:{span}"))])
        .collect::<Vec<_>>();
    rows.push(vec![button("Enter a custom time", "r:custom")]);
    rows.push(vec![button("Cancel", "r:cancel")]);
    let name = preset.name.clone();
    update_session(
        bot,
        sessions,
        key,
        session,
        format!(
            "Choose when to remind {} about “{}”:",
            recipient_label(&recipient),
            name
        ),
        InlineKeyboardMarkup::new(rows),
        Mode::RemindSpan {
            preset_id,
            recipient,
        },
    )
    .await
}

async fn create_reminder(
    bot: &Bot,
    store: &SharedStore,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
    chat_id: ChatId,
    preset_id: u64,
    recipient: Recipient,
    seconds: u64,
) -> Result<()> {
    let now = unix_now();
    let due_at = now.saturating_add(seconds);
    let (preset, reminder_id) = {
        let mut db = store.lock().await;
        let chat = db.chat_mut(chat_id);
        let Some(preset) = chat.presets.iter().find(|p| p.id == preset_id).cloned() else {
            finish_with_text(bot, sessions, key, session, "That preset no longer exists.").await?;
            return Ok(());
        };
        let last_reminder_id = chat
            .reminders
            .iter()
            .map(|reminder| reminder.id)
            .max()
            .unwrap_or(0)
            .max(chat.next_reminder_id);
        let reminder_id = last_reminder_id
            .checked_add(1)
            .context("reminder id space exhausted")?;
        chat.next_reminder_id = reminder_id;
        chat.reminders.push(ActiveReminder {
            id: reminder_id,
            preset_name: preset.name.clone(),
            description: preset.description.clone(),
            recipient: recipient.clone(),
            due_at,
            next_notification_at: Some(due_at),
            sent_count: 0,
            notification_message_ids: Vec::new(),
            delivery_failed: false,
        });
        db.save().await?;
        (preset, reminder_id)
    };
    let delivery_note = if matches!(&recipient, Recipient::User { .. }) {
        "\nThe target must have started a private chat with the bot to receive this."
    } else {
        ""
    };
    let text = format!(
        "Reminder #{} set: {} for {} in {} ({}).",
        reminder_id,
        preset.name,
        recipient_label(&recipient),
        duration_label(seconds),
        utc_timestamp(due_at)
    ) + delivery_note;
    finish_with_text(bot, sessions, key, session, &text).await
}

async fn acknowledge(
    bot: &Bot,
    store: &SharedStore,
    query: &CallbackQuery,
    origin_chat_id: ChatId,
    message_chat_id: ChatId,
    message_id: teloxide::types::MessageId,
    reminder_id: u64,
) -> Result<()> {
    let active_recipient = {
        let db = store.lock().await;
        db.chat(origin_chat_id)
            .reminders
            .into_iter()
            .find(|reminder| reminder.id == reminder_id)
            .map(|reminder| reminder.recipient)
    };
    if let Some(Recipient::User { id, .. }) = &active_recipient
        && *id != query.from.id.0
    {
        bot.answer_callback_query(query.id.clone())
            .text("Only the reminder target can acknowledge this")
            .await?;
        return Ok(());
    }

    let was_active = remove_active_reminder(store, origin_chat_id, reminder_id).await?;
    bot.answer_callback_query(query.id.clone())
        .text(if was_active {
            "Reminder acknowledged"
        } else {
            "This reminder is already finished"
        })
        .await?;
    if was_active {
        bot.edit_message_reply_markup(message_chat_id, message_id)
            .reply_markup(InlineKeyboardMarkup::default())
            .await?;
    }
    Ok(())
}

async fn acknowledge_text_reply(
    bot: &Bot,
    store: &SharedStore,
    message: &Message,
    user_id: UserId,
    text: &str,
) -> Result<bool> {
    if !is_acknowledgment_text(text) {
        return Ok(false);
    }

    let message_chat_id = message.chat.id;
    let mut candidates = {
        let db = store.lock().await;
        db.data
            .chats
            .iter()
            .filter_map(|(id, chat)| {
                let origin_chat_id = ChatId(id.parse().ok()?);
                Some(
                    chat.reminders
                        .iter()
                        .filter(|reminder| {
                            reminder_matches_acknowledgment_chat(
                                origin_chat_id,
                                &reminder.recipient,
                                message_chat_id,
                                user_id,
                            )
                        })
                        .map(|reminder| {
                            (
                                origin_chat_id,
                                reminder.id,
                                reminder.notification_message_ids.clone(),
                            )
                        })
                        .collect::<Vec<_>>(),
                )
            })
            .flatten()
            .collect::<Vec<_>>()
    };

    if let Some(reply) = message.reply_to_message() {
        candidates.retain(|(_, _, notification_ids)| notification_ids.contains(&reply.id.0));
    }

    match candidates.as_slice() {
        [] => Ok(false),
        [(origin_chat_id, reminder_id, _)] => {
            if remove_active_reminder(store, *origin_chat_id, *reminder_id).await? {
                bot.send_message(message_chat_id, "Reminder acknowledged.")
                    .await?;
            }
            Ok(true)
        }
        _ => {
            bot.send_message(
                message_chat_id,
                "More than one reminder is active here. Reply \"OK\" to the specific reminder you want to acknowledge.",
            )
            .await?;
            Ok(true)
        }
    }
}

async fn remove_active_reminder(
    store: &SharedStore,
    origin_chat_id: ChatId,
    reminder_id: u64,
) -> Result<bool> {
    let mut db = store.lock().await;
    let chat = db.chat_mut(origin_chat_id);
    let previous_len = chat.reminders.len();
    chat.reminders.retain(|reminder| reminder.id != reminder_id);
    let removed = previous_len != chat.reminders.len();
    if removed {
        db.save().await?;
    }
    Ok(removed)
}

fn is_acknowledgment_text(text: &str) -> bool {
    text.trim().eq_ignore_ascii_case("OK")
}

fn reminder_matches_acknowledgment_chat(
    origin_chat_id: ChatId,
    recipient: &Recipient,
    message_chat_id: ChatId,
    user_id: UserId,
) -> bool {
    let is_recipient = match recipient {
        Recipient::Everyone => true,
        Recipient::User { id, .. } => *id == user_id.0,
    };
    is_recipient && notification_chat_id(origin_chat_id, recipient).ok() == Some(message_chat_id)
}

async fn reminder_scheduler(bot: Bot, store: SharedStore) {
    loop {
        sleep(Duration::from_secs(1)).await;
        let now = unix_now();
        let due = {
            let db = store.lock().await;
            db.data
                .chats
                .iter()
                .flat_map(|(chat_id, chat)| {
                    let chat_id = chat_id.parse::<i64>().ok().map(ChatId);
                    chat.reminders.iter().filter_map(move |reminder| {
                        (reminder
                            .next_notification_at
                            .is_some_and(|next| next <= now))
                        .then(|| chat_id.map(|chat_id| (chat_id, reminder.clone())))
                        .flatten()
                    })
                })
                .collect::<Vec<_>>()
        };

        for (chat_id, reminder) in due {
            let is_direct = matches!(&reminder.recipient, Recipient::User { .. });
            let result = match notification_chat_id(chat_id, &reminder.recipient) {
                Ok(destination) => bot
                    .send_message(destination, reminder_message(&reminder))
                    .parse_mode(ParseMode::Html)
                    .reply_markup(acknowledge_keyboard(chat_id, reminder.id))
                    .await
                    .map_err(|error| error.to_string()),
                Err(error) => Err(error.to_string()),
            };
            let delivery_error = result.as_ref().err().cloned();
            let next_attempt = unix_now().saturating_add(30);
            let mut db = store.lock().await;
            let chat = db.chat_mut(chat_id);
            let Some(active) = chat
                .reminders
                .iter_mut()
                .find(|active| active.id == reminder.id)
            else {
                continue;
            };
            match result {
                Ok(message) => {
                    active.sent_count = active.sent_count.saturating_add(1);
                    active.delivery_failed = false;
                    active.notification_message_ids.push(message.id.0);
                    active.next_notification_at = if active.sent_count <= 10 {
                        Some(next_attempt)
                    } else {
                        None
                    };
                }
                Err(error) => {
                    error!("failed to send reminder {}: {error}", reminder.id);
                    if is_direct {
                        active.delivery_failed = true;
                        active.next_notification_at = None;
                    } else {
                        active.next_notification_at = Some(next_attempt);
                    }
                }
            }
            if let Err(error) = db.save().await {
                error!("failed to persist reminder delivery status: {error:#}");
            }
            drop(db);

            if is_direct && let Some(error) = delivery_error {
                error!(
                    "private delivery for reminder {} failed; target must start the bot: {error}",
                    reminder.id
                );
                if let Err(notice_error) = bot
                    .send_message(
                        chat_id,
                        format!(
                            "I couldn't send the private reminder to {}. They need to open a 1:1 chat with the bot and press Start.",
                            recipient_label(&reminder.recipient)
                        ),
                    )
                    .await
                {
                    error!("could not report private reminder delivery failure: {notice_error}");
                }
            }
        }
    }
}

fn notification_chat_id(origin_chat_id: ChatId, recipient: &Recipient) -> Result<ChatId> {
    match recipient {
        Recipient::Everyone => Ok(origin_chat_id),
        Recipient::User { id, .. } => Ok(ChatId(
            i64::try_from(*id).context("target user id does not fit Telegram chat id")?,
        )),
    }
}

fn reminder_message(reminder: &ActiveReminder) -> String {
    let text = match &reminder.recipient {
        Recipient::Everyone => "everyone in this chat",
        Recipient::User { .. } => "you",
    };
    let description = if reminder.description.is_empty() {
        String::new()
    } else {
        format!("\n{}", escape_html(&reminder.description))
    };
    format!(
        "⏰ Reminder for {text}: <b>{}</b>{description}\nPlease acknowledge this reminder.",
        escape_html(&reminder.preset_name)
    )
}

fn acknowledge_keyboard(origin_chat_id: ChatId, reminder_id: u64) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![button(
        "Acknowledge",
        format!("ack:{}:{reminder_id}", origin_chat_id.0),
    )]])
}

fn parse_acknowledgment(data: &str, message_chat_id: ChatId) -> Option<(ChatId, u64)> {
    let payload = data.strip_prefix("ack:")?;
    if let Some((origin_chat_id, reminder_id)) = payload.split_once(':') {
        Some((
            ChatId(origin_chat_id.parse().ok()?),
            reminder_id.parse().ok()?,
        ))
    } else {
        Some((message_chat_id, payload.parse().ok()?))
    }
}

fn cancel_keyboard(chat: &ChatData) -> InlineKeyboardMarkup {
    let rows: Vec<Vec<InlineKeyboardButton>> = chat
        .reminders
        .iter()
        .map(|reminder| {
            vec![button(
                shorten(
                    &format!(
                        "{} — {} — {}",
                        reminder.preset_name,
                        recipient_label(&reminder.recipient),
                        utc_timestamp(reminder.due_at)
                    ),
                    60,
                ),
                format!("c:cancel:{}", reminder.id),
            )]
        })
        .chain(std::iter::once(vec![button("Done", "c:done")]))
        .collect();
    InlineKeyboardMarkup::new(rows)
}

fn add_span_keyboard() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![button("Add time span", "m:add-span")],
        vec![button("Finish", "m:finish-add")],
    ])
}

fn confirm_delete_keyboard() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![
        button("Remove preset", "m:confirm-delete"),
        button("Keep it", "m:keep-delete"),
    ]])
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
    bot.edit_message_text(ChatId(key.0), session.message_id, text)
        .reply_markup(markup)
        .await?;
    sessions
        .lock()
        .await
        .insert(key, Session { mode, ..session });
    Ok(())
}

async fn send_force_reply_prompt(
    bot: &Bot,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
    text: String,
    mode: Mode,
) -> Result<()> {
    let old_message_id = session.message_id;
    let owner = session.owner;
    let clear_old_keyboard = matches!(
        &session.mode,
        Mode::ManageHome | Mode::EditMenu { .. } | Mode::RemindSpan { .. } | Mode::AddSpan { .. }
    );
    let sent = bot
        .send_message(ChatId(key.0), text)
        .reply_markup(ForceReply::new())
        .await?;
    sessions.lock().await.insert(
        key,
        Session {
            message_id: sent.id,
            owner,
            mode,
        },
    );
    if clear_old_keyboard
        && let Err(error) = bot
            .edit_message_reply_markup(ChatId(key.0), old_message_id)
            .reply_markup(InlineKeyboardMarkup::default())
            .await
    {
        log::debug!("could not clear the previous reminder menu: {error}");
    }
    Ok(())
}

async fn send_session_prompt(
    bot: &Bot,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
    text: String,
    markup: InlineKeyboardMarkup,
    mode: Mode,
) -> Result<()> {
    let old_message_id = session.message_id;
    let owner = session.owner;
    let had_keyboard = matches!(&session.mode, Mode::AddSpan { .. });
    let sent = bot
        .send_message(ChatId(key.0), text)
        .reply_markup(markup)
        .await?;
    sessions.lock().await.insert(
        key,
        Session {
            message_id: sent.id,
            owner,
            mode,
        },
    );
    if had_keyboard
        && let Err(error) = bot
            .edit_message_reply_markup(ChatId(key.0), old_message_id)
            .reply_markup(InlineKeyboardMarkup::default())
            .await
    {
        log::debug!("could not clear the previous reminder prompt: {error}");
    }
    Ok(())
}

async fn finish_session(
    bot: &Bot,
    sessions: &SharedSessions,
    key: SessionKey,
    session: Session,
) -> Result<()> {
    bot.edit_message_reply_markup(ChatId(key.0), session.message_id)
        .reply_markup(InlineKeyboardMarkup::default())
        .await?;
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
    bot.edit_message_text(ChatId(key.0), session.message_id, text)
        .reply_markup(InlineKeyboardMarkup::default())
        .await?;
    sessions.lock().await.remove(&key);
    Ok(())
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
        log::debug!("could not clear an old menu: {error}");
    }
}

async fn remember_participant(
    store: &SharedStore,
    chat_id: ChatId,
    user: &teloxide::types::User,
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
    let participants = &mut db.chat_mut(chat_id).participants;
    if let Some(participant) = participants.iter_mut().find(|p| p.id == user.id.0) {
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

async fn allocate_preset_id(store: &SharedStore, chat_id: ChatId) -> Result<u64> {
    let mut db = store.lock().await;
    let chat = db.chat_mut(chat_id);
    let last_preset_id = chat
        .presets
        .iter()
        .map(|preset| preset.id)
        .max()
        .unwrap_or(0)
        .max(chat.next_preset_id);
    let preset_id = last_preset_id
        .checked_add(1)
        .context("preset id space exhausted")?;
    chat.next_preset_id = preset_id;
    db.save().await?;
    Ok(preset_id)
}

fn session_key(chat_id: ChatId, user_id: UserId) -> SessionKey {
    (chat_id.0, user_id.0)
}

fn button(text: impl Into<String>, data: impl Into<String>) -> InlineKeyboardButton {
    InlineKeyboardButton::callback(text.into(), data.into())
}

fn parse_id(data: &str, prefix: &str) -> Option<u64> {
    data.strip_prefix(prefix)?.parse().ok()
}

async fn answer_invalid(bot: &Bot, query: &CallbackQuery) -> Result<()> {
    bot.answer_callback_query(query.id.clone())
        .text("That button is no longer valid")
        .await?;
    Ok(())
}

fn spans_text(spans: &[u64]) -> String {
    if spans.is_empty() {
        "none".into()
    } else {
        spans
            .iter()
            .map(|seconds| duration_label(*seconds))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn recipient_label(recipient: &Recipient) -> String {
    match recipient {
        Recipient::Everyone => "everyone in chat".into(),
        Recipient::User { name, .. } => name.clone(),
    }
}

fn participant_label(participant: &Participant) -> String {
    participant
        .username
        .as_ref()
        .map(|username| format!("{} (@{username})", participant.name))
        .unwrap_or_else(|| participant.name.clone())
}

fn shorten(value: &str, max_chars: usize) -> String {
    let mut result = value.chars().take(max_chars).collect::<String>();
    if value.chars().count() > max_chars {
        result.pop();
        result.push('…');
    }
    result
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn relative_time(seconds: u64) -> String {
    if seconds >= 86_400 {
        format!("{}d {}h", seconds / 86_400, (seconds % 86_400) / 3_600)
    } else if seconds >= 3_600 {
        format!("{}h {}m", seconds / 3_600, (seconds % 3_600) / 60)
    } else if seconds >= 60 {
        format!("{}m", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

fn utc_timestamp(timestamp: u64) -> String {
    let days = (timestamp / 86_400) as i64;
    let seconds = timestamp % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        seconds / 3_600,
        (seconds % 3_600) / 60
    )
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    (year, month, day)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

async fn load_token(value: &str) -> Result<String> {
    let path = Path::new(value);
    if path.exists() {
        if let Ok(token) = tokio::fs::read_to_string(path).await {
            let token = token.trim();
            if token.is_empty() {
                anyhow::bail!("token file is empty");
            }
            return Ok(token.to_string());
        }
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
        civil_from_days, escape_html, is_acknowledgment_text, notification_chat_id,
        parse_acknowledgment, relative_time, reminder_matches_acknowledgment_chat, utc_timestamp,
    };
    use crate::data::Recipient;
    use teloxide::types::{ChatId, UserId};

    #[test]
    fn formats_utc_expiry_times() {
        assert_eq!(utc_timestamp(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc_timestamp(1_735_689_600), "2025-01-01 00:00 UTC");
        assert_eq!(civil_from_days(20_000), (2024, 10, 4));
    }

    #[test]
    fn formats_remaining_time_and_escapes_reminder_text() {
        assert_eq!(relative_time(90_061), "1d 1h");
        assert_eq!(relative_time(3_661), "1h 1m");
        assert_eq!(escape_html("<a & \"b\">"), "&lt;a &amp; &quot;b&quot;&gt;");
    }

    #[test]
    fn individual_reminders_go_to_private_chat_and_keep_origin_for_acknowledgment() {
        let group = ChatId(-100123);
        assert_eq!(
            notification_chat_id(
                group,
                &Recipient::User {
                    id: 456,
                    name: "Alex".into()
                }
            )
            .unwrap(),
            ChatId(456)
        );
        assert_eq!(
            notification_chat_id(group, &Recipient::Everyone).unwrap(),
            group
        );
        assert_eq!(
            parse_acknowledgment("ack:-100123:9", ChatId(456)),
            Some((group, 9))
        );
        assert_eq!(parse_acknowledgment("ack:9", group), Some((group, 9)));
    }

    #[test]
    fn text_acknowledgments_are_scoped_to_the_delivery_chat_and_recipient() {
        let group = ChatId(-100123);
        let target = UserId(456);
        let individual = Recipient::User {
            id: target.0,
            name: "Alex".into(),
        };
        assert!(reminder_matches_acknowledgment_chat(
            group,
            &individual,
            ChatId(456),
            target
        ));
        assert!(!reminder_matches_acknowledgment_chat(
            group,
            &individual,
            ChatId(456),
            UserId(789)
        ));
        assert!(reminder_matches_acknowledgment_chat(
            group,
            &Recipient::Everyone,
            group,
            UserId(789)
        ));
        assert!(!is_acknowledgment_text("Okay"));
        assert!(is_acknowledgment_text(" ok "));
    }
}
