use async_trait::async_trait;
use base64::Engine as _;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::Result;
use crate::tools::{parse_args, schema_of, Tool, ToolContext, ToolOutput};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShellArgs {
    pub command: String,
    pub run_in_background: Option<bool>,
    /// Foreground timeout in ms (default 30000).
    pub timeout_ms: Option<u64>,
    /// "text" (default) or "raw" (base64 pty bytes).
    pub capture: Option<String>,
}

pub struct ShellTool {
    spec: crate::shell::ShellSpec,
}

impl ShellTool {
    pub fn new(spec: crate::shell::ShellSpec) -> Self {
        Self { spec }
    }
}

#[async_trait]
impl Tool for ShellTool {
    fn name(&self) -> &str {
        self.spec.tool_name()
    }

    fn description(&self) -> String {
        self.spec.description()
    }

    fn schema(&self) -> Value {
        schema_of::<ShellArgs>()
    }

    /// A build log is a log: it belongs in a file the model can grep, not in
    /// the conversation.
    fn spills_long_output(&self) -> bool {
        true
    }

    async fn run(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput> {
        let args: ShellArgs = parse_args(args)?;
        if args.command.trim().is_empty() {
            return Err(crate::error::HarnessError::tool(
                "E_INVALID_ARGUMENT",
                "command must not be empty",
            ));
        }
        if args.run_in_background.unwrap_or(false) {
            let handle = ctx.proc.spawn_background(&args.command)?;
            let body = format!(
                "started in background\npid: {}\nstatus: {}\ncommand: {}\n\
                 Use await(pid={}) to wait or snapshot its final screen.",
                handle.pid, handle.status, handle.command, handle.pid
            );
            return Ok(ToolOutput::ok(body).with_metadata(json!({
                "pid": handle.pid,
                "status": handle.status,
                "background": true,
            })));
        }
        let live = |screen: &str| ctx.emit_tool_output(screen.to_string());
        let outcome = ctx
            .proc
            .run_foreground_with(&args.command, args.timeout_ms, Some(&live))
            .await?;
        let mut body = format!(
            "exit_code: {}\nstatus: {}\nelapsed_ms: {}\n--- output ---\n{}",
            outcome
                .exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "null".into()),
            outcome.status,
            outcome.elapsed_ms,
            if outcome.output.is_empty() {
                "(no output)"
            } else {
                &outcome.output
            }
        );
        if outcome.truncated {
            body.push_str("\n[output truncated by shell.max_output_bytes]");
        }
        body.push_str(&format!(
            "\n--- stats ---\nraw_bytes={} screen_lines={} ansi_sequences={} inline_rewrites={}",
            outcome.stats.raw_bytes,
            outcome.stats.screen_lines,
            outcome.stats.ansi_sequences,
            outcome.stats.inline_rewrites
        ));
        let mut metadata = json!({
            "pid": outcome.pid,
            "status": outcome.status,
            "exit_code": outcome.exit_code,
            "elapsed_ms": outcome.elapsed_ms,
            "truncated": outcome.truncated,
            "stats": outcome.stats,
        });
        if args.capture.as_deref() == Some("raw") {
            if let Some(raw) = ctx.proc.raw_bytes(outcome.pid) {
                metadata["raw_base64"] =
                    json!(base64::engine::general_purpose::STANDARD.encode(&raw));
                body.push_str("\n[raw bytes attached in metadata.raw_base64]");
            }
        }
        Ok(ToolOutput::ok(body).with_metadata(metadata))
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AwaitArgs {
    pub pid: u32,
    pub timeout_ms: Option<u64>,
    /// Keystrokes written into the pty before waiting, byte for byte: \r Enter,
    /// \u001b Esc, \u0003 Ctrl-C, \t Tab, \u001b[A arrow up.
    pub input: Option<String>,
}

pub struct AwaitTool;

#[async_trait]
impl Tool for AwaitTool {
    fn name(&self) -> &str {
        "await"
    }

    fn description(&self) -> String {
        "Wait for a background process from the shell tool; type into its terminal with \
         `input` when it is interactive. Returns the sanitized screen and stats. On \
         timeout the process stays alive with status \"running\"; timeout_ms 0 snapshots \
         without waiting."
            .to_string()
    }

    fn schema(&self) -> Value {
        schema_of::<AwaitArgs>()
    }

    /// Waiting is a read of another process's screen, so two waits belong in
    /// the same batch; typing into a terminal is not, because the process on
    /// the other end may react by changing the workspace. `None` and `Some` are
    /// decided per call here, so a message that types into one shell is split
    /// even when it also waits on another. An empty `input` types nothing, so
    /// it is a wait like any other.
    fn concurrent(&self, args: &Value) -> bool {
        match serde_json::from_value::<AwaitArgs>(args.clone()) {
            Ok(args) => args.input.as_deref().unwrap_or("").is_empty(),
            Err(_) => false,
        }
    }

    fn spills_long_output(&self) -> bool {
        true
    }

    async fn run(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput> {
        let args: AwaitArgs = parse_args(args)?;
        let sent = match args.input.as_deref() {
            Some(input) => {
                ctx.proc.send(args.pid, input.as_bytes())?;
                // Typing is half a round trip. Give the terminal the moment it
                // needs to echo the keys and the program the moment to react,
                // or a snapshot taken right after the write shows the screen
                // from before them.
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                input.len()
            }
            None => 0,
        };
        let outcome = ctx.proc.await_process(args.pid, args.timeout_ms).await?;
        let typed = if args.input.is_some() {
            format!("sent_bytes: {sent}\n")
        } else {
            String::new()
        };
        let body = format!(
            "pid: {}\nstatus: {}\nexit_code: {}\nelapsed_ms: {}\n{typed}--- output ---\n{}",
            outcome.pid,
            outcome.status,
            outcome
                .exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "null".into()),
            outcome.elapsed_ms,
            if outcome.output.is_empty() {
                "(no output yet)"
            } else {
                &outcome.output
            }
        );
        Ok(ToolOutput::ok(body).with_metadata(json!({
            "pid": outcome.pid,
            "status": outcome.status,
            "exit_code": outcome.exit_code,
            "elapsed_ms": outcome.elapsed_ms,
            "sent_bytes": sent,
            "stats": outcome.stats,
        })))
    }
}

#[cfg(test)]
mod batch {
    use super::*;
    use serde_json::json;

    /// Waiting is a read of another process's screen, so it may share a batch;
    /// typing into one may change the workspace, so it may not. The schema only
    /// requires `pid`, so this classification has to survive arguments that
    /// leave the optional fields out - and `input: ""` types nothing, which
    /// makes it a wait like any other.
    #[test]
    fn waiting_shares_a_batch_and_typing_does_not() {
        let tool = AwaitTool;
        assert!(tool.concurrent(&json!({ "pid": 7 })));
        assert!(tool.concurrent(&json!({ "pid": 7, "timeout_ms": 0 })));
        assert!(tool.concurrent(&json!({ "pid": 7, "input": "" })));
        assert!(!tool.concurrent(&json!({ "pid": 7, "input": "y\r" })));
        assert!(!tool.concurrent(&json!({ "nonsense": true })));
    }
}
