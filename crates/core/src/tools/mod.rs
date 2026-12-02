//! Tool registry, shared context and built-in tools.

pub mod fs_tools;
pub mod lsp_tool;
pub mod mission;
pub mod patch;
pub mod search;
pub mod shell_tool;
pub mod web_tool;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::error::{HarnessError, Result};
use crate::intel::CodeIndex;
use crate::lsp::LspHub;
use crate::mcp::McpManager;
use crate::paths::WorkspacePathResolver;
use crate::proc::ProcRegistry;
use crate::protocol::HarnessEvent;
use crate::provider::{Backend, ToolDefinition};
use crate::web::WebTools;

use self::mission::MissionStore;

#[derive(Debug, Clone, Default)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
    pub metadata: Option<Value>,
    /// Images the tool wants the model to see. They travel as a user message
    /// after the batch of tool results: providers only accept images from the
    /// user role, and a tool message inside a batch cannot be followed by one.
    pub images: Vec<crate::provider::ImagePart>,
}

impl ToolOutput {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            ..Default::default()
        }
    }

    pub fn with_metadata(mut self, metadata: Value) -> Self {
        self.metadata = Some(metadata);
        self
    }

    pub fn with_images(mut self, images: Vec<crate::provider::ImagePart>) -> Self {
        self.images = images;
        self
    }
}

#[derive(Default)]
pub struct NoopTracker {
    entries: Mutex<std::collections::HashMap<String, (String, u32)>>,
}

impl NoopTracker {
    /// Record an identical no-op patch; returns the consecutive count.
    pub fn record(&self, key: &str, fingerprint: &str) -> u32 {
        let mut map = self.entries.lock().unwrap();
        let entry = map
            .entry(key.to_string())
            .or_insert_with(|| (String::new(), 0));
        if entry.0 == fingerprint {
            entry.1 += 1;
        } else {
            entry.0 = fingerprint.to_string();
            entry.1 = 1;
        }
        entry.1
    }

    pub fn reset(&self, key: &str) {
        self.entries.lock().unwrap().remove(key);
    }
}

/// Everything a tool may touch. Path access must go through `resolver` (R1–R4).
#[derive(Clone)]
pub struct ToolContext {
    pub cwd: PathBuf,
    pub resolver: Arc<WorkspacePathResolver>,
    pub config: Arc<Config>,
    pub proc: Arc<ProcRegistry>,
    pub mission: Arc<MissionStore>,
    pub lsp: Arc<LspHub>,
    pub index: Arc<CodeIndex>,
    pub web: Arc<WebTools>,
    pub mcp: Arc<McpManager>,
    pub provider: Arc<dyn Backend>,
    pub compact_model: String,
    pub events: Option<UnboundedSender<HarnessEvent>>,
    pub session_id: String,
    pub noop: Arc<NoopTracker>,
    pub cancel: CancellationToken,
    /// Tool-call id for the invocation currently executing. Set by the agent
    /// before dispatch so long-running tools can stream output to the exact
    /// card in every frontend.
    pub call_id: Option<String>,
    pub tool_name: Option<String>,
}

impl ToolContext {
    pub fn emit(&self, event: HarnessEvent) {
        if let Some(events) = &self.events {
            let _ = events.send(event);
        }
    }

    /// Clone this context for one tool invocation so streaming output can be
    /// correlated with the `tool_call` event.
    pub fn for_call(&self, id: &str, name: &str) -> Self {
        let mut ctx = self.clone();
        ctx.call_id = Some(id.to_string());
        ctx.tool_name = Some(name.to_string());
        ctx
    }

    /// Stream a live screen update for the current tool call. No-op outside a
    /// correlated invocation.
    pub fn emit_tool_output(&self, text: impl Into<String>) {
        let (Some(id), Some(name)) = (&self.call_id, &self.tool_name) else {
            return;
        };
        self.emit(HarnessEvent::ToolOutput {
            id: id.clone(),
            name: name.clone(),
            text: text.into(),
        });
    }

    pub fn rel(&self, path: &std::path::Path) -> String {
        self.resolver.display_rel(path)
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> String;
    fn schema(&self) -> Value;

    /// Whether a long result is a log to be searched rather than the value the
    /// model asked for. Those are written to a file the model can grep; every
    /// other tool's output is truncated instead, because a truncated answer is
    /// still an answer while a truncated file read is not.
    fn spills_long_output(&self) -> bool {
        false
    }

    /// Whether this call may run beside its neighbour in the same batch. Only
    /// reads qualify: a tool that can change the workspace is a barrier, so
    /// every call still observes the effect of every call before it. Args are
    /// inspected because `lsp rename` previews but `lsp rename apply` writes.
    fn concurrent(&self, _args: &Value) -> bool {
        false
    }

    async fn run(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput>;
}

/// One tool call from an assistant message, its arguments already decoded and
/// classified, ready to run.
pub struct PreparedCall {
    pub call: crate::provider::ToolCall,
    /// The object the tool will receive, or the raw arguments when they were
    /// not an object at all (kept for the event stream).
    pub args: Value,
    /// Set when the arguments are unusable; the call is answered without
    /// running anything.
    pub problem: Option<String>,
}

#[derive(Clone)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
    deny: Vec<String>,
}

impl ToolRegistry {
    /// Build the built-in catalog. Platform-specific shell tool naming is
    /// decided here, never at call sites.
    pub fn builtin(ctx: &ToolContext) -> Self {
        let mut tools: BTreeMap<String, Arc<dyn Tool>> = BTreeMap::new();
        let mut insert = |tool: Arc<dyn Tool>| {
            tools.insert(tool.name().to_string(), tool);
        };
        insert(Arc::new(fs_tools::ReadTool));
        insert(Arc::new(fs_tools::WriteTool));
        insert(Arc::new(patch::PatchTool));
        insert(Arc::new(search::GrepTool));
        insert(Arc::new(search::GlobTool));
        insert(Arc::new(shell_tool::ShellTool::new(
            ctx.proc.spec().clone(),
        )));
        insert(Arc::new(shell_tool::AwaitTool));
        insert(Arc::new(lsp_tool::LspTool::new(ctx.cwd.clone())));
        insert(Arc::new(web_tool::WebSearchTool));
        insert(Arc::new(mission::MissionTool));
        // MCP tools are injected as `mcp__server__tool`; a built-in with the
        // same (sanitised) name always wins.
        for tool in ctx.mcp.tools() {
            let name = tool.name().to_string();
            tools.entry(name).or_insert(tool);
        }
        Self {
            tools,
            deny: ctx.config.deny_tools.clone(),
        }
    }

    pub fn names(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn spills_long_output(&self, name: &str) -> bool {
        self.get(name).is_some_and(|tool| tool.spills_long_output())
    }

    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.tools
            .values()
            .filter(|t| !self.deny.iter().any(|d| d == t.name()))
            .map(|t| ToolDefinition {
                name: t.name().to_string(),
                description: t.description(),
                parameters: t.schema(),
            })
            .collect()
    }

    /// Run a batch of calls from one assistant message.
    ///
    /// Consecutive calls that are safe to run beside each other share a
    /// concurrent group; anything that can change the workspace runs alone and
    /// splits the batch, so the batch's effects happen in the order the model
    /// wrote them. The returned vector is aligned with `calls`; `None` means the
    /// call was not started because the turn was cancelled.
    pub async fn run_batch(
        &self,
        ctx: &ToolContext,
        calls: &[PreparedCall],
        token: &CancellationToken,
    ) -> Vec<Option<ToolOutput>> {
        let mut out: Vec<Option<ToolOutput>> = calls.iter().map(|_| None).collect();
        for group in self.plan(calls) {
            if token.is_cancelled() {
                break;
            }
            let runs = group
                .iter()
                .map(|&index| self.run_prepared(ctx, &calls[index]));
            for (&index, output) in group.iter().zip(futures_util::future::join_all(runs).await) {
                out[index] = Some(output);
            }
        }
        out
    }

    /// Which calls may run in the same group, in request order. A call that can
    /// write is always alone, so it splits the batch: every call still sees the
    /// effect of every call the model wrote before it.
    pub fn plan(&self, calls: &[PreparedCall]) -> Vec<Vec<usize>> {
        let mut plan = Vec::new();
        let mut at = 0;
        while at < calls.len() {
            let mut group = vec![at];
            if self.can_share(&calls[at]) {
                while at + group.len() < calls.len() && self.can_share(&calls[at + group.len()]) {
                    group.push(at + group.len());
                }
            }
            at += group.len();
            plan.push(group);
        }
        plan
    }

    /// Unusable arguments and unknown tools run in the cheap group: they only
    /// produce an error and touch nothing.
    fn can_share(&self, call: &PreparedCall) -> bool {
        if call.problem.is_some() {
            return true;
        }
        match self.get(&call.call.function.name) {
            Some(tool) => tool.concurrent(&call.args),
            None => true,
        }
    }

    async fn run_prepared(&self, ctx: &ToolContext, call: &PreparedCall) -> ToolOutput {
        if let Some(problem) = &call.problem {
            return ToolOutput {
                content: HarnessError::tool("E_INVALID_ARGUMENT", problem.clone()).to_model_json(),
                is_error: true,
                ..Default::default()
            };
        }
        let call_ctx = ctx.for_call(&call.call.id, &call.call.function.name);
        self.run(&call.call.function.name, &call_ctx, call.args.clone())
            .await
    }

    pub async fn run(&self, name: &str, ctx: &ToolContext, args: Value) -> ToolOutput {
        if self.deny.iter().any(|d| d == name) {
            return ToolOutput {
                content: HarnessError::tool("E_TOOL_DENIED", format!("tool `{name}` is denied"))
                    .to_model_json(),
                is_error: true,
                ..Default::default()
            };
        }
        let Some(tool) = self.get(name) else {
            return ToolOutput {
                content: HarnessError::tool(
                    "E_UNKNOWN_TOOL",
                    format!(
                        "unknown tool `{name}`; available: {}",
                        self.names().join(", ")
                    ),
                )
                .to_model_json(),
                is_error: true,
                ..Default::default()
            };
        };
        match tool.run(ctx, args).await {
            Ok(output) => output,
            Err(err) => ToolOutput {
                content: err.to_model_json(),
                is_error: true,
                metadata: Some(serde_json::json!({ "code": err.code() })),
                images: Vec::new(),
            },
        }
    }
}

/// Invalidate the name index for a written file and append LSP diagnostics to
/// the tool result. Returns the diagnostics text for use in `metadata`.
///
/// Nothing is appended when no server is involved: a heading with no
/// diagnostics behind it reads as "this file was checked and is clean", which
/// is a claim the harness cannot make without a language server.
pub async fn append_diagnostics(
    ctx: &ToolContext,
    path: &std::path::Path,
    content: &mut String,
) -> Value {
    ctx.index.invalidate(path);
    match ctx
        .lsp
        .diagnostics_for(path, ctx.config.edit.diagnostics_timeout_ms)
        .await
    {
        crate::lsp::Diagnostics::Unavailable => Value::Null,
        crate::lsp::Diagnostics::Clean => {
            content.push_str("\n--- Diagnostics ---\nno diagnostics");
            Value::Null
        }
        crate::lsp::Diagnostics::Errors(text) => {
            content.push_str("\n--- Diagnostics ---\n");
            content.push_str(&text);
            Value::String(text)
        }
    }
}

/// Convert a schemars schema into the JSON Schema accepted by function tools.
/// JSON schema a model reads, not a validator's. `$defs`/`$ref` is resolved
/// here: a provider hands the parameters to a language model, which has to
/// write one argument object, and OpenAI's strict tool mode rejects `$ref`
/// outright.
pub fn schema_of<T: schemars::JsonSchema>() -> Value {
    let mut schema = serde_json::to_value(schemars::schema_for!(T)).unwrap_or(Value::Null);
    inline_refs(&mut schema);
    if let Some(object) = schema.as_object_mut() {
        object.remove("$schema");
        object.remove("title");
        object.insert("additionalProperties".into(), Value::Bool(false));
    }
    strip_validation_noise(&mut schema);
    schema
}

/// Drop the keywords a validator needs and a model does not: numeric bounds and
/// formats, `default: null`, and the `["string","null"]` union an `Option`
/// produces. They cost tokens on every call, and a grammar built from them only
/// gains the ability to emit `null` - which no model does and no tool wants.
fn strip_validation_noise(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for key in [
                "format",
                "minimum",
                "maximum",
                "exclusiveMinimum",
                "default",
            ] {
                map.remove(key);
            }
            if let Some(Value::Array(types)) = map.get_mut("type") {
                types.retain(|kind| kind.as_str() != Some("null"));
                if types.len() == 1 {
                    if let Some(single) = types.first().cloned() {
                        map.insert("type".into(), single);
                    }
                }
            }
            // `Option<Enum>` arrives as `anyOf: [enum, {"type":"null"}]`. The
            // null branch grants the grammar a free "no answer" path and costs
            // tokens, so keep only the real shape and let the field be absent.
            let collapsed = {
                let mut found = None;
                for combinator in ["anyOf", "oneOf"] {
                    if let Some(Value::Array(branches)) = map.get_mut(combinator) {
                        branches.retain(|b| b.get("type").and_then(Value::as_str) != Some("null"));
                        if branches.len() == 1 {
                            found = Some((combinator, branches[0].clone()));
                        }
                    }
                }
                found
            };
            if let Some((combinator, Value::Object(inner))) = collapsed {
                map.remove(combinator);
                for (key, value) in inner {
                    map.entry(key).or_insert(value);
                }
            }
            for child in map.values_mut() {
                strip_validation_noise(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                strip_validation_noise(item);
            }
        }
        _ => {}
    }
}

fn inline_refs(schema: &mut Value) {
    let defs = schema.get("$defs").cloned().unwrap_or(Value::Null);
    resolve(schema, &defs);
    if let Some(object) = schema.as_object_mut() {
        object.remove("$defs");
    }
}

/// Replace every `{"$ref": "#/$defs/Name"}` with the definition itself.
/// `depth` stops a self-referential schema from looping forever.
fn resolve(value: &mut Value, defs: &Value) {
    fn walk(value: &mut Value, defs: &Value, depth: usize) {
        if depth > 12 {
            return;
        }
        if let Some(name) = value
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|reference| reference.rsplit('/').next())
            .map(str::to_string)
        {
            if let Some(target) = defs.get(&name) {
                *value = target.clone();
                walk(value, defs, depth + 1);
                return;
            }
        }
        match value {
            Value::Object(map) => {
                for child in map.values_mut() {
                    walk(child, defs, depth + 1);
                }
            }
            Value::Array(items) => {
                for child in items {
                    walk(child, defs, depth + 1);
                }
            }
            _ => {}
        }
    }
    walk(value, defs, 0);
}

pub fn parse_args<T: serde::de::DeserializeOwned + schemars::JsonSchema>(args: Value) -> Result<T> {
    serde_json::from_value(args).map_err(|e| {
        HarnessError::tool(
            "E_INVALID_ARGUMENT",
            format!("invalid arguments: {e} (schema: {})", schema_of::<T>()),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn noop_tracker_counts_consecutive_identical_patches() {
        let t = NoopTracker::default();
        assert_eq!(t.record("f", "a"), 1);
        assert_eq!(t.record("f", "a"), 2);
        assert_eq!(t.record("f", "a"), 3);
        assert_eq!(t.record("f", "b"), 1);
        t.reset("f");
        assert_eq!(t.record("f", "b"), 1);
    }

    /// Providers receive the schema as the model's instructions, and OpenAI's
    /// strict tool mode rejects `$ref` outright: the definitions are inlined.
    #[test]
    fn schema_definitions_are_inlined() {
        let schema = crate::tools::patch::PatchTool.schema();
        assert!(!schema.to_string().contains("$defs"));
        assert!(!schema.to_string().contains("$ref"));
        // The nesting has to survive inlining, not disappear.
        let item = schema
            .pointer("/properties/files/items")
            .expect("files[] items are still described");
        assert_eq!(item["type"], "object");
        // Every field the model must fill has a type and is required: a
        // partially filled change is always a bug, never a default.
        assert_eq!(item["required"], json!(["path", "pos", "end", "lines"]));
        for field in ["path", "pos", "end"] {
            assert_eq!(item["properties"][field]["type"], "string", "{field}");
        }
        assert_eq!(item["properties"]["lines"]["type"], "array");
        assert_eq!(item["properties"]["lines"]["items"]["type"], "string");
    }

    /// The two arguments a model has to fill in for the newest tools, checked
    /// as the schema a model reads: types, required lists, and the wording
    /// that tells it how to write special keys.
    #[test]
    fn the_mission_and_await_schemas_say_what_they_take() {
        let mission = crate::tools::mission::MissionTool.schema();
        assert_eq!(
            mission["required"],
            json!(["goal", "done"]),
            "a mission is the goal and whether it is reached"
        );
        assert_eq!(mission["properties"]["goal"]["type"], "string");
        assert_eq!(mission["properties"]["done"]["type"], "boolean");

        let schema = crate::tools::shell_tool::AwaitTool.schema();
        assert_eq!(schema["required"], json!(["pid"]));
        assert_eq!(schema["properties"]["pid"]["type"], "integer");
        assert_eq!(schema["properties"]["input"]["type"], "string");
        let help = schema["properties"]["input"]["description"]
            .as_str()
            .expect("the input field explains the escapes");
        assert!(help.contains("\\r"), "{help}");
        assert!(help.contains("u001b"), "{help}");
    }

    #[test]
    fn schema_has_no_meta_noise() {
        #[derive(schemars::JsonSchema)]
        struct Args {
            #[allow(dead_code)] // read through the generated schema
            path: String,
        }
        let schema = schema_of::<Args>();
        assert!(schema.get("$schema").is_none());
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["properties"]["path"]["type"], "string");
    }

    /// Numeric bounds, formats and `default: null` are for validators. A model
    /// that saw `"type": ["integer", "null"]` could legally answer `null`, and
    /// every call pays for the tokens.
    #[test]
    fn schema_keeps_only_what_a_model_needs() {
        #[derive(schemars::JsonSchema)]
        struct Args {
            /// How many.
            #[allow(dead_code)] // read through the generated schema
            limit: Option<usize>,
            #[allow(dead_code)]
            raw: Option<bool>,
            #[allow(dead_code)]
            mode: Option<Mode>,
        }
        #[derive(schemars::JsonSchema)]
        #[serde(rename_all = "snake_case")]
        #[allow(dead_code)] // read through the generated schema
        enum Mode {
            Fast,
            Slow,
        }
        let schema = schema_of::<Args>();
        assert_eq!(schema["properties"]["limit"]["type"], "integer");
        assert_eq!(schema["properties"]["raw"]["type"], "boolean");
        assert_eq!(schema["properties"]["limit"]["description"], "How many.");
        for property in schema["properties"].as_object().unwrap().values() {
            for key in ["format", "minimum", "maximum", "default", "anyOf", "oneOf"] {
                assert!(property.get(key).is_none(), "{key} in {property}");
            }
        }
        // `Option<Mode>` must arrive as the bare enum: a null branch would give a
        // grammar-constrained decoder a free "no answer" path.
        assert_eq!(schema["properties"]["mode"]["enum"][0], "fast");
        assert!(schema["properties"]["mode"]["oneOf"].is_null());
    }
}
