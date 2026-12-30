#![cfg(unix)]

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use app_test_support::MockResponsesConfig;
use app_test_support::create_command_execution_sse_response;
use app_test_support::create_final_assistant_message_sse_response;
use codex_app_server_protocol::CommandExecutionSource;
use codex_app_server_protocol::CommandExecutionStatus;
use codex_app_server_protocol::ItemCompletedNotification;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::ThreadShellCommandParams;
use codex_app_server_protocol::TurnClientEnvironment;
use core_test_support::responses;
use futures::SinkExt;
use futures::StreamExt;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncReadExt;
use tokio::io::BufReader;
use tokio::net::UnixStream;
use tokio::process::Child;
use tokio::process::Command;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::client_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use wiremock::Mock;
use wiremock::MockGuard;
use wiremock::MockServer;
use wiremock::Respond;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

#[derive(Clone)]
struct TurnPromptDispatchResponder {
    commands_by_tag: Arc<HashMap<String, String>>,
}

impl TurnPromptDispatchResponder {
    fn new(commands: Vec<(&str, String)>) -> Self {
        Self {
            commands_by_tag: Arc::new(
                commands
                    .into_iter()
                    .map(|(tag, cmd)| (tag.to_string(), cmd))
                    .collect(),
            ),
        }
    }

    fn extract_message_text(item: &Value) -> String {
        let mut text = String::new();
        if let Some(content) = item.get("content").and_then(Value::as_array) {
            for part in content {
                if let Some(part_text) = part.get("text").and_then(Value::as_str) {
                    text.push_str(part_text);
                }
            }
        }
        text
    }

    fn detect_turn_tag(&self, text: &str) -> Option<&str> {
        if text.contains("no-tool-turn") {
            return Some("no-tool-turn");
        }
        self.commands_by_tag
            .keys()
            .find(|tag| text.contains(tag.as_str()))
            .map(String::as_str)
    }
}

impl Respond for TurnPromptDispatchResponder {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let body: Value = request
            .body_json()
            .expect("POST /v1/responses request body should be valid JSON");
        let input = body
            .get("input")
            .and_then(Value::as_array)
            .expect("request body should contain input array");

        let mut last_prompt: Option<(usize, &str)> = None;
        for (idx, item) in input.iter().enumerate() {
            if item.get("type").and_then(Value::as_str) == Some("message")
                && item.get("role").and_then(Value::as_str) == Some("user")
            {
                let text = Self::extract_message_text(item);
                if let Some(tag) = self.detect_turn_tag(&text) {
                    last_prompt = Some((idx, tag));
                }
            }
        }

        let (prompt_idx, tag) = last_prompt.expect("request should contain a known turn tag");
        let has_tool_output_for_turn = input[prompt_idx + 1..]
            .iter()
            .any(|item| item.get("type").and_then(Value::as_str) == Some("function_call_output"));

        let sse = if has_tool_output_for_turn {
            create_final_assistant_message_sse_response("done")
                .expect("final assistant response should serialize")
        } else if tag == "no-tool-turn" {
            create_final_assistant_message_sse_response("done-no-tool")
                .expect("final assistant response should serialize")
        } else {
            let cmd = self
                .commands_by_tag
                .get(tag)
                .unwrap_or_else(|| panic!("missing command for tag {tag}"));
            let call_id = format!("call-{tag}");
            create_command_execution_sse_response(
                vec!["/bin/sh".to_string(), "-c".to_string(), cmd.clone()],
                None,
                Some(15_000),
                &call_id,
            )
            .expect("command execution response should serialize")
        };

        responses::sse_response(sse)
    }
}

struct DaemonEnvFixture {
    server_home: TempDir,
    socket_path: PathBuf,
    endpoint: String,
    codex: PathBuf,
    child: Option<Child>,
    stderr_task: Option<JoinHandle<Result<String>>>,
    _requests: MockGuard,
    _model: MockServer,
}

impl DaemonEnvFixture {
    async fn start(
        shell_policy_toml: &str,
        daemon_env_overrides: &[(&str, Option<&str>)],
        commands: Vec<(&str, String)>,
    ) -> Result<Self> {
        let server_home = tempfile::tempdir_in("/tmp")?;
        let codex = codex_utils_cargo_bin::cargo_bin("codex")?;
        let model = responses::start_mock_server().await;
        let requests = Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(TurnPromptDispatchResponder::new(commands))
            .mount_as_scoped(&model)
            .await;

        MockResponsesConfig::new(&model.uri())
            .with_sandbox_mode("danger-full-access")
            .with_root_config("features.plugins = false\nanalytics.enabled = false")
            .with_extra_config(shell_policy_toml)
            .write(server_home.path())?;

        let mut cmd = Command::new(&codex);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .current_dir(server_home.path())
            .env("CODEX_HOME", server_home.path())
            .env("RUST_LOG", "warn")
            .env(
                "CODEX_APP_SERVER_MANAGED_CONFIG_PATH",
                server_home.path().join("managed_config.toml"),
            )
            .env("CODEX_APP_SERVER_DISABLE_MANAGED_CONFIG", "1")
            .env_remove("CODEX_INTERNAL_ORIGINATOR_OVERRIDE")
            .env_remove("CODEX_EXEC_SERVER_URL")
            .env_remove("CODEX_EXEC_SERVER_NOISE_REGISTRY_URL")
            .env_remove("CODEX_EXEC_SERVER_NOISE_ENVIRONMENT_ID")
            .env_remove("CODEX_EXEC_SERVER_NOISE_AUTH_TOKEN")
            .env_remove("CODEX_EXEC_SERVER_NOISE_CHATGPT_ACCOUNT_ID")
            .args([
                "-c",
                "features.tool_suggest=false",
                "-c",
                "features.recommended_plugins=false",
                "app-server",
                "--listen",
                "unix://",
            ])
            .kill_on_drop(true);
        for (key, value) in daemon_env_overrides {
            match value {
                Some(val) => {
                    cmd.env(key, val);
                }
                None => {
                    cmd.env_remove(key);
                }
            }
        }

        let mut retries = 0;
        let mut child = loop {
            let spawned = cmd.spawn();
            if !spawned
                .as_ref()
                .is_err_and(|err| err.kind() == std::io::ErrorKind::ExecutableFileBusy)
                || retries == 2
            {
                break spawned.context("codex app-server daemon should start")?;
            }
            retries += 1;
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        let mut stderr = child.stderr.take().context("daemon should have stderr")?;
        let stderr_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            stderr.read_to_end(&mut buf).await?;
            Ok(String::from_utf8_lossy(&buf).into_owned())
        });

        let socket_path = codex_app_server::app_server_control_socket_path(server_home.path())?;
        timeout(Duration::from_secs(30), async {
            while !socket_path.as_path().try_exists()? {
                if let Some(status) = child.try_wait()? {
                    bail!("daemon exited before opening socket: {status}");
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            anyhow::Ok(())
        })
        .await??;

        let socket_path = socket_path.to_path_buf();
        let endpoint = format!("unix://{}", socket_path.display());
        Ok(Self {
            server_home,
            socket_path,
            endpoint,
            codex,
            child: Some(child),
            stderr_task: Some(stderr_task),
            _requests: requests,
            _model: model,
        })
    }

    async fn shutdown_and_collect_stderr(&mut self) -> Result<String> {
        if let Some(mut child) = self.child.take()
            && child.try_wait()?.is_none()
        {
            if let Some(pid) = child.id() {
                let status = std::process::Command::new("kill")
                    .args(["-TERM", &pid.to_string()])
                    .status()
                    .context("failed to send SIGTERM to daemon")?;
                anyhow::ensure!(status.success(), "kill -TERM exited with {status}");
            }
            let exit_status = timeout(Duration::from_secs(15), child.wait())
                .await
                .context("timed out waiting for daemon to exit after SIGTERM")??;
            anyhow::ensure!(
                exit_status.success(),
                "daemon exited with non-zero status: {exit_status}"
            );
        }

        if let Some(stderr_task) = self.stderr_task.take() {
            timeout(Duration::from_secs(15), stderr_task)
                .await
                .context("timed out collecting daemon stderr")?
                .context("daemon stderr collector task panicked")?
        } else {
            Ok(String::new())
        }
    }

    fn build_exec_command(
        &self,
        client_home: &Path,
        resume_thread_id: Option<&str>,
        prompt: &str,
        env_overrides: &[(&str, Option<&str>)],
    ) -> Command {
        let mut command = Command::new(&self.codex);
        command
            .env("CODEX_HOME", client_home)
            .current_dir(client_home)
            .kill_on_drop(true);
        for (key, value) in env_overrides {
            match value {
                Some(val) => {
                    command.env(key, val);
                }
                None => {
                    command.env_remove(key);
                }
            }
        }
        command.arg("exec");
        if let Some(thread_id) = resume_thread_id {
            command.args(["resume", thread_id]);
        }
        command.args(["--remote", &self.endpoint, "--json", prompt]);
        command
    }

    fn spawn_exec(
        &self,
        client_home: &Path,
        resume_thread_id: Option<&str>,
        prompt: &str,
        env_overrides: &[(&str, Option<&str>)],
    ) -> Result<SpawnedExecTurn> {
        let mut command =
            self.build_exec_command(client_home, resume_thread_id, prompt, env_overrides);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().context("failed to spawn codex exec")?;
        let stdout = child.stdout.take().context("codex exec missing stdout")?;
        let mut stderr = child.stderr.take().context("codex exec missing stderr")?;

        let (thread_id_tx, thread_id_rx) = oneshot::channel();
        let stdout_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout).lines();
            let mut lines = Vec::new();
            let mut thread_id_tx = Some(thread_id_tx);
            while let Some(line) = reader.next_line().await? {
                if thread_id_tx.is_some()
                    && let Ok(event) = serde_json::from_str::<Value>(&line)
                    && let Some(thread_id) = event.get("thread_id").and_then(Value::as_str)
                    && let Some(tx) = thread_id_tx.take()
                {
                    let _ = tx.send(thread_id.to_string());
                }
                lines.push(line);
            }
            Ok(lines)
        });

        let stderr_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            stderr.read_to_end(&mut buf).await?;
            Ok(String::from_utf8_lossy(&buf).into_owned())
        });

        Ok(SpawnedExecTurn {
            child,
            stdout_task,
            stderr_task,
            thread_id_rx,
        })
    }

    async fn run_exec(
        &self,
        client_home: &Path,
        resume_thread_id: Option<&str>,
        prompt: &str,
        env_overrides: &[(&str, Option<&str>)],
    ) -> Result<ExecTurnResult> {
        let mut command =
            self.build_exec_command(client_home, resume_thread_id, prompt, env_overrides);

        let output = timeout(Duration::from_secs(30), command.output()).await??;
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        assert!(
            output.status.success(),
            "codex exec failed (prompt={prompt}):\nstderr:\n{stderr}\nstdout:\n{}",
            String::from_utf8_lossy(&output.stdout)
        );

        parse_exec_turn_result(&String::from_utf8(output.stdout)?, prompt)
    }
}

struct SpawnedExecTurn {
    child: Child,
    stdout_task: JoinHandle<Result<Vec<String>>>,
    stderr_task: JoinHandle<Result<String>>,
    thread_id_rx: oneshot::Receiver<String>,
}

impl SpawnedExecTurn {
    async fn wait_for_thread_id(&mut self) -> Result<String> {
        timeout(Duration::from_secs(30), &mut self.thread_id_rx)
            .await
            .context("timed out waiting for thread_id from codex exec")?
            .context("codex exec exited before emitting thread_id")
    }

    async fn finish(mut self, prompt: &str) -> Result<ExecTurnResult> {
        let status = timeout(Duration::from_secs(30), self.child.wait())
            .await
            .context("timed out waiting for spawned codex exec to exit")??;
        let lines = timeout(Duration::from_secs(10), self.stdout_task)
            .await
            .context("timed out draining spawned codex exec stdout")?
            .context("stdout task panicked")??;
        let stderr = timeout(Duration::from_secs(10), self.stderr_task)
            .await
            .context("timed out draining spawned codex exec stderr")?
            .context("stderr task panicked")??;
        let stdout = lines.join("\n");
        assert!(
            status.success(),
            "spawned codex exec failed (prompt={prompt}):\nstderr:\n{stderr}\nstdout:\n{stdout}"
        );
        parse_exec_turn_result(&stdout, prompt)
    }
}

fn parse_exec_turn_result(stdout: &str, prompt: &str) -> Result<ExecTurnResult> {
    let events = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(serde_json::from_str::<Value>)
        .collect::<serde_json::Result<Vec<_>>>()?;

    let thread_id = events
        .iter()
        .find_map(|event| event.get("thread_id").and_then(Value::as_str))
        .context("missing thread_id in exec JSON output")?
        .to_string();

    assert!(
        events.iter().any(|event| event["type"] == "turn.completed"),
        "missing turn.completed event for {prompt}: {events:?}"
    );

    let command_outputs: Vec<String> = events
        .iter()
        .filter_map(|event| {
            if event["type"] == "item.completed" && event["item"]["type"] == "command_execution" {
                event["item"]["aggregated_output"]
                    .as_str()
                    .map(str::to_string)
            } else {
                None
            }
        })
        .collect();
    let command_output = command_outputs.first().cloned();

    Ok(ExecTurnResult {
        thread_id,
        command_output,
        command_outputs,
    })
}

struct UnixWsRpcClient {
    ws: WebSocketStream<UnixStream>,
    next_id: i64,
}

impl UnixWsRpcClient {
    async fn connect_initialized(socket_path: &Path) -> Result<Self> {
        let ws = timeout(Duration::from_secs(15), async {
            loop {
                if let Ok(stream) = UnixStream::connect(socket_path).await
                    && let Ok((ws, _)) = client_async("ws://localhost/", stream).await
                {
                    return ws;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .context("timed out connecting WebSocket client to daemon Unix socket")?;

        let mut client = Self { ws, next_id: 1 };
        client
            .request(
                "initialize",
                json!({
                    "clientInfo": {
                        "name": "daemon-client-environment-test",
                        "version": "0.1.0",
                    },
                    "capabilities": {
                        "experimentalApi": true,
                    },
                }),
            )
            .await?;
        client
            .ws
            .send(WsMessage::Text(
                json!({ "method": "initialized" }).to_string().into(),
            ))
            .await?;
        Ok(client)
    }

    async fn next_json_message(&mut self) -> Result<Value> {
        timeout(Duration::from_secs(30), async {
            loop {
                match self.ws.next().await {
                    Some(Ok(WsMessage::Text(text))) => {
                        return serde_json::from_str::<Value>(&text)
                            .with_context(|| format!("invalid JSON-RPC text frame: {text}"));
                    }
                    Some(Ok(WsMessage::Ping(payload))) => {
                        self.ws.send(WsMessage::Pong(payload)).await?;
                    }
                    Some(Ok(WsMessage::Pong(_))) => {}
                    Some(Ok(WsMessage::Close(frame))) => {
                        bail!("websocket closed unexpectedly: {frame:?}");
                    }
                    Some(Ok(other)) => {
                        bail!("unexpected websocket message: {other:?}");
                    }
                    Some(Err(err)) => return Err(err.into()),
                    None => bail!("websocket stream ended unexpectedly"),
                }
            }
        })
        .await
        .context("timed out reading JSON-RPC message from daemon WebSocket")?
    }

    async fn send_request(&mut self, method: &str, params: Value) -> Result<i64> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        self.ws
            .send(WsMessage::Text(payload.to_string().into()))
            .await?;
        Ok(id)
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.send_request(method, params).await?;
        timeout(Duration::from_secs(30), async {
            loop {
                let msg = self.next_json_message().await?;
                if msg.get("id").and_then(Value::as_i64) == Some(id) {
                    if let Some(error) = msg.get("error") {
                        bail!("JSON-RPC {method} (id={id}) returned error: {error}");
                    }
                    return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
                }
            }
        })
        .await
        .with_context(|| format!("timed out waiting for JSON-RPC response for {method}"))?
    }

    async fn resume_thread(&mut self, thread_id: &str) -> Result<()> {
        self.request("thread/resume", json!({ "threadId": thread_id }))
            .await?;
        Ok(())
    }

    async fn wait_for_turn_completed(&mut self) -> Result<()> {
        timeout(Duration::from_secs(30), async {
            loop {
                let msg = self.next_json_message().await?;
                if msg.get("method").and_then(Value::as_str) == Some("turn/completed") {
                    return Ok(());
                }
            }
        })
        .await
        .context("timed out waiting for turn/completed notification")?
    }

    async fn run_shell_command(
        &mut self,
        thread_id: &str,
        command: &str,
        client_environment: Option<TurnClientEnvironment>,
        wait_for_turn_completed: bool,
    ) -> Result<String> {
        let params = ThreadShellCommandParams {
            thread_id: thread_id.to_string(),
            command: command.to_string(),
            timeout_ms: None,
            client_environment,
        };
        let req_id = self
            .send_request("thread/shellCommand", serde_json::to_value(params)?)
            .await?;

        timeout(Duration::from_secs(30), async {
            let mut got_response = false;
            let mut command_output: Option<String> = None;
            let mut got_turn_completed = !wait_for_turn_completed;

            while !got_response || command_output.is_none() || !got_turn_completed {
                let msg = self.next_json_message().await?;
                if msg.get("id").and_then(Value::as_i64) == Some(req_id) {
                    if let Some(error) = msg.get("error") {
                        bail!("thread/shellCommand (id={req_id}) returned error: {error}");
                    }
                    got_response = true;
                } else if msg.get("method").and_then(Value::as_str) == Some("item/completed") {
                    let params = msg
                        .get("params")
                        .cloned()
                        .context("item/completed notification missing params")?;
                    let completed: ItemCompletedNotification = serde_json::from_value(params)
                        .context("failed to deserialize item/completed notification")?;
                    if let ThreadItemPayload::CommandExecution {
                        source: CommandExecutionSource::UserShell,
                        status,
                        exit_code,
                        aggregated_output,
                        ..
                    } = completed.item.payload
                    {
                        assert_eq!(status, CommandExecutionStatus::Completed);
                        assert_eq!(exit_code, Some(0));
                        command_output = Some(aggregated_output.unwrap_or_default());
                    }
                } else if wait_for_turn_completed
                    && command_output.is_some()
                    && msg.get("method").and_then(Value::as_str) == Some("turn/completed")
                {
                    got_turn_completed = true;
                }
            }

            command_output.context("missing command output from thread/shellCommand")
        })
        .await
        .context("timed out waiting for thread/shellCommand completion")?
    }

    async fn close(mut self) -> Result<()> {
        let _ = self.ws.close(None).await;
        Ok(())
    }
}

fn encode_hex_lower(input: &str) -> String {
    input
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn encode_hex_upper(input: &str) -> String {
    input
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect()
}

struct ExecTurnResult {
    thread_id: String,
    command_output: Option<String>,
    command_outputs: Vec<String>,
}

fn write_client_forward_config(client_home: &Path, patterns: Option<&[&str]>) -> Result<()> {
    let contents = match patterns {
        Some(patterns) => {
            let formatted = patterns
                .iter()
                .map(|p| format!("{p:?}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("[shell_environment_policy]\nforward_client_env = [{formatted}]\n")
        }
        None => String::new(),
    };
    std::fs::write(client_home.join("config.toml"), contents)?;
    Ok(())
}

fn barrier_probe_script(barrier_dir: &Path, own_ready: &str, peer_ready: &str) -> String {
    let own_path = barrier_dir.join(own_ready);
    let peer_path = barrier_dir.join(peer_ready);
    format!(
        r#": > '{own}'
i=0
while [ ! -e '{peer}' ]; do
  i=$((i + 1))
  if [ "$i" -ge 200 ]; then
    echo "BARRIER_TIMEOUT" >&2
    exit 1
  fi
  sleep 0.05
done
printf 'EXAMPLE=%s|CTX_ONE=%s|CTX_TWO=%s|CTX_DAEMON=%s|CTX_POLICY_SET=%s|CTX_EXCLUDED=%s|CTX_SECRET=%s|NON_MATCH=%s|GUARDIAN=%s|HAS_HOME=%s|HAS_PATH=%s\n' \
  "${{EXAMPLE_CONTEXT_ID:-UNSET}}" \
  "${{CTX_ONE:-UNSET}}" \
  "${{CTX_TWO:-UNSET}}" \
  "${{CTX_DAEMON:-UNSET}}" \
  "${{CTX_POLICY_SET:-UNSET}}" \
  "${{CTX_EXCLUDED:-UNSET}}" \
  "${{CTX_SECRET:-UNSET}}" \
  "${{NON_MATCH:-UNSET}}" \
  "${{CODEX_GUARDIAN_DECISIONS_API_KEY:-UNSET}}" \
  "${{HOME:+SET}}" \
  "${{PATH:+SET}}""#,
        own = own_path.display(),
        peer = peer_path.display(),
    )
}

fn simple_probe_script() -> String {
    r#"printf 'EXAMPLE=%s|CTX_ONE=%s|CTX_TWO=%s|CTX_DAEMON=%s|CTX_POLICY_SET=%s\n' \
  "${EXAMPLE_CONTEXT_ID:-UNSET}" \
  "${CTX_ONE:-UNSET}" \
  "${CTX_TWO:-UNSET}" \
  "${CTX_DAEMON:-UNSET}" \
  "${CTX_POLICY_SET:-UNSET}""#
        .to_string()
}

fn collect_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let entry_path = entry.path();
        if entry_path.is_dir() {
            collect_files_recursive(&entry_path, out)?;
        } else {
            out.push(entry_path);
        }
    }
    Ok(())
}

#[tokio::test]
async fn shared_daemon_overlapping_turns_and_resume_under_core() -> Result<()> {
    let barrier_dir = TempDir::new()?;
    let mut fixture = DaemonEnvFixture::start(
        r#"[shell_environment_policy]
inherit = "core"
ignore_default_excludes = false
exclude = ["CTX_EXCLUDED"]
set = { CTX_POLICY_SET = "policy-wins" }
"#,
        &[
            ("EXAMPLE_CONTEXT_ID", Some("daemon-stale")),
            ("CTX_DAEMON", Some("daemon-only")),
            ("CTX_ONE", Some("daemon-one")),
            ("CODEX_GUARDIAN_DECISIONS_API_KEY", Some("daemon-protected")),
            ("CTX_TWO", None),
            ("CTX_POLICY_SET", None),
            ("CTX_EXCLUDED", None),
            ("CTX_SECRET", None),
            ("NON_MATCH", None),
        ],
        vec![
            (
                "turn-1",
                barrier_probe_script(barrier_dir.path(), "ready1", "ready2"),
            ),
            (
                "turn-2",
                barrier_probe_script(barrier_dir.path(), "ready2", "ready1"),
            ),
            ("turn-3", simple_probe_script()),
            ("turn-4", simple_probe_script()),
        ],
    )
    .await?;

    let client1_home = TempDir::new()?;
    let client2_home = TempDir::new()?;
    let client3_home = TempDir::new()?;
    let client4_home = TempDir::new()?;
    let client5_home = TempDir::new()?;

    let forward_patterns = &[
        "EXAMPLE_CONTEXT_ID",
        "CTX_*",
        "CODEX_GUARDIAN_DECISIONS_API_KEY",
    ];
    write_client_forward_config(client1_home.path(), Some(forward_patterns))?;
    write_client_forward_config(client2_home.path(), Some(forward_patterns))?;
    write_client_forward_config(client3_home.path(), Some(forward_patterns))?;
    write_client_forward_config(client4_home.path(), None)?;
    write_client_forward_config(client5_home.path(), Some(&["EXAMPLE_CONTEXT_ID"]))?;

    let (res1, res2) = tokio::join!(
        fixture.run_exec(
            client1_home.path(),
            None,
            "turn-1",
            &[
                ("EXAMPLE_CONTEXT_ID", Some("client-one")),
                ("CTX_ONE", Some("from-one")),
                ("CTX_TWO", None),
                ("CTX_DAEMON", None),
                ("CTX_POLICY_SET", Some("c1-override")),
                ("CTX_EXCLUDED", Some("c1-excluded")),
                ("CTX_SECRET", Some("c1-secret-val")),
                ("NON_MATCH", Some("c1-unmatched")),
                ("CODEX_GUARDIAN_DECISIONS_API_KEY", Some("c1-protected-val")),
            ],
        ),
        fixture.run_exec(
            client2_home.path(),
            None,
            "turn-2",
            &[
                ("EXAMPLE_CONTEXT_ID", Some("client-two")),
                ("CTX_ONE", None),
                ("CTX_TWO", Some("from-two")),
                ("CTX_DAEMON", None),
                ("CTX_POLICY_SET", None),
                ("CTX_EXCLUDED", None),
                ("CTX_SECRET", None),
                ("NON_MATCH", Some("c2-unmatched")),
                ("CODEX_GUARDIAN_DECISIONS_API_KEY", None),
            ],
        ),
    );
    let res1 = res1?;
    let res2 = res2?;
    assert_ne!(res1.thread_id, res2.thread_id);

    assert_eq!(
        res1.command_output
            .as_deref()
            .context("missing command output for turn-1")?
            .trim(),
        "EXAMPLE=client-one|CTX_ONE=from-one|CTX_TWO=UNSET|CTX_DAEMON=UNSET|CTX_POLICY_SET=policy-wins|CTX_EXCLUDED=UNSET|CTX_SECRET=UNSET|NON_MATCH=UNSET|GUARDIAN=UNSET|HAS_HOME=SET|HAS_PATH=SET"
    );
    assert_eq!(
        res2.command_output
            .as_deref()
            .context("missing command output for turn-2")?
            .trim(),
        "EXAMPLE=client-two|CTX_ONE=UNSET|CTX_TWO=from-two|CTX_DAEMON=UNSET|CTX_POLICY_SET=policy-wins|CTX_EXCLUDED=UNSET|CTX_SECRET=UNSET|NON_MATCH=UNSET|GUARDIAN=UNSET|HAS_HOME=SET|HAS_PATH=SET"
    );

    // Client 3: forward_client_env set, no EXAMPLE_CONTEXT_ID or CTX_* in env, resumes Client 1's thread.
    let res3 = fixture
        .run_exec(
            client3_home.path(),
            Some(&res1.thread_id),
            "turn-3",
            &[
                ("EXAMPLE_CONTEXT_ID", None),
                ("CTX_ONE", None),
                ("CTX_TWO", None),
                ("CTX_DAEMON", None),
                ("CTX_POLICY_SET", None),
            ],
        )
        .await?;
    assert_eq!(res3.thread_id, res1.thread_id);
    assert_eq!(
        res3.command_output
            .as_deref()
            .context("missing command output for turn-3")?
            .trim(),
        "EXAMPLE=UNSET|CTX_ONE=UNSET|CTX_TWO=UNSET|CTX_DAEMON=UNSET|CTX_POLICY_SET=policy-wins"
    );

    // Client 4: forwarding disabled, even with EXAMPLE_CONTEXT_ID in env, resumes Client 1's thread.
    let res4 = fixture
        .run_exec(
            client4_home.path(),
            Some(&res1.thread_id),
            "turn-4",
            &[("EXAMPLE_CONTEXT_ID", Some("client-four"))],
        )
        .await?;
    assert_eq!(res4.thread_id, res1.thread_id);
    assert_eq!(
        res4.command_output
            .as_deref()
            .context("missing command output for turn-4")?
            .trim(),
        "EXAMPLE=UNSET|CTX_ONE=UNSET|CTX_TWO=UNSET|CTX_DAEMON=UNSET|CTX_POLICY_SET=policy-wins"
    );

    // No persistence / log leak check.
    let res5 = fixture
        .run_exec(
            client5_home.path(),
            None,
            "no-tool-turn",
            &[("EXAMPLE_CONTEXT_ID", Some("secret-unprinted-canary-123"))],
        )
        .await?;
    assert!(res5.command_output.is_none());

    let daemon_stderr = fixture.shutdown_and_collect_stderr().await?;
    let mut rollout_files = Vec::new();
    collect_files_recursive(
        &fixture.server_home.path().join("sessions"),
        &mut rollout_files,
    )?;
    assert!(
        !rollout_files.is_empty(),
        "expected persisted rollout files under server_home/sessions"
    );
    for canary in [
        "secret-unprinted-canary-123",
        "c1-secret-val",
        "c1-protected-val",
    ] {
        for file in &rollout_files {
            let content = std::fs::read_to_string(file)?;
            assert!(
                !content.contains(canary),
                "rollout file {} leaked {canary}",
                file.display()
            );
        }
        assert!(
            !daemon_stderr.contains(canary),
            "daemon stderr logs leaked {canary}"
        );
    }

    Ok(())
}

#[tokio::test]
async fn shared_daemon_inherit_none_forwards_selected_var_without_core() -> Result<()> {
    let fixture = DaemonEnvFixture::start(
        "[shell_environment_policy]\ninherit = \"none\"\n",
        &[
            ("EXAMPLE_CONTEXT_ID", Some("daemon-stale")),
            ("USER", Some("daemon-user")),
            ("LANG", Some("en_US.UTF-8")),
        ],
        vec![(
            "turn-1",
            r#"printf 'EXAMPLE=%s;USER=%s;LANG=%s\n' "${EXAMPLE_CONTEXT_ID:-UNSET}" "${USER:-UNSET}" "${LANG:-UNSET}""#
                .to_string(),
        )],
    )
    .await?;

    let client_home = TempDir::new()?;
    write_client_forward_config(client_home.path(), Some(&["EXAMPLE_CONTEXT_ID"]))?;

    let res = fixture
        .run_exec(
            client_home.path(),
            None,
            "turn-1",
            &[("EXAMPLE_CONTEXT_ID", Some("client-none-val"))],
        )
        .await?;

    assert_eq!(
        res.command_output
            .as_deref()
            .context("missing command output for inherit=none turn")?
            .trim(),
        "EXAMPLE=client-none-val;USER=UNSET;LANG=C.UTF-8"
    );

    Ok(())
}

#[tokio::test]
async fn shared_daemon_inherit_all_clears_stale_daemon_and_snapshot_vars() -> Result<()> {
    let fixture = DaemonEnvFixture::start(
        "[shell_environment_policy]\ninherit = \"all\"\n",
        &[
            ("EXAMPLE_CONTEXT_ID", Some("daemon-stale")),
            ("CTX_DAEMON", Some("daemon-stale-glob")),
        ],
        vec![
            (
                "turn-1",
                r#"printf 'EXAMPLE=%s|CTX_DAEMON=%s\n' "${EXAMPLE_CONTEXT_ID:-UNSET}" "${CTX_DAEMON:-UNSET}""#
                    .to_string(),
            ),
            (
                "turn-2",
                r#"printf 'EXAMPLE=%s|CTX_DAEMON=%s\n' "${EXAMPLE_CONTEXT_ID:-UNSET}" "${CTX_DAEMON:-UNSET}""#
                    .to_string(),
            ),
            (
                "turn-3",
                r#"printf 'EXAMPLE=%s|CTX_DAEMON=%s\n' "${EXAMPLE_CONTEXT_ID:-UNSET}" "${CTX_DAEMON:-UNSET}""#
                    .to_string(),
            ),
        ],
    )
    .await?;

    let client1_home = TempDir::new()?;
    let client2_home = TempDir::new()?;
    let client3_home = TempDir::new()?;

    write_client_forward_config(client1_home.path(), Some(&["EXAMPLE_CONTEXT_ID", "CTX_*"]))?;
    write_client_forward_config(client2_home.path(), Some(&["EXAMPLE_CONTEXT_ID", "CTX_*"]))?;
    write_client_forward_config(client3_home.path(), None)?;

    let res1 = fixture
        .run_exec(
            client1_home.path(),
            None,
            "turn-1",
            &[
                ("EXAMPLE_CONTEXT_ID", Some("client-all-one")),
                ("CTX_DAEMON", None),
            ],
        )
        .await?;
    assert_eq!(
        res1.command_output
            .as_deref()
            .context("missing command output for turn-1")?
            .trim(),
        "EXAMPLE=client-all-one|CTX_DAEMON=UNSET"
    );

    let res2 = fixture
        .run_exec(
            client2_home.path(),
            Some(&res1.thread_id),
            "turn-2",
            &[("EXAMPLE_CONTEXT_ID", None), ("CTX_DAEMON", None)],
        )
        .await?;
    assert_eq!(res2.thread_id, res1.thread_id);
    assert_eq!(
        res2.command_output
            .as_deref()
            .context("missing command output for turn-2")?
            .trim(),
        "EXAMPLE=UNSET|CTX_DAEMON=UNSET"
    );

    let res3 = fixture
        .run_exec(
            client3_home.path(),
            Some(&res1.thread_id),
            "turn-3",
            &[("EXAMPLE_CONTEXT_ID", None), ("CTX_DAEMON", None)],
        )
        .await?;
    assert_eq!(res3.thread_id, res1.thread_id);
    assert_eq!(
        res3.command_output
            .as_deref()
            .context("missing command output for turn-3")?
            .trim(),
        "EXAMPLE=daemon-stale|CTX_DAEMON=daemon-stale-glob"
    );

    Ok(())
}

#[tokio::test]
async fn shared_daemon_thread_shell_command_isolates_clients_during_active_turn_and_idle()
-> Result<()> {
    let barrier_dir = TempDir::new()?;
    let ready_path = barrier_dir.path().join("ready");
    let release_path = barrier_dir.path().join("release");
    let barrier_script = format!(
        r#": > '{ready}'
i=0
while [ ! -e '{release}' ]; do
  i=$((i + 1))
  if [ "$i" -ge 400 ]; then
    echo "BARRIER_TIMEOUT" >&2
    exit 1
  fi
  sleep 0.05
done
printf 'AFTER_B=%s\n' "${{EXAMPLE_CONTEXT_ID-UNSET}}""#,
        ready = ready_path.display(),
        release = release_path.display(),
    );

    let mut fixture = DaemonEnvFixture::start(
        "[shell_environment_policy]\ninherit = \"all\"\n",
        &[("EXAMPLE_CONTEXT_ID", Some("daemon"))],
        vec![("turn-a", barrier_script)],
    )
    .await?;

    let client_a_home = TempDir::new()?;
    write_client_forward_config(client_a_home.path(), Some(&["EXAMPLE_CONTEXT_ID"]))?;

    let mut client_a = fixture.spawn_exec(
        client_a_home.path(),
        None,
        "turn-a",
        &[("EXAMPLE_CONTEXT_ID", Some("client-a"))],
    )?;

    let thread_id = client_a.wait_for_thread_id().await?;
    timeout(Duration::from_secs(30), async {
        while !ready_path.try_exists()? {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        anyhow::Ok(())
    })
    .await
    .context("timed out waiting for Client A barrier ready sentinel")??;

    let mut ws = UnixWsRpcClient::connect_initialized(&fixture.socket_path).await?;
    ws.resume_thread(&thread_id).await?;

    let probe_cmd = r#"printf 'OUT=%s\n' "${EXAMPLE_CONTEXT_ID-UNSET}""#;

    // While Client A's turn is actively running at the barrier:
    // 1. Forwarding disabled/omitted -> daemon env
    let active_none = ws
        .run_shell_command(
            &thread_id, probe_cmd, None, /*wait_for_turn_completed*/ false,
        )
        .await?;
    assert_eq!(active_none.trim(), "OUT=daemon");

    // 2. Client B forwards EXAMPLE_CONTEXT_ID=client-b
    let active_client_b = ws
        .run_shell_command(
            &thread_id,
            probe_cmd,
            Some(TurnClientEnvironment {
                patterns: vec!["EXAMPLE_CONTEXT_ID".to_string()],
                values: BTreeMap::from([(
                    "EXAMPLE_CONTEXT_ID".to_string(),
                    "client-b".to_string(),
                )]),
            }),
            /*wait_for_turn_completed*/ false,
        )
        .await?;
    assert_eq!(active_client_b.trim(), "OUT=client-b");

    // 3. Explicit absence for matched pattern -> unset
    let active_absent = ws
        .run_shell_command(
            &thread_id,
            probe_cmd,
            Some(TurnClientEnvironment {
                patterns: vec!["EXAMPLE_CONTEXT_ID".to_string()],
                values: BTreeMap::new(),
            }),
            /*wait_for_turn_completed*/ false,
        )
        .await?;
    assert_eq!(active_absent.trim(), "OUT=UNSET");

    // Release Client A's barrier and confirm Client A's active turn kept its own env.
    std::fs::write(&release_path, b"release")?;
    let res_a = client_a.finish("turn-a").await?;
    assert_eq!(res_a.thread_id, thread_id);
    assert_eq!(
        res_a
            .command_outputs
            .last()
            .map(String::as_str)
            .context("missing command output for Client A active turn")?
            .trim(),
        "AFTER_B=client-a"
    );

    // Synchronize the WebSocket stream past Client A's turn completion before idle checks.
    ws.wait_for_turn_completed().await?;

    // Now that the thread is idle:
    // 1. Client A forwards EXAMPLE_CONTEXT_ID=client-a
    let idle_client_a = ws
        .run_shell_command(
            &thread_id,
            probe_cmd,
            Some(TurnClientEnvironment {
                patterns: vec!["EXAMPLE_CONTEXT_ID".to_string()],
                values: BTreeMap::from([(
                    "EXAMPLE_CONTEXT_ID".to_string(),
                    "client-a".to_string(),
                )]),
            }),
            /*wait_for_turn_completed*/ true,
        )
        .await?;
    assert_eq!(idle_client_a.trim(), "OUT=client-a");

    // 2. Forwarding omitted -> daemon env
    let idle_none = ws
        .run_shell_command(
            &thread_id, probe_cmd, None, /*wait_for_turn_completed*/ true,
        )
        .await?;
    assert_eq!(idle_none.trim(), "OUT=daemon");

    // 3. Explicit absence -> unset
    let idle_absent = ws
        .run_shell_command(
            &thread_id,
            probe_cmd,
            Some(TurnClientEnvironment {
                patterns: vec!["EXAMPLE_CONTEXT_ID".to_string()],
                values: BTreeMap::new(),
            }),
            /*wait_for_turn_completed*/ true,
        )
        .await?;
    assert_eq!(idle_absent.trim(), "OUT=UNSET");

    ws.close().await?;
    fixture.shutdown_and_collect_stderr().await?;
    Ok(())
}

#[tokio::test]
async fn shared_daemon_trace_logging_redacts_turn_start_and_thread_shell_command_values()
-> Result<()> {
    let turn_secret = "turn-trace-secret-canary-987";
    let shell_secret = "shell-trace-secret-canary-654";

    let mut fixture = DaemonEnvFixture::start(
        "[shell_environment_policy]\ninherit = \"core\"\n",
        &[("RUST_LOG", Some("trace"))],
        vec![],
    )
    .await?;

    let client_home = TempDir::new()?;
    write_client_forward_config(client_home.path(), Some(&["UNPRINTED_TRACE_*"]))?;

    let turn_res = fixture
        .run_exec(
            client_home.path(),
            None,
            "no-tool-turn",
            &[("UNPRINTED_TRACE_TURN", Some(turn_secret))],
        )
        .await?;
    assert!(turn_res.command_output.is_none());

    let mut ws = UnixWsRpcClient::connect_initialized(&fixture.socket_path).await?;
    ws.resume_thread(&turn_res.thread_id).await?;
    let shell_output = ws
        .run_shell_command(
            &turn_res.thread_id,
            "echo shell-ok",
            Some(TurnClientEnvironment {
                patterns: vec!["UNPRINTED_TRACE_*".to_string()],
                values: BTreeMap::from([(
                    "UNPRINTED_TRACE_SHELL".to_string(),
                    shell_secret.to_string(),
                )]),
            }),
            /*wait_for_turn_completed*/ true,
        )
        .await?;
    assert_eq!(shell_output.trim(), "shell-ok");
    ws.close().await?;

    let daemon_stderr = fixture.shutdown_and_collect_stderr().await?;
    assert!(
        !daemon_stderr.trim().is_empty(),
        "expected non-empty daemon stderr when RUST_LOG=trace is enabled"
    );

    let mut rollout_files = Vec::new();
    collect_files_recursive(
        &fixture.server_home.path().join("sessions"),
        &mut rollout_files,
    )?;
    assert!(
        !rollout_files.is_empty(),
        "expected persisted rollout files under daemon_home/sessions"
    );

    for (secret_label, secret) in [
        ("turn/start", turn_secret),
        ("thread/shellCommand", shell_secret),
    ] {
        let forbidden = [
            ("plain", secret.to_string()),
            ("hex-lower", encode_hex_lower(secret)),
            ("hex-upper", encode_hex_upper(secret)),
        ];
        for (encoding, needle) in &forbidden {
            assert!(
                !daemon_stderr.contains(needle),
                "daemon stderr leaked {secret_label} secret ({encoding})"
            );
            for file in &rollout_files {
                let content = std::fs::read_to_string(file)?;
                assert!(
                    !content.contains(needle),
                    "rollout file {} leaked {secret_label} secret ({encoding})",
                    file.display()
                );
            }
        }
    }

    Ok(())
}
