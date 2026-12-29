use std::collections::BTreeMap;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::sync::Arc;

use codex_analytics::AnalyticsEventsClient;
use codex_analytics::AppServerRpcTransport;
use codex_app_server_protocol::ClientInfo;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::InitializeCapabilities;
use codex_app_server_protocol::InitializeParams;
use codex_app_server_protocol::JSONRPCRequest;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::TurnClientEnvironment;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_transport::AppServerTransport;
use codex_app_server_transport::ConnectionOrigin;
use codex_arg0::Arg0DispatchPaths;
use codex_config::CloudConfigBundleLoader;
use codex_config::LoaderOverrides;
use codex_core::config::ConfigBuilder;
use codex_exec_server::EnvironmentManager;
use codex_feedback::CodexFeedback;
use codex_login::AuthManager;
use codex_protocol::protocol::SessionSource;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use tempfile::TempDir;
use tokio::sync::mpsc;

use super::*;
use crate::config_manager::ConfigManager;
use crate::error_code::INVALID_PARAMS_ERROR_CODE;
use crate::error_code::INVALID_REQUEST_ERROR_CODE;
use crate::message_processor::ConnectionSessionState;
use crate::message_processor::MessageProcessor;
use crate::message_processor::MessageProcessorArgs;
use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::OutgoingEnvelope;
use crate::outgoing_message::OutgoingMessage;
use crate::outgoing_message::OutgoingMessageSender;
use crate::plugin_config_reload::PluginStartupConfig;
use crate::request_processors::InitializeRequestProcessor;

#[test]
fn transport_matrix_allows_only_local_transports() {
    let temp_dir = TempDir::new().expect("temp dir");
    let socket_path = AbsolutePathBuf::from_absolute_path(temp_dir.path().join("daemon.sock"))
        .expect("absolute socket path");
    let bind_address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);

    let transports = [
        AppServerTransport::Stdio,
        AppServerTransport::UnixSocket { socket_path },
        AppServerTransport::WebSocket { bind_address },
        AppServerTransport::Off,
    ];
    let origins = [
        ConnectionOrigin::Stdio,
        ConnectionOrigin::InProcess,
        ConnectionOrigin::WebSocket,
        ConnectionOrigin::RemoteControl,
    ];

    for transport in &transports {
        for origin in origins {
            let expected = matches!(
                (transport, origin),
                (_, ConnectionOrigin::InProcess)
                    | (AppServerTransport::Stdio, ConnectionOrigin::Stdio)
                    | (
                        AppServerTransport::UnixSocket { .. },
                        ConnectionOrigin::WebSocket
                    )
            );
            assert_eq!(
                is_local_client_environment_transport(transport, origin),
                expected,
                "unexpected result for transport={transport:?}, origin={origin:?}",
            );
        }
    }
}

#[test]
fn ingress_rejects_remote_even_when_empty() {
    assert_eq!(
        validate_turn_client_environment_ingress(
            None, /*allow_local_client_environment*/ false
        ),
        Ok(None)
    );

    let err = validate_turn_client_environment_ingress(
        Some(TurnClientEnvironment::default()),
        /*allow_local_client_environment*/ false,
    )
    .expect_err("remote clientEnvironment should be rejected");
    assert_eq!(err.code, INVALID_REQUEST_ERROR_CODE);
    assert!(err.message.contains("local transports"));
}

#[test]
fn ingress_returns_none_for_empty_local_selection() {
    assert_eq!(
        validate_turn_client_environment_ingress(
            None, /*allow_local_client_environment*/ true
        ),
        Ok(None)
    );
    assert_eq!(
        validate_turn_client_environment_ingress(
            Some(TurnClientEnvironment::default()),
            /*allow_local_client_environment*/ true,
        ),
        Ok(None)
    );
}

#[test]
fn ingress_rejects_invalid_patterns_keys_and_values() {
    let empty_patterns_with_values = TurnClientEnvironment {
        patterns: Vec::new(),
        values: BTreeMap::from([("FOO".to_string(), "bar".to_string())]),
    };
    let err = validate_turn_client_environment_ingress(
        Some(empty_patterns_with_values),
        /*allow_local_client_environment*/ true,
    )
    .expect_err("values without patterns should fail");
    assert_eq!(err.code, INVALID_PARAMS_ERROR_CODE);

    for bad_pattern in ["", "   ", "FOO=BAR", "FOO\0BAR"] {
        let env = TurnClientEnvironment {
            patterns: vec![bad_pattern.to_string()],
            values: BTreeMap::new(),
        };
        let err = validate_turn_client_environment_ingress(
            Some(env),
            /*allow_local_client_environment*/ true,
        )
        .expect_err("invalid pattern should fail");
        assert_eq!(err.code, INVALID_PARAMS_ERROR_CODE);
    }

    for bad_key in ["", "FOO=BAR", "FOO\0BAR"] {
        let env = TurnClientEnvironment {
            patterns: vec!["*".to_string()],
            values: BTreeMap::from([(bad_key.to_string(), "val".to_string())]),
        };
        let err = validate_turn_client_environment_ingress(
            Some(env),
            /*allow_local_client_environment*/ true,
        )
        .expect_err("invalid key should fail");
        assert_eq!(err.code, INVALID_PARAMS_ERROR_CODE);
    }

    let nul_value = TurnClientEnvironment {
        patterns: vec!["FOO".to_string()],
        values: BTreeMap::from([("FOO".to_string(), "bad\0val".to_string())]),
    };
    let err = validate_turn_client_environment_ingress(
        Some(nul_value),
        /*allow_local_client_environment*/ true,
    )
    .expect_err("NUL value should fail");
    assert_eq!(err.code, INVALID_PARAMS_ERROR_CODE);
}

#[test]
fn ingress_rejects_unmatched_value_without_echoing_key_or_value() {
    let env = TurnClientEnvironment {
        patterns: vec!["HERDR_*".to_string()],
        values: BTreeMap::from([(
            "SECRET_UNMATCHED_KEY".to_string(),
            "top-secret-val".to_string(),
        )]),
    };
    let err = validate_turn_client_environment_ingress(
        Some(env),
        /*allow_local_client_environment*/ true,
    )
    .expect_err("unmatched key should fail");
    assert_eq!(err.code, INVALID_PARAMS_ERROR_CODE);
    assert!(!err.message.contains("SECRET_UNMATCHED_KEY"));
    assert!(!err.message.contains("top-secret-val"));
}

#[test]
fn ingress_scrubs_non_inheritable_keys_silently_and_preserves_valid_entries() {
    let env = TurnClientEnvironment {
        patterns: vec!["*".to_string()],
        values: BTreeMap::from([
            (
                "CODEX_GUARDIAN_DECISIONS_API_KEY".to_string(),
                "secret-key".to_string(),
            ),
            (
                "OPENAI_IDENTITY_TOKEN_FILE".to_string(),
                "/tmp/token".to_string(),
            ),
            ("HERDR_LANE".to_string(), "client-transport".to_string()),
        ]),
    };
    let validated = validate_turn_client_environment_ingress(
        Some(env),
        /*allow_local_client_environment*/ true,
    )
    .expect("wildcard with non-inheritable vars should succeed")
    .expect("should produce validated client environment");
    assert_eq!(validated.patterns, vec!["*".to_string()]);
    assert_eq!(
        validated.values,
        BTreeMap::from([("HERDR_LANE".to_string(), "client-transport".to_string())])
    );

    let absent_value_env = TurnClientEnvironment {
        patterns: vec!["EXACT_VAR".to_string(), "HERDR_*".to_string()],
        values: BTreeMap::new(),
    };
    let validated_absent = validate_turn_client_environment_ingress(
        Some(absent_value_env),
        /*allow_local_client_environment*/ true,
    )
    .expect("absent value selection should succeed")
    .expect("should produce validated client environment");
    assert_eq!(
        validated_absent.patterns,
        vec!["EXACT_VAR".to_string(), "HERDR_*".to_string()]
    );
    assert!(validated_absent.values.is_empty());

    let debug_output = format!("{validated:?}");
    assert!(debug_output.contains("patterns_count: 1"));
    assert!(debug_output.contains("values_count: 1"));
    assert!(!debug_output.contains("HERDR_LANE"));
    assert!(!debug_output.contains("client-transport"));
}

#[test]
fn analytics_redaction_scrubs_client_environment_from_turn_start() {
    let request = ClientRequest::TurnStart {
        request_id: RequestId::Integer(42),
        params: TurnStartParams {
            thread_id: "thr_123".to_string(),
            client_environment: Some(TurnClientEnvironment {
                patterns: vec!["HERDR_*".to_string()],
                values: BTreeMap::from([(
                    "HERDR_SECRET_VALUE".to_string(),
                    "do-not-log".to_string(),
                )]),
            }),
            ..Default::default()
        },
    };

    let redacted = InitializeRequestProcessor::redact_client_request_for_analytics(&request);
    match redacted.as_ref() {
        ClientRequest::TurnStart { request_id, params } => {
            assert_eq!(request_id, &RequestId::Integer(42));
            assert_eq!(params.thread_id, "thr_123");
            assert_eq!(params.client_environment, None);
        }
        other => panic!("unexpected request variant: {other:?}"),
    }
}

async fn build_test_processor() -> (
    TempDir,
    Arc<MessageProcessor>,
    mpsc::Receiver<OutgoingEnvelope>,
) {
    let codex_home = TempDir::new().expect("temp dir");
    let config = Arc::new(
        ConfigBuilder::default()
            .codex_home(codex_home.path().to_path_buf())
            .build()
            .await
            .expect("build test config"),
    );
    let auth_manager =
        AuthManager::shared_from_config(config.as_ref(), /*enable_codex_api_key_env*/ false)
            .await
            .expect("auth manager");
    let (outgoing_tx, outgoing_rx) = mpsc::channel(16);
    let config_manager = ConfigManager::new(
        config.codex_home.to_path_buf(),
        Vec::new(),
        LoaderOverrides::with_managed_config_path_for_tests(
            config.codex_home.join("managed_config.toml").to_path_buf(),
        ),
        /*strict_config*/ false,
        CloudConfigBundleLoader::default(),
        Arg0DispatchPaths::default(),
        Arc::new(codex_config::NoopThreadConfigLoader),
    );
    let analytics_events_client = AnalyticsEventsClient::disabled();
    let outgoing = Arc::new(OutgoingMessageSender::new(
        outgoing_tx,
        analytics_events_client.clone(),
    ));
    let processor = Arc::new(MessageProcessor::new(MessageProcessorArgs {
        cloud_skill_provider: None,
        outgoing,
        analytics_events_client,
        arg0_paths: Arg0DispatchPaths::default(),
        startup_cwd: Some(config.cwd.to_path_buf()),
        config,
        config_manager,
        environment_manager: Arc::new(EnvironmentManager::default_for_tests()),
        feedback: CodexFeedback::new(),
        log_db: None,
        state_db: None,
        config_warnings: Vec::new(),
        startup_warnings_tx: mpsc::unbounded_channel().0,
        session_source: SessionSource::VSCode,
        user_verification: Arc::new(crate::user_verification::Service::new(Arc::clone(
            &auth_manager,
        ))),
        auth_manager,
        runtime_auth_slot: None,
        installation_id: "11111111-1111-4111-8111-111111111111".to_string(),
        code_mode_session_provider: None,
        rpc_transport: AppServerRpcTransport::Stdio,
        remote_control_handle: None,
        plugin_startup_tasks: Some(PluginStartupConfig::Current),
    }));
    (codex_home, processor, outgoing_rx)
}

fn to_jsonrpc_request(request: ClientRequest) -> JSONRPCRequest {
    serde_json::from_value(serde_json::to_value(request).expect("serialize request"))
        .expect("convert to JSONRPCRequest")
}

async fn initialize_session(
    processor: &Arc<MessageProcessor>,
    outgoing_rx: &mut mpsc::Receiver<OutgoingEnvelope>,
    transport: &AppServerTransport,
    origin: ConnectionOrigin,
) -> Arc<ConnectionSessionState> {
    let session = Arc::new(ConnectionSessionState::new(origin));
    let init_request = to_jsonrpc_request(ClientRequest::Initialize {
        request_id: RequestId::Integer(1),
        params: InitializeParams {
            client_info: ClientInfo {
                name: "client-env-tests".to_string(),
                title: None,
                version: "0.1.0".to_string(),
            },
            capabilities: Some(InitializeCapabilities {
                experimental_api: true,
                ..Default::default()
            }),
        },
    });
    processor
        .process_request(
            ConnectionId(1),
            init_request,
            transport,
            Arc::clone(&session),
        )
        .await;
    let _ = outgoing_rx.recv().await.expect("initialize response");
    assert!(session.initialized());
    session
}

async fn recv_error_for_request(
    outgoing_rx: &mut mpsc::Receiver<OutgoingEnvelope>,
    expected_id: RequestId,
) -> codex_app_server_protocol::JSONRPCErrorError {
    loop {
        match outgoing_rx.recv().await.expect("outgoing envelope") {
            OutgoingEnvelope::ToConnection {
                message: OutgoingMessage::Error(err),
                ..
            } if err.id == expected_id => return err.error,
            _ => continue,
        }
    }
}

#[test]
fn message_processor_rejects_remote_and_allows_local_client_environment() {
    let handle = std::thread::Builder::new()
        .name("message_processor_rejects_remote_and_allows_local_client_environment".to_string())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(Box::pin(async {
                let (_codex_home, processor, mut outgoing_rx) = build_test_processor().await;
                let unique_env_key = "CODEX_SLICE3_CLIENT_ENV_TEST_KEY";
                let env_payload = TurnClientEnvironment {
                    patterns: vec![unique_env_key.to_string()],
                    values: BTreeMap::from([(unique_env_key.to_string(), "test-val".to_string())]),
                };

                let ws_transport = AppServerTransport::WebSocket {
                    bind_address: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080),
                };
                for origin in [ConnectionOrigin::WebSocket, ConnectionOrigin::RemoteControl] {
                    let session =
                        initialize_session(&processor, &mut outgoing_rx, &ws_transport, origin)
                            .await;
                    let req = to_jsonrpc_request(ClientRequest::TurnStart {
                        request_id: RequestId::Integer(2),
                        params: TurnStartParams {
                            thread_id: "00000000-0000-4000-8000-000000000000".to_string(),
                            client_environment: Some(env_payload.clone()),
                            ..Default::default()
                        },
                    });
                    processor
                        .process_request(ConnectionId(1), req, &ws_transport, session)
                        .await;
                    let err = recv_error_for_request(&mut outgoing_rx, RequestId::Integer(2)).await;
                    assert_eq!(err.code, INVALID_REQUEST_ERROR_CODE);
                    assert!(err.message.contains("local transports"));
                }

                let socket_dir = TempDir::new().expect("socket dir");
                let unix_transport = AppServerTransport::UnixSocket {
                    socket_path: AbsolutePathBuf::from_absolute_path(
                        socket_dir.path().join("daemon.sock"),
                    )
                    .expect("socket path"),
                };
                for (transport, origin) in [
                    (AppServerTransport::Stdio, ConnectionOrigin::Stdio),
                    (unix_transport, ConnectionOrigin::WebSocket),
                ] {
                    let session =
                        initialize_session(&processor, &mut outgoing_rx, &transport, origin).await;
                    let req = to_jsonrpc_request(ClientRequest::TurnStart {
                        request_id: RequestId::Integer(3),
                        params: TurnStartParams {
                            thread_id: "00000000-0000-4000-8000-000000000000".to_string(),
                            client_environment: Some(env_payload.clone()),
                            ..Default::default()
                        },
                    });
                    processor
                        .process_request(ConnectionId(1), req, &transport, session)
                        .await;
                    let err = recv_error_for_request(&mut outgoing_rx, RequestId::Integer(3)).await;
                    // Ingress validation passed and reached turn_start_inner (thread lookup).
                    assert!(
                        !err.message.contains("local transports")
                            && !err.message.contains("clientEnvironment"),
                        "expected downstream thread-lookup error after passing ingress validation, got: {}",
                        err.message
                    );
                    assert_ne!(err.code, INVALID_PARAMS_ERROR_CODE);
                }

                let in_process_session =
                    Arc::new(ConnectionSessionState::new(ConnectionOrigin::InProcess));
                processor
                    .process_client_request(
                        ConnectionId(2),
                        ClientRequest::Initialize {
                            request_id: RequestId::Integer(10),
                            params: InitializeParams {
                                client_info: ClientInfo {
                                    name: "in-process-test".to_string(),
                                    title: None,
                                    version: "0.1.0".to_string(),
                                },
                                capabilities: Some(InitializeCapabilities {
                                    experimental_api: true,
                                    ..Default::default()
                                }),
                            },
                        },
                        Arc::clone(&in_process_session),
                        tokio_util::sync::CancellationToken::new(),
                    )
                    .await;
                let _ = outgoing_rx.recv().await.expect("in-process init response");
                processor
                    .process_client_request(
                        ConnectionId(2),
                        ClientRequest::TurnStart {
                            request_id: RequestId::Integer(11),
                            params: TurnStartParams {
                                thread_id: "00000000-0000-4000-8000-000000000000".to_string(),
                                client_environment: Some(env_payload),
                                ..Default::default()
                            },
                        },
                        in_process_session,
                        tokio_util::sync::CancellationToken::new(),
                    )
                    .await;
                let err = recv_error_for_request(&mut outgoing_rx, RequestId::Integer(11)).await;
                assert!(
                    !err.message.contains("local transports")
                        && !err.message.contains("clientEnvironment"),
                    "expected downstream thread-lookup error after passing ingress validation, got: {}",
                    err.message
                );
                assert_ne!(err.code, INVALID_PARAMS_ERROR_CODE);
                assert!(std::env::var_os(unique_env_key).is_none());
            }));
        })
        .expect("spawn test thread");
    if let Err(err) = handle.join() {
        std::panic::resume_unwind(err);
    }
}
