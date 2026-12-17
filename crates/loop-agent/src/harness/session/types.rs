//! Session tree entry types and store traits.

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::harness::types::SessionError;
use crate::types::{AgentMessage, AgentThinkingLevel, CustomAgentMessage};

/// Session metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMetadata {
    /// Session id.
    pub id: String,
    /// Working directory label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Parent session id when forked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    /// Created at unix ms.
    pub created_at: i64,
    /// On-disk path when stored in JSONL (optional).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Tree entry stored in a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "public serde type; boxing variants would break the API"
)]
pub enum SessionTreeEntry {
    /// Transcript message.
    Message {
        /// Entry id.
        id: String,
        /// Parent entry id.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<String>,
        /// Timestamp.
        timestamp: i64,
        /// Message payload.
        message: AgentMessage,
    },
    /// Thinking level change.
    ThinkingLevelChange {
        /// Entry id.
        id: String,
        /// Parent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<String>,
        /// Timestamp.
        timestamp: i64,
        /// New level.
        thinking_level: AgentThinkingLevel,
    },
    /// Model change.
    ModelChange {
        /// Entry id.
        id: String,
        /// Parent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<String>,
        /// Timestamp.
        timestamp: i64,
        /// Provider.
        provider: String,
        /// Model id.
        model_id: String,
    },
    /// Active tools change.
    ActiveToolsChange {
        /// Entry id.
        id: String,
        /// Parent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<String>,
        /// Timestamp.
        timestamp: i64,
        /// Active tool names.
        tool_names: Vec<String>,
    },
    /// Compaction summary entry.
    Compaction {
        /// Entry id.
        id: String,
        /// Parent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<String>,
        /// Timestamp.
        timestamp: i64,
        /// Summary text.
        summary: String,
        /// First retained entry id after cut.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        first_kept_entry_id: Option<String>,
        /// Opaque details.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<Value>,
    },
    /// Branch summary.
    BranchSummary {
        /// Entry id.
        id: String,
        /// Parent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<String>,
        /// Timestamp.
        timestamp: i64,
        /// Summary text.
        summary: String,
    },
    /// Custom opaque entry.
    Custom {
        /// Entry id.
        id: String,
        /// Parent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<String>,
        /// Timestamp.
        timestamp: i64,
        /// Custom type.
        custom_type: String,
        /// Payload.
        data: Value,
    },
    /// Label marker.
    Label {
        /// Entry id.
        id: String,
        /// Parent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<String>,
        /// Timestamp.
        timestamp: i64,
        /// Label text.
        label: String,
    },
    /// Session info (name).
    SessionInfo {
        /// Entry id.
        id: String,
        /// Parent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<String>,
        /// Timestamp.
        timestamp: i64,
        /// Name.
        name: String,
    },
    /// Durable leaf cursor.
    Leaf {
        /// Entry id.
        id: String,
        /// Parent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<String>,
        /// Timestamp.
        timestamp: i64,
        /// Target leaf entry id (null = root).
        target_id: Option<String>,
    },
}

impl SessionTreeEntry {
    /// Entry id.
    pub fn id(&self) -> &str {
        match self {
            Self::Message { id, .. }
            | Self::ThinkingLevelChange { id, .. }
            | Self::ModelChange { id, .. }
            | Self::ActiveToolsChange { id, .. }
            | Self::Compaction { id, .. }
            | Self::BranchSummary { id, .. }
            | Self::Custom { id, .. }
            | Self::Label { id, .. }
            | Self::SessionInfo { id, .. }
            | Self::Leaf { id, .. } => id,
        }
    }

    /// When the entry was written (unix ms).
    pub fn timestamp(&self) -> i64 {
        match self {
            Self::Message { timestamp, .. }
            | Self::ThinkingLevelChange { timestamp, .. }
            | Self::ModelChange { timestamp, .. }
            | Self::ActiveToolsChange { timestamp, .. }
            | Self::Compaction { timestamp, .. }
            | Self::BranchSummary { timestamp, .. }
            | Self::Custom { timestamp, .. }
            | Self::Label { timestamp, .. }
            | Self::SessionInfo { timestamp, .. }
            | Self::Leaf { timestamp, .. } => *timestamp,
        }
    }

    /// Parent id.
    pub fn parent_id(&self) -> Option<&str> {
        match self {
            Self::Message { parent_id, .. }
            | Self::ThinkingLevelChange { parent_id, .. }
            | Self::ModelChange { parent_id, .. }
            | Self::ActiveToolsChange { parent_id, .. }
            | Self::Compaction { parent_id, .. }
            | Self::BranchSummary { parent_id, .. }
            | Self::Custom { parent_id, .. }
            | Self::Label { parent_id, .. }
            | Self::SessionInfo { parent_id, .. }
            | Self::Leaf { parent_id, .. } => parent_id.as_deref(),
        }
    }
}

/// Pending write without generated fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "public serde type; boxing variants would break the API"
)]
pub enum PendingSessionWrite {
    /// Message.
    Message {
        /// Message.
        message: AgentMessage,
    },
    /// Thinking level.
    ThinkingLevelChange {
        /// Level.
        thinking_level: AgentThinkingLevel,
    },
    /// Model.
    ModelChange {
        /// Provider.
        provider: String,
        /// Model id.
        model_id: String,
    },
    /// Active tools.
    ActiveToolsChange {
        /// Names.
        tool_names: Vec<String>,
    },
    /// Compaction.
    Compaction {
        /// Summary.
        summary: String,
        /// First kept.
        first_kept_entry_id: Option<String>,
        /// Details.
        details: Option<Value>,
    },
    /// Branch summary.
    BranchSummary {
        /// Summary.
        summary: String,
    },
    /// Leaf move.
    Leaf {
        /// Target.
        target_id: Option<String>,
    },
    /// Label.
    Label {
        /// Label.
        label: String,
    },
    /// Session info.
    SessionInfo {
        /// Name.
        name: String,
    },
    /// Custom opaque entry.
    Custom {
        /// Custom type.
        custom_type: String,
        /// Payload.
        data: Value,
    },
}

/// Custom entry type recording a Session's response-timeout override:
/// `{"timeout_ms": n}`, or `{"timeout_ms": null}` to inherit the default.
pub const RESPONSE_TIMEOUT_ENTRY: &str = "response_timeout";

/// Custom entry type recording a Session's permission mode:
/// `{"mode": "ask"}` (`session/permission_mode`).
pub const PERMISSION_MODE_ENTRY: &str = "permission_mode";

/// Custom entry type recording a Session's chosen sandbox:
/// `{"choice": {"mode": "local", ...}}` (`session/sandbox`).
pub const SANDBOX_ENTRY: &str = "sandbox";

/// Reader over a session's entries.
#[async_trait]
pub trait SessionReader: Send + Sync {
    /// Metadata.
    fn metadata(&self) -> &SessionMetadata;
    /// Current leaf id.
    async fn read_head(&self) -> Result<Option<String>, SessionError>;
    /// Read one entry.
    async fn read_entry(&self, id: &str) -> Result<Option<SessionTreeEntry>, SessionError>;
    /// Read all entries (optionally from cursor).
    async fn read_entries(
        &self,
        after_seq: Option<u64>,
    ) -> Result<Vec<SessionTreeEntry>, SessionError>;
    /// Path from root/compaction to leaf.
    async fn read_path_to_root_or_compaction(
        &self,
        leaf_id: Option<&str>,
    ) -> Result<Vec<SessionTreeEntry>, SessionError>;
}

/// Session store.
#[async_trait]
pub trait SessionStore: Send + Sync {
    /// Cancellation source for work owned by this writer. Lease renewal failure
    /// cancels this token permanently; harnesses use a child token for each turn.
    fn write_cancellation(&self) -> Option<tokio_util::sync::CancellationToken> {
        None
    }

    /// Release every Session lease this writer holds. Call it once the
    /// writer's work has stopped and its writes have finished. It is terminal:
    /// later writes and claims through this writer fail. Stores without
    /// leases have nothing to release.
    async fn release_leases(&self) -> Result<(), SessionError> {
        Ok(())
    }

    /// Create a session.
    async fn create(
        &self,
        cwd: Option<String>,
        name: Option<String>,
    ) -> Result<Arc<dyn SessionReader>, SessionError>;
    /// Admit a writer for an existing Session. Lease-aware stores acquire ownership
    /// here; reader loading, summaries and search use `load` instead.
    async fn open_writer(&self, id: &str) -> Result<Arc<dyn SessionReader>, SessionError> {
        self.load(id).await
    }
    /// Load a reader by id without acquiring writer ownership.
    async fn load(&self, id: &str) -> Result<Arc<dyn SessionReader>, SessionError>;
    /// List sessions.
    async fn list(&self, cwd: Option<&str>) -> Result<Vec<SessionMetadata>, SessionError>;
    /// Append an entry (generates id/parent/timestamp).
    async fn append_entry(
        &self,
        session_id: &str,
        pending: PendingSessionWrite,
    ) -> Result<SessionTreeEntry, SessionError>;
    /// Delete session.
    async fn delete(&self, id: &str) -> Result<(), SessionError>;
    /// Create an independently leased destination from a captured branch for a
    /// standalone Surface. Uses the same atomic copy and grant filtering as the
    /// Runtime's destination service. The source is never switched or cancelled.
    async fn create_surface_destination(
        &self,
        _file: super::SessionFile,
        _cwd: String,
        _parent: Option<String>,
        _request_key: String,
        _fingerprint: String,
        _receipt: String,
    ) -> Result<String, SessionError> {
        Err(SessionError::Invalid(
            "this store cannot create a Surface destination".into(),
        ))
    }

    /// Fork session.
    ///
    /// When `selection` is [`SessionForkSelection::ThroughEntry`], pass the
    /// target entry id in `through_entry_id` (inclusive).
    async fn fork(
        &self,
        source_id: &str,
        selection: super::SessionForkSelection,
        through_entry_id: Option<&str>,
        name: Option<String>,
    ) -> Result<Arc<dyn SessionReader>, SessionError>;
}

/// Built context from a session branch.
#[derive(Debug, Clone, Default)]
pub struct SessionContext {
    /// Messages for the agent.
    pub messages: Vec<AgentMessage>,
    /// Thinking level.
    pub thinking_level: AgentThinkingLevel,
    /// Provider/model if known.
    pub model: Option<(String, String)>,
    /// Active tool names if set.
    pub active_tool_names: Option<Vec<String>>,
}

/// High-level session facade.
pub struct Session {
    store: Arc<dyn SessionStore>,
    reader: Arc<dyn SessionReader>,
}

impl Session {
    /// Wrap a reader + store.
    pub fn new(store: Arc<dyn SessionStore>, reader: Arc<dyn SessionReader>) -> Self {
        Self { store, reader }
    }

    /// Underlying store.
    pub fn store(&self) -> Arc<dyn SessionStore> {
        Arc::clone(&self.store)
    }

    /// Metadata.
    pub fn metadata(&self) -> &SessionMetadata {
        self.reader.metadata()
    }

    /// Append a message.
    pub async fn append_message(
        &self,
        message: AgentMessage,
    ) -> Result<SessionTreeEntry, SessionError> {
        self.store
            .append_entry(
                &self.metadata().id,
                PendingSessionWrite::Message { message },
            )
            .await
    }

    /// Move leaf.
    pub async fn move_to(
        &self,
        target_id: Option<String>,
    ) -> Result<SessionTreeEntry, SessionError> {
        self.store
            .append_entry(&self.metadata().id, PendingSessionWrite::Leaf { target_id })
            .await
    }

    /// Build agent context from the active branch.
    pub async fn build_context(&self) -> Result<SessionContext, SessionError> {
        let leaf = self.reader.read_head().await?;
        let entries = self
            .reader
            .read_path_to_root_or_compaction(leaf.as_deref())
            .await?;
        Ok(default_context_from_entries(&entries))
    }

    /// Underlying reader.
    pub fn reader(&self) -> Arc<dyn SessionReader> {
        Arc::clone(&self.reader)
    }

    /// Read all session entries (full tree, including compacted history).
    pub async fn read_entries(&self) -> Result<Vec<SessionTreeEntry>, SessionError> {
        self.reader.read_entries(None).await
    }

    /// Read the active branch path (root/compaction → leaf).
    pub async fn read_branch(&self) -> Result<Vec<SessionTreeEntry>, SessionError> {
        let leaf = self.reader.read_head().await?;
        self.reader
            .read_path_to_root_or_compaction(leaf.as_deref())
            .await
    }
}

/// Project entries to session context (compaction-aware).
///
/// Entries before a `Compaction` entry are the retained tail recorded via
/// `first_kept_entry_id`; the summary is inserted in front of them. Legacy
/// compaction entries without a retained range replace all prior messages.
pub fn default_context_from_entries(entries: &[SessionTreeEntry]) -> SessionContext {
    let mut ctx = SessionContext::default();
    // The entry behind each context message, for compactions that shorten
    // tool outputs by entry.
    let mut ids: Vec<&str> = Vec::new();
    for e in entries {
        match e {
            SessionTreeEntry::Compaction {
                summary,
                first_kept_entry_id,
                details,
                ..
            } => {
                // Tool outputs the compaction shortened stay shortened.
                crate::harness::compaction::apply_shortened(
                    &mut ctx.messages,
                    &ids,
                    details.as_ref(),
                );
                if first_kept_entry_id.is_none() {
                    ctx.messages.clear();
                    ids.clear();
                }
                // A compaction whose kept part reaches back past an earlier
                // compaction summarized that earlier summary too.
                if matches!(
                    ctx.messages.first(),
                    Some(AgentMessage::Custom(
                        CustomAgentMessage::CompactionSummary { .. }
                    ))
                ) {
                    ctx.messages.remove(0);
                    ids.remove(0);
                }
                ctx.messages.insert(
                    0,
                    crate::messages::create_compaction_summary_message(summary),
                );
                ids.insert(0, e.id());
            }
            SessionTreeEntry::Message { message, .. } => {
                ctx.messages.push(message.clone());
                ids.push(e.id());
            }
            SessionTreeEntry::ThinkingLevelChange { thinking_level, .. } => {
                ctx.thinking_level = *thinking_level;
            }
            SessionTreeEntry::ModelChange {
                provider, model_id, ..
            } => {
                ctx.model = Some((provider.clone(), model_id.clone()));
            }
            SessionTreeEntry::ActiveToolsChange { tool_names, .. } => {
                ctx.active_tool_names = Some(tool_names.clone());
            }
            SessionTreeEntry::BranchSummary { summary, .. } => {
                ctx.messages
                    .push(crate::messages::create_branch_summary_message(summary));
                ids.push(e.id());
            }
            _ => {}
        }
    }
    ctx
}

/// A Session's recorded model, reasoning effort and name, read from its
/// whole tree rather than only the part since the last compaction.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionConfigEntries {
    /// Skills explicitly activated on this branch.
    pub active_skills: Vec<String>,
    /// Provider and model id last chosen on the active branch.
    pub model: Option<(String, String)>,
    /// Effort last chosen on the active branch, including an explicit
    /// `Off`. `None` means the Session inherits the default.
    pub thinking_level: Option<AgentThinkingLevel>,
    /// Name last given to the Session.
    pub name: Option<String>,
    /// Response-timeout override last recorded; `None` inherits the
    /// default, `Some(0)` waits indefinitely.
    pub response_timeout_ms: Option<u64>,
    /// Permission mode last recorded with `session/permission_mode`.
    pub permission_mode: Option<String>,
    /// Sandbox choice last recorded with `session/sandbox`.
    pub sandbox: Option<Value>,
    /// How many model, effort, name, branch, compaction, response-timeout
    /// and permission-mode changes the Session ever recorded: its one
    /// Session revision, stable across restarts.
    pub revision: u64,
}

/// Read [`SessionConfigEntries`] from all of a Session's `entries`, for the
/// branch ending at `head`.
pub fn config_from_entries(
    entries: &[SessionTreeEntry],
    head: Option<&str>,
) -> SessionConfigEntries {
    let mut config = SessionConfigEntries::default();
    let mut by_id = std::collections::HashMap::with_capacity(entries.len());
    for entry in entries {
        match entry {
            SessionTreeEntry::ModelChange { .. }
            | SessionTreeEntry::ThinkingLevelChange { .. }
            | SessionTreeEntry::Compaction { .. }
            | SessionTreeEntry::Leaf { .. } => {
                config.revision += 1;
            }
            SessionTreeEntry::SessionInfo { name, .. } => {
                config.revision += 1;
                config.name = Some(name.clone());
            }
            SessionTreeEntry::Custom {
                custom_type, data, ..
            } if custom_type == RESPONSE_TIMEOUT_ENTRY => {
                config.revision += 1;
                config.response_timeout_ms = data["timeout_ms"].as_u64();
            }
            SessionTreeEntry::Custom {
                custom_type, data, ..
            } if custom_type == PERMISSION_MODE_ENTRY => {
                config.revision += 1;
                config.permission_mode = data["mode"].as_str().map(str::to_owned);
            }
            SessionTreeEntry::Custom {
                custom_type, data, ..
            } if custom_type == SANDBOX_ENTRY => {
                config.revision += 1;
                config.sandbox = data.get("choice").filter(|c| c.is_object()).cloned();
            }
            SessionTreeEntry::Custom { custom_type, .. } if custom_type == "active_skills" => {
                config.revision += 1;
            }
            _ => {}
        }
        by_id.insert(entry.id(), entry);
    }
    // Nearest first: the first value found on the way to the root wins.
    let mut skills_read = false;
    let mut next = head;
    let mut steps = 0;
    while let Some(entry) = next.and_then(|id| by_id.get(id)) {
        match entry {
            SessionTreeEntry::Custom {
                custom_type, data, ..
            } if custom_type == "active_skills" && !skills_read => {
                config.active_skills =
                    serde_json::from_value(data["names"].clone()).unwrap_or_default();
                skills_read = true;
            }
            SessionTreeEntry::ModelChange {
                provider, model_id, ..
            } if config.model.is_none() => {
                config.model = Some((provider.clone(), model_id.clone()));
            }
            SessionTreeEntry::ThinkingLevelChange { thinking_level, .. }
                if config.thinking_level.is_none() =>
            {
                config.thinking_level = Some(*thinking_level);
            }
            _ => {}
        }
        steps += 1;
        if steps > entries.len()
            || (config.model.is_some() && config.thinking_level.is_some() && skills_read)
        {
            break;
        }
        next = entry.parent_id();
    }
    config
}

/// Create a session id.
pub fn create_session_id() -> String {
    loop_ai::new_id()
}
