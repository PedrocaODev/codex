#![cfg(unix)]

use anyhow::Context;
use anyhow::Result;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use app_test_support::create_command_execution_sse_response;
use app_test_support::create_final_assistant_message_sse_response;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::process::Command;
use tokio::time::timeout;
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
    endpoint: String,
    codex: PathBuf,
    server: TestAppServer,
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

        let server = TestAppServer::builder()
            .with_program(&codex)
            .with_codex_home(server_home.path())
            .with_plugin_startup_tasks()
            .without_managed_config()
            .with_args(&["app-server", "--listen", "unix://"])
            .with_env_overrides(daemon_env_overrides)
            .build()
            .await?;

        let socket_path = codex_app_server::app_server_control_socket_path(server_home.path())?;
        timeout(Duration::from_secs(30), async {
            while !socket_path.as_path().try_exists()? {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            anyhow::Ok(())
        })
        .await??;

        let endpoint = format!("unix://{}", socket_path.as_path().display());
        Ok(Self {
            server_home,
            endpoint,
            codex,
            server,
            _requests: requests,
            _model: model,
        })
    }

    async fn run_exec(
        &self,
        client_home: &Path,
        resume_thread_id: Option<&str>,
        prompt: &str,
        env_overrides: &[(&str, Option<&str>)],
    ) -> Result<ExecTurnResult> {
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

        let output = timeout(Duration::from_secs(30), command.output()).await??;
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        assert!(
            output.status.success(),
            "codex exec failed (prompt={prompt}):\nstderr:\n{stderr}\nstdout:\n{}",
            String::from_utf8_lossy(&output.stdout)
        );

        let events = String::from_utf8(output.stdout)?
            .lines()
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

        let command_output = events.iter().find_map(|event| {
            if event["type"] == "item.completed" && event["item"]["type"] == "command_execution" {
                event["item"]["aggregated_output"]
                    .as_str()
                    .map(str::to_string)
            } else {
                None
            }
        });

        Ok(ExecTurnResult {
            thread_id,
            command_output,
        })
    }
}

struct ExecTurnResult {
    thread_id: String,
    command_output: Option<String>,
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
    let fixture = DaemonEnvFixture::start(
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
            fixture
                .server
                .wait_for_stderr_line(canary, Duration::from_millis(50))
                .await
                .is_err(),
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
