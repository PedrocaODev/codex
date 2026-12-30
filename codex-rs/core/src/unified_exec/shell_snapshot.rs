use std::collections::HashMap;
use std::sync::Arc;

use codex_exec_server::ExecParams;
use codex_exec_server::FileSystemSandboxContext;
use codex_exec_server::ShellInfo;
use codex_exec_server::ShellSnapshotRequest;
use codex_features::Feature;
use codex_protocol::config_types::EnvironmentVariablePattern;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::sandbox::SandboxOverride;
use codex_protocol::shell_environment::ClientLaunchEnvironment;
use codex_sandboxing::SandboxManager;
use codex_sandboxing::SandboxablePreference;
use codex_tools::ToolName;
use tokio_util::task::AbortOnDropHandle;
use uuid::Uuid;

use super::UnifiedExecContext;
use super::process_manager::apply_unified_exec_env;
use super::process_manager::exec_env_policy_from_shell_policy_with_selected_patterns;
use crate::config::NetworkProxySpec;
use crate::exec_env::CODEX_THREAD_ID_ENV_VAR;
use crate::exec_env::inject_apply_patch_env;
use crate::exec_env::inject_permission_profile_env;
use crate::exec_env::inject_session_env;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::shell::Shell;
use crate::shell::ShellType;
use crate::tools::handlers::unified_exec::preparation::PreparedExecCommand;
use crate::tools::sandboxing::executor_windows_sandbox_selection;

impl Session {
    pub(crate) fn prewarm_shell_snapshots(
        self: &Arc<Self>,
        step_context: &StepContext,
    ) -> Option<AbortOnDropHandle<()>> {
        if !self.features().enabled(Feature::ShellSnapshotV2)
            || step_context
                .tool_router
                .registered_tool(&ToolName::plain("exec_command"))
                .is_none()
        {
            return None;
        }

        let config = Arc::clone(&step_context.turn.config);
        let user_shell = self.user_shell();
        if config.active_project.is_untrusted()
            || matches!(
                step_context.settings.approval_policy(),
                AskForApproval::UnlessTrusted
            )
            || step_context.environments.turn_environments().any(|env| {
                step_context
                    .turn
                    .network_for(env.permission_profile())
                    .is_some()
            })
            || config
                .permissions
                .network
                .as_ref()
                .is_some_and(NetworkProxySpec::enabled)
        {
            return None;
        }

        let environments = step_context.environments.clone();
        let selected_client_env_patterns = prewarm_selected_client_env_patterns(
            step_context.turn.client_launch_environment.as_ref(),
        );
        let session = Arc::clone(self);
        Some(AbortOnDropHandle::new(tokio::spawn(async move {
            for environment in environments.turn_environments() {
                // Remote starts cannot cancel an in-flight capture. Leave them, deferred
                // environments, and managed networking on the normal lazy capture path.
                if environment.environment().is_remote()
                    || !environment.shell_snapshot_v2_supported
                    || !environment.config().allow_login_shell
                    || environment.config().network_policy.is_some()
                {
                    continue;
                }

                let shell = environment.shell.as_ref().unwrap_or(user_shell.as_ref());
                if !matches!(
                    shell.shell_type,
                    ShellType::Bash | ShellType::Zsh | ShellType::Sh
                ) {
                    continue;
                }
                let sandbox = SandboxManager::new()
                    .should_sandbox(
                        environment.permission_profile(),
                        SandboxablePreference::Auto,
                        /*has_managed_network_requirements*/ false,
                    )
                    .then(|| FileSystemSandboxContext {
                        sandbox_override: SandboxOverride::NoOverride,
                        permissions: environment.permission_profile().clone(),
                        cwd: environment.cwd().clone(),
                        workspace_roots: environment.workspace_roots().to_vec(),
                        user_home_dir: None,
                        temporary_directories: None,
                        windows_sandbox_selection: executor_windows_sandbox_selection(
                            environment.config().windows_sandbox_type,
                            environment.config().windows_sandbox_level,
                            environment.cwd(),
                        ),
                        windows_sandbox_proxy_settings_mode: Some(
                            session.windows_sandbox_proxy_settings_mode,
                        ),
                        use_legacy_landlock: environment.config().use_legacy_landlock,
                    });
                let mut env = apply_unified_exec_env(HashMap::new());
                env.insert(
                    CODEX_THREAD_ID_ENV_VAR.to_string(),
                    session.thread_id().to_string(),
                );
                inject_session_env(&mut env, session.session_id());
                inject_apply_patch_env(&mut env);
                inject_permission_profile_env(
                    &mut env,
                    environment.active_permission_profile().as_ref(),
                );
                #[cfg(unix)]
                if let Some(path) = environment.shell_environment_policy().r#set.get("PATH") {
                    env.insert("PATH".to_string(), path.clone());
                    crate::tools::runtimes::apply_package_path_prepend(
                        &mut env,
                        &mut crate::tools::runtimes::RuntimePathPrepends::default(),
                    );
                }
                let params = ExecParams {
                    process_id: format!("shell-snapshot-warmup-{}", Uuid::new_v4()).into(),
                    metadata: None,
                    // This capture-only operation never starts the command or routes
                    // speculative work through tool approvals or exec-policy bypass.
                    argv: shell.derive_exec_args("", /*use_login_shell*/ true),
                    cwd: environment.cwd().clone(),
                    env_policy: Some(exec_env_policy_from_shell_policy_with_selected_patterns(
                        environment.shell_environment_policy(),
                        &selected_client_env_patterns,
                    )),
                    shell_snapshot: Some(build_shell_snapshot_request(
                        format!(
                            "{}:{}",
                            session.thread_id(),
                            environment.selection.environment_id
                        ),
                        shell,
                        environment.environment().is_remote(),
                        &selected_client_env_patterns,
                    )),
                    env,
                    tty: false,
                    pipe_stdin: false,
                    arg0: None,
                    sandbox,
                    enforce_managed_network: false,
                    managed_network: None,
                    network_proxy: None,
                };

                let result = environment
                    .environment()
                    .get_exec_backend()
                    .prewarm_shell_snapshot(params)
                    .await;
                if let Err(err) = result {
                    tracing::debug!("failed to warm shell snapshot: {err}");
                }
            }
        })))
    }
}

pub(super) fn shell_snapshot_request(
    request: &PreparedExecCommand,
    context: &UnifiedExecContext,
) -> Option<ShellSnapshotRequest> {
    if !context.session.features().enabled(Feature::ShellSnapshotV2)
        || !request.turn_environment.shell_snapshot_v2_supported
        || request.turn_environment.selection.cwd != request.cwd
        || !request.resolved.shell.is_posix_login()
    {
        return None;
    }

    let shell = &request.resolved.shell.shell;
    let selected_client_env_patterns = prewarm_selected_client_env_patterns(
        context.step_context.turn.client_launch_environment.as_ref(),
    );
    Some(build_shell_snapshot_request(
        format!(
            "{}:{}",
            context.session.thread_id(),
            request.turn_environment.selection.environment_id
        ),
        shell,
        request.turn_environment.environment().is_remote(),
        &selected_client_env_patterns,
    ))
}

fn build_shell_snapshot_request(
    scope_id: String,
    shell: &Shell,
    environment_is_remote: bool,
    selected_client_env_patterns: &[EnvironmentVariablePattern],
) -> ShellSnapshotRequest {
    let client_env_patterns = if environment_is_remote {
        Vec::new()
    } else {
        selected_client_env_patterns
            .iter()
            .map(ToString::to_string)
            .collect()
    };
    ShellSnapshotRequest {
        scope_id,
        shell: ShellInfo {
            name: shell.name().to_string(),
            path: shell.shell_path.to_string_lossy().into_owned(),
        },
        client_env_patterns,
    }
}

fn prewarm_selected_client_env_patterns(
    client_env: Option<&ClientLaunchEnvironment>,
) -> Vec<EnvironmentVariablePattern> {
    client_env
        .filter(|env| !env.is_empty_selection())
        .map(|env| env.selected_patterns().to_vec())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unified_exec::process_manager::exec_env_policy_from_shell_policy_with_client_env;
    use codex_protocol::config_types::ShellEnvironmentPolicy;
    use codex_protocol::config_types::ShellEnvironmentPolicyInherit;
    use pretty_assertions::assert_eq;

    #[test]
    fn prewarm_env_policy_matches_execution_policy_without_capturing_client_values() {
        let shell_policy = ShellEnvironmentPolicy {
            inherit: ShellEnvironmentPolicyInherit::All,
            ignore_default_excludes: false,
            exclude: vec![EnvironmentVariablePattern::new_case_insensitive(
                "LOCAL_EXCL",
            )],
            r#set: HashMap::from([("EXPLICIT_SET".to_string(), "1".to_string())]),
            include_only: vec![EnvironmentVariablePattern::new_case_insensitive("PATH")],
            ..Default::default()
        };

        // Disabled forwarding: `None`
        let none_patterns = prewarm_selected_client_env_patterns(/*client_env*/ None);
        assert!(none_patterns.is_empty());
        assert_eq!(
            exec_env_policy_from_shell_policy_with_selected_patterns(&shell_policy, &none_patterns),
            exec_env_policy_from_shell_policy_with_client_env(
                &shell_policy,
                /*client_env*/ None
            )
        );

        // Disabled forwarding: empty selection
        let empty_client_env = ClientLaunchEnvironment::default();
        let empty_patterns = prewarm_selected_client_env_patterns(Some(&empty_client_env));
        assert!(empty_patterns.is_empty());
        assert_eq!(
            exec_env_policy_from_shell_policy_with_selected_patterns(
                &shell_policy,
                &empty_patterns
            ),
            exec_env_policy_from_shell_policy_with_client_env(
                &shell_policy,
                Some(&empty_client_env)
            )
        );

        // Enabled forwarding: exact + glob patterns with sensitive client values
        let secret_a = "super-secret-token-a";
        let secret_b = "super-secret-token-b";
        let client_env = ClientLaunchEnvironment::new(
            vec![
                EnvironmentVariablePattern::new_case_insensitive("EXAMPLE_CONTEXT_ID"),
                EnvironmentVariablePattern::new_case_insensitive("CTX_*"),
            ],
            [
                ("EXAMPLE_CONTEXT_ID".to_string(), secret_a.to_string()),
                ("CTX_TOKEN".to_string(), secret_b.to_string()),
            ],
        );
        let selected_patterns = prewarm_selected_client_env_patterns(Some(&client_env));
        let policy = exec_env_policy_from_shell_policy_with_selected_patterns(
            &shell_policy,
            &selected_patterns,
        );
        assert_eq!(
            policy,
            exec_env_policy_from_shell_policy_with_client_env(&shell_policy, Some(&client_env))
        );

        let patterns_debug = format!("{selected_patterns:?}");
        let policy_debug = format!("{policy:?}");
        assert!(!patterns_debug.contains(secret_a));
        assert!(!patterns_debug.contains(secret_b));
        assert!(!policy_debug.contains(secret_a));
        assert!(!policy_debug.contains(secret_b));
    }

    #[test]
    fn build_shell_snapshot_request_shares_local_patterns_and_excludes_remote_and_values() {
        let shell = Shell {
            shell_type: ShellType::Bash,
            shell_path: std::path::PathBuf::from("/bin/bash"),
        };
        let scope_id = "thread-1:local".to_string();

        // Disabled forwarding (`None` and empty selection) produces empty `client_env_patterns`.
        let none_patterns = prewarm_selected_client_env_patterns(/*client_env*/ None);
        let empty_client_env = ClientLaunchEnvironment::default();
        let empty_patterns = prewarm_selected_client_env_patterns(Some(&empty_client_env));
        assert_eq!(
            build_shell_snapshot_request(
                scope_id.clone(),
                &shell,
                /*environment_is_remote*/ false,
                &none_patterns,
            )
            .client_env_patterns,
            Vec::<String>::new()
        );
        assert_eq!(
            build_shell_snapshot_request(
                scope_id.clone(),
                &shell,
                /*environment_is_remote*/ false,
                &empty_patterns,
            )
            .client_env_patterns,
            Vec::<String>::new()
        );

        let patterns = vec![
            EnvironmentVariablePattern::new_case_insensitive("EXAMPLE_CONTEXT_ID"),
            EnvironmentVariablePattern::new_case_insensitive("CTX_*"),
        ];
        let secret_a = "client-a-secret-value";
        let secret_b = "client-b-secret-value";
        let client_a = ClientLaunchEnvironment::new(
            patterns.clone(),
            [
                ("EXAMPLE_CONTEXT_ID".to_string(), secret_a.to_string()),
                ("CTX_TOKEN".to_string(), "tok-a".to_string()),
            ],
        );
        let client_b = ClientLaunchEnvironment::new(
            patterns.clone(),
            [("EXAMPLE_CONTEXT_ID".to_string(), secret_b.to_string())],
        );
        let client_absent = ClientLaunchEnvironment::new(patterns, std::iter::empty());

        let prewarm_request = build_shell_snapshot_request(
            scope_id.clone(),
            &shell,
            /*environment_is_remote*/ false,
            &prewarm_selected_client_env_patterns(Some(&client_a)),
        );
        let exec_a_request = build_shell_snapshot_request(
            scope_id.clone(),
            &shell,
            /*environment_is_remote*/ false,
            &prewarm_selected_client_env_patterns(Some(&client_a)),
        );
        let exec_b_request = build_shell_snapshot_request(
            scope_id.clone(),
            &shell,
            /*environment_is_remote*/ false,
            &prewarm_selected_client_env_patterns(Some(&client_b)),
        );
        let exec_absent_request = build_shell_snapshot_request(
            scope_id.clone(),
            &shell,
            /*environment_is_remote*/ false,
            &prewarm_selected_client_env_patterns(Some(&client_absent)),
        );

        assert_eq!(
            prewarm_request.client_env_patterns,
            vec!["EXAMPLE_CONTEXT_ID".to_string(), "CTX_*".to_string()]
        );
        assert_eq!(prewarm_request, exec_a_request);
        assert_eq!(prewarm_request, exec_b_request);
        assert_eq!(prewarm_request, exec_absent_request);

        // Remote environments always omit `client_env_patterns`.
        let remote_request = build_shell_snapshot_request(
            scope_id,
            &shell,
            /*environment_is_remote*/ true,
            &prewarm_selected_client_env_patterns(Some(&client_a)),
        );
        assert_eq!(remote_request.client_env_patterns, Vec::<String>::new());

        // Zero client values appear in the request or its `Debug` output.
        for request in [
            &prewarm_request,
            &exec_a_request,
            &exec_b_request,
            &exec_absent_request,
            &remote_request,
        ] {
            let debug = format!("{request:?}");
            assert!(!debug.contains(secret_a));
            assert!(!debug.contains(secret_b));
            assert!(!debug.contains("tok-a"));
        }
    }
}
