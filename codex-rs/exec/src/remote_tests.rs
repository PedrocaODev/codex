#![cfg(test)]

use super::*;
use codex_app_server_client::CloudClient;
use codex_app_server_client::CloudOperation;
use pretty_assertions::assert_eq;
use serde_json::json;

#[tokio::test]
async fn cloud_exec_only_replaces_output_after_recovering_the_completed_turn() -> anyhow::Result<()>
{
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("last-message");
    for (history_available, rejection) in [
        (true, None),
        (false, None),
        (false, Some(-32602)),
        (false, Some(-32000)),
    ] {
        std::fs::write(&path, "previous output")?;
        let input = vec![codex_app_server_protocol::UserInput::Text {
            text: "Say hello".into(),
            text_elements: Vec::new(),
        }];
        let turn = PreparedTurn {
            session_id: None,
            input: input.clone(),
            processor: Box::new(EventProcessorWithJsonOutput::new(Some(path.clone()))),
            bound_output: Some(codex_exec_server::BoundOutput::open(&path)?),
        };
        let (client, mut commands, events) = CloudClient::channel(/*capacity*/ 1);
        let worker = async {
            let start = commands.recv().await.unwrap();
            let CloudOperation::StartThreadWithEnvironment {
                environment: EnvironmentSelection::Saved(environment),
                params,
                ..
            } = start.operation
            else {
                panic!("expected Cloud prewarm");
            };
            assert_eq!(environment, "asenvcfg_test");
            assert_eq!(
                *params,
                ThreadStartParams {
                    model: Some("chosen".into()),
                    ..Default::default()
                }
            );
            start.response.send(Ok(Ok(json!({
            "thread": {
                "id": "thread", "sessionId": "thread", "preview": "", "ephemeral": false,
                "modelProvider": "openai", "createdAt": 0, "updatedAt": 0, "historyMode": "paginated",
                "status": {"type": "idle"}, "cwd": "/workspace", "cliVersion": "",
                "source": "cli", "turns": [],
            },
            "model": "chosen", "modelProvider": "openai", "cwd": "/workspace",
            "approvalPolicy": "never", "approvalsReviewer": "user", "sandbox": {"type": "readOnly"},
        })))).unwrap();

            let command = commands.recv().await.unwrap();
            let CloudOperation::Request(request) = command.operation else {
                panic!("expected request");
            };
            let ClientRequest::TurnStart { mut params, .. } = *request else {
                panic!("expected start-if-idle turn");
            };
            Uuid::parse_str(&params.client_user_message_id.take().unwrap()).unwrap();
            assert_eq!(
                params,
                TurnStartParams {
                    thread_id: "thread".into(),
                    input,
                    turn_trigger: Some("exec".into()),
                    ..Default::default()
                }
            );
            if let Some(code) = rejection {
                command
                    .response
                    .send(Ok(Err(codex_app_server_protocol::JSONRPCErrorError {
                        code,
                        message: "request failed".into(),
                        data: None,
                    })))
                    .unwrap();
                return;
            }
            let mut turn =
                json!({"id":"turn","items":[],"itemsView":"notLoaded","status":"inProgress"});
            command.response.send(Ok(Ok(json!({"turn":turn})))).unwrap();
            turn["status"] = json!("completed");
            let notification = serde_json::from_value(json!({
                "method": "turn/completed",
                "params": {"threadId":"thread", "turn":turn},
            }))
            .unwrap();
            events
                .send(AppServerEvent::ServerNotification(Box::new(notification)))
                .unwrap();

            let history = commands.recv().await.unwrap();
            assert!(
                matches!(history.operation, CloudOperation::Request(request) if matches!(*request, ClientRequest::ThreadItemsList { .. }))
            );
            if !history_available {
                history
                    .response
                    .send(Err(std::io::Error::other("history unavailable")))
                    .unwrap();
                return;
            }
            history.response.send(Ok(Ok(json!({
            "data":[{"turnId":"turn","item":{"type":"agentMessage","id":"item","text":"Hello!"}}]
        })))).unwrap();
            let unsubscribe = commands.recv().await.unwrap();
            assert!(
                matches!(unsubscribe.operation, CloudOperation::Request(request) if matches!(*request, ClientRequest::ThreadUnsubscribe { .. }))
            );
            unsubscribe
                .response
                .send(Ok(Ok(json!({"status":"unsubscribed"}))))
                .unwrap();
            let shutdown = commands.recv().await.unwrap();
            assert!(matches!(shutdown.operation, CloudOperation::Shutdown));
            shutdown.response.send(Ok(Ok(json!({})))).unwrap();
        };
        let (_, result) = tokio::join!(
            worker,
            run_turn(
                AppServerClient::Cloud(client),
                turn,
                Some("chosen".into()),
                /*effort*/ None,
                Some(EnvironmentSelection::Saved("asenvcfg_test".into())),
                /*client_environment*/ None,
            )
        );
        let output = std::fs::read_to_string(&path)?;
        if let Some(code) = rejection {
            let error = result.unwrap_err().to_string();
            assert_eq!(error.contains("Check Cloud thread"), code == -32000);
            assert_eq!(output, "previous output");
        } else if history_available {
            result?;
            assert_eq!(output, "Hello!");
        } else {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("history unavailable")
            );
            assert_eq!(output, "previous output");
        }
    }
    Ok(())
}

#[tokio::test]
async fn cloud_turn_never_receives_client_environment() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("last-message");
    let input = vec![codex_app_server_protocol::UserInput::Text {
        text: "Say hello".into(),
        text_elements: Vec::new(),
    }];
    let turn = PreparedTurn {
        session_id: Some("thread".into()),
        input: input.clone(),
        processor: Box::new(EventProcessorWithJsonOutput::new(Some(path.clone()))),
        bound_output: Some(codex_exec_server::BoundOutput::open(&path)?),
    };
    let (client, mut commands, _events) = CloudClient::channel(/*capacity*/ 1);
    let worker = async {
        let resume = commands.recv().await.unwrap();
        let CloudOperation::Request(request) = resume.operation else {
            panic!("expected resume request");
        };
        assert!(matches!(*request, ClientRequest::ThreadResume { .. }));
        resume
            .response
            .send(Ok(Ok(json!({
                "thread": {
                    "id": "thread", "sessionId": "thread", "preview": "", "ephemeral": false,
                    "modelProvider": "openai", "createdAt": 0, "updatedAt": 0, "historyMode": "paginated",
                    "status": {"type": "idle"}, "cwd": "/workspace", "cliVersion": "",
                    "source": "cli", "turns": [],
                },
                "model": "chosen", "modelProvider": "openai", "cwd": "/workspace",
                "approvalPolicy": "never", "approvalsReviewer": "user", "sandbox": {"type": "readOnly"},
            }))))
            .unwrap();

        let command = commands.recv().await.unwrap();
        let CloudOperation::Request(request) = command.operation else {
            panic!("expected turn/start request");
        };
        let ClientRequest::TurnStart { params, .. } = *request else {
            panic!("expected turn/start");
        };
        assert_eq!(params.client_environment, None);
        command
            .response
            .send(Ok(Err(codex_app_server_protocol::JSONRPCErrorError {
                code: -32602,
                message: "stop after check".into(),
                data: None,
            })))
            .unwrap();
    };
    let leaked_env = codex_app_server_protocol::TurnClientEnvironment {
        patterns: vec!["FOO".to_string()],
        values: [("FOO".to_string(), "bar".to_string())]
            .into_iter()
            .collect(),
    };
    let (_, result) = tokio::join!(
        worker,
        run_turn(
            AppServerClient::Cloud(client),
            turn,
            /*model*/ None,
            /*effort*/ None,
            /*environment*/ None,
            Some(leaked_env),
        )
    );
    assert!(result.is_err());
    Ok(())
}

#[tokio::test]
async fn verified_unix_socket_captures_exact_glob_and_absent_patterns() -> anyhow::Result<()> {
    let codex_home = tempfile::tempdir()?;
    std::fs::write(
        codex_home.path().join("config.toml"),
        "[shell_environment_policy]\nforward_client_env = [\"EXACT_VAR\", \"FOO_*\", \"MISSING_VAR\"]\n",
    )?;
    let advertised = codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(
        codex_home.path().join("advertised.sock"),
    )?;
    let physical = codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(
        codex_home.path().join("physical.sock"),
    )?;
    let endpoint = RemoteAppServerEndpoint::UnixSocket {
        socket_path: advertised,
    };
    let expected_physical = physical.clone();
    let (resolved, captured) = resolve_and_capture_remote_client_environment_with(
        endpoint,
        |_| codex_app_server_client::ResolvedClientEndpoint {
            endpoint: RemoteAppServerEndpoint::UnixSocket {
                socket_path: expected_physical,
            },
            verified_local_daemon: true,
        },
        || Ok(codex_home.path().to_path_buf()),
        ConfigLoadOptions::default(),
        || {
            vec![
                (
                    std::ffi::OsString::from("EXACT_VAR"),
                    std::ffi::OsString::from("yes"),
                ),
                (
                    std::ffi::OsString::from("FOO_ONE"),
                    std::ffi::OsString::from("1"),
                ),
                (
                    std::ffi::OsString::from("OTHER"),
                    std::ffi::OsString::from("2"),
                ),
            ]
        },
    )
    .await?;

    assert!(resolved.verified_local_daemon);
    assert_eq!(
        resolved.endpoint,
        RemoteAppServerEndpoint::UnixSocket {
            socket_path: physical,
        }
    );
    let captured = captured.expect("verified socket with patterns should capture");
    assert_eq!(
        captured.patterns,
        vec![
            "EXACT_VAR".to_string(),
            "FOO_*".to_string(),
            "MISSING_VAR".to_string()
        ]
    );
    assert_eq!(
        captured.values,
        [
            ("EXACT_VAR".to_string(), "yes".to_string()),
            ("FOO_ONE".to_string(), "1".to_string()),
        ]
        .into_iter()
        .collect()
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn unverified_unix_socket_and_websocket_skip_config_and_env_capture() -> anyhow::Result<()> {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    let temp_dir = tempfile::tempdir()?;
    let raw_socket = temp_dir.path().join("raw.sock");
    let _listener = tokio::net::UnixListener::bind(&raw_socket)?;
    let raw_endpoint = RemoteAppServerEndpoint::UnixSocket {
        socket_path: codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(&raw_socket)?,
    };

    let home_called = AtomicBool::new(false);
    let vars_called = AtomicBool::new(false);
    let (resolved_unix, captured_unix) = resolve_and_capture_remote_client_environment_with(
        raw_endpoint.clone(),
        codex_app_server_client::resolve_client_environment_endpoint,
        || {
            home_called.store(true, Ordering::SeqCst);
            anyhow::bail!("codex_home must not be called for unverified unix socket")
        },
        ConfigLoadOptions::default(),
        || {
            vars_called.store(true, Ordering::SeqCst);
            Vec::<(std::ffi::OsString, std::ffi::OsString)>::new()
        },
    )
    .await?;
    assert!(!resolved_unix.verified_local_daemon);
    assert_eq!(resolved_unix.endpoint, raw_endpoint);
    assert_eq!(captured_unix, None);
    assert!(!home_called.load(Ordering::SeqCst));
    assert!(!vars_called.load(Ordering::SeqCst));

    let ws_endpoint = RemoteAppServerEndpoint::WebSocket {
        websocket_url: "ws://127.0.0.1:4500/".to_string(),
        auth_token: None,
    };
    let (resolved_ws, captured_ws) = resolve_and_capture_remote_client_environment_with(
        ws_endpoint.clone(),
        codex_app_server_client::resolve_client_environment_endpoint,
        || {
            home_called.store(true, Ordering::SeqCst);
            anyhow::bail!("codex_home must not be called for websocket")
        },
        ConfigLoadOptions::default(),
        || {
            vars_called.store(true, Ordering::SeqCst);
            Vec::<(std::ffi::OsString, std::ffi::OsString)>::new()
        },
    )
    .await?;
    assert!(!resolved_ws.verified_local_daemon);
    assert_eq!(resolved_ws.endpoint, ws_endpoint);
    assert_eq!(captured_ws, None);
    assert!(!home_called.load(Ordering::SeqCst));
    assert!(!vars_called.load(Ordering::SeqCst));
    Ok(())
}

#[tokio::test]
async fn disabled_and_enabled_forwarding_tolerate_unrelated_invalid_config_fields()
-> anyhow::Result<()> {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    let codex_home = tempfile::tempdir()?;
    let sock = codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(
        codex_home.path().join("daemon.sock"),
    )?;
    let endpoint = RemoteAppServerEndpoint::UnixSocket {
        socket_path: sock.clone(),
    };
    let verified = |ep: RemoteAppServerEndpoint| codex_app_server_client::ResolvedClientEndpoint {
        endpoint: ep,
        verified_local_daemon: true,
    };

    // Disabled + model = 1 -> succeeds, read_vars never invoked.
    std::fs::write(codex_home.path().join("config.toml"), "model = 1\n")?;
    let vars_called = AtomicBool::new(false);
    let (_, disabled_capture) = resolve_and_capture_remote_client_environment_with(
        endpoint.clone(),
        verified,
        || Ok(codex_home.path().to_path_buf()),
        ConfigLoadOptions::default(),
        || {
            vars_called.store(true, Ordering::SeqCst);
            Vec::<(std::ffi::OsString, std::ffi::OsString)>::new()
        },
    )
    .await?;
    assert_eq!(disabled_capture, None);
    assert!(!vars_called.load(Ordering::SeqCst));

    // Enabled + model = 1 -> succeeds and captures matching vars.
    std::fs::write(
        codex_home.path().join("config.toml"),
        "model = 1\n[shell_environment_policy]\nforward_client_env = [\"FOO_*\"]\n",
    )?;
    let (_, enabled_capture) = resolve_and_capture_remote_client_environment_with(
        endpoint,
        verified,
        || Ok(codex_home.path().to_path_buf()),
        ConfigLoadOptions::default(),
        || {
            vec![(
                std::ffi::OsString::from("FOO_A"),
                std::ffi::OsString::from("1"),
            )]
        },
    )
    .await?;
    let enabled_capture = enabled_capture.expect("should capture when enabled");
    assert_eq!(
        enabled_capture.values,
        [("FOO_A".to_string(), "1".to_string())]
            .into_iter()
            .collect()
    );
    Ok(())
}

#[tokio::test]
async fn invalid_forward_client_env_patterns_fail_with_descriptive_error() -> anyhow::Result<()> {
    let codex_home = tempfile::tempdir()?;
    let sock = codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(
        codex_home.path().join("daemon.sock"),
    )?;
    let endpoint = RemoteAppServerEndpoint::UnixSocket { socket_path: sock };
    let verified = |ep: RemoteAppServerEndpoint| codex_app_server_client::ResolvedClientEndpoint {
        endpoint: ep,
        verified_local_daemon: true,
    };

    for invalid_toml in [
        "[shell_environment_policy]\nforward_client_env = [\"\"]\n",
        "[shell_environment_policy]\nforward_client_env = [\"FOO=BAR\"]\n",
        "[shell_environment_policy]\nforward_client_env = [123]\n",
        "[shell_environment_policy]\nforward_client_env = \"NOT_A_LIST\"\n",
    ] {
        std::fs::write(codex_home.path().join("config.toml"), invalid_toml)?;
        let err = resolve_and_capture_remote_client_environment_with(
            endpoint.clone(),
            verified,
            || Ok(codex_home.path().to_path_buf()),
            ConfigLoadOptions::default(),
            Vec::<(std::ffi::OsString, std::ffi::OsString)>::new,
        )
        .await
        .expect_err("invalid forward_client_env should fail");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("forward_client_env"),
            "expected error mentioning forward_client_env, got: {msg}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn config_layering_system_and_user_forward_client_env_semantics() -> anyhow::Result<()> {
    use codex_core::config::LoaderOverrides;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    let temp = tempfile::tempdir()?;
    let codex_home = temp.path().join("home");
    std::fs::create_dir_all(&codex_home)?;
    let system_config_path = temp.path().join("system.toml");
    std::fs::write(
        &system_config_path,
        "[shell_environment_policy]\nforward_client_env = [\"SYS_*\"]\n",
    )?;
    let config_options = ConfigLoadOptions {
        loader_overrides: LoaderOverrides {
            system_config_path: Some(system_config_path),
            ..Default::default()
        },
        ..Default::default()
    };
    let endpoint = RemoteAppServerEndpoint::UnixSocket {
        socket_path: codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(
            codex_home.join("daemon.sock"),
        )?,
    };
    let verified = |ep: RemoteAppServerEndpoint| codex_app_server_client::ResolvedClientEndpoint {
        endpoint: ep,
        verified_local_daemon: true,
    };

    // 1. System ["SYS_*"] + user model = 1 -> honors ["SYS_*"].
    std::fs::write(codex_home.join("config.toml"), "model = 1\n")?;
    let (_, sys_captured) = resolve_and_capture_remote_client_environment_with(
        endpoint.clone(),
        verified,
        || Ok(codex_home.clone()),
        config_options.clone(),
        || {
            vec![
                (
                    std::ffi::OsString::from("SYS_ONE"),
                    std::ffi::OsString::from("s"),
                ),
                (
                    std::ffi::OsString::from("USER_ONE"),
                    std::ffi::OsString::from("u"),
                ),
            ]
        },
    )
    .await?;
    let sys_captured = sys_captured.expect("system patterns should apply");
    assert_eq!(sys_captured.patterns, vec!["SYS_*".to_string()]);
    assert_eq!(
        sys_captured.values,
        [("SYS_ONE".to_string(), "s".to_string())]
            .into_iter()
            .collect()
    );

    // 2. System ["SYS_*"] + user ["USER_*"] -> honors ["USER_*"].
    std::fs::write(
        codex_home.join("config.toml"),
        "[shell_environment_policy]\nforward_client_env = [\"USER_*\"]\n",
    )?;
    let (_, user_captured) = resolve_and_capture_remote_client_environment_with(
        endpoint.clone(),
        verified,
        || Ok(codex_home.clone()),
        config_options.clone(),
        || {
            vec![
                (
                    std::ffi::OsString::from("SYS_ONE"),
                    std::ffi::OsString::from("s"),
                ),
                (
                    std::ffi::OsString::from("USER_ONE"),
                    std::ffi::OsString::from("u"),
                ),
            ]
        },
    )
    .await?;
    let user_captured = user_captured.expect("user patterns should override system");
    assert_eq!(user_captured.patterns, vec!["USER_*".to_string()]);
    assert_eq!(
        user_captured.values,
        [("USER_ONE".to_string(), "u".to_string())]
            .into_iter()
            .collect()
    );

    // 3. System ["SYS_*"] + user [] -> disables forwarding and skips read_vars.
    std::fs::write(
        codex_home.join("config.toml"),
        "[shell_environment_policy]\nforward_client_env = []\n",
    )?;
    let vars_called = AtomicBool::new(false);
    let (_, disabled_captured) = resolve_and_capture_remote_client_environment_with(
        endpoint,
        verified,
        || Ok(codex_home.clone()),
        config_options,
        || {
            vars_called.store(true, Ordering::SeqCst);
            Vec::<(std::ffi::OsString, std::ffi::OsString)>::new()
        },
    )
    .await?;
    assert_eq!(disabled_captured, None);
    assert!(!vars_called.load(Ordering::SeqCst));
    Ok(())
}

#[tokio::test]
async fn launch_versus_dotenv_preserves_launch_present_and_absent_states() -> anyhow::Result<()> {
    let codex_home = tempfile::tempdir()?;
    std::fs::write(
        codex_home.path().join("config.toml"),
        "[shell_environment_policy]\nforward_client_env = [\"EXAMPLE_CONTEXT_ID\"]\n",
    )?;
    let endpoint = RemoteAppServerEndpoint::UnixSocket {
        socket_path: codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(
            codex_home.path().join("daemon.sock"),
        )?,
    };
    let verified = |ep: RemoteAppServerEndpoint| codex_app_server_client::ResolvedClientEndpoint {
        endpoint: ep,
        verified_local_daemon: true,
    };

    // Case A: launch-present EXAMPLE_CONTEXT_ID=client-a overridden by .env=dotenv-value -> captures "client-a".
    let mut overrides_present = codex_arg0::LaunchEnvironmentOverrides::default();
    let launch_present = [(
        std::ffi::OsString::from("EXAMPLE_CONTEXT_ID"),
        std::ffi::OsString::from("client-a"),
    )];
    overrides_present
        .record_before_set_var_with(std::ffi::OsStr::new("EXAMPLE_CONTEXT_ID"), |_| {
            Some(std::ffi::OsString::from("client-a"))
        });
    let _ = launch_present;
    let mutated_present = vec![(
        std::ffi::OsString::from("EXAMPLE_CONTEXT_ID"),
        std::ffi::OsString::from("dotenv-value"),
    )];
    let (_, captured_present) = resolve_and_capture_remote_client_environment_with(
        endpoint.clone(),
        verified,
        || Ok(codex_home.path().to_path_buf()),
        ConfigLoadOptions::default(),
        || codex_arg0::reconstruct_launch_vars_os(mutated_present.into_iter(), &overrides_present),
    )
    .await?;
    let captured_present = captured_present.expect("pattern configured");
    assert_eq!(
        captured_present.values,
        [("EXAMPLE_CONTEXT_ID".to_string(), "client-a".to_string())]
            .into_iter()
            .collect()
    );

    // Case B: launch-absent EXAMPLE_CONTEXT_ID populated by .env=dotenv-value -> Some with empty values.
    let mut overrides_absent = codex_arg0::LaunchEnvironmentOverrides::default();
    overrides_absent
        .record_before_set_var_with(std::ffi::OsStr::new("EXAMPLE_CONTEXT_ID"), |_| None);
    let mutated_absent = vec![(
        std::ffi::OsString::from("EXAMPLE_CONTEXT_ID"),
        std::ffi::OsString::from("dotenv-value"),
    )];
    let (_, captured_absent) = resolve_and_capture_remote_client_environment_with(
        endpoint,
        verified,
        || Ok(codex_home.path().to_path_buf()),
        ConfigLoadOptions::default(),
        || codex_arg0::reconstruct_launch_vars_os(mutated_absent.into_iter(), &overrides_absent),
    )
    .await?;
    let captured_absent = captured_absent.expect("pattern configured -> Some with empty values");
    assert_eq!(
        captured_absent.patterns,
        vec!["EXAMPLE_CONTEXT_ID".to_string()]
    );
    assert!(captured_absent.values.is_empty());
    Ok(())
}
