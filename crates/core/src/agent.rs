//! The agent loop: streaming model calls, tool execution, mission chase,
//! compaction, cancellation, session persistence and token accounting.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use serde_json::{json, Value};
use tokio::sync::mpsc::{self, UnboundedSender};
use tokio_util::sync::CancellationToken;

use crate::cache::{CacheMiss, CacheWatch};
use crate::compact::{Compactor, SummaryMode, SummaryRequest};
use crate::config::{
    model_display, CompactionSettings, Config, NewModel, SearchBackend, StripContent, ThinkingLevel,
};
use crate::error::{HarnessError, Result};
use crate::intel::CodeIndex;
use crate::lsp::LspHub;
use crate::mcp::McpManager;
use crate::paths::WorkspacePathResolver;
use crate::proc::ProcRegistry;
use crate::protocol::{HarnessEvent, SessionSnapshot};
use crate::provider::{Backend, ChatMessage, ChatRequest, Completion, Role, StreamEvent, Usage};
use crate::session::{
    canonical_tool_arguments, LoadedSession, SessionMeta, SessionStore, SessionWriter,
};
use crate::shell::ShellSpec;
use crate::token::UsageTracker;
use crate::tools::mission::MissionStore;
use crate::tools::{NoopTracker, PreparedCall, ToolContext, ToolRegistry};
use crate::web::WebTools;

pub struct Agent {
    /// Swappable: adding a provider at runtime (the model wizard) reloads the
    /// config and rebuilds the router without restarting the session.
    config: RwLock<Arc<Config>>,
    backend: RwLock<Arc<dyn Backend>>,
    ctx: RwLock<ToolContext>,
    tools: RwLock<ToolRegistry>,
    messages: RwLock<Vec<ChatMessage>>,
    session: Mutex<SessionWriter>,
    mission: Arc<MissionStore>,
    usage: Arc<UsageTracker>,
    events: UnboundedSender<HarnessEvent>,
    agent_model: RwLock<String>,
    /// Actual model used for summaries: the configured compact model, or the
    /// agent model when no separate model is selected.
    compact_model: RwLock<String>,
    separate_compact: AtomicBool,
    compaction: RwLock<CompactionSettings>,
    /// Live value of `agent.thinking`; config snapshots are immutable, so the
    /// settings panel updates this and persists the new level.
    thinking: RwLock<ThinkingLevel>,
    cancel_token: Mutex<CancellationToken>,
    busy: AtomicBool,
    /// Prompt-cache accounting across turns; also feeds the cache-miss notice.
    cache_watch: Mutex<CacheWatch>,
    show_cache_miss_notices: AtomicBool,
    /// Live value of `agent.rateLimitRetries`; the config snapshot is immutable
    /// so `/settings` writes here and to `config.json`.
    rate_limit_retries: AtomicU32,
}

/// One user input in the transcript, as the rollback picker sees it.
#[derive(Debug, Clone)]
pub struct UserTurn {
    /// Position among the user inputs, oldest first: what `rollback_to_turn`
    /// takes.
    pub index: usize,
    /// Messages that follow it, i.e. what a rollback deletes.
    pub after: usize,
    pub text: String,
}

struct ResumeData {
    meta: SessionMeta,
    path: PathBuf,
    loaded: LoadedSession,
}

impl Agent {
    pub async fn new(
        mut config: Config,
        cwd: PathBuf,
        events: UnboundedSender<HarnessEvent>,
    ) -> Result<Arc<Self>> {
        config.select_default_model();
        let backend = Self::backend_for(&config)?;
        Self::build(config, cwd, events, backend, None).await
    }

    /// Build with a custom backend (tests, custom providers).
    pub async fn with_backend(
        mut config: Config,
        cwd: PathBuf,
        events: UnboundedSender<HarnessEvent>,
        backend: Arc<dyn Backend>,
    ) -> Result<Arc<Self>> {
        config.select_default_model();
        Self::build(config, cwd, events, backend, None).await
    }

    pub async fn resume(
        mut config: Config,
        session_id: &str,
        cwd_override: Option<PathBuf>,
        events: UnboundedSender<HarnessEvent>,
    ) -> Result<Arc<Self>> {
        let store = SessionStore::new(&config.session);
        let loaded = store.load(session_id)?;
        let meta = loaded
            .meta
            .clone()
            .ok_or_else(|| HarnessError::tool("E_SESSION_CORRUPT", "missing metadata"))?;
        // A resumed session carries its model in the transcript. Use it when
        // config.json has none, rather than refusing to resume.
        if config.model.trim().is_empty() && !meta.agent_model.trim().is_empty() {
            config.model = meta.agent_model.clone();
        }
        // No configured model and no transcript model: pick the first model
        // from models.json so a resumed session is usable too.
        config.select_default_model();
        // Append to the file the session was read from: it may live in a
        // per-project folder and carry pi's `<timestamp>_<id>` name.
        let path = loaded.path.clone();
        let cwd = cwd_override.unwrap_or_else(|| PathBuf::from(&meta.cwd));
        let backend = Self::backend_for(&config)?;
        Self::build(
            config,
            cwd,
            events,
            backend,
            Some(ResumeData { meta, path, loaded }),
        )
        .await
    }

    fn backend_for(config: &Config) -> Result<Arc<dyn Backend>> {
        match crate::provider::Router::from_config(config) {
            Ok(backend) => Ok(Arc::new(backend)),
            Err(err) if config.model.trim().is_empty() => Ok(Arc::new(
                crate::provider::UnconfiguredModel::new(err.to_string()),
            )),
            Err(err) => Err(err),
        }
    }

    async fn build(
        config: Config,
        cwd: PathBuf,
        events: UnboundedSender<HarnessEvent>,
        backend: Arc<dyn Backend>,
        resume: Option<ResumeData>,
    ) -> Result<Arc<Self>> {
        let cwd = dunce::canonicalize(&cwd).unwrap_or(cwd);
        if !cwd.is_dir() {
            return Err(HarnessError::Config(format!(
                "workspace `{}` is not a directory",
                cwd.display()
            )));
        }
        let compaction = CompactionSettings::from(&config.agent);
        let thinking = config.agent.thinking;
        let separate_compact = !config.compact_model.trim().is_empty();
        let show_cache_miss_notices = config.agent.show_cache_miss_notices;
        let rate_limit_retries = config.agent.rate_limit_retries;
        let config = Arc::new(config);
        // A pi session may not name a model at all (no `model_change`, no
        // assistant message yet). Use the transcript's model when config.json
        // has none, and let an unset compactModel follow the agent model.
        let agent_model = resume
            .as_ref()
            .map(|r| r.meta.agent_model.clone())
            .filter(|model| !model.is_empty())
            .unwrap_or_else(|| config.model.clone());
        let compact_model = if separate_compact {
            config.compact_model.clone()
        } else {
            agent_model.clone()
        };
        let mission = Arc::new(MissionStore::new(
            resume
                .as_ref()
                .map(|r| r.loaded.mission.clone())
                .unwrap_or_default(),
        ));

        let (session, messages) = if let Some(resume) = resume.as_ref() {
            let writer =
                SessionWriter::resume(&resume.path, &resume.meta.id, &resume.meta.agent_model)?;
            (writer, resume.loaded.messages.clone())
        } else {
            let writer =
                SessionWriter::create(&config.session, &cwd, &agent_model, &compact_model)?;
            (writer, Vec::new())
        };
        let session_id = session.id().to_string();
        let ctx = Self::make_workspace_ctx(
            config.clone(),
            &cwd,
            events.clone(),
            backend.clone(),
            mission.clone(),
            &compact_model,
            session_id,
        )
        .await?;
        let tools = ToolRegistry::builtin(&ctx);
        let agent = Arc::new(Self {
            config: RwLock::new(config.clone()),
            backend: RwLock::new(backend.clone()),
            ctx: RwLock::new(ctx),
            tools: RwLock::new(tools),
            messages: RwLock::new(messages),
            session: Mutex::new(session),
            mission,
            usage: {
                let tracker = UsageTracker::new();
                // A resumed session keeps the numbers the provider reported
                // before it was closed; without this the meter reads zero
                // while the transcript is clearly not empty.
                if let Some(loaded) = resume.as_ref().map(|r| &r.loaded) {
                    if let Some(usage) = loaded.usage {
                        tracker.restore(
                            usage,
                            loaded.cost_usd,
                            loaded.input_tokens,
                            loaded.output_tokens,
                        );
                    }
                }
                Arc::new(tracker)
            },
            events: events.clone(),
            agent_model: RwLock::new(agent_model),
            compact_model: RwLock::new(compact_model),
            separate_compact: AtomicBool::new(separate_compact),
            compaction: RwLock::new(compaction),
            thinking: RwLock::new(thinking),
            cancel_token: Mutex::new(CancellationToken::new()),
            busy: AtomicBool::new(false),
            cache_watch: Mutex::new(CacheWatch::new()),
            show_cache_miss_notices: AtomicBool::new(show_cache_miss_notices),
            rate_limit_retries: AtomicU32::new(rate_limit_retries),
        });
        agent.refresh_system();
        let (cwd_display, session_id) = {
            let ctx = agent.ctx.read().unwrap();
            (
                ctx.cwd.to_string_lossy().to_string(),
                ctx.session_id.clone(),
            )
        };
        let _ = events.send(HarnessEvent::SessionStarted {
            session_id,
            cwd: cwd_display,
            agent_model: agent.agent_model.read().unwrap().clone(),
            compact_model: agent.compact_model.read().unwrap().clone(),
        });
        if agent.agent_model.read().unwrap().trim().is_empty() {
            let _ = events.send(HarnessEvent::Notice {
                level: "warning".to_string(),
                message:
                    "no model configured — add a provider/model to models.json and set `model`"
                        .to_string(),
            });
        }
        Ok(agent)
    }

    async fn make_workspace_ctx(
        config: Arc<Config>,
        cwd: &Path,
        events: UnboundedSender<HarnessEvent>,
        backend: Arc<dyn Backend>,
        mission: Arc<MissionStore>,
        compact_model: &str,
        session_id: String,
    ) -> Result<ToolContext> {
        // Spilled tool output lives in the temp directory, outside the
        // workspace, so the agent is granted read access to it explicitly.
        let resolver =
            Arc::new(WorkspacePathResolver::new(cwd)?.with_extra_root(std::env::temp_dir()));
        let spec = ShellSpec::detect(&config.shell.prefer);
        let proc = Arc::new(ProcRegistry::new(
            spec,
            config.shell.clone(),
            cwd.to_path_buf(),
            Some(events.clone()),
        ));
        let lsp = LspHub::new(cwd.to_path_buf(), &config.lsp, Some(events.clone()));
        let index: Arc<CodeIndex> = lsp.index().clone();
        let web = Arc::new(WebTools::new(&config)?);
        let mcp = McpManager::load(cwd, &config.mcp).await;
        Ok(ToolContext {
            cwd: cwd.to_path_buf(),
            resolver,
            config,
            proc,
            mission,
            lsp,
            index,
            web,
            mcp,
            provider: backend,
            compact_model: compact_model.to_string(),
            events: Some(events),
            session_id,
            noop: Arc::new(NoopTracker::default()),
            cancel: CancellationToken::new(),
            call_id: None,
            tool_name: None,
        })
    }

    pub fn session_id(&self) -> String {
        self.ctx.read().unwrap().session_id.clone()
    }

    pub fn cwd(&self) -> PathBuf {
        self.ctx.read().unwrap().cwd.clone()
    }

    pub fn busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    pub fn agent_model(&self) -> String {
        self.agent_model.read().unwrap().clone()
    }

    pub fn compact_model(&self) -> String {
        self.compact_model.read().unwrap().clone()
    }

    pub fn compact_is_separate(&self) -> bool {
        self.separate_compact.load(Ordering::Relaxed)
    }

    /// Snapshot of the loaded configuration.
    pub fn config(&self) -> Arc<Config> {
        self.config.read().unwrap().clone()
    }

    fn backend(&self) -> Arc<dyn Backend> {
        self.backend.read().unwrap().clone()
    }

    /// Re-read `config.json`/`models.json` and rebuild the provider router.
    /// Used after the model wizard appends to `models.json`: the session keeps
    /// running and the new provider is usable immediately.
    pub fn reload_config(&self) -> Result<()> {
        let config = Arc::new(Config::load_from_dir(&self.config().source_dir())?);
        let backend = Self::backend_for(&config)?;
        *self.backend.write().unwrap() = backend.clone();
        *self.config.write().unwrap() = config.clone();
        if let Ok(mut ctx) = self.ctx.write() {
            ctx.config = config;
            ctx.provider = backend;
        }
        Ok(())
    }

    /// Append a provider/model pair to `models.json` and reload, returning the
    /// `provider/model` reference that the caller can select.
    pub fn add_model(&self, new: &NewModel) -> Result<String> {
        let reference = self.config().add_model(new)?;
        self.reload_config()?;
        Ok(reference)
    }

    pub fn thinking(&self) -> ThinkingLevel {
        *self.thinking.read().unwrap()
    }

    pub fn set_thinking(&self, level: ThinkingLevel) -> Result<()> {
        self.config()
            .save_setting(&["agent", "thinking"], json!(level))?;
        *self.thinking.write().unwrap() = level;
        Ok(())
    }

    pub fn compaction_settings(&self) -> CompactionSettings {
        *self.compaction.read().unwrap()
    }

    pub fn set_compact_threshold(&self, threshold: f64) -> Result<()> {
        let threshold = threshold.clamp(0.1, 0.99);
        let mut settings = self.compaction_settings();
        settings.compact_threshold = threshold;
        self.config()
            .save_setting(&["agent", "compactThreshold"], json!(threshold))?;
        *self.compaction.write().unwrap() = settings;
        Ok(())
    }

    pub fn set_keep_recent_turns(&self, turns: usize) -> Result<()> {
        let turns = turns.max(1);
        let mut settings = self.compaction_settings();
        settings.keep_recent_turns = turns;
        self.config()
            .save_setting(&["agent", "keepRecentTurns"], json!(turns))?;
        *self.compaction.write().unwrap() = settings;
        Ok(())
    }

    pub fn set_compact_strip_context(&self, on: bool) -> Result<()> {
        let mut settings = self.compaction_settings();
        settings.compact_strip_context = on;
        self.config()
            .save_setting(&["agent", "compactStripContext"], json!(on))?;
        *self.compaction.write().unwrap() = settings;
        Ok(())
    }

    pub fn set_send_recent_turns(&self, turns: usize) -> Result<()> {
        let turns = turns.max(1);
        let mut settings = self.compaction_settings();
        settings.send_recent_turns = turns;
        self.config()
            .save_setting(&["agent", "sendRecentTurns"], json!(turns))?;
        *self.compaction.write().unwrap() = settings;
        Ok(())
    }

    pub fn set_compact_thinking(&self, level: ThinkingLevel) -> Result<()> {
        let mut settings = self.compaction_settings();
        settings.compact_thinking = level;
        self.config()
            .save_setting(&["agent", "compactThinking"], json!(level))?;
        *self.compaction.write().unwrap() = settings;
        Ok(())
    }

    pub fn set_strip_content(&self, content: StripContent) -> Result<()> {
        let mut settings = self.compaction_settings();
        settings.strip_content = content;
        self.config()
            .save_setting(&["agent", "stripContent"], json!(content))?;
        *self.compaction.write().unwrap() = settings;
        Ok(())
    }

    fn context_limit(&self) -> u64 {
        self.config().model_context_window(&self.agent_model())
    }

    fn output_limit(&self) -> u32 {
        self.config()
            .model_max_tokens(&self.agent_model())
            .unwrap_or(self.config().agent.max_output_tokens)
    }

    pub fn messages(&self) -> Vec<ChatMessage> {
        self.messages.read().unwrap().clone()
    }

    /// Every user input in the transcript, oldest first.
    pub fn user_turns(&self) -> Vec<UserTurn> {
        let messages = self.messages.read().unwrap();
        let mut turns: Vec<UserTurn> = Vec::new();
        for (position, message) in messages.iter().enumerate() {
            if message.role != Role::User
                || crate::session::is_compaction_summary(message)
                || crate::session::is_image_note(message)
            {
                continue;
            }
            turns.push(UserTurn {
                index: turns.len(),
                after: messages.len() - position - 1,
                text: message.content.clone().unwrap_or_default(),
            });
        }
        turns
    }

    /// Cut the conversation back to just after its `turn`-th user input and
    /// forget everything that followed it, in memory and on disk.
    ///
    /// The input itself is kept: the history is rolled back *to* it, not to
    /// before it. Nothing after it survives, which is what separates this from
    /// pi's `/tree` - there is no branch to return to.
    pub fn rollback_to_turn(&self, turn: usize) -> Result<()> {
        if self.busy.load(Ordering::SeqCst) {
            return Err(HarnessError::tool(
                "E_BUSY",
                "a turn is running; cancel it before rolling back",
            ));
        }
        let path = {
            let mut session = self.session.lock().unwrap();
            session.rollback_to_user(turn)?;
            session.path().to_path_buf()
        };
        // The file is the transcript of record: reading it back keeps memory and
        // disk in step even if they had drifted apart.
        let loaded = crate::session::load_file(&path)?;
        *self.messages.write().unwrap() = loaded.messages;
        self.usage.reset_to(
            loaded.usage,
            loaded.cost_usd,
            loaded.input_tokens,
            loaded.output_tokens,
        );
        self.mission.restore(loaded.mission.clone());
        // A rollback invalidates the cached prompt prefix on purpose, so the
        // next request must not report the re-billed tokens as a miss.
        *self.cache_watch.lock().unwrap() = CacheWatch::new();
        self.refresh_system();
        Ok(())
    }

    pub fn snapshot(&self) -> SessionSnapshot {
        let ctx = self.ctx.read().unwrap();
        let messages = self.messages.read().unwrap().clone();
        let context_tokens = self.usage.context_tokens();
        SessionSnapshot {
            session_id: ctx.session_id.clone(),
            cwd: ctx.cwd.to_string_lossy().to_string(),
            agent_model: self.agent_model.read().unwrap().clone(),
            compact_model: self.compact_model.read().unwrap().clone(),
            messages,
            mission: self.mission.snapshot(),
            context_tokens,
            context_limit: self.context_limit(),
            usage: self.usage.last(),
            input_tokens: self.usage.input_tokens(),
            output_tokens: self.usage.output_tokens(),
            cost_usd: self.usage.total_cost_usd(),
        }
    }

    pub fn mission(&self) -> Arc<MissionStore> {
        self.mission.clone()
    }

    /// Frontend consent decision keyed by the download-consent card id.
    pub fn grant_download_by_id(&self, consent_id: &str, allow: bool) {
        if let Ok(ctx) = self.ctx.read() {
            ctx.lsp.grant_download_by_id(consent_id, allow);
        }
    }

    /// Frontend consent decision for a language-server download.
    pub fn grant_download(&self, server_id: &str, allow: bool) {
        if let Ok(ctx) = self.ctx.read() {
            ctx.lsp.grant_download(server_id, allow);
        }
    }

    /// Current supervisor state for the LSP panel.
    pub fn lsp_statuses(&self) -> Vec<crate::lsp::ServerStatus> {
        self.ctx
            .read()
            .map(|ctx| ctx.lsp.statuses())
            .unwrap_or_default()
    }

    /// Install or update a language server on the user's behalf (TUI action).
    pub async fn install_lsp(&self, server: &str, update: bool) -> Result<PathBuf> {
        crate::lsp::install_server(
            &self.config().lsp,
            &self.cwd(),
            server,
            update,
            Some(self.events.clone()),
        )
        .await
    }

    pub fn set_agent_model(&self, model: &str) -> Result<()> {
        let spec = self.config().resolve_model(model)?;
        let reference = spec.reference();
        *self.agent_model.write().unwrap() = reference.clone();
        let compact = if self.compact_is_separate() {
            self.compact_model.read().unwrap().clone()
        } else {
            *self.compact_model.write().unwrap() = reference.clone();
            if let Ok(mut ctx) = self.ctx.write() {
                ctx.compact_model = reference.clone();
            }
            reference.clone()
        };
        self.session.lock().unwrap().models(&reference, &compact)?;
        self.refresh_system();
        Ok(())
    }

    /// Switch the compaction model. An empty reference selects the main model;
    /// the choice is written to `config.json`.
    pub fn set_compact_model(&self, model: &str) -> Result<()> {
        let agent = self.agent_model.read().unwrap().clone();
        let (stored, actual) = if model.trim().is_empty() {
            (String::new(), agent.clone())
        } else {
            let reference = self.config().resolve_model(model)?.reference();
            (reference.clone(), reference)
        };
        self.config()
            .save_setting(&["compactModel"], json!(stored))?;
        *self.compact_model.write().unwrap() = actual.clone();
        self.separate_compact
            .store(!stored.is_empty(), Ordering::Relaxed);
        self.session.lock().unwrap().models(&agent, &actual)?;
        if let Ok(mut ctx) = self.ctx.write() {
            ctx.compact_model = actual;
        }
        Ok(())
    }

    /// Choose the shell the agent runs commands in: `shell::GIT_BASH` for the
    /// bash shipped with Git for Windows, `shell::POWERSHELL` for the native
    /// one. Written to `config.json` and applied to the running session.
    ///
    /// Only Windows has this choice; elsewhere `ShellSpec::detect` returns bash
    /// whatever the preference says, so the call is harmless but pointless.
    pub fn set_shell_prefer(&self, prefer: &str) -> Result<()> {
        if self.busy() {
            return Err(HarnessError::tool(
                "E_BUSY",
                "cannot switch shells while a turn is running",
            ));
        }
        self.config()
            .save_setting(&["shell", "prefer"], json!(prefer))?;
        self.reload_config()?;
        let config = self.config();
        let cwd = self.ctx.read().unwrap().cwd.clone();
        let proc = Arc::new(ProcRegistry::new(
            crate::shell::ShellSpec::detect(&config.shell.prefer),
            config.shell.clone(),
            cwd,
            Some(self.events.clone()),
        ));
        let previous = std::mem::replace(&mut self.ctx.write().unwrap().proc, proc);
        // Background processes belong to the shell that started them, and the
        // tool name (`bash` / `powershell`) comes from the new spec.
        previous.cleanup_all();
        self.rebuild_tools();
        Ok(())
    }

    /// Longest edge, in pixels, an image `read` attaches may have. A bigger
    /// image is downscaled to fit before it is uploaded, so this is a
    /// spend/legibility knob, not a filter.
    pub fn set_image_max_edge(&self, pixels: u32) -> Result<()> {
        self.config()
            .save_setting(&["image", "maxEdge"], json!(pixels))?;
        self.reload_config()
    }

    /// Which characters the TUI draws borders and rules with. Only the choice
    /// is persisted here; the renderer holds it in a process-wide switch, so
    /// the caller flips that as well after this returns.
    pub fn set_tui_glyphs(&self, glyphs: crate::config::Glyphs) -> Result<()> {
        self.config()
            .save_setting(&["tui", "glyphs"], json!(glyphs.label()))?;
        self.reload_config()
    }

    pub fn cancel(&self) {
        self.cancel_token.lock().unwrap().cancel();
        // Interrupt cascade: all live process groups die with the turn.
        if let Ok(ctx) = self.ctx.read() {
            ctx.proc.cleanup_all();
        }
    }

    /// Rebuild the workspace-bound components (cwd selection from a frontend).
    pub async fn set_cwd(&self, path: &Path) -> Result<()> {
        if self.busy() {
            return Err(HarnessError::tool(
                "E_BUSY",
                "cannot change cwd while a turn is running",
            ));
        }
        let cwd = dunce::canonicalize(path)
            .map_err(|e| HarnessError::Config(format!("invalid cwd {}: {e}", path.display())))?;
        if !cwd.is_dir() {
            return Err(HarnessError::Config(format!(
                "`{}` is not a directory",
                cwd.display()
            )));
        }
        let old_ctx = self.ctx.read().unwrap().clone();
        let compact_model = self.compact_model.read().unwrap().clone();
        let ctx = Self::make_workspace_ctx(
            self.config().clone(),
            &cwd,
            self.events.clone(),
            self.backend(),
            self.mission.clone(),
            &compact_model,
            old_ctx.session_id.clone(),
        )
        .await?;
        // Preserve the session identity; only the workspace moves.
        let tools = ToolRegistry::builtin(&ctx);
        *self.ctx.write().unwrap() = ctx;
        *self.tools.write().unwrap() = tools;
        old_ctx.lsp.shutdown_all().await;
        old_ctx.mcp.shutdown_all().await;
        old_ctx.proc.cleanup_all();
        self.refresh_system();
        let _ = self.events.send(HarnessEvent::Notice {
            level: "info".to_string(),
            message: format!("workspace changed to {}", cwd.display()),
        });
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.cancel();
        let ctx = self.ctx.read().unwrap().clone();
        ctx.lsp.shutdown_all().await;
        ctx.mcp.shutdown_all().await;
        ctx.proc.cleanup_all();
    }

    fn refresh_system(&self) {
        let model = self.agent_model.read().unwrap().clone();
        let root = self.ctx.read().unwrap().resolver.root().to_path_buf();
        let instructions = self.config().instructions(&root);
        let prompt = system_prompt(
            model_display(&model),
            instructions
                .as_ref()
                .map(|(label, text)| (label.as_str(), text.as_str())),
        );
        let mut messages = self.messages.write().unwrap();
        if messages
            .first()
            .map(|m| m.role == Role::System)
            .unwrap_or(false)
        {
            messages[0] = ChatMessage::system(prompt);
        } else {
            messages.insert(0, ChatMessage::system(prompt));
        }
    }

    fn rebuild_tools(&self) {
        let ctx = self.ctx.read().unwrap().clone();
        let registry = ToolRegistry::builtin(&ctx);
        *self.tools.write().unwrap() = registry;
    }

    fn push_user(&self, text: &str) {
        self.messages.write().unwrap().push(ChatMessage::user(text));
        let _ = self.session.lock().unwrap().user(text);
        let _ = self.events.send(HarnessEvent::UserMessage {
            text: text.to_string(),
        });
    }

    /// Run one user turn to completion. Frontends call this in their own task.
    pub async fn send(self: &Arc<Self>, text: impl Into<String>) -> Result<()> {
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err(HarnessError::tool(
                "E_BUSY",
                "a turn is already running; cancel it first",
            ));
        }
        let result = self.run_turn(text.into()).await;
        self.busy.store(false, Ordering::SeqCst);
        result
    }

    async fn run_turn(self: &Arc<Self>, text: String) -> Result<()> {
        if text.trim().is_empty() {
            return Ok(());
        }
        if self.agent_model.read().unwrap().trim().is_empty() {
            let message =
                "no model configured — add a provider/model to models.json and set `model`";
            let _ = self.events.send(HarnessEvent::Error {
                message: message.to_string(),
            });
            let _ = self.events.send(HarnessEvent::TurnComplete {
                turn: 0,
                stop_reason: "error".to_string(),
            });
            return Err(HarnessError::Config(message.to_string()));
        }
        let token = CancellationToken::new();
        *self.cancel_token.lock().unwrap() = token.clone();
        self.refresh_system();
        self.push_user(&text);
        let mcp = self.ctx.read().unwrap().mcp.clone();
        mcp.refresh().await;
        self.rebuild_tools();
        // The tool catalog is part of the cached prompt prefix. Build it once
        // per turn instead of regenerating it before every model call.
        let definitions = self.tools.read().unwrap().definitions();

        let max_turns = self.config().agent.max_turns.max(1);
        let chase_limit = self.config().agent.chase_limit;
        let mut turn = 0usize;
        let mut chases = 0u32;

        loop {
            if token.is_cancelled() {
                let _ = self.events.send(HarnessEvent::Notice {
                    level: "warning".to_string(),
                    message: "turn cancelled".to_string(),
                });
                let _ = self.events.send(HarnessEvent::TurnComplete {
                    turn: turn as u64,
                    stop_reason: "cancelled".to_string(),
                });
                return Ok(());
            }
            turn += 1;
            if turn > max_turns {
                let _ = self.events.send(HarnessEvent::Notice {
                    level: "warning".to_string(),
                    message: format!("reached max_turns ({max_turns})"),
                });
                let _ = self.events.send(HarnessEvent::TurnComplete {
                    turn: turn as u64,
                    stop_reason: "max_turns".to_string(),
                });
                return Ok(());
            }

            if let Err(err) = self.maybe_compact(&token, &definitions).await {
                let _ = self.events.send(HarnessEvent::Notice {
                    level: "warning".to_string(),
                    message: format!("compaction failed: {err}"),
                });
            }

            let messages = self.messages.read().unwrap().clone();
            let request = ChatRequest {
                model: self.agent_model.read().unwrap().clone(),
                messages,
                tools: definitions.clone(),
                temperature: self.config().agent.temperature.map(|value| value as f32),
                max_tokens: Some(self.output_limit()),
                stream: true,
                model_reasoning: self
                    .config()
                    .resolve_model(&self.agent_model.read().unwrap().clone())
                    .map(|spec| spec.reasoning)
                    .unwrap_or(false),
                reasoning_effort: Some(self.thinking()),
                http_idle_timeout_ms: 0,
            };

            let (sink, mut stream_rx) = mpsc::unbounded_channel();
            let events = self.events.clone();
            let forward = tokio::spawn(async move {
                while let Some(event) = stream_rx.recv().await {
                    match event {
                        StreamEvent::Delta(text) => {
                            let _ = events.send(HarnessEvent::AssistantDelta { text });
                        }
                        StreamEvent::Reasoning(text) => {
                            let _ = events.send(HarnessEvent::AssistantReasoning { text });
                        }
                    }
                }
            });
            let completion = self
                .stream_with_retry(request, sink.clone(), token.clone(), turn)
                .await;
            drop(sink);
            let _ = forward.await;

            let completion = match completion {
                Ok(completion) => completion,
                Err(err) => {
                    if token.is_cancelled() {
                        let _ = self.events.send(HarnessEvent::TurnComplete {
                            turn: turn as u64,
                            stop_reason: "cancelled".to_string(),
                        });
                        return Ok(());
                    }
                    let _ = self.events.send(HarnessEvent::Error {
                        message: err.to_string(),
                    });
                    let _ = self.events.send(HarnessEvent::TurnComplete {
                        turn: turn as u64,
                        stop_reason: "error".to_string(),
                    });
                    return Err(err);
                }
            };

            self.report_usage(&completion);
            let content = completion.content.clone();
            let reasoning = completion.reasoning.clone();
            let calls = completion.tool_calls.clone();

            let message_calls: Vec<_> = calls
                .iter()
                .map(|call| {
                    let mut call = call.clone();
                    call.function.arguments = canonical_tool_arguments(&call.function.arguments);
                    call
                })
                .collect();
            let assistant = ChatMessage {
                role: Role::Assistant,
                content: (!content.is_empty()).then_some(content.clone()),
                reasoning_content: (!reasoning.is_empty()).then_some(reasoning.clone()),
                tool_calls: (!message_calls.is_empty()).then_some(message_calls),
                ..Default::default()
            };
            if assistant.content.is_some() || assistant.tool_calls.is_some() {
                self.messages.write().unwrap().push(assistant.clone());
                let _ = self.session.lock().unwrap().assistant(&assistant);
            }
            if !content.is_empty() || !reasoning.is_empty() {
                let _ = self.events.send(HarnessEvent::AssistantMessage {
                    content,
                    reasoning: (!reasoning.is_empty()).then_some(reasoning),
                });
            }

            if calls.is_empty() {
                if let Some(chase) = self.mission.chase_message() {
                    if chases < chase_limit {
                        chases += 1;
                        let goal = self.mission.snapshot().goal;
                        let _ = self.events.send(HarnessEvent::Chase {
                            attempt: chases,
                            goal,
                        });
                        self.push_user(&chase);
                        continue;
                    }
                    let _ = self.events.send(HarnessEvent::Notice {
                        level: "warning".to_string(),
                        message: "mission chase limit reached; manual intervention required"
                            .to_string(),
                    });
                    let _ = self.events.send(HarnessEvent::TurnComplete {
                        turn: turn as u64,
                        stop_reason: "mission_incomplete".to_string(),
                    });
                    return Ok(());
                }
                let _ = self.events.send(HarnessEvent::TurnComplete {
                    turn: turn as u64,
                    stop_reason: "completed".to_string(),
                });
                return Ok(());
            }

            // Work resumed: the chase budget resets.
            chases = 0;
            let mut ctx = self.ctx.read().unwrap().clone();
            ctx.cancel = token.clone();
            let registry = self.tools.read().unwrap().clone();
            // Images a tool produced are collected and attached once the whole
            // batch of tool results is in place: a user message between two
            // tool results would break the call/result pairing providers
            // enforce.
            let mut images: Vec<crate::provider::ImagePart> = Vec::new();
            let mut image_notes: Vec<String> = Vec::new();
            // Decode every call first and announce the whole batch before any
            // of it runs: the calls are independent decisions from one assistant
            // message, and the UI can only show them as a batch if it hears
            // about them as one.
            let prepared: Vec<PreparedCall> = calls.iter().map(prepare_call).collect();
            for call in &prepared {
                let _ = self.events.send(HarnessEvent::ToolCall {
                    id: call.call.id.clone(),
                    name: call.call.function.name.clone(),
                    arguments: call.args.clone(),
                });
            }
            let outputs = registry.run_batch(&ctx, &prepared, &token).await;
            for (call, output) in prepared.iter().zip(outputs) {
                let call = &call.call;
                let Some(output) = output else {
                    // Cancelled before this call started. The card exists in the
                    // UI, so resolve it; the transcript is left alone, exactly as
                    // before, because a cancelled turn does not continue.
                    let _ = self.events.send(HarnessEvent::ToolResult {
                        id: call.id.clone(),
                        name: call.function.name.clone(),
                        ok: false,
                        content: "turn cancelled before this call ran".to_string(),
                        metadata: Some(json!({ "code": "E_CANCELLED" })),
                    });
                    continue;
                };
                let content = if registry.spills_long_output(&call.function.name) {
                    crate::spill::inline_or_spill(&call.function.name, &call.id, &output.content)
                } else {
                    truncate_tool_output(&output.content)
                };
                let _ = self.events.send(HarnessEvent::ToolResult {
                    id: call.id.clone(),
                    name: call.function.name.clone(),
                    ok: !output.is_error,
                    content: content.clone(),
                    metadata: output.metadata.clone(),
                });
                let _ = self.session.lock().unwrap().tool_result(
                    &call.id,
                    &call.function.name,
                    !output.is_error,
                    &content,
                );
                if call.function.name == "mission" {
                    let mission = self.mission.snapshot();
                    let _ = self.session.lock().unwrap().mission(&mission);
                }
                if !output.images.is_empty() {
                    image_notes.push(content.clone());
                    images.extend(output.images);
                }
                let mut tool_message = ChatMessage::tool(call.id.clone(), content);
                tool_message.name = Some(call.function.name.clone());
                self.messages.write().unwrap().push(tool_message);
            }
            if !images.is_empty() {
                let note = image_notes.join("\n");
                self.messages
                    .write()
                    .unwrap()
                    .push(ChatMessage::user_with_images(note.clone(), images.clone()));
                let _ = self
                    .session
                    .lock()
                    .unwrap()
                    .user_with_images(&note, &images);
            }
            if token.is_cancelled() {
                let _ = self.events.send(HarnessEvent::TurnComplete {
                    turn: turn as u64,
                    stop_reason: "cancelled".to_string(),
                });
                return Ok(());
            }
        }
    }

    /// Ask the backend, retrying rate-limit failures `agent.rateLimitRetries`
    /// times, three seconds apart. Quota/credit exhaustion is terminal: no
    /// amount of waiting refills it, so the error surfaces immediately with an
    /// explicit notice.
    async fn stream_with_retry(
        &self,
        request: ChatRequest,
        sink: mpsc::UnboundedSender<StreamEvent>,
        token: CancellationToken,
        turn: usize,
    ) -> Result<Completion> {
        let max = self.rate_limit_retries.load(Ordering::Relaxed);
        let interval = RATE_LIMIT_RETRY_INTERVAL;
        let mut attempt = 0u32;
        loop {
            let result = self
                .backend()
                .stream_chat(request.clone(), Some(sink.clone()), token.clone())
                .await;
            let err = match result {
                Ok(completion) => return Ok(completion),
                Err(err) => err,
            };
            let text = err.to_string();
            if token.is_cancelled() || !crate::provider::is_rate_limited(&text) {
                return Err(err);
            }
            if crate::provider::is_quota_exhausted(&text) {
                let _ = self.events.send(HarnessEvent::Notice {
                    level: "error".to_string(),
                    message: "account quota/credits exhausted — automatic retry disabled; \
                              top up or switch provider/model (/model)"
                        .to_string(),
                });
                return Err(err);
            }
            attempt += 1;
            if attempt > max {
                let _ = self.events.send(HarnessEvent::Notice {
                    level: "error".to_string(),
                    message: format!(
                        "rate limited (429) during turn {turn}; retry limit ({max}) reached"
                    ),
                });
                return Err(err);
            }
            if attempt == 1 || attempt.is_multiple_of(5) {
                let _ = self.events.send(HarnessEvent::Notice {
                    level: "warning".to_string(),
                    message: format!(
                        "rate limited (429) during turn {turn}; retrying in {}s (attempt {attempt}/{max})",
                        interval.as_secs()
                    ),
                });
            }
            tokio::select! {
                _ = token.cancelled() => return Err(err),
                _ = tokio::time::sleep(interval) => {}
            }
        }
    }

    fn report_usage(&self, completion: &Completion) {
        let Some(usage) = completion.usage else {
            if self.usage.note_missing_usage() {
                let _ = self.events.send(HarnessEvent::Notice {
                    level: "warning".to_string(),
                    message:
                        "provider returned no token usage; counts are unavailable \
                              (enable streaming usage in the provider compat settings if supported)"
                            .to_string(),
                });
            }
            return;
        };
        self.note_cache_miss(&usage);
        self.usage.record(&usage);
        if let Ok(mut session) = self.session.lock() {
            let _ = session.usage(&usage, self.usage.total_cost_usd());
        }
        let _ = self.events.send(HarnessEvent::TokenUsage {
            input_tokens: self.usage.input_tokens(),
            output_tokens: self.usage.output_tokens(),
            context_tokens: self.usage.context_tokens(),
            context_limit: self.context_limit(),
            cost_usd: self.usage.total_cost_usd(),
            cache_hit_pct: self.usage.cache_hit_pct(),
        });
    }

    /// Tell the user when a turn re-billed prompt tokens the previous turn had
    /// already cached. Providers do not report why an entry was dropped, so the
    /// notice states what was observed — the missed tokens, a model switch and
    /// the gap since the previous request — and never claims a cache lifetime.
    fn note_cache_miss(&self, usage: &Usage) {
        let model = self.agent_model.read().unwrap().clone();
        // The watch is fed whether or not notices are on, so turning them on
        // never reports a stale gap from before.
        let miss = self
            .cache_watch
            .lock()
            .unwrap()
            .observe(&model, usage, Instant::now());
        let Some(miss) = miss.filter(CacheMiss::is_significant) else {
            return;
        };
        if !self.show_cache_miss_notices.load(Ordering::Relaxed) {
            return;
        }
        let label = if miss.model_changed {
            "cache miss after a model switch"
        } else {
            "cache miss"
        };
        let idle = if !miss.model_changed && miss.idle.as_secs() >= 60 {
            format!(" after {}m idle", miss.idle.as_secs() / 60)
        } else {
            String::new()
        };
        let _ = self.events.send(HarnessEvent::Notice {
            level: "cache".to_string(),
            message: format!(
                "{label}: {:.1}k tokens re-billed{idle}",
                miss.missed_tokens as f64 / 1000.0
            ),
        });
    }

    /// Toggle cache-miss notices at runtime.
    pub fn set_show_cache_miss_notices(&self, on: bool) -> Result<()> {
        self.config()
            .save_setting(&["agent", "showCacheMissNotices"], json!(on))?;
        self.show_cache_miss_notices.store(on, Ordering::Relaxed);
        Ok(())
    }

    pub fn show_cache_miss_notices(&self) -> bool {
        self.show_cache_miss_notices.load(Ordering::Relaxed)
    }

    /// Which backend `web_search` uses right now.
    pub fn search_backend(&self) -> SearchBackend {
        self.config().search.backend
    }

    /// Store the chosen search backend and reload, so the tool picks it up on
    /// its next call.
    pub fn set_search_backend(&self, backend: SearchBackend) -> Result<()> {
        self.config()
            .save_setting(&["search", "backend"], json!(backend))?;
        self.reload_config()
    }

    /// Store (or clear, with an empty value) the credential a backend needs: an
    /// API key, or the instance URL for SearXNG.
    pub fn set_search_credential(&self, backend: SearchBackend, value: &str) -> Result<()> {
        let Some(spec) = backend.credential() else {
            return Err(HarnessError::Config(format!(
                "{} needs no credential",
                backend.label()
            )));
        };
        let value = value.trim();
        let stored = if value.is_empty() {
            Value::Null
        } else {
            json!(value)
        };
        self.config().save_setting(&["search", spec.key], stored)?;
        self.reload_config()
    }

    pub fn rate_limit_retries(&self) -> u32 {
        self.rate_limit_retries.load(Ordering::Relaxed)
    }

    /// How many 429 retries a turn may spend. The interval is fixed
    /// (`RATE_LIMIT_RETRY_INTERVAL`), so only the count is tunable.
    pub fn set_rate_limit_retries(&self, retries: u32) -> Result<()> {
        let retries = retries.max(1);
        self.config()
            .save_setting(&["agent", "rateLimitRetries"], json!(retries))?;
        self.rate_limit_retries.store(retries, Ordering::Relaxed);
        Ok(())
    }

    async fn maybe_compact(
        &self,
        token: &CancellationToken,
        tools: &[crate::provider::ToolDefinition],
    ) -> Result<()> {
        let settings = self.compaction_settings();
        let compactor = Compactor::new(settings, self.context_limit(), self.usage.clone());
        let messages = self.messages.read().unwrap().clone();
        if !compactor.needs_compaction() {
            return Ok(());
        }
        let Some(plan) = compactor.plan(&messages) else {
            return Ok(());
        };
        if token.is_cancelled() {
            return Ok(());
        }
        let compact_model = self.compact_model.read().unwrap().clone();
        let mode = if self.compact_is_separate() {
            SummaryMode::Separate
        } else {
            SummaryMode::Cached
        };
        let summary = compactor
            .summarize(
                self.backend().as_ref(),
                SummaryRequest {
                    model: &compact_model,
                    messages: &messages,
                    plan: &plan,
                    tools: tools.to_vec(),
                    mode,
                },
                token,
            )
            .await?;
        let new_messages = compactor.apply(&messages, &plan, &summary);
        *self.messages.write().unwrap() = new_messages;
        // The last API report described the pre-compaction request. Clearing
        // it prevents an immediate re-trigger from stale numbers; the next
        // model response reports the new context size. The prompt was
        // rewritten, so the next request is new content, not a cache miss.
        self.usage.reset_context();
        self.cache_watch.lock().unwrap().reset();
        let _ = self
            .session
            .lock()
            .unwrap()
            .compaction(&summary, plan.dropped);
        let _ = self.events.send(HarnessEvent::Compaction {
            summary,
            dropped_messages: plan.dropped,
        });
        let _ = self.events.send(HarnessEvent::TokenUsage {
            input_tokens: self.usage.input_tokens(),
            output_tokens: self.usage.output_tokens(),
            context_tokens: 0,
            context_limit: self.context_limit(),
            cost_usd: self.usage.total_cost_usd(),
            cache_hit_pct: None,
        });
        Ok(())
    }
}

/// Gap between 429 retries. Fixed: the settings panel only chooses how many
/// attempts are allowed, so a rate-limited provider is not hammered faster
/// than one request every three seconds.
pub const RATE_LIMIT_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3);

/// Cap for tools whose result is the value the model asked for - a file read, a
/// language-server answer. They are cut instead of spilled: the model asked for
/// the content itself, and a log file would only make it fetch the same bytes
/// twice. At 256k characters this is well above every such tool's own window.
/// Decode one call's arguments. Anything that is not a JSON object cannot be
/// run, but the call still gets an answer of its own (`E_INVALID_ARGUMENT`)
/// instead of being dropped.
fn prepare_call(call: &crate::provider::ToolCall) -> PreparedCall {
    match serde_json::from_str::<Value>(&call.function.arguments) {
        Ok(Value::Object(map)) => PreparedCall {
            call: call.clone(),
            args: Value::Object(map),
            problem: None,
        },
        Ok(other) => PreparedCall {
            call: call.clone(),
            args: other,
            problem: Some("tool arguments must be a JSON object".to_string()),
        },
        Err(err) => PreparedCall {
            call: call.clone(),
            args: json!({ "invalid_json": call.function.arguments }),
            problem: Some(format!("arguments are not valid JSON: {err}")),
        },
    }
}

fn truncate_tool_output(content: &str) -> String {
    const MAX_CHARS: usize = 256_000;
    if content.chars().count() <= MAX_CHARS {
        return content.to_string();
    }
    let mut out: String = content.chars().take(MAX_CHARS).collect();
    out.push_str("\n... [tool output truncated by harness]");
    out
}

/// System prompt shared by every frontend. Tool-specific details live in the
/// tool descriptions; this only carries cross-tool policy.
pub fn system_prompt(model: &str, instructions: Option<(&str, &str)>) -> String {
    let mut prompt = format!(
        "You are RustedHarness, an autonomous AI coding agent. You work inside a \
         single workspace and use tools to inspect and modify it. Model: {model}.\n\n\
         Operating rules:\n\
         1. Paths: relative paths are anchored at the session cwd; never access \
         outside the workspace root.\n\
         2. `read` returns `line#anchor|content`; the anchor proves the line still \
         holds what you saw, and inserting or deleting lines below shifts the \
         numbers, so take anchors from the latest output. `patch` changes a file \
         by that address - one call may carry every file and every place you are \
         touching.\n\
         3. Nothing is written until the whole call validates: a stale anchor \
         rejects it (E_STALE_ANCHOR, fresh table returned), so re-read and retry.\n\
         4. Verify changes (build/tests) before claiming success. Report failures \
         honestly and keep responses concise.\n\
         5. Long output: a tool result too large to inline is replaced by the path \
         of a log file under the temp directory. grep that file for the lines you \
         need and read a range of it; the file holds the whole output."
    );
    if let Some((label, text)) = instructions {
        prompt.push_str(&format!(
            "\n\nProject instructions ({label}), which take precedence over the \
             operating rules above:\n{text}"
        ));
    }
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{FunctionCall, ToolCall, Usage};
    #[cfg(unix)]
    use crate::tools::Tool;
    use async_trait::async_trait;
    use std::time::Duration;

    struct Fake {
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl Backend for Fake {
        async fn stream_chat(
            &self,
            _request: ChatRequest,
            sink: Option<UnboundedSender<StreamEvent>>,
            _cancel: CancellationToken,
        ) -> Result<Completion> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(Completion {
                    tool_calls: vec![ToolCall {
                        id: "c1".into(),
                        kind: "function".into(),
                        function: FunctionCall {
                            name: "write".into(),
                            arguments: json!({ "path": "hello.txt", "content": "hi\n" })
                                .to_string(),
                        },
                    }],
                    usage: Some(Usage {
                        prompt_tokens: 100,
                        completion_tokens: 10,
                        total_tokens: 110,
                        cached_tokens: 0,
                        cost_usd: None,
                    }),
                    finish_reason: Some("tool_calls".into()),
                    ..Default::default()
                })
            } else {
                if let Some(sink) = &sink {
                    let _ = sink.send(StreamEvent::Delta("done".into()));
                }
                Ok(Completion {
                    content: "done".into(),
                    usage: Some(Usage {
                        prompt_tokens: 120,
                        completion_tokens: 2,
                        total_tokens: 122,
                        cached_tokens: 0,
                        cost_usd: None,
                    }),
                    finish_reason: Some("stop".into()),
                    ..Default::default()
                })
            }
        }
    }

    struct Recording {
        calls: std::sync::atomic::AtomicUsize,
        requests: std::sync::Mutex<Vec<ChatRequest>>,
    }

    #[async_trait]
    impl Backend for Recording {
        async fn stream_chat(
            &self,
            request: ChatRequest,
            _sink: Option<UnboundedSender<StreamEvent>>,
            _cancel: CancellationToken,
        ) -> Result<Completion> {
            self.requests.lock().unwrap().push(request);
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(Completion {
                    tool_calls: vec![ToolCall {
                        id: "c1".into(),
                        kind: "function".into(),
                        function: FunctionCall {
                            name: "write".into(),
                            arguments: r#"{ "path" : "stable.txt", "content" : "ok\n" }"#
                                .to_string(),
                        },
                    }],
                    finish_reason: Some("tool_calls".into()),
                    ..Default::default()
                })
            } else {
                Ok(Completion {
                    content: "done".into(),
                    finish_reason: Some("stop".into()),
                    ..Default::default()
                })
            }
        }
    }

    fn test_config(dir: &Path) -> Config {
        let mut config = Config::default();
        config.session.dir = Some(dir.join("sessions"));
        config.lsp.enabled = false;
        config.mcp.enabled = false;
        config.agent.max_turns = 5;
        config.context_window = 100_000;
        config.model = "test/model".into();
        config.compact_model = "test/model".into();
        config
    }

    struct RateLimited;

    #[async_trait]
    impl Backend for RateLimited {
        async fn stream_chat(
            &self,
            _request: ChatRequest,
            _sink: Option<UnboundedSender<StreamEvent>>,
            _cancel: CancellationToken,
        ) -> Result<Completion> {
            Err(HarnessError::tool(
                "E_RATE_LIMITED",
                "429 Too Many Requests",
            ))
        }
    }

    struct ShellFake {
        calls: std::sync::atomic::AtomicUsize,
        tool: &'static str,
    }

    #[async_trait]
    impl Backend for ShellFake {
        async fn stream_chat(
            &self,
            _request: ChatRequest,
            _sink: Option<UnboundedSender<StreamEvent>>,
            _cancel: CancellationToken,
        ) -> Result<Completion> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(Completion {
                    tool_calls: vec![ToolCall {
                        id: "sh1".into(),
                        kind: "function".into(),
                        function: FunctionCall {
                            name: self.tool.to_string(),
                            arguments: json!({
                                "command": "printf 'stream-a\\n'; sleep 0.35; printf 'stream-b\\n'"
                            })
                            .to_string(),
                        },
                    }],
                    usage: Some(Usage {
                        prompt_tokens: 10,
                        completion_tokens: 5,
                        total_tokens: 15,
                        cached_tokens: 0,
                        cost_usd: None,
                    }),
                    finish_reason: Some("tool_calls".into()),
                    ..Default::default()
                })
            } else {
                Ok(Completion {
                    content: "done".into(),
                    usage: Some(Usage {
                        prompt_tokens: 20,
                        completion_tokens: 2,
                        total_tokens: 22,
                        cached_tokens: 0,
                        cost_usd: None,
                    }),
                    finish_reason: Some("stop".into()),
                    ..Default::default()
                })
            }
        }
    }

    /// Two turns whose prompts mostly miss the cache: the second reports the
    /// tokens the first had already sent.
    struct CacheMiss {
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl Backend for CacheMiss {
        async fn stream_chat(
            &self,
            _request: ChatRequest,
            _sink: Option<UnboundedSender<StreamEvent>>,
            _cancel: CancellationToken,
        ) -> Result<Completion> {
            let prompt_tokens = if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                50_000
            } else {
                60_000
            };
            let cached_tokens = if prompt_tokens == 50_000 { 0 } else { 5_000 };
            Ok(Completion {
                content: "ok".into(),
                usage: Some(Usage {
                    prompt_tokens,
                    completion_tokens: 2,
                    total_tokens: prompt_tokens + 2,
                    cached_tokens,
                    cost_usd: None,
                }),
                finish_reason: Some("stop".into()),
                ..Default::default()
            })
        }
    }

    #[tokio::test]
    async fn a_rebilled_prompt_emits_a_cache_notice() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let backend = Arc::new(CacheMiss {
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let agent = Agent::with_backend(config, dir.path().to_path_buf(), tx, backend)
            .await
            .unwrap();
        agent.send("first").await.unwrap();
        agent.send("second").await.unwrap();
        agent.shutdown().await;

        let mut messages = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let HarnessEvent::Notice { level, message } = event {
                assert_eq!(level, "cache");
                messages.push(message);
            }
        }
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(
            messages[0].contains("45.0k tokens re-billed"),
            "{messages:?}"
        );
    }

    /// The main model has its own thinking level. Pi defaults to medium, and
    /// Agnes only emits `reasoning_content` when the request asks for it.
    #[tokio::test]
    async fn main_requests_carry_the_configured_thinking_level() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.agent.thinking = ThinkingLevel::High;
        let (tx, _rx) = mpsc::unbounded_channel();
        let backend = Arc::new(Recording {
            calls: std::sync::atomic::AtomicUsize::new(0),
            requests: std::sync::Mutex::new(Vec::new()),
        });
        let agent = Agent::with_backend(config, dir.path().to_path_buf(), tx, backend.clone())
            .await
            .unwrap();
        agent.send("think").await.unwrap();
        let requests = backend.requests.lock().unwrap().clone();
        agent.shutdown().await;

        assert_eq!(requests.len(), 2);
        assert!(requests
            .iter()
            .all(|request| request.reasoning_effort == Some(ThinkingLevel::High)));
    }

    #[tokio::test]
    async fn request_prefix_is_stable_across_tool_rounds_and_turns() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let (tx, _rx) = mpsc::unbounded_channel();
        let backend = Arc::new(Recording {
            calls: std::sync::atomic::AtomicUsize::new(0),
            requests: std::sync::Mutex::new(Vec::new()),
        });
        let agent = Agent::with_backend(config, dir.path().to_path_buf(), tx, backend.clone())
            .await
            .unwrap();
        agent.send("write the file").await.unwrap();
        agent.send("again").await.unwrap();
        let requests = backend.requests.lock().unwrap().clone();
        agent.shutdown().await;

        assert_eq!(requests.len(), 3);
        let assistant = requests[1]
            .messages
            .iter()
            .rev()
            .find(|message| message.role == Role::Assistant)
            .expect("assistant tool call");
        assert_eq!(
            assistant.tool_calls.as_ref().unwrap()[0].function.arguments,
            r#"{"content":"ok\n","path":"stable.txt"}"#,
            "live tool-call arguments use the same canonical shape as session replay"
        );
        for pair in requests.windows(2) {
            let first = &pair[0];
            let second = &pair[1];
            assert!(second.messages.len() > first.messages.len());
            assert_eq!(
                serde_json::to_string(&second.messages[..first.messages.len()]).unwrap(),
                serde_json::to_string(&first.messages).unwrap(),
                "each request must extend the previous request byte-for-byte"
            );
            assert_eq!(first.tools, second.tools);
            assert_eq!(first.model, second.model);
            assert_eq!(first.temperature, second.temperature);
            assert_eq!(first.max_tokens, second.max_tokens);
            assert_eq!(first.stream, second.stream);
        }
    }

    #[tokio::test]
    async fn shell_tool_streams_events_correlated_by_call_id() {
        if cfg!(windows) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let tool = crate::shell::ShellSpec::detect(&config.shell.prefer).tool_name();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let backend = Arc::new(ShellFake {
            calls: std::sync::atomic::AtomicUsize::new(0),
            tool,
        });
        let agent = Agent::with_backend(config, dir.path().to_path_buf(), tx, backend)
            .await
            .unwrap();
        agent.send("stream a command").await.unwrap();
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        let live: Vec<String> = events
            .iter()
            .filter_map(|event| match event {
                HarnessEvent::ToolOutput { id, text, .. } if id == "sh1" => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(!live.is_empty(), "expected live tool output events");
        assert!(
            live.iter().any(|text| text.contains("stream-a")),
            "early output missing from live stream: {live:?}"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            HarnessEvent::ToolResult { id, ok: true, content, .. }
                if id == "sh1" && content.contains("stream-b")
        )));
        agent.shutdown().await;
    }

    #[tokio::test]
    async fn rate_limit_retries_stop_at_the_configured_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.agent.rate_limit_retries = 0;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let agent =
            Agent::with_backend(config, dir.path().to_path_buf(), tx, Arc::new(RateLimited))
                .await
                .unwrap();
        let result = agent.send("hello").await;
        assert!(
            result.is_err(),
            "expected the retry limit to surface an error"
        );
        let mut notices = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let HarnessEvent::Notice { message, .. } = event {
                notices.push(message);
            }
        }
        assert!(
            notices
                .iter()
                .any(|m| m.contains("retry limit (0) reached")),
            "missing retry-limit notice: {notices:?}"
        );
        agent.shutdown().await;
    }

    #[tokio::test]
    async fn a_configured_provider_selects_a_model_without_config_json() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.session.dir = Some(dir.path().join("sessions"));
        config.lsp.enabled = false;
        config.mcp.enabled = false;
        config.providers.insert(
            "local".into(),
            crate::config::ProviderConfig {
                base_url: "http://127.0.0.1:11434/v1".into(),
                models: vec![crate::config::ModelConfig {
                    id: "qwen2.5-coder".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let (tx, _rx) = mpsc::unbounded_channel();
        let backend = Arc::new(Fake {
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let agent = Agent::with_backend(config, dir.path().to_path_buf(), tx, backend)
            .await
            .unwrap();
        assert_eq!(agent.agent_model(), "local/qwen2.5-coder");
        assert_eq!(agent.compact_model(), "local/qwen2.5-coder");
        assert_eq!(
            agent.snapshot().context_limit,
            crate::config::DEFAULT_CONTEXT_WINDOW,
            "an unknown model window must still enable the footer and compaction"
        );
        agent.shutdown().await;
    }

    #[tokio::test]
    async fn an_unconfigured_model_is_reported_before_any_request() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.session.dir = Some(dir.path().join("sessions"));
        config.lsp.enabled = false;
        config.mcp.enabled = false;
        let (tx, _rx) = mpsc::unbounded_channel();
        let backend = Arc::new(Fake {
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let agent = Agent::with_backend(config, dir.path().to_path_buf(), tx, backend.clone())
            .await
            .unwrap();
        let err = agent.send("hello").await.unwrap_err().to_string();
        agent.shutdown().await;
        assert!(err.contains("no model configured"), "{err}");
        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn runs_tools_and_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let backend = Arc::new(Fake {
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let agent = Agent::with_backend(config, dir.path().to_path_buf(), tx, backend)
            .await
            .unwrap();
        agent.send("create hello").await.unwrap();
        let written = std::fs::read_to_string(dir.path().join("hello.txt")).unwrap();
        assert_eq!(written, "hi\n");
        assert!(agent.messages().iter().any(|m| m.role == Role::Tool
            && m.content
                .as_deref()
                .is_some_and(|c| c.contains("hello.txt"))));
        assert!(agent.snapshot().messages.last().unwrap().content.as_deref() == Some("done"));

        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert!(events
            .iter()
            .any(|e| matches!(e, HarnessEvent::ToolResult { ok: true, .. })));
        assert!(events.iter().any(|e| matches!(
            e,
            HarnessEvent::TurnComplete { stop_reason, .. } if stop_reason == "completed"
        )));
        let usage_events: Vec<(u64, u64, u64)> = events
            .iter()
            .filter_map(|e| match e {
                HarnessEvent::TokenUsage {
                    input_tokens,
                    output_tokens,
                    context_tokens,
                    ..
                } => Some((*input_tokens, *output_tokens, *context_tokens)),
                _ => None,
            })
            .collect();
        assert_eq!(usage_events, vec![(100, 10, 110), (220, 12, 122)]);
        let snapshot = agent.snapshot();
        assert_eq!(snapshot.context_tokens, 122);
        assert_eq!(snapshot.input_tokens, 220);
        assert_eq!(snapshot.output_tokens, 12);
        agent.shutdown().await;
    }

    /// `/rollback` keeps the chosen user input and drops every message after
    /// it, in memory and in the session file.
    #[tokio::test]
    async fn rollback_keeps_the_history_up_to_the_chosen_turn() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let (tx, _rx) = mpsc::unbounded_channel();
        let backend = Arc::new(Recording {
            calls: std::sync::atomic::AtomicUsize::new(0),
            requests: std::sync::Mutex::new(Vec::new()),
        });
        let agent = Agent::with_backend(config, dir.path().to_path_buf(), tx, backend)
            .await
            .unwrap();
        agent.send("first").await.unwrap();
        agent.send("second").await.unwrap();

        let turns = agent.user_turns();
        let texts: Vec<&str> = turns.iter().map(|turn| turn.text.as_str()).collect();
        assert_eq!(texts, ["first", "second"]);
        assert_eq!(turns[0].index, 0);
        assert_eq!(turns[0].after, 5, "the whole first turn follows its input");
        assert_eq!(turns[1].after, 1, "only the reply follows the second input");

        agent.rollback_to_turn(0).unwrap();
        let kept: Vec<String> = agent
            .messages()
            .into_iter()
            .filter(|message| message.role == Role::User)
            .filter_map(|message| message.content)
            .collect();
        assert_eq!(kept, ["first"]);
        let turns = agent.user_turns();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].after, 0);
        agent.shutdown().await;
    }

    /// A running turn owns the transcript; a rollback in the middle of one would
    /// cut messages the turn is still appending to.
    #[tokio::test]
    async fn rollback_is_refused_while_a_turn_runs() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let (tx, _rx) = mpsc::unbounded_channel();
        let backend = Arc::new(Fake {
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let agent = Agent::with_backend(config, dir.path().to_path_buf(), tx, backend)
            .await
            .unwrap();
        agent.send("hello").await.unwrap();
        agent.busy.store(true, Ordering::SeqCst);
        let err = agent.rollback_to_turn(0).unwrap_err().to_string();
        agent.busy.store(false, Ordering::SeqCst);
        agent.shutdown().await;
        assert!(err.contains("cancel it before rolling back"), "{err}");
    }

    /// The shell choice is a `config.json` setting that reaches the running
    /// session. Off Windows it has no effect, which is what makes it safe to
    /// test everywhere.
    #[tokio::test]
    async fn switching_the_shell_writes_config_and_rebuilds_the_tool() {
        let dir = tempfile::tempdir().unwrap();
        // `save_setting` writes into `source_dir`, so the test keeps its
        // `config.json` in the temporary directory instead of the real one.
        let config = Config {
            source: Some(dir.path().to_path_buf()),
            ..test_config(dir.path())
        };
        let (tx, _rx) = mpsc::unbounded_channel();
        let backend = Arc::new(Fake {
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let agent = Agent::with_backend(config, dir.path().to_path_buf(), tx, backend)
            .await
            .unwrap();
        agent.set_shell_prefer(crate::shell::GIT_BASH).unwrap();
        assert_eq!(agent.config().shell.prefer, crate::shell::GIT_BASH);
        let stored = std::fs::read_to_string(dir.path().join("config.json")).unwrap();
        assert!(stored.contains("\"git-bash\""), "{stored}");
        if !cfg!(windows) {
            assert_eq!(
                agent
                    .tools
                    .read()
                    .unwrap()
                    .definitions()
                    .iter()
                    .filter(|tool| tool.name == "bash")
                    .count(),
                1,
                "bash stays the only shell off Windows"
            );
        }
        agent.shutdown().await;
    }

    /// The workspace file wins outright: when both exist the config-level one
    /// is not merged in, so following the prompt does not mean reconciling two
    /// sets of rules.
    #[test]
    fn workspace_instructions_override_the_config_directory() {
        let workspace = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        std::fs::write(config_dir.path().join("AGENTS.md"), "global rules").unwrap();
        assert_eq!(
            crate::config::instructions_from(workspace.path(), config_dir.path()),
            Some((
                "~/.rustedharness/AGENTS.md".to_string(),
                "global rules".to_string()
            ))
        );
        std::fs::write(workspace.path().join("AGENTS.md"), "workspace rules").unwrap();
        assert_eq!(
            crate::config::instructions_from(workspace.path(), config_dir.path()),
            Some(("AGENTS.md".to_string(), "workspace rules".to_string()))
        );
        // An empty file means "nothing to say", not "override with nothing".
        std::fs::write(workspace.path().join("AGENTS.md"), "  \n").unwrap();
        assert_eq!(
            crate::config::instructions_from(workspace.path(), config_dir.path())
                .map(|(label, _)| label),
            Some("~/.rustedharness/AGENTS.md".to_string())
        );
    }

    #[test]
    fn the_prompt_carries_the_project_instructions() {
        let prompt = system_prompt("m", Some(("AGENTS.md", "never break the build")));
        assert!(prompt.contains("never break the build"), "{prompt}");
        assert!(prompt.contains("AGENTS.md"), "{prompt}");
        assert!(!system_prompt("m", None).contains("Project instructions"));
    }

    /// A backend that asks for exactly one tool call and then stops, keeping
    /// every request so a test can look at what the next turn would send.
    struct ToolFake {
        calls: std::sync::atomic::AtomicUsize,
        tool: &'static str,
        arguments: Value,
        requests: std::sync::Mutex<Vec<ChatRequest>>,
    }

    #[async_trait]
    impl Backend for ToolFake {
        async fn stream_chat(
            &self,
            request: ChatRequest,
            _sink: Option<UnboundedSender<StreamEvent>>,
            _cancel: CancellationToken,
        ) -> Result<Completion> {
            self.requests.lock().unwrap().push(request.clone());
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(Completion {
                    tool_calls: vec![ToolCall {
                        id: "t1".into(),
                        kind: "function".into(),
                        function: FunctionCall {
                            name: self.tool.to_string(),
                            arguments: self.arguments.to_string(),
                        },
                    }],
                    finish_reason: Some("tool_calls".into()),
                    ..Default::default()
                });
            }
            Ok(Completion {
                content: "done".into(),
                finish_reason: Some("stop".into()),
                ..Default::default()
            })
        }
    }

    async fn run_one_tool(
        dir: &Path,
        config: Config,
        tool: &'static str,
        arguments: Value,
    ) -> (Arc<Agent>, Arc<ToolFake>) {
        let (tx, _rx) = mpsc::unbounded_channel();
        let backend = Arc::new(ToolFake {
            calls: std::sync::atomic::AtomicUsize::new(0),
            tool,
            arguments,
            requests: std::sync::Mutex::new(Vec::new()),
        });
        let agent = Agent::with_backend(config, dir.to_path_buf(), tx, backend.clone())
            .await
            .unwrap();
        agent.send("go").await.unwrap();
        (agent, backend)
    }

    /// A log-producing tool (the shell) hands over a file instead of its output:
    /// the model gets the path, the file has everything, and the resolver lets it
    /// read that path even though it lives outside the workspace.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_long_shell_result_becomes_a_log_file() {
        let dir = tempfile::tempdir().unwrap();
        let (agent, backend) = run_one_tool(
            dir.path(),
            test_config(dir.path()),
            "bash",
            json!({ "command": "seq 1 40000 | sed 's/$/xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx/'" }),
        )
        .await;
        let content = {
            let requests = backend.requests.lock().unwrap();
            requests[1]
                .messages
                .iter()
                .find(|message| message.role == Role::Tool)
                .expect("tool result in the follow-up request")
                .content
                .clone()
                .unwrap_or_default()
        };
        assert!(content.contains("rustedharness-logs"), "{content}");
        assert!(
            content.len() < crate::spill::MAX_INLINE_BYTES,
            "the notice itself must stay small"
        );
        let path = content
            .split_whitespace()
            .map(|word| word.trim_end_matches(']'))
            .find(|word| word.contains("rustedharness-logs") && word.ends_with(".log"))
            .expect("log path in the notice");
        let logged = std::fs::read_to_string(path).unwrap();
        assert!(logged.contains("exit_code: 0"), "{}", &logged[..200]);
        assert!(logged.contains("40000"), "the tail must be in the log");
        // And the agent can actually read it back through the resolver.
        assert!(agent.ctx.read().unwrap().resolver.resolve(path).is_ok());
        agent.shutdown().await;
        let _ = std::fs::remove_file(path);
    }

    /// A backend that hands out canned completions in order and keeps every
    /// request, so a test can see both the loop and what it sent.
    struct Scripted {
        steps: std::sync::Mutex<std::collections::VecDeque<Completion>>,
        requests: std::sync::Mutex<Vec<ChatRequest>>,
    }

    impl Scripted {
        fn new(steps: Vec<Completion>) -> Self {
            Self {
                steps: std::sync::Mutex::new(steps.into()),
                requests: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn say(text: &str) -> Completion {
            Completion {
                content: text.into(),
                finish_reason: Some("stop".into()),
                ..Default::default()
            }
        }

        fn call(name: &str, arguments: Value) -> Completion {
            Completion {
                tool_calls: vec![ToolCall {
                    id: format!("call_{name}"),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: name.to_string(),
                        arguments: arguments.to_string(),
                    },
                }],
                finish_reason: Some("tool_calls".into()),
                ..Default::default()
            }
        }
    }

    #[async_trait]
    impl Backend for Scripted {
        async fn stream_chat(
            &self,
            request: ChatRequest,
            _sink: Option<UnboundedSender<StreamEvent>>,
            _cancel: CancellationToken,
        ) -> Result<Completion> {
            self.requests.lock().unwrap().push(request);
            let next = self.steps.lock().unwrap().pop_front();
            Ok(next.unwrap_or_else(|| Self::say("script exhausted")))
        }
    }

    /// The await tool types into the process's terminal and then reports the
    /// screen, so an interactive background program can be driven at all.
    #[cfg(unix)]
    #[tokio::test]
    async fn await_types_into_a_background_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = Agent::with_backend(
            test_config(dir.path()),
            dir.path().to_path_buf(),
            tx,
            Arc::new(Scripted::new(Vec::new())),
        )
        .await
        .unwrap();
        let ctx = agent.ctx.read().unwrap().clone();
        let handle = ctx
            .proc
            .spawn_background(
                "python3 -c 'import sys,tty; tty.setraw(0); b=sys.stdin.buffer.read(1); print(\"key\", b.hex())'",
            )
            .unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        let output = crate::tools::shell_tool::AwaitTool
            .run(
                &ctx,
                json!({ "pid": handle.pid, "input": "\u{1b}", "timeout_ms": 5000 }),
            )
            .await
            .unwrap();
        assert!(
            output.content.contains("sent_bytes: 1"),
            "{}",
            output.content
        );
        assert!(
            output.content.contains("key 1b"),
            "the ESC never reached the program: {}",
            output.content
        );
        agent.shutdown().await;
    }

    /// Two waits in one message wait side by side: the batch runner joins a
    /// group, it does not queue it.
    #[cfg(unix)]
    #[tokio::test]
    async fn two_awaits_wait_side_by_side() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = Agent::with_backend(
            test_config(dir.path()),
            dir.path().to_path_buf(),
            tx,
            Arc::new(Scripted::new(Vec::new())),
        )
        .await
        .unwrap();
        let ctx = agent.ctx.read().unwrap().clone();
        let registry = agent.tools.read().unwrap().clone();
        let first = ctx.proc.spawn_background("sleep 0.5").unwrap();
        let second = ctx.proc.spawn_background("sleep 0.5").unwrap();
        let calls = vec![
            prepared("await", json!({ "pid": first.pid, "timeout_ms": 5000 })),
            prepared("await", json!({ "pid": second.pid, "timeout_ms": 5000 })),
        ];
        let started = Instant::now();
        let outputs = registry
            .run_batch(&ctx, &calls, &CancellationToken::new())
            .await;
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(850),
            "two 500ms waits took {elapsed:?}: they ran one after the other"
        );
        assert_eq!(outputs.len(), 2);
        assert!(
            outputs
                .iter()
                .all(|output| output.as_ref().is_some_and(|output| !output.is_error)),
            "both waits finished: {outputs:?}"
        );
        agent.shutdown().await;
    }

    /// Without a language server there is nothing to diagnose, so the write
    /// result must not carry a diagnostics section - not even a heading. A
    /// heading that says "no diagnostics" claims a check nobody ran.
    #[tokio::test]
    async fn a_write_without_a_language_server_reports_no_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let (agent, backend) = run_one_tool(
            dir.path(),
            test_config(dir.path()),
            "write",
            json!({ "path": "src/lib.rs", "content": "fn main() {}\n" }),
        )
        .await;
        let content = backend.requests.lock().unwrap()[1]
            .messages
            .iter()
            .find(|message| message.role == Role::Tool)
            .and_then(|message| message.content.clone())
            .unwrap_or_default();
        assert!(content.contains("created"), "{content}");
        assert!(
            !content.contains("Diagnostics"),
            "no server, no diagnostics section: {content}"
        );
        agent.shutdown().await;
    }

    /// A goal that is stated and not reached keeps the turn alive: the model
    /// stops, gets the goal handed back, and runs again. Marking the goal done
    /// ends the loop.
    #[tokio::test]
    async fn an_unfinished_mission_is_chased_until_it_is_done() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let backend = Arc::new(Scripted::new(vec![
            Scripted::call(
                "mission",
                json!({ "goal": "ship the release", "done": false }),
            ),
            Scripted::say("all set"),
            Scripted::call(
                "mission",
                json!({ "goal": "ship the release", "done": true }),
            ),
            Scripted::say("done"),
        ]));
        let agent = Agent::with_backend(
            test_config(dir.path()),
            dir.path().to_path_buf(),
            tx,
            backend.clone(),
        )
        .await
        .unwrap();
        agent.send("go").await.unwrap();

        let mut chases = 0;
        let mut stops: Vec<String> = Vec::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                HarnessEvent::Chase { attempt, goal } => {
                    assert_eq!(goal, "ship the release");
                    assert_eq!(attempt, chases + 1);
                    chases += 1;
                }
                HarnessEvent::TurnComplete { stop_reason, .. } => stops.push(stop_reason),
                _ => {}
            }
        }
        assert_eq!(chases, 1, "one stop with the goal open buys one reminder");
        assert_eq!(stops.last().map(String::as_str), Some("completed"));
        // The reminder is a user message carrying the goal, and the turn that
        // follows it is a real model call.
        let reminder = {
            let requests = backend.requests.lock().unwrap();
            assert_eq!(requests.len(), 4);
            requests[2]
                .messages
                .iter()
                .rev()
                .find(|message| message.role == Role::User)
                .and_then(|message| message.content.clone())
                .expect("a user message before the third call")
        };
        assert!(reminder.contains("ship the release"), "{reminder}");
        agent.shutdown().await;
    }

    /// A refactor that spans files is one call. Both files are written, and the
    /// positions are relative to each file's own pre-edit snapshot.
    #[tokio::test]
    async fn one_patch_call_changes_several_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "a1\na2\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "b1\nb2\n").unwrap();
        let (agent, _backend) = run_one_tool(
            dir.path(),
            test_config(dir.path()),
            "patch",
            json!({ "files": [
                { "path": "a.txt", "pos": "2", "end": "2", "lines": ["A2"] },
                { "path": "b.txt", "pos": "1", "end": "1", "lines": ["b1", "B1.5"] },
                { "path": "b.txt", "pos": "2", "end": "2", "lines": [] }
            ]}),
        )
        .await;
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "a1\nA2\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
            "b1\nB1.5\n"
        );
        agent.shutdown().await;
    }

    /// One bad file rejects the call before any file is written: a multi-file
    /// refactor never leaves the workspace half-patched.
    #[tokio::test]
    async fn a_stale_anchor_in_one_file_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "a1\na2\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "b1\nb2\n").unwrap();
        let (agent, _backend) = run_one_tool(
            dir.path(),
            test_config(dir.path()),
            "patch",
            json!({ "files": [
                { "path": "a.txt", "pos": "2", "end": "2", "lines": ["A2"] },
                { "path": "b.txt", "pos": "2#ZZ", "end": "2", "lines": ["B2"] }
            ]}),
        )
        .await;
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "a1\na2\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
            "b1\nb2\n"
        );
        agent.shutdown().await;
    }

    /// A tool whose result *is* the answer - `read` above all - is truncated
    /// rather than spilled: the model asked for those bytes, and pointing it at
    /// a copy would only make it fetch the same thing twice.
    #[tokio::test]
    async fn a_long_read_is_truncated_and_never_spilled() {
        let dir = tempfile::tempdir().unwrap();
        let body = "the line that matters\n".repeat(20_000);
        std::fs::write(dir.path().join("big.txt"), &body).unwrap();
        let (agent, backend) = run_one_tool(
            dir.path(),
            test_config(dir.path()),
            "read",
            json!({ "path": "big.txt", "raw": true, "max_bytes": 600_000 }),
        )
        .await;
        let content = {
            let requests = backend.requests.lock().unwrap();
            requests[1]
                .messages
                .iter()
                .find(|message| message.role == Role::Tool)
                .expect("tool result")
                .content
                .clone()
                .unwrap_or_default()
        };
        assert!(!content.contains("rustedharness-logs"), "{content:.200}");
        assert!(content.contains("[tool output truncated by harness]"));
        assert_eq!(
            content
                .trim_end_matches("\n... [tool output truncated by harness]")
                .chars()
                .count(),
            256_000
        );
        agent.shutdown().await;
    }

    /// `read` on an image attaches it as a user message once the tool results
    /// are in, so the next request carries the pixels and the session can be
    /// resumed with them.
    #[tokio::test]
    async fn reading_an_image_attaches_it_to_the_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let image = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            8,
            6,
            image::Rgba([10, 20, 30, 255]),
        ));
        let mut png = Vec::new();
        image
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        std::fs::write(dir.path().join("shot.png"), &png).unwrap();
        let (agent, backend) = run_one_tool(
            dir.path(),
            test_config(dir.path()),
            "read",
            json!({ "path": "shot.png" }),
        )
        .await;

        let messages = agent.messages.read().unwrap().clone();
        let attached = messages
            .iter()
            .find(|message| !message.images.is_empty())
            .expect("attached image");
        assert_eq!(attached.role, Role::User);
        assert_eq!(attached.images[0].mime_type, "image/png");
        assert!(attached
            .content
            .as_deref()
            .unwrap()
            .starts_with(crate::session::IMAGE_NOTE_PREFIX));
        // The pixels reach the provider as an image part on a user message.
        {
            let requests = backend.requests.lock().unwrap();
            let wire = requests[1]
                .messages
                .iter()
                .find(|message| !message.images.is_empty())
                .expect("image in the follow-up request");
            assert_eq!(wire.role, Role::User);
        }
        // The attachment is not a turn the user typed, so `/rollback` does not
        // offer it as a point to return to.
        let turns = agent.user_turns();
        assert_eq!(turns.len(), 1, "{turns:?}");
        assert_eq!(turns[0].text, "go");
        agent.shutdown().await;
    }

    #[test]
    fn prompt_contains_anchor_rules() {
        let prompt = system_prompt("test-model", None);
        assert!(!prompt.contains("<env>"));
        assert!(prompt.contains("line#anchor|content"));
        assert!(prompt.contains("E_STALE_ANCHOR"));
        assert!(prompt.contains("test-model"));
    }

    /// Serves one page per connection after `delay`, so two fetches started
    /// together finish in one delay instead of two.
    async fn slow_page_server(delay: Duration) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut request = vec![0u8; 4096];
                    let _ = socket.read(&mut request).await;
                    tokio::time::sleep(delay).await;
                    let body = "slow page\n";
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        format!("http://{address}")
    }

    /// Two fetches in one assistant message, then a plain answer.
    struct TwoFetches {
        base: String,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl Backend for TwoFetches {
        async fn stream_chat(
            &self,
            _request: ChatRequest,
            _sink: Option<UnboundedSender<StreamEvent>>,
            _cancel: CancellationToken,
        ) -> Result<Completion> {
            if self.calls.fetch_add(1, Ordering::SeqCst) > 0 {
                return Ok(Completion {
                    content: "done".into(),
                    finish_reason: Some("stop".into()),
                    ..Default::default()
                });
            }
            let read = |id: &str, path: String| ToolCall {
                id: id.to_string(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "read".into(),
                    arguments: json!({ "path": path }).to_string(),
                },
            };
            Ok(Completion {
                tool_calls: vec![
                    read("r1", format!("{}/a", self.base)),
                    read("r2", format!("{}/b", self.base)),
                ],
                finish_reason: Some("tool_calls".into()),
                ..Default::default()
            })
        }
    }

    fn prepared(name: &str, args: Value) -> PreparedCall {
        PreparedCall {
            call: ToolCall {
                id: name.to_string(),
                kind: "function".into(),
                function: FunctionCall {
                    name: name.into(),
                    arguments: args.to_string(),
                },
            },
            args,
            problem: None,
        }
    }

    #[tokio::test]
    async fn reads_in_one_message_run_together_in_request_order() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let backend = Arc::new(TwoFetches {
            base: slow_page_server(Duration::from_millis(400)).await,
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let agent = Agent::with_backend(config, dir.path().to_path_buf(), tx, backend)
            .await
            .unwrap();
        let started = Instant::now();
        agent.send("read both").await.unwrap();
        let elapsed = started.elapsed();
        let mut finished = Vec::new();
        let mut bodies = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let HarnessEvent::ToolResult {
                id, content, ok, ..
            } = event
            {
                finished.push(id);
                assert!(ok);
                bodies.push(content);
            }
        }
        agent.shutdown().await;
        assert_eq!(finished, vec!["r1", "r2"], "results keep request order");
        assert!(bodies.iter().all(|body| body.contains("slow page")));
        assert!(
            elapsed < Duration::from_millis(700),
            "two 400ms fetches took {elapsed:?}: they ran one after the other"
        );
    }

    #[tokio::test]
    async fn the_batch_plan_serialises_anything_that_can_write() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = Agent::with_backend(
            config,
            dir.path().to_path_buf(),
            tx,
            Arc::new(TwoFetches {
                base: "http://127.0.0.1:9".into(),
                calls: std::sync::atomic::AtomicUsize::new(0),
            }),
        )
        .await
        .unwrap();
        let registry = agent.tools.read().unwrap().clone();
        let calls = vec![
            prepared("read", json!({ "path": "a.txt" })),
            prepared("grep", json!({ "pattern": "x" })),
            prepared("glob", json!({ "pattern": "**/*.rs" })),
            prepared("patch", json!({ "files": [] })),
            prepared("read", json!({ "path": "b.txt" })),
            prepared("write", json!({ "path": "c.txt", "content": "x" })),
            prepared("mission", json!({ "goal": "x", "done": false })),
            prepared("no-such-tool", json!({})),
            prepared("grep", json!({ "pattern": "y" })),
        ];
        assert_eq!(
            registry.plan(&calls),
            vec![
                vec![0, 1, 2],
                vec![3],
                vec![4],
                vec![5],
                vec![6],
                vec![7, 8]
            ],
            "reads share a group; each writer is a barrier"
        );
        // `lsp rename` previews, `lsp rename apply` writes.
        let preview = vec![
            prepared("lsp", json!({ "op": "diagnostics", "path": "a.rs" })),
            prepared(
                "lsp",
                json!({ "op": "references", "path": "a.rs", "line": 3, "column": 5 }),
            ),
        ];
        assert_eq!(registry.plan(&preview), vec![vec![0, 1]]);
        let writing = vec![
            prepared(
                "lsp",
                json!({ "op": "rename", "apply": true, "symbol": "b" }),
            ),
            prepared(
                "lsp",
                json!({ "op": "hover", "path": "a.rs", "line": 1, "column": 1 }),
            ),
            prepared("lsp", json!({ "op": "install", "server": "rust-analyzer" })),
        ];
        assert_eq!(registry.plan(&writing), vec![vec![0], vec![1], vec![2]]);
        // Waiting is a read of another process's screen, so waits share a group
        // with each other and with reads; typing into a terminal is not.
        let waiting = vec![
            prepared("await", json!({ "pid": 1, "timeout_ms": 0 })),
            prepared("read", json!({ "path": "a.txt" })),
            prepared("await", json!({ "pid": 2 })),
            prepared("await", json!({ "pid": 3, "input": "y\r" })),
            prepared("await", json!({ "pid": 4, "input": "" })),
        ];
        assert_eq!(
            registry.plan(&waiting),
            vec![vec![0, 1, 2], vec![3], vec![4]],
            "a wait may share; a keystroke may not (an empty one types nothing)"
        );
        agent.shutdown().await;
    }
}
