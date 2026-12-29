use std::collections::BTreeMap;
use std::fmt;

use codex_app_server_protocol::JSONRPCErrorError;
use codex_app_server_protocol::TurnClientEnvironment;
use codex_app_server_transport::AppServerTransport;
use codex_app_server_transport::ConnectionOrigin;
use codex_protocol::config_types::EnvironmentVariablePattern;
use codex_protocol::shell_environment::is_non_inheritable_env_var;

use crate::error_code::invalid_params;
use crate::error_code::invalid_request;

const REMOTE_CLIENT_ENVIRONMENT_ERROR: &str =
    "`clientEnvironment` is only supported on local transports";
const UNMATCHED_VALUE_ERROR: &str =
    "`clientEnvironment.values` contains a variable not matched by `clientEnvironment.patterns`";

/// Returns whether a connection transport + origin pair is local and allowed
/// to attach per-turn `clientEnvironment` overrides.
pub fn is_local_client_environment_transport(
    transport: &AppServerTransport,
    origin: ConnectionOrigin,
) -> bool {
    matches!(
        (transport, origin),
        (_, ConnectionOrigin::InProcess)
            | (AppServerTransport::Stdio, ConnectionOrigin::Stdio)
            | (
                AppServerTransport::UnixSocket { .. },
                ConnectionOrigin::WebSocket
            )
    )
}

#[derive(Clone, PartialEq, Eq)]
pub struct ValidatedTurnClientEnvironment {
    pub patterns: Vec<String>,
    pub values: BTreeMap<String, String>,
}

impl fmt::Debug for ValidatedTurnClientEnvironment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ValidatedTurnClientEnvironment")
            .field("patterns_count", &self.patterns.len())
            .field("values_count", &self.values.len())
            .finish()
    }
}

impl ValidatedTurnClientEnvironment {
    pub fn into_client_launch_environment(
        self,
    ) -> codex_protocol::shell_environment::ClientLaunchEnvironment {
        codex_protocol::shell_environment::ClientLaunchEnvironment::from_pattern_strings(
            self.patterns,
            self.values,
        )
    }
}

pub fn validate_turn_client_environment_ingress(
    client_environment: Option<TurnClientEnvironment>,
    allow_local_client_environment: bool,
) -> Result<Option<ValidatedTurnClientEnvironment>, JSONRPCErrorError> {
    let Some(env) = client_environment else {
        return Ok(None);
    };
    if !allow_local_client_environment {
        return Err(invalid_request(REMOTE_CLIENT_ENVIRONMENT_ERROR));
    }
    env.validate().map_err(invalid_params)?;
    if env.patterns.is_empty() {
        return Ok(None);
    }

    let compiled_patterns: Vec<EnvironmentVariablePattern> = env
        .patterns
        .iter()
        .map(|pattern| EnvironmentVariablePattern::new_case_insensitive(pattern))
        .collect();

    for key in env.values.keys() {
        if !compiled_patterns.iter().any(|pattern| pattern.matches(key)) {
            return Err(invalid_params(UNMATCHED_VALUE_ERROR));
        }
    }

    let mut values = env.values;
    values.retain(|key, _| !is_non_inheritable_env_var(key));

    Ok(Some(ValidatedTurnClientEnvironment {
        patterns: env.patterns,
        values,
    }))
}

#[cfg(test)]
#[path = "client_environment_tests.rs"]
mod tests;
