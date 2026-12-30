use std::collections::BTreeMap;
use std::collections::HashMap;

use codex_otel::MetricsClient;
use codex_otel::MetricsConfig;
use codex_protocol::config_types::ShellEnvironmentPolicyInherit;
use codex_sandboxing::WrappedSandboxCommand;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::data::AggregatedMetrics;
use opentelemetry_sdk::metrics::data::MetricData;
use pretty_assertions::assert_eq;
use test_case::test_case;

use super::CapturePurpose;
use super::MAX_FILE_SNAPSHOT_BYTES;
use super::MAX_SNAPSHOT_ATTEMPTS;
use super::MAX_SNAPSHOT_BYTES;
use super::SNAPSHOT_RETRY_BACKOFF;
use super::ShellSnapshotCache;
use super::SnapshotReplay;
use super::parse_snapshot;
use crate::process_sandbox::prepare_exec_request_with_telemetry;
use crate::process_telemetry::ProcessTelemetry;
use crate::protocol::ExecEnvPolicy;
use crate::protocol::ExecParams;
use crate::protocol::ProcessId;
use crate::protocol::ShellInfo;
use crate::protocol::ShellSnapshotRequest;
use crate::telemetry::ExecServerTelemetry;

#[test_case(1, CapturePurpose::Execution; "succeeds_on_first_attempt")]
#[test_case(2, CapturePurpose::Execution; "recovers_on_second_attempt")]
#[test_case(3, CapturePurpose::Execution; "recovers_on_last_attempt")]
#[test_case(4, CapturePurpose::Execution; "stops_after_three_failures")]
#[test_case(2, CapturePurpose::Prewarm; "failed_prewarm_releases_waiting_command")]
#[test_case(3, CapturePurpose::Prewarm; "failed_prewarm_preserves_last_attempt")]
#[test_case(4, CapturePurpose::Prewarm; "failed_prewarm_preserves_retry_limit")]
#[tokio::test]
async fn snapshot_failure_retries_are_bounded_and_single_flight(
    recovery_attempt: usize,
    initial_purpose: CapturePurpose,
) -> anyhow::Result<()> {
    let prewarm_fails_first = initial_purpose == CapturePurpose::Prewarm;
    let home = tempfile::TempDir::new()?;
    let profile = home.path().join(".bashrc");
    std::fs::write(&profile, "printf x >> \"$HOME/captures\"\nexit 7\n")?;
    let params = ExecParams {
        metadata: Default::default(),
        process_id: ProcessId::from("snapshot-retry"),
        argv: vec![
            "/bin/bash".to_string(),
            "-lc".to_string(),
            "true".to_string(),
        ],
        cwd: codex_utils_path_uri::PathUri::from_host_native_path(home.path())?,
        env: HashMap::from([
            (
                "HOME".to_string(),
                home.path().to_string_lossy().into_owned(),
            ),
            ("PATH".to_string(), "/usr/bin:/bin".to_string()),
        ]),
        env_policy: None,
        shell_snapshot: Some(ShellSnapshotRequest {
            scope_id: "attachment-1".to_string(),
            shell: ShellInfo {
                name: "bash".to_string(),
                path: "/bin/bash".to_string(),
            },
            client_env_patterns: Vec::new(),
        }),
        tty: false,
        pipe_stdin: false,
        arg0: None,
        sandbox: None,
        enforce_managed_network: false,
        managed_network: None,
        network_proxy: None,
    };
    let cache = ShellSnapshotCache::default();
    let metrics = MetricsClient::new(
        MetricsConfig::in_memory(
            "test",
            "codex-exec-server",
            env!("CARGO_PKG_VERSION"),
            InMemoryMetricExporter::default(),
        )
        .with_runtime_reader(),
    )?;
    let telemetry = ExecServerTelemetry::new(metrics.clone());

    let mut expected_commands = BTreeMap::new();
    for attempt in 1..=5 {
        if attempt == recovery_attempt {
            std::fs::write(
                &profile,
                "printf x >> \"$HOME/captures\"\nprofile_helper() { printf recovered; }\n",
            )?;
        }
        let (mut prepared, _) = prepare_exec_request_with_telemetry(
            &params,
            params.env.clone(),
            /*runtime_paths*/ None,
            /*network_policy_decider*/ None,
            /*network_policy_audit_observer*/ None,
            &codex_network_proxy::RemoteCredentialBrokerCache::default(),
            &ProcessTelemetry::default(),
        )
        .await
        .expect("prepare capture");
        let (mut concurrent, _) = prepare_exec_request_with_telemetry(
            &params,
            params.env.clone(),
            /*runtime_paths*/ None,
            /*network_policy_decider*/ None,
            /*network_policy_audit_observer*/ None,
            &codex_network_proxy::RemoteCredentialBrokerCache::default(),
            &ProcessTelemetry::default(),
        )
        .await
        .expect("prepare concurrent capture");
        let prewarming = prewarm_fails_first && attempt == 1;
        let purpose = if prewarming {
            CapturePurpose::Prewarm
        } else {
            CapturePurpose::Execution
        };
        let credential_brokers = codex_network_proxy::RemoteCredentialBrokerCache::default();
        let (first, second) = tokio::join!(
            biased;
            cache.prepare(&params, &mut prepared, /*proxy*/ None, &telemetry, purpose, &credential_brokers),
            cache.prepare(&params, &mut concurrent, /*proxy*/ None, &telemetry, CapturePurpose::Execution, &credential_brokers),
        );
        let first = if prewarming {
            first.expect_err("prewarm must report failure without caching it");
            None
        } else {
            first.expect("capture failure must preserve command fallback")
        };
        let second = second.expect("waiting command must complete even when prewarm fails");
        let replay = |prepared: WrappedSandboxCommand, reader: Option<std::fs::File>| {
            let mut request = prepared.into_command_request().expect("shell command");
            if let Some(reader) = reader {
                let fd = std::os::fd::AsRawFd::as_raw_fd(&reader);
                request.command[2] =
                    request.command[2].replace(&format!("/dev/fd/{fd}"), "/dev/fd/SNAPSHOT");
            }
            (request.command, request.env)
        };
        let (command, env) = replay(concurrent, second);

        let outcome = if command != params.argv {
            "used"
        } else {
            "fallback"
        };
        *expected_commands.entry(outcome.to_string()).or_insert(0) +=
            if prewarming { 1 } else { 2 };
        tokio::time::pause();
        if attempt < recovery_attempt || recovery_attempt > MAX_SNAPSHOT_ATTEMPTS {
            cache
                .prepare(
                    &params,
                    &mut prepared,
                    /*proxy*/ None,
                    &telemetry,
                    CapturePurpose::Execution,
                    &credential_brokers,
                )
                .await
                .expect("capture must stay cached during backoff");
            *expected_commands.entry("fallback".to_string()).or_insert(0) += 1;
            assert_eq!((&command, &env), (&params.argv, &params.env));
        } else {
            assert_ne!(command, params.argv);
        }
        assert_eq!(replay(prepared, first), (command, env));
        assert_eq!(
            std::fs::read_to_string(home.path().join("captures"))?,
            "x".repeat(
                attempt.min(recovery_attempt).min(MAX_SNAPSHOT_ATTEMPTS)
                    + usize::from(prewarm_fails_first)
            )
        );
        tokio::time::advance(SNAPSHOT_RETRY_BACKOFF).await;
        tokio::time::resume();
    }

    let snapshot = metrics.snapshot()?;
    let mut counters = BTreeMap::new();
    let mut durations = BTreeMap::new();
    let mut commands = BTreeMap::new();
    let mut waits = BTreeMap::new();
    for metric in snapshot
        .scope_metrics()
        .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
    {
        match metric.name() {
            "codex.shell_snapshot" => {
                let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
                    panic!("expected shell snapshot counter");
                };
                for point in sum.data_points() {
                    let tags = point
                        .attributes()
                        .map(|attribute| (attribute.key.to_string(), attribute.value.to_string()))
                        .collect::<BTreeMap<_, _>>();
                    counters.insert(tags, point.value());
                }
            }
            "codex.shell_snapshot.duration_ms" => {
                let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = metric.data() else {
                    panic!("expected shell snapshot duration histogram");
                };
                for point in histogram.data_points() {
                    let tags = point
                        .attributes()
                        .map(|attribute| (attribute.key.to_string(), attribute.value.to_string()))
                        .collect::<BTreeMap<_, _>>();
                    durations.insert(tags, point.count());
                }
            }
            "codex.shell_snapshot.command" => {
                let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
                    panic!("expected command counter");
                };
                for point in sum.data_points() {
                    let outcome = point
                        .attributes()
                        .find(|tag| tag.key.as_str() == "outcome")
                        .unwrap()
                        .value
                        .to_string();
                    *commands.entry(outcome).or_insert(0) += point.value();
                }
            }
            "codex.shell_snapshot.wait_ms" => {
                let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = metric.data() else {
                    panic!("expected wait histogram");
                };
                for point in histogram.data_points() {
                    let outcome = point
                        .attributes()
                        .find(|tag| tag.key.as_str() == "outcome")
                        .unwrap()
                        .value
                        .to_string();
                    *waits.entry(outcome).or_insert(0) += point.count();
                }
            }
            _ => {}
        }
    }
    assert_eq!(
        (commands, waits),
        (expected_commands.clone(), expected_commands)
    );
    let mut expected_counters = BTreeMap::new();
    let mut expected_durations = BTreeMap::new();
    let captures = prewarm_fails_first
        .then_some(("prewarm", 1))
        .into_iter()
        .chain(
            (1..=recovery_attempt.min(MAX_SNAPSHOT_ATTEMPTS)).map(|attempt| ("execution", attempt)),
        );
    for (purpose, attempt) in captures {
        let success = purpose == "execution" && attempt == recovery_attempt;
        let mut tags = BTreeMap::from([
            ("version".to_string(), "v2".to_string()),
            ("success".to_string(), success.to_string()),
            ("purpose".to_string(), purpose.to_string()),
            ("attempt".to_string(), attempt.to_string()),
            ("shell".to_string(), "bash".to_string()),
            ("sandbox".to_string(), "none".to_string()),
        ]);
        if !success {
            tags.insert("failure_reason".to_string(), "nonzero_exit".to_string());
        }
        expected_durations.insert(tags.clone(), /*value*/ 1);
        expected_counters.insert(tags, /*value*/ 1);
    }
    assert_eq!(
        (counters, durations),
        (expected_counters, expected_durations)
    );
    Ok(())
}

#[test]
fn snapshot_size_limit_counts_state_and_environment_before_filtering() {
    let half = "x".repeat(MAX_SNAPSHOT_BYTES / 2);
    let oversized = format!("# Snapshot file\n# {half}\n\0\0\0FILTERED={half}\0");
    let policy = ExecEnvPolicy {
        inherit: ShellEnvironmentPolicyInherit::All,
        ignore_default_excludes: false,
        exclude: vec!["FILTERED".to_string()],
        r#set: HashMap::new(),
        include_only: Vec::new(),
    };
    assert!(
        parse_snapshot(
            ShellType::Bash,
            oversized.as_bytes(),
            Some(&policy),
            SnapshotReplay::Environment
        )
        .is_err()
    );
}

#[test]
fn snapshot_filters_profile_exports_after_capture() {
    let policy = ExecEnvPolicy {
        inherit: ShellEnvironmentPolicyInherit::All,
        ignore_default_excludes: false,
        exclude: vec!["PROFILE_DENIED".to_string()],
        r#set: HashMap::from([
            ("PROFILE_ALLOWED".to_string(), "override".to_string()),
            ("CODEX_THREAD_ID".to_string(), "policy-thread".to_string()),
            ("CODEX_TOOL_CALL_ID".to_string(), "policy-call".to_string()),
        ]),
        // Metadata must survive policy filtering so the cache owns its removal.
        include_only: vec![
            "PROFILE_*".to_string(),
            "CODEX_THREAD_ID".to_string(),
            "CODEX_TOOL_CALL_ID".to_string(),
        ],
    };
    let snapshot = parse_snapshot(
        ShellType::Bash,
        b"profile \xff noise\n# Snapshot file\nfunction profile_helper() { :; }\n\0alias profile_alias='profile_helper'\n\0PROFILE_DENIED\0export PROFILE_DENIED=denied\n\0NON_UTF8\0export NON_UTF8='\xff'\n\0\0PROFILE_ALLOWED=profile\0PROFILE_DENIED=denied\0PROFILE_SECRET=secret\0PWD=/tmp\0NON_UTF8=\xff\0CODEX_THREAD_ID=capture-thread\0CODEX_TOOL_CALL_ID=profile-call\0",
        Some(&policy),
        SnapshotReplay::Environment,
    )
    .expect("snapshot should parse");

    assert_eq!(
        snapshot.environment,
        HashMap::from([("PROFILE_ALLOWED".to_string(), "override".to_string())])
    );
    assert_eq!(
        snapshot.state,
        "# Snapshot file\nfunction profile_helper() { :; }\nalias profile_alias='profile_helper'\n"
    );
}

#[test]
fn snapshot_preserves_profile_exports_with_restrictive_inheritance() {
    for inherit in [
        ShellEnvironmentPolicyInherit::None,
        ShellEnvironmentPolicyInherit::Core,
    ] {
        let policy = ExecEnvPolicy {
            inherit,
            ignore_default_excludes: false,
            exclude: vec!["PROFILE_DENIED".to_string()],
            r#set: HashMap::new(),
            include_only: Vec::new(),
        };
        let snapshot = parse_snapshot(
            ShellType::Bash,
            b"# Snapshot file\n\0\0\0PROFILE_ALLOWED=profile\0SDKROOT=/sdk\0PROFILE_SECRET=secret\0PROFILE_DENIED=denied\0",
            Some(&policy),
            SnapshotReplay::Environment,
        )
        .expect("snapshot should parse");

        assert_eq!(
            snapshot.environment,
            HashMap::from([
                ("PROFILE_ALLOWED".to_string(), "profile".to_string()),
                ("SDKROOT".to_string(), "/sdk".to_string()),
            ])
        );
    }
}

#[test]
fn snapshot_caches_only_unmanaged_proxy_state() {
    for (exports, expected) in [
        (
            "PROFILE_ALLOWED=profile\0HTTP_PROXY=http://127.0.0.1:4321\0CODEX_NETWORK_PROXY_ACTIVE=1\0CODEX_NETWORK_PROXY_CREDENTIAL_BROKER_ACTIVE=1\0",
            HashMap::from([("PROFILE_ALLOWED".to_string(), "profile".to_string())]),
        ),
        (
            "PROFILE_ALLOWED=profile\0HTTP_PROXY=http://user-proxy.example\0",
            HashMap::from([
                ("PROFILE_ALLOWED".to_string(), "profile".to_string()),
                (
                    "HTTP_PROXY".to_string(),
                    "http://user-proxy.example".to_string(),
                ),
            ]),
        ),
    ] {
        let output = format!(
            "# Snapshot file\n\0\0\0{exports}CODEX_THREAD_ID=capture-thread\0CODEX_TOOL_CALL_ID=profile-call\0"
        );
        let snapshot = parse_snapshot(
            ShellType::Bash,
            output.as_bytes(),
            /*env_policy*/ None,
            SnapshotReplay::Environment,
        )
        .expect("snapshot should parse");

        assert_eq!(snapshot.environment, expected);
    }
}

use codex_shell_command::shell_detect::ShellType;

#[test_case(SnapshotReplay::File, 1024 * 1024, 0, None; "file_accepts_large_state")]
#[test_case(SnapshotReplay::Environment, 1024 * 1024, 0, Some("state_too_large"); "fallback_rejects_large_state")]
#[test_case(SnapshotReplay::File, MAX_FILE_SNAPSHOT_BYTES, 0, Some("state_too_large"); "file_rejects_oversized_state")]
#[test_case(SnapshotReplay::File, 0, MAX_SNAPSHOT_BYTES, Some("environment_too_large"); "file_keeps_environment_limit")]
fn snapshot_replay_size_limits(
    replay: SnapshotReplay,
    state_bytes: usize,
    environment_bytes: usize,
    expected_failure: Option<&str>,
) {
    let output = format!(
        "# Snapshot file\n# {}\n\0\0\0PADDING={}\0",
        "x".repeat(state_bytes),
        "x".repeat(environment_bytes),
    );
    let result = parse_snapshot(
        ShellType::Bash,
        output.as_bytes(),
        /*env_policy*/ None,
        replay,
    );
    assert_eq!(result.err().map(|(reason, _)| reason), expected_failure);
}

#[tokio::test]
async fn snapshot_capture_excludes_client_env_across_shared_scope_turns() -> anyhow::Result<()> {
    let home = tempfile::TempDir::new()?;
    let baseline_output = std::process::Command::new("/bin/bash")
        .args(["-lc", "printf '%s' \"${LANG:-unset}\""])
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", "/usr/bin:/bin")
        .output()?;
    anyhow::ensure!(
        baseline_output.status.success(),
        "baseline command failed: {baseline_output:?}"
    );
    let baseline_lang = String::from_utf8_lossy(&baseline_output.stdout).into_owned();

    let profile = home.path().join(".bash_profile");
    std::fs::write(
        &profile,
        concat!(
            "printf 'x' >> \"$HOME/captures\"\n",
            "export EXAMPLE_CONTEXT_ID=rc-stale\n",
            "export DERIVED_FROM_CTX=\"${EXAMPLE_CONTEXT_ID:-unset}\"\n",
            "export DERIVED_FROM_VERSION=\"${CODEX_VERSION:-missing}\"\n",
            "export DERIVED_FROM_LANG=\"${LANG:-unset}\"\n",
            "export DERIVED_FROM_NO_COLOR=\"${NO_COLOR:-unset}\"\n",
        ),
    )?;
    let cache = ShellSnapshotCache::default();
    let metrics = MetricsClient::new(
        MetricsConfig::in_memory(
            "test",
            "codex-exec-server",
            env!("CARGO_PKG_VERSION"),
            InMemoryMetricExporter::default(),
        )
        .with_runtime_reader(),
    )?;
    let telemetry = ExecServerTelemetry::new(metrics);
    let credential_brokers = codex_network_proxy::RemoteCredentialBrokerCache::default();

    let run_turn = |client_value: Option<&str>,
                    lang_value: Option<&str>,
                    no_color_value: Option<&str>| {
        let client_value = client_value.map(str::to_string);
        let lang_value = lang_value.map(str::to_string);
        let no_color_value = no_color_value.map(str::to_string);
        let home = home.path().to_path_buf();
        let cache = &cache;
        let telemetry = &telemetry;
        let credential_brokers = &credential_brokers;
        async move {
            let mut env = HashMap::from([
                ("HOME".to_string(), home.to_string_lossy().into_owned()),
                ("PATH".to_string(), "/usr/bin:/bin".to_string()),
                ("CODEX_VERSION".to_string(), "0.0.0".to_string()),
            ]);
            if let Some(value) = client_value {
                env.insert("EXAMPLE_CONTEXT_ID".to_string(), value);
            }
            if let Some(lang) = lang_value {
                env.insert("LANG".to_string(), lang);
            }
            if let Some(no_color) = no_color_value {
                env.insert("NO_COLOR".to_string(), no_color);
            }
            let params = ExecParams {
                metadata: Default::default(),
                process_id: ProcessId::from("v2-client-env"),
                argv: vec![
                    "/bin/bash".to_string(),
                    "-lc".to_string(),
                    "printf '%s|%s|%s|%s|%s|%s|%s' \"${EXAMPLE_CONTEXT_ID:-unset}\" \"${DERIVED_FROM_CTX:-unset}\" \"${DERIVED_FROM_VERSION:-missing}\" \"${LANG:-unset}\" \"${DERIVED_FROM_LANG:-unset}\" \"${NO_COLOR:-unset}\" \"${DERIVED_FROM_NO_COLOR:-unset}\"".to_string(),
                ],
                cwd: codex_utils_path_uri::PathUri::from_host_native_path(&home)?,
                env,
                env_policy: Some(ExecEnvPolicy {
                    inherit: ShellEnvironmentPolicyInherit::All,
                    ignore_default_excludes: true,
                    exclude: vec![
                        "EXAMPLE_CONTEXT_ID".to_string(),
                        "LANG".to_string(),
                        "NO_COLOR".to_string(),
                        "CODEX_VERSION".to_string(),
                    ],
                    r#set: HashMap::new(),
                    include_only: Vec::new(),
                }),
                shell_snapshot: Some(ShellSnapshotRequest {
                    scope_id: "shared-scope".to_string(),
                    shell: ShellInfo {
                        name: "bash".to_string(),
                        path: "/bin/bash".to_string(),
                    },
                    client_env_patterns: vec![
                        "EXAMPLE_CONTEXT_ID".to_string(),
                        "LANG".to_string(),
                        "NO_COLOR".to_string(),
                    ],
                }),
                tty: false,
                pipe_stdin: false,
                arg0: None,
                sandbox: None,
                enforce_managed_network: false,
                managed_network: None,
                network_proxy: None,
            };

            let (mut prepared, _) = prepare_exec_request_with_telemetry(
                &params,
                params.env.clone(),
                /*runtime_paths*/ None,
                /*network_policy_decider*/ None,
                /*network_policy_audit_observer*/ None,
                credential_brokers,
                &ProcessTelemetry::default(),
            )
            .await
            .expect("prepare capture");
            let snapshot_file = cache
                .prepare(
                    &params,
                    &mut prepared,
                    /*proxy*/ None,
                    telemetry,
                    CapturePurpose::Execution,
                    credential_brokers,
                )
                .await
                .expect("capture snapshot");
            let request = prepared.into_command_request().expect("shell command");
            let mut command = std::process::Command::new(&request.command[0]);
            command
                .args(&request.command[1..])
                .env_clear()
                .envs(&request.env);
            #[cfg(unix)]
            if let Some(file) = &snapshot_file {
                use std::os::fd::AsRawFd;
                use std::os::unix::process::CommandExt;
                let fd = file.as_raw_fd();
                // SAFETY: `snapshot_file` stays alive until after `output()`.
                unsafe {
                    command.pre_exec(move || {
                        if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
            }
            let output = command.output()?;
            drop(snapshot_file);
            anyhow::ensure!(output.status.success(), "command failed: {output:?}");
            Ok::<String, anyhow::Error>(String::from_utf8_lossy(&output.stdout).into_owned())
        }
    };

    assert_eq!(
        run_turn(
            Some("client-1"),
            Some("client-1-lang"),
            Some("client-1-no-color"),
        )
        .await?,
        format!("client-1|rc-stale|0.0.0|client-1-lang|{baseline_lang}|client-1-no-color|unset")
    );
    assert_eq!(
        run_turn(
            Some("client-2"),
            Some("client-2-lang"),
            Some("client-2-no-color"),
        )
        .await?,
        format!("client-2|rc-stale|0.0.0|client-2-lang|{baseline_lang}|client-2-no-color|unset")
    );
    assert_eq!(
        run_turn(None, None, None).await?,
        format!("unset|rc-stale|0.0.0|unset|{baseline_lang}|unset|unset")
    );
    assert_eq!(std::fs::read_to_string(home.path().join("captures"))?, "x");
    Ok(())
}

#[tokio::test]
async fn snapshot_capture_preserves_codex_version_when_forwarding_disabled() -> anyhow::Result<()> {
    let home = tempfile::TempDir::new()?;
    let startup_script = "export DERIVED_FROM_VERSION=\"${CODEX_VERSION:-missing}\"\n";
    std::fs::write(home.path().join(".bash_profile"), startup_script)?;
    let mut shells = vec![("bash", "/bin/bash")];
    if std::path::Path::new("/bin/zsh").exists() {
        std::fs::write(home.path().join(".zshrc"), startup_script)?;
        shells.push(("zsh", "/bin/zsh"));
    }

    let metrics = MetricsClient::new(
        MetricsConfig::in_memory(
            "test",
            "codex-exec-server",
            env!("CARGO_PKG_VERSION"),
            InMemoryMetricExporter::default(),
        )
        .with_runtime_reader(),
    )?;
    let telemetry = ExecServerTelemetry::new(metrics);
    let credential_brokers = codex_network_proxy::RemoteCredentialBrokerCache::default();

    for (shell_name, shell_path) in shells {
        for prewarm_first in [false, true] {
            let cache = ShellSnapshotCache::default();
            let make_params = |script: &str| -> anyhow::Result<ExecParams> {
                Ok(ExecParams {
                    metadata: Default::default(),
                    process_id: ProcessId::from("v2-codex-version"),
                    argv: vec![
                        shell_path.to_string(),
                        "-lc".to_string(),
                        script.to_string(),
                    ],
                    cwd: codex_utils_path_uri::PathUri::from_host_native_path(home.path())?,
                    env: HashMap::from([
                        (
                            "HOME".to_string(),
                            home.path().to_string_lossy().into_owned(),
                        ),
                        ("PATH".to_string(), "/usr/bin:/bin".to_string()),
                        ("CODEX_VERSION".to_string(), "0.0.0".to_string()),
                    ]),
                    env_policy: Some(ExecEnvPolicy {
                        inherit: ShellEnvironmentPolicyInherit::All,
                        ignore_default_excludes: true,
                        exclude: vec!["CODEX_VERSION".to_string()],
                        r#set: HashMap::new(),
                        include_only: Vec::new(),
                    }),
                    shell_snapshot: Some(ShellSnapshotRequest {
                        scope_id: format!("version-scope-{shell_name}-{prewarm_first}"),
                        shell: ShellInfo {
                            name: shell_name.to_string(),
                            path: shell_path.to_string(),
                        },
                        client_env_patterns: Vec::new(),
                    }),
                    tty: false,
                    pipe_stdin: false,
                    arg0: None,
                    sandbox: None,
                    enforce_managed_network: false,
                    managed_network: None,
                    network_proxy: None,
                })
            };

            if prewarm_first {
                let prewarm_params = make_params("")?;
                let (mut prewarm_prepared, _) = prepare_exec_request_with_telemetry(
                    &prewarm_params,
                    prewarm_params.env.clone(),
                    /*runtime_paths*/ None,
                    /*network_policy_decider*/ None,
                    /*network_policy_audit_observer*/ None,
                    &credential_brokers,
                    &ProcessTelemetry::default(),
                )
                .await
                .expect("prepare prewarm");
                let snapshot_file = cache
                    .prepare(
                        &prewarm_params,
                        &mut prewarm_prepared,
                        /*proxy*/ None,
                        &telemetry,
                        CapturePurpose::Prewarm,
                        &credential_brokers,
                    )
                    .await
                    .expect("prewarm snapshot");
                drop(snapshot_file);
            }

            let exec_params = make_params(
                "printf '%s|%s' \"${CODEX_VERSION:-missing}\" \"${DERIVED_FROM_VERSION:-missing}\"",
            )?;
            let (mut prepared, _) = prepare_exec_request_with_telemetry(
                &exec_params,
                exec_params.env.clone(),
                /*runtime_paths*/ None,
                /*network_policy_decider*/ None,
                /*network_policy_audit_observer*/ None,
                &credential_brokers,
                &ProcessTelemetry::default(),
            )
            .await
            .expect("prepare execution");
            let snapshot_file = cache
                .prepare(
                    &exec_params,
                    &mut prepared,
                    /*proxy*/ None,
                    &telemetry,
                    CapturePurpose::Execution,
                    &credential_brokers,
                )
                .await
                .expect("capture snapshot");
            let request = prepared.into_command_request().expect("shell command");
            let mut command = std::process::Command::new(&request.command[0]);
            command
                .args(&request.command[1..])
                .env_clear()
                .envs(&request.env);
            #[cfg(unix)]
            if let Some(file) = &snapshot_file {
                use std::os::fd::AsRawFd;
                use std::os::unix::process::CommandExt;
                let fd = file.as_raw_fd();
                // SAFETY: `snapshot_file` stays alive until after `output()`.
                unsafe {
                    command.pre_exec(move || {
                        if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
            }
            let output = command.output()?;
            drop(snapshot_file);
            anyhow::ensure!(output.status.success(), "command failed: {output:?}");
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                "0.0.0|0.0.0",
                "shell={shell_name} prewarm_first={prewarm_first}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn snapshot_capture_preserves_excluded_runtime_env_when_forwarding_disabled()
-> anyhow::Result<()> {
    let home = tempfile::TempDir::new()?;
    let startup_script = concat!(
        "export COLOR_AT_STARTUP=\"${NO_COLOR:-missing}\"\n",
        "export DERIVED_FROM_VERSION=\"${CODEX_VERSION:-missing}\"\n",
    );
    std::fs::write(home.path().join(".bash_profile"), startup_script)?;
    let mut shells = vec![("bash", "/bin/bash")];
    if std::path::Path::new("/bin/zsh").exists() {
        std::fs::write(home.path().join(".zshrc"), startup_script)?;
        shells.push(("zsh", "/bin/zsh"));
    }

    let metrics = MetricsClient::new(
        MetricsConfig::in_memory(
            "test",
            "codex-exec-server",
            env!("CARGO_PKG_VERSION"),
            InMemoryMetricExporter::default(),
        )
        .with_runtime_reader(),
    )?;
    let telemetry = ExecServerTelemetry::new(metrics);
    let credential_brokers = codex_network_proxy::RemoteCredentialBrokerCache::default();

    for (shell_name, shell_path) in shells {
        for prewarm_first in [false, true] {
            let cache = ShellSnapshotCache::default();
            let make_params = |script: &str| -> anyhow::Result<ExecParams> {
                Ok(ExecParams {
                    metadata: Default::default(),
                    process_id: ProcessId::from("v2-excluded-runtime-env"),
                    argv: vec![
                        shell_path.to_string(),
                        "-lc".to_string(),
                        script.to_string(),
                    ],
                    cwd: codex_utils_path_uri::PathUri::from_host_native_path(home.path())?,
                    env: HashMap::from([
                        (
                            "HOME".to_string(),
                            home.path().to_string_lossy().into_owned(),
                        ),
                        ("PATH".to_string(), "/usr/bin:/bin".to_string()),
                        ("NO_COLOR".to_string(), "1".to_string()),
                        ("CODEX_VERSION".to_string(), "0.0.0".to_string()),
                    ]),
                    env_policy: Some(ExecEnvPolicy {
                        inherit: ShellEnvironmentPolicyInherit::All,
                        ignore_default_excludes: true,
                        exclude: vec!["NO_COLOR".to_string(), "CODEX_VERSION".to_string()],
                        r#set: HashMap::new(),
                        include_only: Vec::new(),
                    }),
                    shell_snapshot: Some(ShellSnapshotRequest {
                        scope_id: format!("excluded-runtime-scope-{shell_name}-{prewarm_first}"),
                        shell: ShellInfo {
                            name: shell_name.to_string(),
                            path: shell_path.to_string(),
                        },
                        client_env_patterns: Vec::new(),
                    }),
                    tty: false,
                    pipe_stdin: false,
                    arg0: None,
                    sandbox: None,
                    enforce_managed_network: false,
                    managed_network: None,
                    network_proxy: None,
                })
            };

            if prewarm_first {
                let prewarm_params = make_params("")?;
                let (mut prewarm_prepared, _) = prepare_exec_request_with_telemetry(
                    &prewarm_params,
                    prewarm_params.env.clone(),
                    /*runtime_paths*/ None,
                    /*network_policy_decider*/ None,
                    /*network_policy_audit_observer*/ None,
                    &credential_brokers,
                    &ProcessTelemetry::default(),
                )
                .await
                .expect("prepare prewarm");
                let snapshot_file = cache
                    .prepare(
                        &prewarm_params,
                        &mut prewarm_prepared,
                        /*proxy*/ None,
                        &telemetry,
                        CapturePurpose::Prewarm,
                        &credential_brokers,
                    )
                    .await
                    .expect("prewarm snapshot");
                drop(snapshot_file);
            }

            let exec_params = make_params(
                "printf '%s|%s|%s|%s' \"${NO_COLOR:-missing}\" \"${COLOR_AT_STARTUP:-missing}\" \"${CODEX_VERSION:-missing}\" \"${DERIVED_FROM_VERSION:-missing}\"",
            )?;
            let (mut prepared, _) = prepare_exec_request_with_telemetry(
                &exec_params,
                exec_params.env.clone(),
                /*runtime_paths*/ None,
                /*network_policy_decider*/ None,
                /*network_policy_audit_observer*/ None,
                &credential_brokers,
                &ProcessTelemetry::default(),
            )
            .await
            .expect("prepare execution");
            let snapshot_file = cache
                .prepare(
                    &exec_params,
                    &mut prepared,
                    /*proxy*/ None,
                    &telemetry,
                    CapturePurpose::Execution,
                    &credential_brokers,
                )
                .await
                .expect("capture snapshot");
            let request = prepared.into_command_request().expect("shell command");
            let mut command = std::process::Command::new(&request.command[0]);
            command
                .args(&request.command[1..])
                .env_clear()
                .envs(&request.env);
            #[cfg(unix)]
            if let Some(file) = &snapshot_file {
                use std::os::fd::AsRawFd;
                use std::os::unix::process::CommandExt;
                let fd = file.as_raw_fd();
                // SAFETY: `snapshot_file` stays alive until after `output()`.
                unsafe {
                    command.pre_exec(move || {
                        if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
            }
            let output = command.output()?;
            drop(snapshot_file);
            anyhow::ensure!(output.status.success(), "command failed: {output:?}");
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                "1|1|0.0.0|0.0.0",
                "shell={shell_name} prewarm_first={prewarm_first}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn snapshot_prewarm_and_replay_share_cache_across_clients_and_absences() -> anyhow::Result<()>
{
    let home = tempfile::TempDir::new()?;
    std::fs::write(
        home.path().join(".bash_profile"),
        concat!(
            "printf 'x' >> \"$HOME/captures\"\n",
            "export DERIVED_FROM_VERSION=\"${CODEX_VERSION:-missing}\"\n",
            "export EXAMPLE_CONTEXT_ID=rc-stale\n",
            "export DERIVED_FROM_CTX=\"${EXAMPLE_CONTEXT_ID:-missing}\"\n",
            "export CTX_RC_ONLY=rc-only-stale\n",
            "export DERIVED_FROM_POLICY_SET=\"${CTX_POLICY_SET:-missing}\"\n",
            "export SNAPSHOT_KEEP=from-rc\n",
        ),
    )?;
    let cache = ShellSnapshotCache::default();
    let metrics = MetricsClient::new(
        MetricsConfig::in_memory(
            "test",
            "codex-exec-server",
            env!("CARGO_PKG_VERSION"),
            InMemoryMetricExporter::default(),
        )
        .with_runtime_reader(),
    )?;
    let telemetry = ExecServerTelemetry::new(metrics);
    let credential_brokers = codex_network_proxy::RemoteCredentialBrokerCache::default();

    let env_policy = ExecEnvPolicy {
        inherit: ShellEnvironmentPolicyInherit::All,
        ignore_default_excludes: true,
        exclude: vec![
            "EXAMPLE_CONTEXT_ID".to_string(),
            "CTX_*".to_string(),
            "CODEX_VERSION".to_string(),
            "CODEX_PERMISSION_PROFILE".to_string(),
            "CODEX_APPLY_PATCH_PRESERVE_LINE_ENDINGS".to_string(),
            "CODEX_PLUGIN_METRICS_OUTPUT".to_string(),
        ],
        r#set: HashMap::from([("CTX_POLICY_SET".to_string(), "policy-wins".to_string())]),
        include_only: Vec::new(),
    };

    let make_params = |script: &str, extra_env: &[(&str, &str)]| -> anyhow::Result<ExecParams> {
        let mut env = HashMap::from([
            (
                "HOME".to_string(),
                home.path().to_string_lossy().into_owned(),
            ),
            ("PATH".to_string(), "/usr/bin:/bin".to_string()),
            ("CODEX_VERSION".to_string(), "0.0.0".to_string()),
            ("CTX_POLICY_SET".to_string(), "policy-wins".to_string()),
        ]);
        for (key, value) in extra_env {
            env.insert((*key).to_string(), (*value).to_string());
        }
        Ok(ExecParams {
            metadata: Default::default(),
            process_id: ProcessId::from("v2-prewarm-replay"),
            argv: vec![
                "/bin/bash".to_string(),
                "-lc".to_string(),
                script.to_string(),
            ],
            cwd: codex_utils_path_uri::PathUri::from_host_native_path(home.path())?,
            env,
            env_policy: Some(env_policy.clone()),
            shell_snapshot: Some(ShellSnapshotRequest {
                scope_id: "prewarm-shared-scope".to_string(),
                shell: ShellInfo {
                    name: "bash".to_string(),
                    path: "/bin/bash".to_string(),
                },
                client_env_patterns: vec!["EXAMPLE_CONTEXT_ID".to_string(), "CTX_*".to_string()],
            }),
            tty: false,
            pipe_stdin: false,
            arg0: None,
            sandbox: None,
            enforce_managed_network: false,
            managed_network: None,
            network_proxy: None,
        })
    };

    // Prewarm with no client values in `params.env`.
    let prewarm_params = make_params("", &[])?;
    let (mut prewarm_prepared, _) = prepare_exec_request_with_telemetry(
        &prewarm_params,
        prewarm_params.env.clone(),
        /*runtime_paths*/ None,
        /*network_policy_decider*/ None,
        /*network_policy_audit_observer*/ None,
        &credential_brokers,
        &ProcessTelemetry::default(),
    )
    .await
    .expect("prepare prewarm");
    let prewarm_file = cache
        .prepare(
            &prewarm_params,
            &mut prewarm_prepared,
            /*proxy*/ None,
            &telemetry,
            CapturePurpose::Prewarm,
            &credential_brokers,
        )
        .await
        .expect("prewarm snapshot");
    drop(prewarm_file);

    let run_exec = |extra_env: &[(&str, &str)]| {
        let params = make_params(
            "printf '%s|%s|%s|%s|%s|%s|%s|%s|%s' \"${EXAMPLE_CONTEXT_ID:-unset}\" \"${CTX_A:-unset}\" \"${CTX_B:-unset}\" \"${CTX_RC_ONLY:-unset}\" \"${DERIVED_FROM_VERSION:-unset}\" \"${DERIVED_FROM_CTX:-unset}\" \"${SNAPSHOT_KEEP:-unset}\" \"${CTX_POLICY_SET:-unset}\" \"${DERIVED_FROM_POLICY_SET:-missing}\"",
            extra_env,
        );
        let cache = &cache;
        let telemetry = &telemetry;
        let credential_brokers = &credential_brokers;
        async move {
            let params = params?;
            let (mut prepared, _) = prepare_exec_request_with_telemetry(
                &params,
                params.env.clone(),
                /*runtime_paths*/ None,
                /*network_policy_decider*/ None,
                /*network_policy_audit_observer*/ None,
                credential_brokers,
                &ProcessTelemetry::default(),
            )
            .await
            .expect("prepare execution");
            let snapshot_file = cache
                .prepare(
                    &params,
                    &mut prepared,
                    /*proxy*/ None,
                    telemetry,
                    CapturePurpose::Execution,
                    credential_brokers,
                )
                .await
                .expect("replay snapshot");
            let request = prepared.into_command_request().expect("shell command");
            let mut command = std::process::Command::new(&request.command[0]);
            command
                .args(&request.command[1..])
                .env_clear()
                .envs(&request.env);
            #[cfg(unix)]
            if let Some(file) = &snapshot_file {
                use std::os::fd::AsRawFd;
                use std::os::unix::process::CommandExt;
                let fd = file.as_raw_fd();
                // SAFETY: `snapshot_file` stays alive until after `output()`.
                unsafe {
                    command.pre_exec(move || {
                        if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
            }
            let output = command.output()?;
            drop(snapshot_file);
            anyhow::ensure!(output.status.success(), "command failed: {output:?}");
            Ok::<String, anyhow::Error>(String::from_utf8_lossy(&output.stdout).into_owned())
        }
    };

    assert_eq!(
        run_exec(&[("EXAMPLE_CONTEXT_ID", "client-a"), ("CTX_A", "val-a")]).await?,
        "client-a|val-a|unset|unset|0.0.0|rc-stale|from-rc|policy-wins|policy-wins"
    );
    assert_eq!(
        run_exec(&[("EXAMPLE_CONTEXT_ID", "client-b"), ("CTX_B", "val-b")]).await?,
        "client-b|unset|val-b|unset|0.0.0|rc-stale|from-rc|policy-wins|policy-wins"
    );
    assert_eq!(
        run_exec(&[]).await?,
        "unset|unset|unset|unset|0.0.0|rc-stale|from-rc|policy-wins|policy-wins"
    );
    assert_eq!(std::fs::read_to_string(home.path().join("captures"))?, "x");
    Ok(())
}
