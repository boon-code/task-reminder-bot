use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};
use teloxide::types::ChatId;
use tokio::fs;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Database {
    #[serde(default)]
    pub schema_version: u32,
    #[serde(default)]
    pub chats: HashMap<String, ChatData>,
    #[serde(default)]
    pub users: HashMap<String, UserSettings>,
}

impl Default for Database {
    fn default() -> Self {
        Self {
            schema_version: 1,
            chats: HashMap::new(),
            users: HashMap::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct ChatData {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub templates: Vec<Template>,
    #[serde(default)]
    pub tasks: Vec<Task>,
    #[serde(default)]
    pub recurring: Vec<RecurringDefinition>,
    #[serde(default)]
    pub participants: Vec<Participant>,
    #[serde(default)]
    pub next_template_id: u64,
    #[serde(default)]
    pub next_task_id: u64,
    #[serde(default)]
    pub next_recurring_id: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Template {
    pub id: u64,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub reminder_suggestions: Vec<String>,
    pub default_assignee: Option<Assignee>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Participant {
    pub id: u64,
    pub name: String,
    pub username: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum Assignee {
    Everyone,
    User { id: u64, name: String },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum TaskStatus {
    Open,
    Completed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Task {
    pub id: u64,
    pub origin_chat_id: i64,
    pub creator_id: u64,
    pub assignee: Assignee,
    pub description: String,
    pub display_name: Option<String>,
    pub status: TaskStatus,
    pub created_at: u64,
    pub completed_at: Option<u64>,
    pub time_zone: String,
    pub reminder: Option<Reminder>,
    pub recurring_id: Option<u64>,
    pub occurrence_key: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Reminder {
    pub due_at: u64,
    pub local_spec: String,
    pub time_zone: String,
    pub next_notification_at: Option<u64>,
    pub sent_count: u8,
    #[serde(default)]
    pub delivery_failed: bool,
    #[serde(default)]
    pub notifications: Vec<DeliveredMessage>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct DeliveredMessage {
    pub chat_id: i64,
    pub message_id: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct RecurringDefinition {
    pub id: u64,
    pub name: String,
    pub description: String,
    pub time_spec: String,
    pub assignee: Assignee,
    pub creator_id: u64,
    pub time_zone: String,
    pub next_at: u64,
    pub enabled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct UserSettings {
    pub time_zone: String,
    pub cleanup_time: String,
    #[serde(default)]
    pub reschedule_presets: Vec<String>,
    #[serde(default)]
    pub silent_spans: Vec<SilentSpan>,
}

impl Default for UserSettings {
    fn default() -> Self {
        Self {
            time_zone: "UTC".into(),
            cleanup_time: "00:00".into(),
            reschedule_presets: Vec::new(),
            silent_spans: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SilentSpan {
    pub from: String,
    pub until: String,
}

pub(crate) struct Store {
    path: PathBuf,
    pub data: Database,
}

impl Store {
    pub(crate) async fn load(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let data = match fs::read(&path).await {
            Ok(contents) => {
                let data: Database = serde_json::from_slice(&contents)
                    .with_context(|| format!("invalid task database {}", path.display()))?;
                if data.schema_version == 1 {
                    data
                } else {
                    Database::default()
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Database::default(),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to read task database {}", path.display()));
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
                format!("failed to replace task database {}", self.path.display())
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

    pub(crate) fn settings(&self, user_id: u64) -> UserSettings {
        self.data
            .users
            .get(&user_id.to_string())
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn settings_mut(&mut self, user_id: u64) -> &mut UserSettings {
        self.data.users.entry(user_id.to_string()).or_default()
    }
}

fn temporary_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".tmp");
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::{Database, Store};
    use std::path::PathBuf;
    use tokio::fs;

    fn test_path() -> PathBuf {
        std::env::temp_dir().join(format!(
            "task-reminder-db-test-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[tokio::test]
    async fn ignores_pre_task_database_without_migration() {
        let path = test_path();
        fs::write(
            &path,
            r#"{"chats":{"-100":{"presets":[{"id":1,"name":"Old","description":"Old data","spans":[3600]}],"reminders":[],"participants":[{"id":3,"name":"Old user","username":null}]}}}"#,
        )
        .await
        .unwrap();

        let store = Store::load(&path).await.unwrap();
        assert_eq!(store.data.schema_version, 1);
        assert!(store.data.chats.is_empty());
        assert!(store.data.users.is_empty());
        fs::remove_file(path).await.unwrap();
    }

    #[tokio::test]
    async fn persists_task_schema_records() {
        let path = test_path();
        let store = Store::load(&path).await.unwrap();
        assert_eq!(store.data.schema_version, 1);
        store.save().await.unwrap();
        let loaded = Store::load(&path).await.unwrap();
        assert_eq!(loaded.data.schema_version, 1);
        assert!(loaded.data.chats.is_empty());
        assert!(loaded.data.users.is_empty());
        fs::remove_file(path).await.unwrap();
    }

    #[test]
    fn default_database_starts_on_current_schema() {
        assert_eq!(Database::default().schema_version, 1);
    }
}
