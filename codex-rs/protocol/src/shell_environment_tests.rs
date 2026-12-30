use std::collections::BTreeMap;
use std::collections::HashMap;
use std::process::Command;

use pretty_assertions::assert_eq;

use super::*;

const CHILD_MODE_ENV_VAR: &str = "CODEX_SHELL_ENVIRONMENT_SCRUBBER_TEST_MODE";
const TEST_NAME: &str =
    "shell_environment::tests::command_scrubber_removes_names_from_real_child_environment";

#[test]
fn tool_call_id_replaces_platform_equivalent_names() {
    let representable = format!("exec-雪-{}", "x".repeat(512));
    for (call_id, expected_call) in [
        (None, None),
        (Some(""), Some("")),
        (Some("invalid\0call"), None),
        (Some("current-call"), Some("current-call")),
        (Some(representable.as_str()), Some(representable.as_str())),
    ] {
        let mut env = HashMap::from([
            ("CODEX_TOOL_CALL_ID".to_string(), "stale-call".to_string()),
            (
                "Codex_Tool_Call_Id".to_string(),
                "mixed-case-call".to_string(),
            ),
            (
                "codex_tool_call_id".to_string(),
                "lowercase-call".to_string(),
            ),
            ("OTHER".to_string(), "unchanged".to_string()),
        ]);

        set_tool_call_id_env_var(&mut env, call_id);

        let mut expected = HashMap::from([("OTHER".to_string(), "unchanged".to_string())]);
        #[cfg(not(windows))]
        expected.extend([
            (
                "Codex_Tool_Call_Id".to_string(),
                "mixed-case-call".to_string(),
            ),
            (
                "codex_tool_call_id".to_string(),
                "lowercase-call".to_string(),
            ),
        ]);
        if let Some(expected_call) = expected_call {
            expected.insert("CODEX_TOOL_CALL_ID".to_string(), expected_call.to_string());
        }
        assert_eq!(env, expected, "call_id: {call_id:?}");
    }
}

#[test]
fn non_inheritable_environment_is_removed_after_policy_overrides() {
    let vars = [
        ("SAFE".to_string(), "inherited".to_string()),
        (
            "codex_guardian_decisions_api_key".into(),
            "synthetic-inherited-key".into(),
        ),
        ("node_repl_auth_token".into(), "inherited-token".into()),
        ("OPENAI_IDENTITY_TOKEN_SOURCE".into(), "spiffe".into()),
        ("openai_spiffe_audience".into(), "codex-test".into()),
        (
            "OpenAI_Spiffe_Id".into(),
            "spiffe://example.org/workload".into(),
        ),
        (
            "openai_federation_rule_id".to_string(),
            "inherited-rule".to_string(),
        ),
        (
            "OPENAI_WORKLOAD_IDENTITY_CONTEXT".to_string(),
            r#"{"instance_id":"box-one"}"#.to_string(),
        ),
        (
            "codex_exec_server_noise_auth_token".to_string(),
            "inherited-noise-token".to_string(),
        ),
    ];
    let policy = ShellEnvironmentPolicy {
        inherit: ShellEnvironmentPolicyInherit::All,
        ignore_default_excludes: true,
        r#set: HashMap::from([
            ("SAFE".to_string(), "override".to_string()),
            (
                "CODEX_GUARDIAN_DECISIONS_API_KEY".into(),
                "synthetic-override-key".into(),
            ),
            ("Node_Repl_Auth_Token".into(), "configured-token".into()),
            (
                "OpenAI_Identity_Token_File".to_string(),
                "/run/identity-token".to_string(),
            ),
            (
                "Codex_Exec_Server_Noise_Auth_Token".to_string(),
                "configured-noise-token".to_string(),
            ),
        ]),
        ..Default::default()
    };

    assert_eq!(
        populate_env(vars, &policy, /*thread_id*/ None),
        HashMap::from([("SAFE".to_string(), "override".to_string())])
    );
}

#[test]
fn command_scrubber_removes_names_from_real_child_environment() {
    if std::env::var_os(CHILD_MODE_ENV_VAR).is_none() {
        let output = Command::new(std::env::current_exe().expect("locate current test binary"))
            .args([TEST_NAME, "--exact", "--nocapture"])
            .env(CHILD_MODE_ENV_VAR, "1")
            .env(
                "Codex_Guardian_Decisions_Api_Key",
                "synthetic-inherited-key",
            )
            .env("Node_Repl_Auth_Token", "inherited-token")
            .env("OpenAI_Federation_Rule_Id", "inherited-rule")
            .env(
                "OpenAI_Workload_Identity_Context",
                r#"{"instance_id":"box-one"}"#,
            )
            .env(
                "Codex_Exec_Server_Noise_Auth_Token",
                "inherited-noise-token",
            )
            .output()
            .expect("run inherited-environment test process");
        assert!(
            output.status.success(),
            "child failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    let mut command = environment_command();
    command
        .env("NODE_REPL_AUTH_TOKEN", "configured-token")
        .env("openai_identity_token_file", "/run/identity-token")
        .env(
            CODEX_EXEC_SERVER_NOISE_AUTH_TOKEN_ENV_VAR,
            "configured-noise-token",
        )
        .env("CODEX_GUARDIAN_DECISIONS_API_KEY", "synthetic-override-key")
        .env("SAFE", "value");
    scrub_non_inheritable_env_vars(&mut command);
    let output = command.output().expect("read child environment");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let restricted_names = stdout
        .lines()
        .filter_map(|line| line.split_once('=').map(|(name, _)| name))
        .filter(|name| is_non_inheritable_env_var(name))
        .collect::<Vec<_>>();
    assert_eq!(restricted_names, Vec::<&str>::new());
}

#[cfg(windows)]
fn environment_command() -> Command {
    let mut command = Command::new("cmd.exe");
    command.args(["/D", "/C", "set"]);
    command
}

#[cfg(not(windows))]
fn environment_command() -> Command {
    Command::new("env")
}

fn vars(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect()
}

fn env_map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    vars(pairs).into_iter().collect()
}

fn expected_created_env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
    let mut expected = env_map(pairs);
    #[cfg(target_os = "windows")]
    if !expected
        .keys()
        .any(|key| key.eq_ignore_ascii_case("PATHEXT"))
    {
        expected.insert("PATHEXT".to_string(), ".COM;.EXE;.BAT;.CMD".to_string());
    }
    expected
}

fn client_env(patterns: &[&str], pairs: &[(&str, &str)]) -> ClientLaunchEnvironment {
    ClientLaunchEnvironment::from_pattern_strings(patterns, vars(pairs))
}

#[test]
fn empty_client_launch_environment_preserves_existing_behavior() {
    let daemon_vars = vars(&[
        ("PATH", "/usr/bin"),
        ("LANG", "en_US.UTF-8"),
        ("CUSTOM_VAR", "daemon-custom"),
        ("API_SECRET", "daemon-secret"),
    ]);
    let empty_default = ClientLaunchEnvironment::default();
    let empty_patterns =
        ClientLaunchEnvironment::from_pattern_strings(Vec::<String>::new(), daemon_vars.clone());

    for inherit in [
        ShellEnvironmentPolicyInherit::All,
        ShellEnvironmentPolicyInherit::Core,
        ShellEnvironmentPolicyInherit::None,
    ] {
        let policy = ShellEnvironmentPolicy {
            inherit,
            ..Default::default()
        };
        let baseline = populate_env(daemon_vars.clone(), &policy, /*thread_id*/ None);
        let baseline_created =
            create_env_from_vars(daemon_vars.clone(), &policy, /*thread_id*/ None);
        for candidate in [None, Some(&empty_default), Some(&empty_patterns)] {
            assert_eq!(
                populate_env_with_client_env(
                    daemon_vars.clone(),
                    &policy,
                    /*thread_id*/ None,
                    candidate,
                ),
                baseline
            );
            assert_eq!(
                create_env_from_vars_with_client_env(
                    daemon_vars.clone(),
                    &policy,
                    /*thread_id*/ None,
                    candidate,
                ),
                baseline_created
            );
        }
    }
}

#[test]
fn client_launch_environment_selection_replacement_clearing_and_isolation() {
    let cases = [
        (
            "exact replacement and empty string value",
            ShellEnvironmentPolicyInherit::All,
            vars(&[
                ("FOO", "daemon-foo"),
                ("EMPTY_VAR", "daemon-non-empty"),
                ("UNSELECTED", "daemon-unselected"),
            ]),
            client_env(
                &["FOO", "EMPTY_VAR"],
                &[("FOO", "client-foo"), ("EMPTY_VAR", "")],
            ),
            env_map(&[
                ("FOO", "client-foo"),
                ("EMPTY_VAR", ""),
                ("UNSELECTED", "daemon-unselected"),
            ]),
        ),
        (
            "exact absence clears under All",
            ShellEnvironmentPolicyInherit::All,
            vars(&[
                ("LANG", "C.UTF-8"),
                ("KEEP", "keep-value"),
                ("PATH", "/usr/bin"),
            ]),
            client_env(&["LANG"], &[]),
            env_map(&[("KEEP", "keep-value"), ("PATH", "/usr/bin")]),
        ),
        (
            "exact absence clears core var under Core",
            ShellEnvironmentPolicyInherit::Core,
            vars(&[("TMP", "/tmp"), ("PATH", "/usr/bin")]),
            client_env(&["TMP"], &[]),
            env_map(&[("PATH", "/usr/bin")]),
        ),
        (
            "glob partial overlap replaces adds clears and preserves non-matching",
            ShellEnvironmentPolicyInherit::All,
            vars(&[
                ("HERDR_SHARED", "daemon-shared"),
                ("HERDR_DAEMON_ONLY", "daemon-only"),
                ("APP_1_ID", "daemon-app-1"),
                ("APP_12_ID", "daemon-app-12"),
                ("OTHER", "daemon-other"),
            ]),
            client_env(
                &["HERDR_*", "APP_?_ID"],
                &[
                    ("HERDR_SHARED", "client-shared"),
                    ("HERDR_CLIENT_ONLY", "client-only"),
                    ("APP_2_ID", "client-app-2"),
                ],
            ),
            env_map(&[
                ("HERDR_SHARED", "client-shared"),
                ("HERDR_CLIENT_ONLY", "client-only"),
                ("APP_2_ID", "client-app-2"),
                ("APP_12_ID", "daemon-app-12"),
                ("OTHER", "daemon-other"),
            ]),
        ),
        (
            "glob total absence clears all matching daemon vars",
            ShellEnvironmentPolicyInherit::All,
            vars(&[("HERDR_ONE", "1"), ("HERDR_TWO", "2"), ("KEEP", "keep")]),
            client_env(&["HERDR_*"], &[]),
            env_map(&[("KEEP", "keep")]),
        ),
        (
            "case-insensitive pattern clears differently-cased daemon keys",
            ShellEnvironmentPolicyInherit::All,
            vars(&[
                ("my_var", "daemon-lower"),
                ("My_Var", "daemon-mixed"),
                ("OTHER", "daemon-other"),
            ]),
            client_env(&["MY_VAR"], &[("MY_VAR", "client-upper")]),
            env_map(&[("MY_VAR", "client-upper"), ("OTHER", "daemon-other")]),
        ),
    ];

    for (label, inherit, daemon_vars, client, expected) in cases {
        let policy = ShellEnvironmentPolicy {
            inherit,
            ignore_default_excludes: true,
            ..Default::default()
        };
        assert_eq!(
            populate_env_with_client_env(
                daemon_vars,
                &policy,
                /*thread_id*/ None,
                Some(&client)
            ),
            expected,
            "{label}"
        );
    }

    let shared_daemon = vars(&[("SESSION_CTX", "daemon-ctx"), ("SHARED", "daemon-shared")]);
    let policy = ShellEnvironmentPolicy {
        inherit: ShellEnvironmentPolicyInherit::All,
        ignore_default_excludes: true,
        ..Default::default()
    };
    for (client, expected) in [
        (
            client_env(&["SESSION_CTX"], &[("SESSION_CTX", "client-a")]),
            expected_created_env(&[("SESSION_CTX", "client-a"), ("SHARED", "daemon-shared")]),
        ),
        (
            client_env(&["SESSION_CTX"], &[("SESSION_CTX", "client-b")]),
            expected_created_env(&[("SESSION_CTX", "client-b"), ("SHARED", "daemon-shared")]),
        ),
        (
            client_env(&["SESSION_CTX"], &[]),
            expected_created_env(&[("SHARED", "daemon-shared")]),
        ),
    ] {
        assert_eq!(
            create_env_from_vars_with_client_env(
                shared_daemon.clone(),
                &policy,
                /*thread_id*/ None,
                Some(&client),
            ),
            expected
        );
    }
}

#[test]
fn client_launch_environment_sanitizes_entries_and_redacts_debug() {
    let from_new = ClientLaunchEnvironment::new(
        vec![EnvironmentVariablePattern::new_case_insensitive("ALLOWED")],
        vars(&[("ALLOWED", "yes"), ("UNSELECTED", "should-drop")]),
    );
    let from_strings = client_env(
        &["ALLOWED"],
        &[("ALLOWED", "yes"), ("UNSELECTED", "should-drop")],
    );
    assert_eq!(from_new, from_strings);
    assert_eq!(
        from_new.values(),
        &BTreeMap::from([("ALLOWED".to_string(), "yes".to_string())])
    );

    let invalid_and_restricted = client_env(
        &["*"],
        &[
            ("", "empty-key"),
            ("BAD=KEY", "equals-in-key"),
            ("BAD\0KEY", "nul-in-key"),
            ("VALID_KEY", "bad\0value"),
            ("CODEX_GUARDIAN_DECISIONS_API_KEY", "exact-key"),
            ("Node_Repl_Auth_Token", "mixed-token"),
            ("OpenAI_Identity_Token_File", "/run/token"),
            ("SAFE", "ok"),
        ],
    );
    assert_eq!(
        invalid_and_restricted.values(),
        &BTreeMap::from([("SAFE".to_string(), "ok".to_string())])
    );

    let policy = ShellEnvironmentPolicy {
        inherit: ShellEnvironmentPolicyInherit::All,
        ignore_default_excludes: true,
        ..Default::default()
    };
    assert_eq!(
        populate_env_with_client_env(
            vars(&[("VALID_KEY", "daemon-valid")]),
            &policy,
            /*thread_id*/ None,
            Some(&invalid_and_restricted),
        ),
        env_map(&[("SAFE", "ok")])
    );

    let redacted_target = client_env(
        &["SECRET_API_KEY", "CUSTOM_TOKEN"],
        &[
            ("SECRET_API_KEY", "super-secret-value-123"),
            ("CUSTOM_TOKEN", "token-value-456"),
        ],
    );
    let debug_output = format!("{redacted_target:?}");
    for sensitive in [
        "SECRET_API_KEY",
        "CUSTOM_TOKEN",
        "super-secret-value-123",
        "token-value-456",
    ] {
        assert!(!debug_output.contains(sensitive));
    }
}

#[test]
fn client_launch_environment_precedence_under_core_and_none() {
    let daemon_vars = vars(&[
        ("PATH", "/usr/bin"),
        ("HOME", "/home/daemon"),
        ("USERPROFILE", r"C:\Users\daemon"),
        ("UNSELECTED_NON_CORE", "daemon-non-core"),
        ("EXAMPLE_CONTEXT_ID", "daemon-context"),
        ("HERDR_OLD", "daemon-herdr-old"),
        ("CLEARED_VAR", "daemon-cleared"),
    ]);

    #[cfg(not(target_os = "windows"))]
    let platform_core = [("PATH", "/usr/bin"), ("HOME", "/home/daemon")];
    #[cfg(target_os = "windows")]
    let platform_core = [("PATH", "/usr/bin"), ("USERPROFILE", r"C:\Users\daemon")];

    let cases = [
        (
            "forwards selected without unselected non-core daemon vars",
            true,
            Vec::new(),
            Vec::new(),
            client_env(
                &["EXAMPLE_CONTEXT_ID", "HERDR_*"],
                &[
                    ("EXAMPLE_CONTEXT_ID", "client-context"),
                    ("HERDR_LANE", "client-lane"),
                ],
            ),
            &[
                ("EXAMPLE_CONTEXT_ID", "client-context"),
                ("HERDR_LANE", "client-lane"),
            ][..],
            &platform_core[..],
        ),
        (
            "applies default excludes to forwarded client vars",
            false,
            Vec::new(),
            Vec::new(),
            client_env(
                &["SAFE_VAR", "CLIENT_*"],
                &[
                    ("SAFE_VAR", "safe"),
                    ("CLIENT_API_KEY", "secret-key"),
                    ("CLIENT_SECRET", "secret-val"),
                    ("CLIENT_AUTH_TOKEN", "secret-token"),
                ],
            ),
            &[("SAFE_VAR", "safe")][..],
            &platform_core[..],
        ),
        (
            "applies custom exclude to forwarded client vars",
            true,
            vec![EnvironmentVariablePattern::new_case_insensitive(
                "HERDR_DROP",
            )],
            Vec::new(),
            client_env(
                &["HERDR_*"],
                &[("HERDR_KEEP", "keep"), ("HERDR_DROP", "drop")],
            ),
            &[("HERDR_KEEP", "keep")][..],
            &platform_core[..],
        ),
        (
            "applies include_only over core and forwarded vars",
            true,
            Vec::new(),
            vec![
                EnvironmentVariablePattern::new_case_insensitive("PATH"),
                EnvironmentVariablePattern::new_case_insensitive("HERDR_KEEP"),
            ],
            client_env(
                &["HERDR_*"],
                &[("HERDR_KEEP", "keep"), ("HERDR_SKIP", "skip")],
            ),
            &[("HERDR_KEEP", "keep")][..],
            &[("PATH", "/usr/bin")][..],
        ),
    ];

    for (
        label,
        ignore_default_excludes,
        exclude,
        include_only,
        client,
        base_expected,
        core_additions,
    ) in cases
    {
        for inherit in [
            ShellEnvironmentPolicyInherit::Core,
            ShellEnvironmentPolicyInherit::None,
        ] {
            let policy = ShellEnvironmentPolicy {
                inherit,
                ignore_default_excludes,
                exclude: exclude.clone(),
                include_only: include_only.clone(),
                ..Default::default()
            };
            let mut expected = env_map(base_expected);
            if policy.inherit == ShellEnvironmentPolicyInherit::Core {
                expected.extend(vars(core_additions));
            }
            assert_eq!(
                populate_env_with_client_env(
                    daemon_vars.clone(),
                    &policy,
                    /*thread_id*/ None,
                    Some(&client),
                ),
                expected,
                "{:?} {label}",
                policy.inherit
            );
        }
    }

    let set_client = client_env(
        &["CLEARED_VAR", "HERDR_LANE"],
        &[("HERDR_LANE", "client-lane")],
    );
    for inherit in [
        ShellEnvironmentPolicyInherit::Core,
        ShellEnvironmentPolicyInherit::None,
        ShellEnvironmentPolicyInherit::All,
    ] {
        let policy = ShellEnvironmentPolicy {
            inherit,
            ignore_default_excludes: true,
            r#set: env_map(&[
                ("HERDR_LANE", "policy-override"),
                ("CLEARED_VAR", "policy-restored"),
            ]),
            ..Default::default()
        };
        let mut expected = env_map(&[
            ("HERDR_LANE", "policy-override"),
            ("CLEARED_VAR", "policy-restored"),
        ]);
        if policy.inherit == ShellEnvironmentPolicyInherit::Core {
            expected.extend(vars(&platform_core));
        }
        if policy.inherit == ShellEnvironmentPolicyInherit::All {
            expected.extend(vars(&[
                ("PATH", "/usr/bin"),
                ("HOME", "/home/daemon"),
                ("USERPROFILE", r"C:\Users\daemon"),
                ("UNSELECTED_NON_CORE", "daemon-non-core"),
                ("EXAMPLE_CONTEXT_ID", "daemon-context"),
                ("HERDR_OLD", "daemon-herdr-old"),
            ]));
        }
        assert_eq!(
            populate_env_with_client_env(
                daemon_vars.clone(),
                &policy,
                /*thread_id*/ None,
                Some(&set_client),
            ),
            expected
        );
    }
}

#[test]
fn client_launch_environment_preserves_protected_variables() {
    let white_box_client_env = ClientLaunchEnvironment {
        selected_patterns: vec![EnvironmentVariablePattern::new_case_insensitive("*")],
        values: BTreeMap::from([
            (
                "CODEX_GUARDIAN_DECISIONS_API_KEY".to_string(),
                "injected-key".to_string(),
            ),
            (
                "Node_Repl_Auth_Token".to_string(),
                "injected-token".to_string(),
            ),
            (
                "OpenAI_Workload_Identity_Context".to_string(),
                "injected-context".to_string(),
            ),
            ("SAFE".to_string(), "client-safe".to_string()),
        ]),
    };

    for inherit in [
        ShellEnvironmentPolicyInherit::Core,
        ShellEnvironmentPolicyInherit::None,
        ShellEnvironmentPolicyInherit::All,
    ] {
        let policy = ShellEnvironmentPolicy {
            inherit,
            ignore_default_excludes: true,
            ..Default::default()
        };
        assert_eq!(
            populate_env_with_client_env(
                Vec::new(),
                &policy,
                /*thread_id*/ None,
                Some(&white_box_client_env),
            ),
            env_map(&[("SAFE", "client-safe")])
        );
    }

    let policy = ShellEnvironmentPolicy {
        inherit: ShellEnvironmentPolicyInherit::All,
        ignore_default_excludes: true,
        ..Default::default()
    };
    for client in [
        client_env(
            &[CODEX_THREAD_ID_ENV_VAR],
            &[(CODEX_THREAD_ID_ENV_VAR, "client-thread")],
        ),
        client_env(&[CODEX_THREAD_ID_ENV_VAR], &[]),
    ] {
        assert_eq!(
            populate_env_with_client_env(
                vars(&[(CODEX_THREAD_ID_ENV_VAR, "daemon-thread")]),
                &policy,
                Some("server-thread"),
                Some(&client),
            ),
            env_map(&[(CODEX_THREAD_ID_ENV_VAR, "server-thread")])
        );
    }
}
