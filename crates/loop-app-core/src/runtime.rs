//! Bootstrap Models, sessions, harness, and first-run auth.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::bail;

use loop_agent::harness::{
    create_bash_tool_with, create_edit_tool, create_exit_plan_tool, create_read_tool,
    create_session_repository, create_sqlite_session_store, create_todo_tool, create_write_tool,
    search_tools_with_filter, AgentHarness, AgentHarnessOptions, AgentHarnessResources,
    SandboxMode,
};
use loop_agent::types::AgentTool;
use loop_ai::providers::{
    custom_provider, provider_preset, CustomModelSpec, CustomProviderConfig, ProviderPreset,
};
use loop_ai::{CreateModelsOptions, FileModelsStore, Models, ModelsRefreshOptions};

use crate::config::auth::FileCredentialStore;
use crate::config::paths::trust_path;
use crate::config::paths::{
    auth_path, ensure_agent_dirs, get_agent_dir, models_json_path, models_store_path,
    sessions_db_path, settings_path,
};
use crate::config::settings::{
    load_settings, set_disabled_name, set_skill_disabled, McpServerConfig, Settings,
};
use crate::config::trust::TrustStore;
use crate::model_selection::StartupModel;
use crate::provider_login::ProviderStores;
use crate::resources::{load_resources_in, LoadedResources};
use crate::system_prompt::{
    build_system_prompt, default_tool_snippets, load_context_files_in, BuildSystemPromptOptions,
    ContextFile,
};
use crate::theme::{theme_search_dirs, Theme};
use loop_ai::CredentialStore;

#[path = "session_factory.rs"]
mod session_factory;
pub use session_factory::{GlobalResources, OpenedSession, SessionFactory, WorkspaceResources};

/// Fully constructed application bootstrap result.
/// The multi-Session owner is the future `loop_runtime::Runtime`.
pub struct Runtime {
    /// Agent config dir.
    pub agent_dir: PathBuf,
    /// Cwd.
    pub cwd: PathBuf,
    /// Custom system prompt loaded at startup, when configured.
    pub custom_system_prompt: Option<String>,
    /// Appended system prompt loaded at startup, when configured.
    pub append_system_prompt: Option<String>,
    /// Project and user context files loaded at startup.
    pub context_files: Vec<ContextFile>,
    /// Settings.
    pub settings: Settings,
    /// Models collection.
    pub models: Arc<Models>,
    /// Credential store.
    pub credentials: Arc<FileCredentialStore>,
    /// Harness.
    pub harness: Arc<AgentHarness>,
    /// The agent prompts go to. Surfaces talk to it only through
    /// [`loop_protocol::AgentBackend`].
    pub backend: Arc<dyn loop_protocol::AgentBackend>,
    /// Loop's own agent, for native-only features (sandbox, skills, MCP,
    /// forking, workflows). Same harness as `harness`.
    pub native: Arc<loop_agent::native_backend::NativeBackend>,
    /// External ACP agents Loop can switch to.
    pub agents: Arc<crate::agents::AgentManager>,
    /// The external agent prompts go to, or `None` for Loop's own agent.
    pub active_agent: Option<String>,
    /// The model chosen for the active subscription, when one was chosen.
    pub agent_model: Option<String>,
    /// The active subscription's reasoning effort, when it has one.
    pub agent_effort: Option<String>,
    /// Theme.
    pub theme: Theme,
    /// Resources.
    pub resources: LoadedResources,
    /// Project trusted.
    pub project_trusted: bool,
    /// Trust store.
    pub trust: TrustStore,
    /// Session store path.
    pub sessions_db: PathBuf,
    /// Active session id (persisted in SQLite; sent to the provider API).
    pub session_id: String,
    /// True when started with `--resume <id>` (transcript hydrated from store).
    pub resumed: bool,
    /// When true, the TUI opens the first-run provider setup (`/login`).
    pub needs_provider_setup: bool,
    /// The model prompts go to (mirrors the harness; change it via [`Runtime::select_model`]).
    pub selected_model: Option<loop_ai::Model>,
    /// Why no model is selected, when a saved one could not be used.
    pub model_note: Option<String>,
    /// Interactive tool approval bridge (set by the TUI).
    pub tool_approval: Option<std::sync::Arc<crate::tool_approval::ToolApprovalBridge>>,
    /// The check every tool call passes; surfaces attach their approver to it.
    pub tool_gate: std::sync::Arc<crate::tool_gate::ToolGate>,
    /// Problems found at startup (hooks, permission mode), shown once.
    pub startup_notices: Vec<String>,
    /// MCP client manager for external tool servers.
    pub mcp_client: Arc<loop_mcp::McpClientManager>,
    /// Skills activated via `/skill:name` (not yet cleared; mirrored on the harness).
    pub active_skills: Vec<String>,
    /// Started with `--no-web`: no web tools this run (until `/websearch on`).
    pub web_disabled_for_run: bool,
    /// Process telemetry, when the host application installed it.
    #[cfg(feature = "telemetry")]
    pub telemetry: Option<loop_telemetry::TelemetryHandle>,
    /// This Surface's Session store, which holds its Session leases.
    pub session_store: Option<Arc<dyn loop_agent::harness::session::SessionStore>>,
}

/// Ends a standalone Surface's Session work and releases its leases. Take it
/// before the [`Runtime`] is moved, so every exit path can still run it.
#[derive(Clone)]
pub struct SessionShutdown {
    harness: Arc<AgentHarness>,
    store: Option<Arc<dyn loop_agent::harness::session::SessionStore>>,
    /// Releases work queued for the next turn.
    native: Option<Arc<loop_agent::native_backend::NativeBackend>>,
    grace: std::time::Duration,
}

/// How long shutdown waits for the current turn to stop.
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

impl SessionShutdown {
    /// Shut down `harness`, then release the leases `store` holds.
    pub fn new(
        harness: Arc<AgentHarness>,
        store: Option<Arc<dyn loop_agent::harness::session::SessionStore>>,
    ) -> Self {
        Self {
            harness,
            store,
            native: None,
            grace: SHUTDOWN_GRACE,
        }
    }

    /// Also release what `native` holds for the next turn, such as a
    /// sandbox started ahead of it.
    pub fn with_native(mut self, native: Arc<loop_agent::native_backend::NativeBackend>) -> Self {
        self.native = Some(native);
        self
    }

    /// How long to wait for the current turn to stop (default 5 s).
    pub fn with_grace(mut self, grace: std::time::Duration) -> Self {
        self.grace = grace;
        self
    }

    /// Stop admission, cancel the current turn and wait for it to finish:
    /// its tools, writes and `Settled` hooks. Remove the harness's sandbox
    /// container (Podman), also when the turn did not stop. Only then release this
    /// store's leases. A turn still running after the grace keeps them, and
    /// this returns an error: the Session is not handed on while work in
    /// this process may still touch it. Safe to repeat.
    pub async fn run(&self) -> anyhow::Result<()> {
        // Requested once per harness: it clears queued work and runs the
        // `shutdown_requested` hooks, which must not fire again on a repeat.
        if !self.harness.is_shutting_down() {
            self.harness.request_shutdown();
        }
        if let Some(native) = &self.native {
            native.release_next_turn().await;
        }
        let settled = tokio::time::timeout(self.grace, self.harness.wait_for_settled())
            .await
            .is_ok();
        // This process ends next: remove its sandbox container, also when the
        // turn did not stop. Safe to repeat: the harness then keeps no
        // container. Other sandboxes (Seatbelt) end with the process.
        self.harness.clear_sandbox_outliving_process().await;
        if !settled {
            anyhow::bail!(
                "the turn did not stop within {} s; its Session lease is kept until this process exits and expires 30 s later",
                self.grace.as_secs_f32()
            );
        }
        if let Some(store) = &self.store {
            store
                .release_leases()
                .await
                .map_err(|e| anyhow::anyhow!("could not release Session leases: {e}"))?;
        }
        Ok(())
    }
}

impl Runtime {
    /// A handle that ends this Surface's Session work and releases its leases.
    pub fn session_shutdown(&self) -> SessionShutdown {
        SessionShutdown::new(Arc::clone(&self.harness), self.session_store.clone())
            .with_native(Arc::clone(&self.native))
    }
}

impl Runtime {
    /// Whether prompts go to Loop's own agent.
    pub fn is_native(&self) -> bool {
        self.active_agent.is_none()
    }

    /// Whether `provider` is a subscription served by an external agent.
    pub fn is_subscription(&self, provider: &str) -> bool {
        self.agents.entry(provider).is_some()
    }

    /// Make `backend`'s `session` the active one, for subscription `id`
    /// running `model`.
    pub fn adopt_agent(
        &mut self,
        id: &str,
        backend: Arc<dyn loop_protocol::AgentBackend>,
        session: loop_protocol::SessionRef,
        model: Option<String>,
    ) {
        self.backend = backend;
        self.session_id = session.native_id;
        self.active_agent = Some(id.to_owned());
        self.agent_model = model;
        self.agent_effort = None;
    }

    /// Read the active subscription's current reasoning effort into
    /// [`Self::agent_effort`], and its model into [`Self::agent_model`] when
    /// Loop did not choose one (a resumed session).
    pub async fn sync_agent_effort(&mut self) {
        let session = self.session_ref();
        let Some(control) = self.backend.model_control().filter(|_| !self.is_native()) else {
            self.agent_effort = None;
            return;
        };
        self.agent_effort = control.efforts(&session).await.ok().and_then(|e| e.current);
        if self.agent_model.is_none() {
            self.agent_model = control.models(&session).await.ok().and_then(|m| m.current);
        }
    }

    /// The reasoning effort Loop's own agent uses with the selected model:
    /// the Session's level, or `off` when the model does not accept it.
    pub fn native_effort(&self) -> String {
        loop_agent::effort::effective_effort(
            self.selected_model.as_ref(),
            self.native.thinking_level(),
        )
    }

    /// The reasoning effort levels on offer, and the current one.
    pub async fn efforts(&self) -> anyhow::Result<(Vec<String>, String)> {
        let session = self.session_ref();
        let control = self
            .backend
            .model_control()
            .ok_or_else(|| anyhow::anyhow!("this subscription has no reasoning effort setting"))?;
        let choices = control.efforts(&session).await?;
        let levels = choices.models.into_iter().map(|m| m.id).collect();
        Ok((levels, choices.current.unwrap_or_default()))
    }

    /// Set the Session's reasoning effort to `level` and remember it for the
    /// next session. Returns the level set.
    pub async fn set_effort(&mut self, level: &str) -> anyhow::Result<String> {
        let level = level.trim().to_lowercase();
        let session = self.session_ref();
        let control = self
            .backend
            .model_control()
            .ok_or_else(|| anyhow::anyhow!("this subscription has no reasoning effort setting"))?;
        match self.active_agent.clone() {
            None => {
                control.set_effort(&session, &level, None).await?;
                // Today's TUI also makes the choice the default for new Sessions.
                self.settings.default_thinking_level = level.clone();
                self.native
                    .set_default_effort(loop_agent::effort::parse_thinking(&level));
                self.save_settings()?;
            }
            Some(id) => {
                let (levels, _) = self.efforts().await?;
                if !levels.contains(&level) {
                    anyhow::bail!(
                        "unknown effort `{level}`; choose one of: {}",
                        levels.join(", ")
                    );
                }
                control.set_effort(&session, &level, None).await?;
                self.agents.remember_effort(&id, &level)?;
                self.agent_effort = Some(level.clone());
            }
        }
        Ok(level)
    }

    /// Step to the next reasoning effort (wrapping). Loop's own agent cycles
    /// off → low → medium → high.
    pub async fn cycle_effort(&mut self) -> anyhow::Result<String> {
        let (levels, current) = if self.is_native() {
            let levels = loop_agent::effort::native_efforts(
                self.selected_model.as_ref(),
                &loop_agent::effort::CYCLE_EFFORTS,
            );
            (levels, self.native_effort())
        } else {
            self.efforts().await?
        };
        let next = levels
            .iter()
            .position(|l| *l == current)
            .map_or(0, |i| (i + 1) % levels.len());
        let level = levels
            .get(next)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no reasoning effort levels on offer"))?;
        self.set_effort(&level).await
    }

    /// Start a new session with subscription `id` (on `model`, when given)
    /// and make it active.
    pub async fn use_agent(&mut self, id: &str, model: Option<&str>) -> anyhow::Result<()> {
        let (backend, session) = self.agents.new_session(id, model).await?;
        self.adopt_agent(id, backend, session, model.map(str::to_owned));
        self.sync_agent_effort().await;
        self.sync_agent_mode().await;
        Ok(())
    }

    /// Save `provider/model` as the default for the next start.
    pub fn remember_model(&mut self, provider: &str, model: &str) -> anyhow::Result<()> {
        self.settings.set_selected_model(provider, model);
        self.sync_native_default_model();
        self.save_settings()
    }

    /// `provider/model` of what prompts go to, with the kind of access.
    pub fn active_model_label(&self) -> Option<String> {
        match (&self.active_agent, &self.agent_model) {
            (Some(agent), model) => {
                let mut label = agent.clone();
                if let Some(model) = model {
                    label = format!("{label}/{model}");
                }
                if let Some(effort) = &self.agent_effort {
                    label = format!("{label} · {effort}");
                }
                Some(format!("{label} · subscription"))
            }
            (None, _) => self.selected_model_spec(),
        }
    }

    /// Reopen a recorded external-agent session and make it active. The
    /// session id is set first, so replayed history routes to it.
    pub async fn resume_agent(
        &mut self,
        record: &crate::agents::AgentSessionRecord,
    ) -> anyhow::Result<()> {
        let previous = std::mem::replace(&mut self.session_id, record.id.clone());
        match self.agents.resume(record).await {
            Ok((backend, session)) => {
                self.adopt_agent(&record.agent, backend, session, None);
                self.sync_agent_effort().await;
                self.sync_agent_mode().await;
                Ok(())
            }
            Err(e) => {
                self.session_id = previous;
                Err(e)
            }
        }
    }

    /// Switch prompts back to Loop's own agent and its current session.
    pub async fn use_native(&mut self) {
        self.backend = self.native.clone();
        self.session_id = self.harness.session_id().await;
        self.active_agent = None;
        self.agent_model = None;
        self.agent_effort = None;
    }

    /// Sessions opened in this folder, Loop's own and subscription ones,
    /// most recently used first.
    pub async fn list_sessions(&self) -> anyhow::Result<Vec<crate::sessions::SessionChoice>> {
        let cwd = self.cwd.to_string_lossy();
        let native = self.harness.session_summaries(Some(&cwd)).await?;
        Ok(crate::sessions::merge(
            native,
            self.agents.sessions_in(&self.cwd),
        ))
    }

    /// Write the current Session as a Markdown transcript and a session file
    /// (see [`crate::sessions::export_paths`]); returns both paths.
    pub async fn export_session(
        &self,
        path: Option<&str>,
    ) -> anyhow::Result<(std::path::PathBuf, std::path::PathBuf)> {
        if !self.is_native() {
            bail!("/export saves Loop's own sessions; this one runs in a subscription agent");
        }
        let file = self.harness.export_session().await?;
        let (markdown, session_file) =
            crate::sessions::export_paths(&self.cwd, &self.session_id, path);
        if let Some(dir) = markdown.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&markdown, file.markdown())?;
        std::fs::write(&session_file, file.to_jsonl())?;
        Ok((markdown, session_file))
    }

    /// Read a session file written by `/export` into a new Session opened in
    /// this folder, and return its id. The current Session stays active.
    pub async fn import_session(&self, path: &str) -> anyhow::Result<String> {
        let path = self.cwd.join(path);
        let text = std::fs::read_to_string(&path)
            .map_err(|e| anyhow::anyhow!("could not read {}: {e}", path.display()))?;
        let file = loop_agent::harness::session::SessionFile::from_jsonl(&text)
            .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        let cwd = Some(self.cwd.to_string_lossy().into_owned());
        Ok(self.harness.import_session(&file, cwd).await?)
    }

    /// Switch to Loop's own session `id`, leaving any subscription, and go
    /// back to the model it last used when one is recorded and still
    /// available (as `--resume` does; the saved default is left alone).
    /// The session's own "accept all" approvals replace the previous ones.
    pub async fn open_native_session(&mut self, id: &str) -> anyhow::Result<()> {
        if !self.is_native() {
            self.use_native().await;
        }
        let id = self.harness.switch_session(id).await?;
        self.native.adopt_session(&id);
        self.session_id = id;
        self.resumed = true;
        self.active_skills.clear();
        if let Some(bridge) = &self.tool_approval {
            bridge.clear_session_grants();
            if let Ok(entries) = self.harness.read_session_entries().await {
                for group in crate::tool_approval::auto_approve_from_entries(&entries) {
                    bridge.grant_session(&group);
                }
            }
        }
        self.native.restore_config().await?;
        let restored = self.harness.model().await;
        if restored.as_ref().map(|m| (&m.provider, &m.id))
            != self.selected_model.as_ref().map(|m| (&m.provider, &m.id))
        {
            self.selected_model = restored;
            self.model_note = None;
        }
        Ok(())
    }

    /// Name the active session; `/sessions` shows the name as its title.
    pub async fn rename_session(&self, name: &str) -> anyhow::Result<()> {
        if self.is_native() {
            self.harness.set_session_name(name).await?;
        } else {
            self.agents.rename(&self.session_id, name)?;
        }
        Ok(())
    }

    /// Note a prompt the user sent, so a subscription session gets a title.
    pub fn note_prompt(&self, prompt: &str) {
        if self.is_native() {
            return;
        }
        if let Err(e) = self.agents.note_prompt(&self.session_id, prompt) {
            tracing::warn!("could not record the session title: {e:#}");
        }
    }

    /// Start a new session with the active agent.
    pub async fn new_session(&mut self) -> anyhow::Result<()> {
        match self.active_agent.clone() {
            Some(id) => {
                let model = self.agent_model.clone();
                self.use_agent(&id, model.as_deref()).await
            }
            None => {
                let session = self
                    .backend
                    .new_session(loop_protocol::SessionSpec {
                        cwd: Some(self.cwd.clone()),
                        name: None,
                        ..Default::default()
                    })
                    .await?;
                self.session_id = session.native_id;
                // A new Session starts on the default model.
                self.selected_model = self.harness.model().await;
                Ok(())
            }
        }
    }

    /// Point Loop's own new Sessions at the saved default model. A default
    /// that is a subscription agent leaves the native default unchanged.
    fn sync_native_default_model(&self) {
        let Some((provider, id)) = self.settings.selected_model() else {
            self.native.set_default_model(None);
            return;
        };
        if self.agents.entry(provider).is_some() {
            return;
        }
        let model = self
            .models
            .model(provider, id)
            .filter(|m| !self.credentials.is_logged_out(&m.provider));
        self.native.set_default_model(model);
    }

    /// The active session as the backend interface names it.
    pub fn session_ref(&self) -> loop_protocol::SessionRef {
        loop_protocol::SessionRef {
            instance: self.backend.instance().clone(),
            key: loop_protocol::SessionKey(self.session_id.clone()),
            native_id: self.session_id.clone(),
        }
    }

    /// Persist the current settings to the global settings file.
    pub fn save_settings(&self) -> anyhow::Result<()> {
        self.settings.save_file(&settings_path(&self.agent_dir))
    }

    /// Push the loaded skills and prompt templates to the harness.
    pub async fn sync_harness_resources(&self) {
        self.harness
            .set_resources(AgentHarnessResources {
                skills: self.resources.skills.clone(),
                prompt_templates: self.resources.prompts.clone(),
            })
            .await;
    }

    /// Enable or disable a discovered skill for this session and in the global settings file.
    ///
    /// Disabling also deactivates the skill if it was turned on with `/skill:name`.
    /// Returns `Ok(false)` when no skill has that name.
    pub async fn set_skill_enabled(&mut self, name: &str, enabled: bool) -> anyhow::Result<bool> {
        if !self.resources.set_skill_enabled(name, enabled) {
            return Ok(false);
        }
        set_skill_disabled(&mut self.settings.disabled_skills, name, enabled);
        if !enabled && self.active_skills.iter().any(|n| n == name) {
            self.active_skills.retain(|n| n != name);
            self.harness.clear_active_skills().await;
        }
        self.sync_harness_resources().await;
        for active in &self.active_skills {
            self.harness.activate_skill(active).await;
        }

        // Edit only the global file so project overrides are not copied into it.
        let path = settings_path(&self.agent_dir);
        let mut global = Settings::load_file(&path)?;
        set_skill_disabled(&mut global.disabled_skills, name, enabled);
        global.save_file(&path)?;
        Ok(true)
    }

    /// Enable or disable a configured MCP server for this session and in the global settings file.
    ///
    /// Disabling disconnects it and drops its tools. Enabling connects it and registers its tools.
    /// [`McpToggleOutcome::Missing`] means no server has that name. A connect failure is reported
    /// after the enabled state has already been saved. `Err` means saving settings failed.
    pub async fn set_mcp_server_enabled(
        &mut self,
        name: &str,
        enabled: bool,
    ) -> anyhow::Result<McpToggleOutcome> {
        if !self.settings.mcp_servers.contains_key(name) {
            return Ok(McpToggleOutcome::Missing);
        }
        set_disabled_name(&mut self.settings.disabled_mcp_servers, name, enabled);
        let path = settings_path(&self.agent_dir);
        let mut global = Settings::load_file(&path)?;
        set_disabled_name(&mut global.disabled_mcp_servers, name, enabled);
        global.save_file(&path)?;

        let connect_error = if enabled {
            let cfg = self.settings.mcp_servers.get(name).cloned();
            if let Some(cfg) = cfg {
                let mut one = std::collections::BTreeMap::new();
                one.insert(name.to_string(), cfg);
                match enabled_mcp_server_entries(&one, &[]).into_iter().next() {
                    Some(entry) => self.mcp_client.connect(&entry).await.err(),
                    None => Some(format!("mcp server '{name}' has neither command nor url")),
                }
            } else {
                None
            }
        } else {
            self.mcp_client.disconnect(name).await;
            None
        };
        self.refresh_mcp_tools().await?;
        Ok(match connect_error {
            Some(err) => McpToggleOutcome::ConnectFailed(err),
            None => McpToggleOutcome::Updated,
        })
    }

    /// Replace harness `mcp__*` tools with the ones from currently connected servers.
    pub async fn refresh_mcp_tools(&self) -> anyhow::Result<()> {
        let mcp_tools = loop_agent::harness::mcp::bridge::mcp_tools_to_agent_tools_async(
            self.mcp_client.connections(),
        )
        .await;
        let mut all_tools: Vec<_> = self
            .harness
            .tools()
            .await
            .into_iter()
            .filter(|tool| !tool.name.starts_with("mcp__"))
            .collect();
        all_tools.extend(mcp_tools);
        self.harness
            .set_tools(all_tools)
            .await
            .map_err(|e| anyhow::anyhow!("set MCP tools: {e}"))
    }

    /// `/login`: save the key (and custom entry), register the provider and list its
    /// models. Nothing is kept if the key is rejected or the listing fails.
    pub async fn connect_provider(
        &mut self,
        request: &crate::config::ProviderLoginRequest,
    ) -> anyhow::Result<ConnectedProvider> {
        let connected = ProviderStores {
            agent_dir: &self.agent_dir,
            models: &self.models,
            credentials: &self.credentials,
        }
        .connect_model_provider(&mut self.settings, request)
        .await?;
        let (id, name) = (connected.id.clone(), connected.name.clone());
        if let Some(model_id) = self
            .selected_model
            .as_ref()
            .filter(|model| model.provider == id)
            .map(|model| model.id.clone())
        {
            if let Some(model) = self.models.model(&id, &model_id) {
                self.harness.set_model(model.clone()).await;
                self.selected_model = Some(model);
            } else {
                self.harness.clear_model().await;
                self.selected_model = None;
                self.model_note = Some(format!(
                    "{id}/{model_id} is no longer available; select a model with /model"
                ));
                self.settings.clear_selected_model();
                self.save_settings()?;
            }
        }
        // The default's metadata may have changed with the provider.
        self.sync_native_default_model();
        self.needs_provider_setup = false;
        if id == loop_ai::providers::SOKET_PROVIDER_ID {
            // The Soket key also powers the default web search and fetch.
            self.rebuild_tools().await.map_err(|e| {
                anyhow::anyhow!("{name} connected, but web tools could not be refreshed: {e:#}")
            })?;
        }
        Ok(connected)
    }

    /// `/login tavily|brave`: verify the key with a probe search, save it in the
    /// credential store (auth.json), enable `webSearch` in settings and
    /// register the `web_search` tool on the live harness. Nothing is kept if
    /// the key is rejected.
    pub async fn connect_web_search(
        &mut self,
        provider: &str,
        api_key: &str,
    ) -> anyhow::Result<String> {
        let name = ProviderStores {
            agent_dir: &self.agent_dir,
            models: &self.models,
            credentials: &self.credentials,
        }
        .connect_web_search(&mut self.settings, provider, api_key)
        .await?;
        self.rebuild_tools().await?;
        Ok(name)
    }

    /// `/logout tavily|brave`: block this search backend until login.
    /// Keep the selection so logout cannot silently switch search providers.
    pub async fn disconnect_web_search(&mut self, provider: &str) -> anyhow::Result<String> {
        let provider = provider.trim().to_ascii_lowercase();
        if loop_agent::harness::web_search_backend(&provider)
            .is_some_and(|backend| backend.shares_model_provider_key)
        {
            return self.disconnect_provider(&provider).await;
        }
        let name = ProviderStores {
            agent_dir: &self.agent_dir,
            models: &self.models,
            credentials: &self.credentials,
        }
        .disconnect_web_search(&provider)?;
        self.rebuild_tools().await?;
        Ok(name)
    }

    /// The web tools this runtime should register.
    pub fn web_tools(&self) -> crate::web_tools::WebTools {
        crate::web_tools::WebTools::from_settings(
            &self.settings,
            Some(Arc::clone(&self.credentials)),
            self.web_disabled_for_run,
        )
    }

    /// `bash` time limits from settings.
    pub fn bash_limits(&self) -> loop_agent::harness::BashLimits {
        self.settings.bash.unwrap_or_default().limits()
    }

    /// The active permission mode.
    pub fn permission_mode(&self) -> crate::permissions::PermissionMode {
        self.tool_gate.mode()
    }

    /// Switch the permission mode for the rest of this run, including the
    /// active subscription agent's own mode.
    pub async fn set_permission_mode(&mut self, mode: crate::permissions::PermissionMode) {
        self.tool_gate.set_mode(mode);
        self.sync_agent_mode().await;
    }

    /// Set the active external agent's own mode from Loop's permission mode,
    /// when the agent offers one. Returns the agent mode now in effect.
    pub async fn sync_agent_mode(&mut self) -> Option<String> {
        if self.is_native() {
            return None;
        }
        let session = self.session_ref();
        let control = self.backend.model_control()?;
        let offered = control.modes(&session).await.ok()?;
        let wanted = self
            .permission_mode()
            .agent_modes()
            .iter()
            .find(|m| offered.models.iter().any(|o| o.id == **m))?;
        if offered.current.as_deref() != Some(*wanted) {
            if let Err(e) = control.set_mode(&session, wanted, None).await {
                tracing::warn!("could not set the agent's mode to {wanted}: {e}");
                return offered.current;
            }
        }
        Some((*wanted).to_owned())
    }

    /// Status of Loop's web tools, distinct from external agents' own tools.
    pub fn web_status(&self) -> String {
        let mut status = format!("Loop's {}", self.web_tools().status());
        if let Some(agent) = self
            .active_agent
            .as_deref()
            .and_then(|id| self.agents.entry(id))
        {
            status.push_str(&format!(
                " · {} uses its own tools; Loop's web settings do not control them",
                agent.display_name()
            ));
        }
        status
    }

    /// `/websearch on|off`: persist `webSearch.enabled` and add or drop the
    /// web tools on the live harness. `on` also lifts `--no-web`.
    pub async fn set_web_enabled(&mut self, enabled: bool) -> anyhow::Result<String> {
        self.settings
            .web_search
            .get_or_insert_with(Default::default)
            .enabled = enabled;
        if enabled {
            self.web_disabled_for_run = false;
        }
        self.save_settings()?;
        self.rebuild_tools().await?;
        Ok(self.web_status())
    }

    /// `/websearch <provider>`: search with `provider` from now on.
    pub async fn set_web_provider(&mut self, provider: &str) -> anyhow::Result<String> {
        let provider = provider.trim().to_ascii_lowercase();
        if loop_agent::harness::web_search_backend(&provider).is_none() {
            let ids: Vec<&str> = loop_agent::harness::WEB_SEARCH_BACKENDS
                .iter()
                .map(|b| b.id)
                .collect();
            anyhow::bail!(
                "unknown search provider `{provider}`; choose one of: {}",
                ids.join(", ")
            );
        }
        self.settings
            .web_search
            .get_or_insert_with(Default::default)
            .provider = Some(provider);
        self.save_settings()?;
        self.rebuild_tools().await?;
        Ok(self.web_status())
    }

    /// Swap the harness tool set for a freshly built one (keeps MCP tools).
    pub async fn rebuild_tools(&self) -> anyhow::Result<()> {
        let env = self
            .harness
            .tool_env()
            .await
            .map_err(|e| anyhow::anyhow!("tool env: {e}"))?;
        let tools = build_tools(
            env,
            &self.web_tools(),
            self.bash_limits(),
            self.tool_gate.search_filter(),
        );
        self.harness
            .set_tools(tools)
            .await
            .map_err(|e| anyhow::anyhow!("set tools: {e}"))?;
        self.refresh_system_prompt().await;
        self.refresh_mcp_tools().await
    }

    async fn refresh_system_prompt(&self) {
        let tools = self.harness.tools().await;
        let selected: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
        let snippets = default_tool_snippets();
        let prompt = build_system_prompt(BuildSystemPromptOptions {
            custom_prompt: self.custom_system_prompt.as_deref(),
            append_system_prompt: self.append_system_prompt.as_deref(),
            cwd: &self.cwd,
            selected_tools: &selected,
            tool_snippets: &snippets,
            context_files: &self.context_files,
        });
        self.harness.set_system_prompt(prompt).await;
    }

    /// Disconnect a model or search provider, respecting shared credentials.
    pub async fn logout_provider(&mut self, provider: &str) -> anyhow::Result<String> {
        let provider = provider.trim().to_ascii_lowercase();
        if crate::provider_login::is_search_only(&provider) {
            self.disconnect_web_search(&provider).await
        } else {
            self.disconnect_provider(&provider).await
        }
    }

    /// `/logout`: forget the provider's key; custom providers are removed entirely. A
    /// selected model from that provider is deselected.
    pub async fn disconnect_provider(&mut self, id: &str) -> anyhow::Result<String> {
        let id = id.trim().to_ascii_lowercase();
        let name = ProviderStores {
            agent_dir: &self.agent_dir,
            models: &self.models,
            credentials: &self.credentials,
        }
        .disconnect_model_provider(&mut self.settings, &id)?;
        if self
            .selected_model
            .as_ref()
            .is_some_and(|m| m.provider == id)
        {
            self.model_note = self
                .selected_model_spec()
                .map(|spec| format!("{spec} was disconnected"));
            self.selected_model = None;
            self.harness.clear_model().await;
            self.settings.clear_selected_model();
            self.sync_native_default_model();
            self.save_settings()?;
        }
        if id == loop_ai::providers::SOKET_PROVIDER_ID {
            self.rebuild_tools().await.map_err(|e| {
                anyhow::anyhow!("{name} disconnected, but web tools could not be refreshed: {e:#}")
            })?;
        }
        Ok(name)
    }

    /// Select `provider/id` for Loop's own Session and future runs (the
    /// Session records it; the TUI also saves it as the default).
    pub async fn select_model(
        &mut self,
        provider: &str,
        id: &str,
    ) -> anyhow::Result<loop_ai::Model> {
        if self.credentials.is_logged_out(provider) {
            anyhow::bail!("{provider} is logged out; run /login {provider}");
        }
        let model = self
            .models
            .model(provider, id)
            .ok_or_else(|| anyhow::anyhow!("model not found: {provider}/{id}"))?;
        let session = self.native.current_session().await;
        loop_protocol::ModelControl::set_model(
            self.native.as_ref(),
            &session,
            &format!("{provider}/{id}"),
            None,
        )
        .await?;
        self.settings.set_selected_model(provider, id);
        self.sync_native_default_model();
        self.selected_model = Some(model.clone());
        self.model_note = None;
        self.save_settings()?;
        Ok(model)
    }

    /// `provider/id` of the selected model.
    pub fn selected_model_spec(&self) -> Option<String> {
        self.selected_model
            .as_ref()
            .map(|m| format!("{}/{}", m.provider, m.id))
    }

    /// Models of connected providers, in picker order (Soket first).
    pub async fn available_models(&self) -> Vec<loop_ai::Model> {
        crate::config::providers::sort_models_for_picker(self.models.available().await)
    }

    /// Ids of providers usable right now (presets with a key, then custom providers).
    pub fn connected_providers(&self) -> Vec<String> {
        ProviderStores {
            agent_dir: &self.agent_dir,
            models: &self.models,
            credentials: &self.credentials,
        }
        .connected(&self.settings)
    }
}

#[cfg(feature = "telemetry")]
impl Runtime {
    /// Take ownership of the process telemetry, start the usage log and apply saved
    /// tracing settings.
    pub fn attach_telemetry(
        &mut self,
        handle: loop_telemetry::TelemetryHandle,
    ) -> anyhow::Result<loop_telemetry::TelemetryStatus> {
        handle.install_local(&crate::config::paths::usage_dir(&self.agent_dir));
        self.telemetry = Some(handle);
        self.tracing_control()?.apply()
    }

    /// The usage log behind `/usage`, once telemetry is attached.
    pub fn usage_log(&self) -> Option<loop_telemetry::UsageLog> {
        self.telemetry.as_ref().and_then(|t| t.usage_log())
    }

    /// Write spans queued for the usage log, on a blocking thread so the caller never
    /// waits for it.
    pub fn flush_usage_log(&self) {
        if let Some(telemetry) = self.telemetry.clone() {
            tokio::task::spawn_blocking(move || telemetry.flush_local());
        }
    }

    /// Current tracing state, if telemetry is attached.
    pub fn tracing_status(&self) -> Option<loop_telemetry::TelemetryStatus> {
        self.telemetry.as_ref().map(|t| t.status())
    }

    /// `/tracing enable|disable`, persisted to global settings.
    pub fn set_tracing_enabled(
        &mut self,
        enabled: bool,
    ) -> anyhow::Result<loop_telemetry::TelemetryStatus> {
        let status = self.tracing_control()?.set_enabled(enabled);
        self.save_settings()?;
        Ok(status)
    }

    /// `/tracing setup`, persisted to global settings and the credential store.
    pub fn setup_tracing(
        &mut self,
        request: &crate::config::TracingSetupRequest,
    ) -> anyhow::Result<loop_telemetry::TelemetryStatus> {
        let status = self.tracing_control()?.setup(request)?;
        self.save_settings()?;
        Ok(status)
    }

    fn tracing_control(&mut self) -> anyhow::Result<crate::config::TracingControl<'_>> {
        let handle = self
            .telemetry
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("tracing is not available in this mode"))?;
        Ok(crate::config::TracingControl {
            settings: &mut self.settings.tracing,
            store: self.credentials.as_ref(),
            handle,
        })
    }
}

/// Result of a successful `/login`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectedProvider {
    /// Provider id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Models listed after connecting.
    pub model_count: usize,
}

/// The mode to start in, from `--permission-mode` (`flag`) or the
/// `permissionMode` setting, and a notice when a setting was ignored.
///
/// With neither, the old `fileEditReview: never` (no prompts) starts in
/// `accept-edits`, the nearest mode that still asks before bash.
///
/// Without a terminal (`--print`, `mcp serve`) nobody sees a warning, so
/// `full-access` must be asked for with the flag; from settings alone it
/// falls back to `ask`.
pub fn startup_permission_mode(
    flag: Option<&str>,
    setting: Option<&str>,
    file_edit_review: &str,
    interactive: bool,
) -> anyhow::Result<(crate::permissions::PermissionMode, Option<String>)> {
    use crate::permissions::PermissionMode;
    if let Some(value) = flag {
        let mode = PermissionMode::parse(value).ok_or_else(|| {
            anyhow::anyhow!(
                "unknown --permission-mode `{value}`: use read-only, ask, accept-edits, full-access or plan"
            )
        })?;
        return Ok((mode, None));
    }
    let Some(value) = setting else {
        if crate::tool_approval::ApprovalPolicy::parse(file_edit_review)
            == crate::tool_approval::ApprovalPolicy::Never
        {
            return Ok((
                PermissionMode::AcceptEdits,
                Some(
                    "fileEditReview: never now means permissionMode accept-edits; \
                     set permissionMode to choose"
                        .into(),
                ),
            ));
        }
        return Ok((PermissionMode::default(), None));
    };
    match PermissionMode::parse(value) {
        Some(PermissionMode::FullAccess) if !interactive => Ok((
            PermissionMode::Ask,
            Some(
                "permissionMode full-access from settings is ignored without a terminal; \
                 pass --permission-mode full-access to run unattended"
                    .into(),
            ),
        )),
        Some(mode) => Ok((mode, None)),
        None => Ok((
            PermissionMode::default(),
            Some(format!(
                "unknown permissionMode `{value}` in settings; using ask"
            )),
        )),
    }
}

/// CLI bootstrap flags affecting runtime.
pub struct BootstrapOpts {
    /// Working directory.
    pub cwd: PathBuf,
    /// Provider override.
    pub provider: Option<String>,
    /// Model override.
    pub model: Option<String>,
    /// Theme override.
    pub theme: Option<String>,
    /// System prompt override.
    pub system_prompt: Option<String>,
    /// Append system prompt.
    pub append_system_prompt: Option<String>,
    /// Skip context files.
    pub no_context_files: bool,
    /// Interactive (prompt for API key).
    pub interactive: bool,
    /// Resume session id.
    pub session_id: Option<String>,
    /// `--no-web`: register no web tools this run.
    pub no_web: bool,
    /// `--permission-mode`; overrides `permissionMode` in settings.
    pub permission_mode: Option<String>,
    /// Start with this external agent. Loop's own provider is then optional.
    pub agent: Option<String>,
}

/// Build the standard tool set bound to an execution environment, plus the
/// web tools `web` asks for (see [`crate::web_tools`]). The search tools
/// hide what `search` refuses ([`crate::tool_gate::ToolGate::search_filter`]).
pub fn build_tools(
    env: Arc<dyn loop_agent::harness::ExecutionEnv>,
    web: &crate::web_tools::WebTools,
    bash: loop_agent::harness::BashLimits,
    search: loop_agent::harness::SearchFilter,
) -> Vec<AgentTool> {
    let mut tools = vec![create_read_tool(Arc::clone(&env))];
    tools.extend(search_tools_with_filter(Arc::clone(&env), search));
    tools.extend([
        create_write_tool(Arc::clone(&env)),
        create_edit_tool(Arc::clone(&env)),
        create_bash_tool_with(env, None, bash),
        create_todo_tool(),
        create_exit_plan_tool(),
    ]);
    tools.extend(web.build());
    tools
}

/// Ensure at least one LLM provider is connected, or defer to the TUI's `/login` wizard.
///
/// Returns `true` when the TUI should open the first-run provider setup.
pub fn ensure_provider_connected(
    store: &FileCredentialStore,
    custom: &[crate::config::CustomProviderEntry],
    interactive: bool,
) -> anyhow::Result<bool> {
    let connected =
        crate::config::providers::connected_providers(store, custom, |k| std::env::var(k).ok());
    if !connected.is_empty() {
        return Ok(false);
    }
    if !interactive {
        bail!(
            "No LLM provider connected. Set SOKET_API_KEY, OPENROUTER_API_KEY, OPENAI_API_KEY, \
             ANTHROPIC_API_KEY or GEMINI_API_KEY, or run `loop` and use /login. Logged-out providers must reconnect through /login."
        );
    }
    Ok(true)
}

/// Build models with every preset, saved custom providers and `models.json` customs.
pub fn build_models(
    agent_dir: &Path,
    credentials: Arc<FileCredentialStore>,
    custom: &[crate::config::CustomProviderEntry],
) -> anyhow::Result<Arc<Models>> {
    let store = Arc::new(FileModelsStore::new(models_store_path(agent_dir)));
    let models = Arc::new(Models::create(CreateModelsOptions {
        credentials: Some(credentials),
        models_store: Some(store),
    }));
    crate::config::providers::register_providers(&models, custom);
    load_custom_models_json(agent_dir, &models, custom)?;
    Ok(models)
}

/// Reread `models.json` and the settings' custom providers into `models`,
/// replacing providers of the same id, then rehydrate from the local
/// catalog cache. Never touches the network.
pub async fn reload_model_definitions(
    agent_dir: &Path,
    models: &Models,
    custom: &[crate::config::CustomProviderEntry],
) -> anyhow::Result<()> {
    crate::config::providers::register_providers(models, custom);
    load_custom_models_json(agent_dir, models, custom)?;
    let _ = models
        .refresh(ModelsRefreshOptions {
            allow_network: Some(false),
            force: false,
            provider_id: None,
        })
        .await;
    Ok(())
}

pub(crate) fn load_custom_models_json(
    agent_dir: &Path,
    models: &Models,
    custom: &[crate::config::CustomProviderEntry],
) -> anyhow::Result<()> {
    let path = models_json_path(agent_dir);
    if !path.exists() {
        return Ok(());
    }
    let raw = std::fs::read_to_string(path)?;
    let value: serde_json::Value = serde_json::from_str(&raw)?;
    // Support { "providers": [ { id, baseUrl, apiKeyEnv, models: ["id" | { id,
    // name?, contextWindow?, maxTokens?, reasoning? }] } ] }. Model entries as
    // objects pin metadata that the `/models` listing cannot provide (most
    // OpenAI-compatible servers return bare ids), e.g. the real context window.
    // An entry that only pins models onto a built-in preset (see
    // `pinned_preset`) keeps that preset's wire API instead of becoming an
    // OpenAI-compatible custom provider.
    if let Some(arr) = value.get("providers").and_then(|v| v.as_array()) {
        for p in arr {
            let id = p.get("id").and_then(|v| v.as_str()).unwrap_or("custom");
            let explicit_base_url = p
                .get("baseUrl")
                .or_else(|| p.get("base_url"))
                .and_then(|v| v.as_str());
            let base_url = explicit_base_url.unwrap_or("http://localhost:11434/v1");
            let raw_api_key_env = p.get("apiKeyEnv").or_else(|| p.get("api_key_env"));
            let api_key_env = raw_api_key_env
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let mut model_specs = p
                .get("models")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|m| {
                            if let Some(s) = m.as_str() {
                                return Some(CustomModelSpec::new(s));
                            }
                            let id = m.get("id")?.as_str()?;
                            Some(parse_model_spec(m, id))
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if model_specs.is_empty() {
                continue;
            }
            let saved_custom = custom.iter().any(|entry| entry.id == id);
            if let Some(preset) = (!saved_custom)
                .then(|| pinned_preset(id, explicit_base_url, raw_api_key_env))
                .flatten()
            {
                let pinned = model_specs
                    .into_iter()
                    .map(|spec| preset.pinned_model(spec))
                    .collect();
                models.set_provider(preset.provider_with_pinned(pinned));
                continue;
            }
            if let Some(entry) = custom.iter().find(|entry| entry.id == id) {
                for saved in entry.models.iter().flatten() {
                    if !model_specs.iter().any(|spec| spec.id == saved.id) {
                        model_specs.push(saved.spec());
                    }
                }
            }
            models.set_provider(custom_provider(CustomProviderConfig {
                id: id.into(),
                name: p
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                base_url: base_url.into(),
                api_key_env,
                models: model_specs,
                headers: None,
            }));
        }
    }
    Ok(())
}

/// The built-in preset a `models.json` entry pins models onto: its `id` is the
/// preset's id, its base URL is absent or the preset's own, and its
/// `apiKeyEnv` is absent, empty or the preset's own env list. Anything else
/// (say `"id": "openai"` pointed at a local server, or another key variable)
/// stays an OpenAI-compatible custom provider.
fn pinned_preset(
    id: &str,
    base_url: Option<&str>,
    api_key_env: Option<&serde_json::Value>,
) -> Option<&'static ProviderPreset> {
    let preset = provider_preset(id).filter(|preset| preset.id == id)?;
    let trim = |url: &str| url.trim().trim_end_matches('/').to_owned();
    if base_url.is_some_and(|url| trim(url) != trim(preset.base_url)) {
        return None;
    }
    let own_envs = match api_key_env {
        None | Some(serde_json::Value::Null) => true,
        Some(serde_json::Value::Array(envs)) => {
            let mut names = Vec::with_capacity(envs.len());
            for env in envs {
                names.push(env.as_str()?.trim());
            }
            let own: std::collections::BTreeSet<&str> =
                preset.api_key_envs.iter().copied().collect();
            names.is_empty() || names.into_iter().collect::<std::collections::BTreeSet<_>>() == own
        }
        Some(_) => false,
    };
    own_envs.then_some(preset)
}

/// Build a pinned model spec from a `models.json` object entry, accepting
/// camelCase and snake_case keys (like the provider fields).
fn parse_model_spec(m: &serde_json::Value, id: &str) -> CustomModelSpec {
    let field = |camel: &str, snake: &str| {
        m.get(camel)
            .or_else(|| m.get(snake))
            .and_then(|v| v.as_u64())
    };
    let mut spec = CustomModelSpec::new(id)
        .with_reasoning(
            m.get("reasoning")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        )
        .with_name(m.get("name").and_then(|v| v.as_str()))
        .with_context_window(field("contextWindow", "context_window"))
        .with_max_tokens(field("maxTokens", "max_tokens"));
    let thinking_format = m
        .get("thinkingFormat")
        .or_else(|| m.get("thinking_format"))
        .and_then(|value| serde_json::from_value(value.clone()).ok());
    let supports_metadata = m
        .get("supportsMetadata")
        .or_else(|| m.get("supports_metadata"))
        .and_then(|value| value.as_bool());
    // `"reasoningReplayField": "reasoning_content"` sends the model's earlier
    // reasoning back in that assistant-message field; `true` means
    // `reasoning_content`, the field most Chat Completions servers read.
    let reasoning_replay_field = m
        .get("reasoningReplayField")
        .or_else(|| m.get("reasoning_replay_field"))
        .and_then(|value| match value {
            serde_json::Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
            serde_json::Value::Bool(true) => Some("reasoning_content".to_string()),
            _ => None,
        });
    if thinking_format.is_some() || supports_metadata.is_some() || reasoning_replay_field.is_some()
    {
        spec = spec.with_compat(loop_ai::OpenAICompletionsCompat {
            thinking_format,
            supports_metadata,
            reasoning_replay_field,
            ..Default::default()
        });
    }
    spec
}

/// Resolve project trust (ask interactively when needed).
pub fn resolve_trust(
    trust: &mut TrustStore,
    cwd: &Path,
    settings: &Settings,
    interactive: bool,
) -> anyhow::Result<bool> {
    if let Some(v) = trust.get(cwd) {
        return Ok(v);
    }
    match settings.default_project_trust.as_str() {
        "always" => {
            trust.set(cwd, true)?;
            Ok(true)
        }
        "never" => {
            trust.set(cwd, false)?;
            Ok(false)
        }
        _ => {
            if !interactive {
                return Ok(false);
            }
            eprintln!(
                "Trust project config from {}? Its settings, skills and hooks will load, and its \
                 hooks can run commands. [y/N]",
                cwd.display()
            );
            let mut answer = String::new();
            std::io::Write::write_all(&mut std::io::stderr(), b"> ").ok();
            std::io::stdin().read_line(&mut answer)?;
            let yes = matches!(answer.trim().to_lowercase().as_str(), "y" | "yes");
            trust.set(cwd, yes)?;
            Ok(yes)
        }
    }
}

/// Bootstrap the full application Runtime, preserving interactive trust and sandbox fallback.
pub async fn bootstrap(mut opts: BootstrapOpts) -> anyhow::Result<Runtime> {
    let agent_dir = get_agent_dir();
    ensure_agent_dirs(&agent_dir)?;
    std::env::set_var("LOOP_CODING_AGENT", "true");

    let mut trust = TrustStore::load(trust_path(&agent_dir))?;
    // Load global settings first for trust default
    let global_settings = Settings::load_file(&settings_path(&agent_dir))?;
    if !settings_path(&agent_dir).exists() {
        global_settings.save_file(&settings_path(&agent_dir))?;
    }

    let project_trusted = resolve_trust(&mut trust, &opts.cwd, &global_settings, opts.interactive)?;
    let mut settings = load_settings(&agent_dir, &opts.cwd, project_trusted)?;
    if let Some(t) = &opts.theme {
        settings.theme = t.clone();
    }

    let credentials = Arc::new(FileCredentialStore::open(auth_path(&agent_dir))?);
    let agents = Arc::new(crate::agents::AgentManager::new(
        crate::agents::agent_entries(&settings.agents),
        opts.cwd.clone(),
        &agent_dir,
    ));
    // A signed-in subscription is a connected provider too.
    let subscribed = agents
        .entries()
        .iter()
        .any(|e| e.needs_sign_in() && agents.is_signed_in(&e.id));
    let needs_provider_setup = opts.agent.is_none()
        && !subscribed
        && ensure_provider_connected(&credentials, &settings.providers, opts.interactive)?;

    let globals = Arc::new(
        GlobalResources::load(
            agent_dir.clone(),
            &settings.providers,
            !needs_provider_setup,
        )
        .await?,
    );
    let workspace = Arc::new(
        WorkspaceResources::load_resolved(&globals, &opts, project_trusted, settings, true).await?,
    );
    let factory = SessionFactory::new(Arc::clone(&globals));
    // Standalone context discovery has already walked the caller's lexical path.
    // Session identity and execution use the normalized workspace from here on.
    opts.cwd = workspace.cwd.clone();
    let opened = match factory.open(Arc::clone(&workspace), &opts).await {
        Ok(opened) => opened,
        Err(error) => {
            // The sandbox may have started before the open failed.
            workspace.destroy_sandbox().await;
            return Err(error);
        }
    };
    let OpenedSession {
        harness,
        native,
        tool_gate,
        settings,
        session_id,
        selected_model,
        model_note,
        startup_notices,
        session_store,
        ..
    } = opened;
    // Standalone Surfaces install their own approval transport, as before.
    tool_gate.set_approver(None);
    agents.set_gate(Arc::clone(&tool_gate));
    let resources = workspace.resources.clone();
    let ext = crate::extensions::load_extensions(&resources.extension_paths);
    for n in &ext.notices {
        tracing::info!("extension: {n}");
    }

    let theme_dirs = theme_search_dirs(
        &agent_dir,
        project_trusted
            .then_some(crate::config::paths::get_project_dir(&opts.cwd))
            .as_deref(),
    );
    let theme = Theme::load(&settings.theme, &theme_dirs).unwrap_or_else(|_| Theme::dark());

    let backend: Arc<dyn loop_protocol::AgentBackend> = native.clone();
    Ok(Runtime {
        agent_dir,
        cwd: workspace.cwd.clone(),
        custom_system_prompt: workspace.custom_system_prompt.clone(),
        append_system_prompt: workspace.append_system_prompt.clone(),
        context_files: workspace.context_files.clone(),
        settings,
        models: Arc::clone(&globals.models),
        credentials: Arc::clone(&globals.credentials),
        harness,
        backend,
        native,
        agents,
        active_agent: None,
        agent_model: None,
        agent_effort: None,
        theme,
        resources,
        project_trusted,
        trust,
        sessions_db: globals.sessions_db.clone(),
        session_id,
        resumed: opts.session_id.is_some(),
        needs_provider_setup,
        selected_model,
        model_note,
        tool_approval: None,
        tool_gate,
        startup_notices,
        mcp_client: Arc::clone(&workspace.mcp_client),
        active_skills: Vec::new(),
        web_disabled_for_run: opts.no_web,
        #[cfg(feature = "telemetry")]
        telemetry: None,
        session_store,
    })
}

/// Result of enabling or disabling one configured MCP server.
#[derive(Debug)]
pub enum McpToggleOutcome {
    /// No server with that name is configured.
    Missing,
    /// The enabled state was saved and the connection matches it.
    Updated,
    /// The server was marked enabled, but connecting to it failed.
    ConnectFailed(String),
}

/// MCP entries that are configured and not listed in `disabled`.
pub fn enabled_mcp_server_entries(
    configs: &std::collections::BTreeMap<String, McpServerConfig>,
    disabled: &[String],
) -> Vec<loop_mcp::McpServerEntry> {
    mcp_server_entries(configs)
        .into_iter()
        .filter(|entry| !disabled.iter().any(|name| name == &entry.name))
        .collect()
}

/// Convert settings MCP config into client entries.
pub fn mcp_server_entries(
    configs: &std::collections::BTreeMap<String, McpServerConfig>,
) -> Vec<loop_mcp::McpServerEntry> {
    let mut entries = Vec::new();
    for (name, cfg) in configs {
        let transport = if let Some(url) = &cfg.url {
            loop_mcp::McpTransport::Http {
                url: url.clone(),
                headers: cfg
                    .headers
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            }
        } else if let Some(command) = &cfg.command {
            loop_mcp::McpTransport::Stdio {
                command: command.clone(),
                args: cfg.args.clone(),
                env: cfg
                    .env
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            }
        } else {
            tracing::warn!("mcp: skipping '{name}': neither 'command' nor 'url' configured");
            continue;
        };
        entries.push(loop_mcp::McpServerEntry {
            name: name.clone(),
            transport,
        });
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_standard_tools_include_search_and_todo() {
        let env: Arc<dyn loop_agent::harness::ExecutionEnv> = Arc::new(
            loop_agent::harness::HostExecutionEnv::new(std::env::temp_dir()),
        );
        let web = crate::web_tools::WebTools::from_settings(&Default::default(), None, true);
        let tools = build_tools(env, &web, Default::default(), Arc::new(|_, _| true));
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        for name in [
            "read", "write", "edit", "bash", "grep", "glob", "ls", "todo",
        ] {
            assert!(names.contains(&name), "{name}: {names:?}");
        }
        let snippets = crate::system_prompt::default_tool_snippets();
        for name in ["grep", "glob", "ls", "todo"] {
            assert!(snippets.iter().any(|(n, _)| *n == name), "{name} snippet");
        }
    }

    #[test]
    fn models_json_pins_model_metadata() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            models_json_path(dir.path()),
            r#"{
                "providers": [{
                    "id": "zai",
                    "baseUrl": "https://api.z.ai/api/paas/v4",
                    "models": [
                        { "id": "glm-5.3-flash", "contextWindow": 1000000, "maxTokens": 65536, "reasoning": true },
                        { "id": "snake-model", "name": "Snake model", "context_window": 512000, "max_tokens": 32768, "reasoning": true },
                        { "id": "wrong-types", "name": 7, "contextWindow": "large", "max_tokens": -1, "reasoning": "yes" },
                        { "contextWindow": 1000000, "reasoning": true },
                        42,
                        "plain-model"
                    ]
                }]
            }"#,
        )
        .unwrap();
        let models = Models::create(CreateModelsOptions {
            credentials: None,
            models_store: None,
        });
        load_custom_models_json(dir.path(), &models, &[]).unwrap();

        let pinned = models.model("zai", "glm-5.3-flash").unwrap();
        assert_eq!(pinned.context_window, 1_000_000);
        assert_eq!(pinned.max_tokens, 65_536);
        assert!(pinned.reasoning);

        let snake = models.model("zai", "snake-model").unwrap();
        assert_eq!(snake.name, "Snake model");
        assert_eq!(snake.context_window, 512_000);
        assert_eq!(snake.max_tokens, 32_768);
        assert!(snake.reasoning);

        // Invalid optional values are ignored, and entries without a string id are skipped.
        let wrong_types = models.model("zai", "wrong-types").unwrap();
        assert_eq!(wrong_types.name, "wrong-types");
        assert_eq!(wrong_types.context_window, 128_000);
        assert_eq!(wrong_types.max_tokens, 16_384);
        assert!(!wrong_types.reasoning);
        assert!(models.model("zai", "").is_none());

        // String entries keep the listing defaults.
        let plain = models.model("zai", "plain-model").unwrap();
        assert_eq!(plain.context_window, 128_000);
    }

    #[test]
    fn models_json_overrides_matching_settings_models_and_keeps_other_pins() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            models_json_path(dir.path()),
            serde_json::json!({
                "providers": [{"id": "gateway", "baseUrl": "http://localhost/v1",
                    "models": [{"id": "override", "reasoning": false}]}]
            })
            .to_string(),
        )
        .unwrap();
        let entry: crate::config::CustomProviderEntry = serde_json::from_value(serde_json::json!({
            "id": "gateway", "name": "Gateway", "baseUrl": "http://localhost/v1",
            "models": [
                {"id": "override", "reasoning": true, "thinkingFormat": "zai"},
                {"id": "keep", "reasoning": true, "thinkingFormat": "zai"}
            ]
        }))
        .unwrap();
        let models = Models::new();
        models.set_provider(entry.provider());
        load_custom_models_json(dir.path(), &models, &[entry]).unwrap();
        assert!(!models.model("gateway", "override").unwrap().reasoning);
        let kept = models.model("gateway", "keep").unwrap();
        assert!(kept.reasoning);
        assert_eq!(
            kept.compat.unwrap().thinking_format,
            Some(loop_ai::ThinkingFormat::Zai)
        );
    }

    /// `build_models` over `body` as `models.json`, then an offline refresh
    /// (what a Runtime start does next), so pins must survive it.
    async fn models_from_json(body: serde_json::Value) -> Arc<Models> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(models_json_path(dir.path()), body.to_string()).unwrap();
        let credentials =
            Arc::new(FileCredentialStore::open(dir.path().join("auth.json")).unwrap());
        let models = build_models(dir.path(), credentials, &[]).unwrap();
        let _ = models
            .refresh(ModelsRefreshOptions {
                allow_network: Some(false),
                force: false,
                provider_id: None,
            })
            .await;
        models
    }

    /// The api key env vars a provider's auth reads, from its error text.
    async fn key_envs(models: &Models, provider: &str) -> String {
        let provider = models.provider(provider).unwrap();
        let auth = provider.auth.api_key.as_ref().unwrap();
        match (auth.resolve)().await {
            Ok(_) => "resolved".into(),
            Err(err) => err,
        }
    }

    #[tokio::test]
    async fn models_json_pins_onto_builtin_presets_with_their_wire_api() {
        // What the web gateway writes, one entry per preset id.
        let cases = [
            ("soket", "https://api.soket.ai/v1", "openai-completions"),
            (
                "openrouter",
                "https://openrouter.ai/api/v1",
                "openai-completions",
            ),
            ("openai", "https://api.openai.com/v1", "openai-responses"),
            (
                "anthropic",
                "https://api.anthropic.com/v1",
                "anthropic-messages",
            ),
            (
                "gemini",
                "https://generativelanguage.googleapis.com/v1beta",
                "google-generative-ai",
            ),
        ];
        for (id, base_url, api) in cases {
            let models = models_from_json(serde_json::json!({
                "providers": [{
                    "id": id,
                    "baseUrl": format!("{base_url}/"),
                    "models": ["admin-model", {"id": "big-model", "contextWindow": 900000}]
                }]
            }))
            .await;
            let pinned = models
                .model(id, "admin-model")
                .unwrap_or_else(|| panic!("{id}: pinned model missing after refresh"));
            assert_eq!(pinned.provider, id);
            assert_eq!(pinned.api, api, "{id}");
            assert_eq!(pinned.base_url, base_url, "{id}");
            let big = models.model(id, "big-model").unwrap();
            assert_eq!((big.api.as_str(), big.context_window), (api, 900_000));
            // The preset's own models and key variables stay.
            let preset = provider_preset(id).unwrap();
            for seed in preset.fallback_models.map(|f| f()).unwrap_or_default() {
                assert!(models.model(id, &seed.id).is_some(), "{id}: {}", seed.id);
            }
            let envs = key_envs(&models, id).await;
            if envs != "resolved" {
                assert!(envs.contains(preset.api_key_envs[0]), "{id}: {envs}");
            }
        }
    }

    #[tokio::test]
    async fn models_json_pin_keeps_known_metadata_for_a_bare_id() {
        let known = loop_ai::providers::anthropic_seed_models()[0].clone();
        let models = models_from_json(serde_json::json!({
            "providers": [{"id": "anthropic", "models": [known.id]}]
        }))
        .await;
        let pinned = models.model("anthropic", &known.id).unwrap();
        assert_eq!(pinned.context_window, known.context_window);
        assert_eq!(pinned.cost.input, known.cost.input);
    }

    #[tokio::test]
    async fn models_json_with_the_presets_own_key_envs_still_pins_onto_it() {
        // Older gateways also wrote the preset's own key variables, in any order.
        let models = models_from_json(serde_json::json!({
            "providers": [
                {"id": "soket", "baseUrl": "https://api.soket.ai/v1",
                 "apiKeyEnv": [" LOOP_API_KEY", "SOKET_API_KEY", "TENSORSTUDIO_API_KEY"],
                 "models": ["admin-model"]},
                {"id": "gemini", "baseUrl": "https://generativelanguage.googleapis.com/v1beta",
                 "apiKeyEnv": ["GEMINI_API_KEY", "GOOGLE_API_KEY"], "models": ["admin-model"]},
                {"id": "anthropic", "apiKeyEnv": [], "models": ["admin-model"]}
            ]
        }))
        .await;
        assert_eq!(
            models.model("soket", "admin-model").unwrap().api,
            "openai-completions"
        );
        for seed in loop_ai::providers::soket_seed_models() {
            assert!(models.model("soket", &seed.id).is_some(), "{}", seed.id);
        }
        assert_eq!(
            models.model("gemini", "admin-model").unwrap().api,
            "google-generative-ai"
        );
        assert_eq!(
            models.model("anthropic", "admin-model").unwrap().api,
            "anthropic-messages"
        );
    }

    #[tokio::test]
    async fn models_json_preset_id_with_its_own_endpoint_or_key_stays_custom() {
        let models = models_from_json(serde_json::json!({
            "providers": [
                // A CLI user pointing "openai" at Ollama.
                {"id": "openai", "baseUrl": "http://localhost:11434/v1",
                 "apiKeyEnv": ["LOOP_TEST_OLLAMA_KEY_UNSET"], "models": ["llama3"]},
                // The preset's endpoint with another key variable.
                {"id": "anthropic", "baseUrl": "https://api.anthropic.com/v1",
                 "apiKeyEnv": ["LOOP_TEST_OTHER_KEY_UNSET"], "models": ["claude-x"]},
                // A subset of the preset's key variables is not its own list.
                {"id": "gemini", "apiKeyEnv": ["GOOGLE_API_KEY"], "models": ["gem-x"]},
                // A string `apiKeyEnv` (0.7.1 reads only arrays, so it is keyless).
                {"id": "openrouter", "baseUrl": "http://localhost:11434/v1",
                 "apiKeyEnv": "X", "models": ["llama3"]}
            ]
        }))
        .await;
        let ollama = models.model("openai", "llama3").unwrap();
        assert_eq!(ollama.api, "openai-completions");
        assert_eq!(ollama.base_url, "http://localhost:11434/v1");
        assert!(key_envs(&models, "openai")
            .await
            .contains("LOOP_TEST_OLLAMA_KEY_UNSET"));
        let other = models.model("anthropic", "claude-x").unwrap();
        assert_eq!(other.api, "openai-completions");
        assert!(key_envs(&models, "anthropic")
            .await
            .contains("LOOP_TEST_OTHER_KEY_UNSET"));
        let gem = models.model("gemini", "gem-x").unwrap();
        assert_eq!(gem.api, "openai-completions");
        assert_eq!(gem.base_url, "http://localhost:11434/v1");
        let local = models.model("openrouter", "llama3").unwrap();
        assert_eq!(local.api, "openai-completions");
        assert_eq!(local.base_url, "http://localhost:11434/v1");
        assert_eq!(key_envs(&models, "openrouter").await, "resolved");
    }
}

#[cfg(test)]
mod models_json_metadata_tests {
    use super::parse_model_spec;

    #[test]
    fn models_json_reads_supports_metadata_in_both_spellings() {
        let metadata = |value: serde_json::Value| {
            let spec = parse_model_spec(&value, "m");
            loop_ai::resolve_compat("https://gateway.example.com/v1", spec.compat.as_ref())
                .supports_metadata
        };
        assert!(metadata(
            serde_json::json!({"id": "m", "supportsMetadata": true})
        ));
        assert!(metadata(
            serde_json::json!({"id": "m", "supports_metadata": true})
        ));
        assert!(!metadata(
            serde_json::json!({"id": "m", "supportsMetadata": false})
        ));
        assert!(!metadata(serde_json::json!({"id": "m"})));
        // Soket's detected default can be turned off.
        let spec = parse_model_spec(
            &serde_json::json!({"id": "m", "supportsMetadata": false}),
            "m",
        );
        assert!(
            !loop_ai::resolve_compat("https://api.soket.ai/v1", spec.compat.as_ref())
                .supports_metadata
        );
    }
}

#[cfg(test)]
mod models_json_reasoning_replay_tests {
    use super::parse_model_spec;

    fn replay(value: serde_json::Value) -> Option<String> {
        let spec = parse_model_spec(&value, "m");
        loop_ai::resolve_compat("https://gateway.example.com/v1", spec.compat.as_ref())
            .reasoning_replay_field
    }

    #[test]
    fn models_json_reads_reasoning_replay_field() {
        assert_eq!(
            replay(serde_json::json!({"id": "m", "reasoningReplayField": "reasoning"})),
            Some("reasoning".to_string())
        );
        assert_eq!(
            replay(serde_json::json!({"id": "m", "reasoning_replay_field": "reasoning_content"})),
            Some("reasoning_content".to_string())
        );
        // `true` is shorthand for the common field name.
        assert_eq!(
            replay(serde_json::json!({"id": "m", "reasoningReplayField": true})),
            Some("reasoning_content".to_string())
        );
    }

    #[test]
    fn reasoning_replay_is_off_unless_configured() {
        assert_eq!(replay(serde_json::json!({"id": "m"})), None);
        assert_eq!(
            replay(serde_json::json!({"id": "m", "reasoningReplayField": false})),
            None
        );
        assert_eq!(
            replay(serde_json::json!({"id": "m", "reasoningReplayField": "  "})),
            None
        );
    }
}

#[cfg(test)]
mod permission_mode_tests {
    use super::startup_permission_mode;
    use crate::permissions::PermissionMode::*;

    #[test]
    fn the_flag_wins_and_headless_full_access_needs_it() {
        assert_eq!(
            startup_permission_mode(None, None, "newSession", true)
                .unwrap()
                .0,
            Ask
        );
        assert_eq!(
            startup_permission_mode(Some("read-only"), Some("full-access"), "newSession", false)
                .unwrap()
                .0,
            ReadOnly
        );
        let (mode, notice) =
            startup_permission_mode(None, Some("full-access"), "newSession", false).unwrap();
        assert_eq!(mode, Ask);
        assert!(notice.unwrap().contains("--permission-mode full-access"));
        assert_eq!(
            startup_permission_mode(Some("full-access"), None, "newSession", false)
                .unwrap()
                .0,
            FullAccess
        );
        assert_eq!(
            startup_permission_mode(None, Some("full-access"), "newSession", true)
                .unwrap()
                .0,
            FullAccess
        );
        let (mode, notice) =
            startup_permission_mode(None, Some("yolo"), "newSession", true).unwrap();
        assert_eq!(mode, Ask);
        assert!(notice.unwrap().contains("unknown permissionMode"));
        assert!(startup_permission_mode(Some("yolo"), None, "newSession", true).is_err());
    }

    #[test]
    fn file_edit_review_never_starts_in_accept_edits() {
        let (mode, notice) = startup_permission_mode(None, None, "never", true).unwrap();
        assert_eq!(mode, AcceptEdits);
        assert!(notice.unwrap().contains("accept-edits"));
        let (mode, notice) = startup_permission_mode(None, Some("ask"), "never", true).unwrap();
        assert_eq!((mode, notice), (Ask, None));
        assert_eq!(
            startup_permission_mode(Some("read-only"), None, "never", false)
                .unwrap()
                .0,
            ReadOnly
        );
        assert_eq!(
            startup_permission_mode(None, None, "always", true)
                .unwrap()
                .0,
            Ask
        );
    }
}
