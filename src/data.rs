use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};
use teloxide::types::ChatId;
use tokio::fs;

const MAX_DURATION_SECONDS: u64 = 365 * 24 * 60 * 60;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Database {
    #[serde(default)]
    pub chats: HashMap<String, ChatData>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct ChatData {
    #[serde(default)]
    pub presets: Vec<Preset>,
    #[serde(default)]
    pub reminders: Vec<ActiveReminder>,
    #[serde(default)]
    pub participants: Vec<Participant>,
    #[serde(default)]
    pub next_preset_id: u64,
    #[serde(default)]
    pub next_reminder_id: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Preset {
    pub id: u64,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub spans: Vec<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Participant {
    pub id: u64,
    pub name: String,
    pub username: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum Recipient {
    Everyone,
    User { id: u64, name: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ActiveReminder {
    pub id: u64,
    pub preset_name: String,
    pub description: String,
    pub recipient: Recipient,
    pub due_at: u64,
    pub next_notification_at: Option<u64>,
    pub sent_count: u8,
    #[serde(default)]
    pub notification_message_ids: Vec<i32>,
    #[serde(default)]
    pub delivery_failed: bool,
}

pub(crate) struct Store {
    path: PathBuf,
    pub data: Database,
}

impl Store {
    pub(crate) async fn load(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let data = match fs::read(&path).await {
            Ok(contents) => serde_json::from_slice(&contents)
                .with_context(|| format!("invalid reminder database {}", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Database::default(),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to read reminder database {}", path.display())
                });
            }
        };
        Ok(Self { path, data })
    }

    pub(crate) async fn save(&self) -> Result<()> {
        if let Some(parent) = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)
                .await
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }

        let contents = serde_json::to_vec_pretty(&self.data)?;
        let temporary = temporary_path(&self.path);
        fs::write(&temporary, contents)
            .await
            .with_context(|| format!("failed to write {}", temporary.display()))?;
        if let Err(error) = fs::rename(&temporary, &self.path).await {
            let _ = fs::remove_file(&temporary).await;
            return Err(error).with_context(|| {
                format!(
                    "failed to replace reminder database {}",
                    self.path.display()
                )
            });
        }
        Ok(())
    }

    pub(crate) fn chat(&self, chat_id: ChatId) -> ChatData {
        self.data
            .chats
            .get(&chat_id.0.to_string())
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn chat_mut(&mut self, chat_id: ChatId) -> &mut ChatData {
        self.data.chats.entry(chat_id.0.to_string()).or_default()
    }
}

fn temporary_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".tmp");
    PathBuf::from(name)
}

pub(crate) fn parse_duration(input: &str) -> std::result::Result<u64, String> {
    let input = input.trim().to_ascii_lowercase();
    let (number, unit) = if let Some((number, unit)) = input.split_once(char::is_whitespace) {
        (number.trim(), unit.trim())
    } else {
        let split = input
            .find(|character: char| !character.is_ascii_digit())
            .unwrap_or(input.len());
        (&input[..split], input[split..].trim())
    };

    let amount = number
        .parse::<u64>()
        .map_err(|_| "Enter a duration such as 15m, 2 hours, or 1 day.".to_string())?;
    let multiplier = match unit {
        "m" | "min" | "mins" | "minute" | "minutes" => 60,
        "h" | "hr" | "hrs" | "hour" | "hours" => 60 * 60,
        "d" | "day" | "days" => 24 * 60 * 60,
        _ => return Err("Use minutes, hours, or days (for example 15m, 2h, or 1d).".into()),
    };
    let seconds = amount
        .checked_mul(multiplier)
        .filter(|seconds| (60..=MAX_DURATION_SECONDS).contains(seconds))
        .ok_or_else(|| "The duration must be from 1 minute to 365 days.".to_string())?;
    Ok(seconds)
}

pub(crate) fn duration_label(seconds: u64) -> String {
    if seconds % 86_400 == 0 {
        format!("{} {}", seconds / 86_400, plural(seconds / 86_400, "day"))
    } else if seconds % 3_600 == 0 {
        format!("{} {}", seconds / 3_600, plural(seconds / 3_600, "hour"))
    } else if seconds % 60 == 0 {
        format!("{} {}", seconds / 60, plural(seconds / 60, "minute"))
    } else {
        format!("{seconds} {}", plural(seconds, "second"))
    }
}

fn plural(amount: u64, unit: &str) -> String {
    if amount == 1 {
        unit.to_string()
    } else {
        format!("{unit}s")
    }
}

#[cfg(test)]
mod tests {
    use super::{ChatData, Preset, Store, duration_label, parse_duration};
    use teloxide::types::ChatId;
    use tokio::fs;

    #[test]
    fn parses_supported_duration_formats() {
        assert_eq!(parse_duration("15m").unwrap(), 900);
        assert_eq!(parse_duration("2 hours").unwrap(), 7200);
        assert_eq!(parse_duration("1 day").unwrap(), 86400);
        assert_eq!(parse_duration("30 MINUTES").unwrap(), 1800);
    }

    #[test]
    fn rejects_invalid_and_out_of_range_durations() {
        for value in ["0m", "59s", "2 weeks", "-1d", "366d", "one hour"] {
            assert!(parse_duration(value).is_err(), "{value}");
        }
    }

    #[test]
    fn formats_preset_durations() {
        assert_eq!(duration_label(60), "1 minute");
        assert_eq!(duration_label(7200), "2 hours");
        assert_eq!(duration_label(86_400), "1 day");
    }

    #[tokio::test]
    async fn saves_and_reloads_chat_presets() {
        let path = std::env::temp_dir().join(format!(
            "remind-bot-test-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut store = Store::load(&path).await.unwrap();
        store.data.chats.insert(
            "-100".into(),
            ChatData {
                presets: vec![Preset {
                    id: 1,
                    name: "Break".into(),
                    description: "Stand up".into(),
                    spans: vec![3600],
                }],
                next_preset_id: 1,
                ..ChatData::default()
            },
        );
        store.save().await.unwrap();

        let loaded = Store::load(&path).await.unwrap();
        let chat = loaded.chat(ChatId(-100));
        assert_eq!(chat.presets.len(), 1);
        assert_eq!(chat.presets[0].name, "Break");
        assert_eq!(chat.presets[0].spans, vec![3600]);
        assert_eq!(chat.next_preset_id, 1);
        fs::remove_file(path).await.unwrap();
    }
}
