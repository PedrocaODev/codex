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
async fn unix_socket_client_environment_captures_matching_vars_and_respects_disabled()
-> anyhow::Result<()> {
    let codex_home = tempfile::tempdir()?;
    let vars = [
        ("FOO_ONE".to_string(), "1".to_string()),
        ("OTHER".to_string(), "2".to_string()),
    ];

    assert_eq!(
        capture_unix_socket_client_environment_from_vars(codex_home.path(), vars.clone()).await?,
        None
    );

    std::fs::write(
        codex_home.path().join("config.toml"),
        "[shell_environment_policy]\nforward_client_env = [\"FOO_*\"]\n",
    )?;
    let captured = capture_unix_socket_client_environment_from_vars(codex_home.path(), vars)
        .await?
        .expect("unix socket helper should capture matching env vars");
    assert_eq!(captured.patterns, vec!["FOO_*".to_string()]);
    assert_eq!(
        captured.values,
        [("FOO_ONE".to_string(), "1".to_string())]
            .into_iter()
            .collect()
    );
    Ok(())
}
