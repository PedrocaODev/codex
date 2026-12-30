use codex_protocol::config_types::EnvironmentVariablePattern;
use codex_protocol::config_types::ShellEnvironmentPolicy;
use codex_protocol::config_types::ShellEnvironmentPolicyFilter;
use codex_protocol::config_types::ShellEnvironmentPolicyInherit;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;
use std::collections::HashMap;
use toml::Value as TomlValue;

/// Policy for building the `env` when spawning a process via shell-like tools.
#[derive(Serialize, Debug, Clone, PartialEq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct ShellEnvironmentPolicyToml {
    pub inherit: Option<ShellEnvironmentPolicyInherit>,

    pub ignore_default_excludes: Option<bool>,

    /// Legacy list of regular expressions to exclude.
    pub exclude: Option<Vec<String>>,

    pub r#set: Option<HashMap<String, String>>,

    /// Legacy list of regular expressions to include.
    pub include_only: Option<Vec<String>>,

    /// Pattern actions used by the canonical table representation.
    ///
    /// Ordinary config keeps accepting the legacy arrays above during the
    /// migration. Requirements will accept only this keyed form, keeping array
    /// compatibility isolated so the legacy fields can be deprecated later.
    /// Pattern keys merge case-insensitively across config layers, matching how
    /// the resulting patterns match environment variable names.
    pub filters: Option<BTreeMap<String, ShellEnvironmentPolicyFilter>>,

    pub experimental_use_profile: Option<bool>,

    /// Case-insensitive exact names and `*`/`?` glob patterns of client
    /// environment variables to forward when connecting to a remote/daemon
    /// session. Empty or omitted disables forwarding. Orthogonal to `filters`,
    /// `exclude`, and `include_only`.
    pub forward_client_env: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct ShellEnvironmentPolicyTomlRaw {
    inherit: Option<ShellEnvironmentPolicyInherit>,
    ignore_default_excludes: Option<bool>,
    exclude: Option<Vec<String>>,
    r#set: Option<HashMap<String, String>>,
    include_only: Option<Vec<String>>,
    filters: Option<BTreeMap<String, ShellEnvironmentPolicyFilter>>,
    experimental_use_profile: Option<bool>,
    forward_client_env: Option<Vec<String>>,
}

#[derive(Deserialize)]
pub(crate) struct ShellEnvironmentPolicyFilterConfigToml {
    #[serde(
        default,
        rename = "shell_environment_policy",
        deserialize_with = "deserialize_shell_environment_policy_filters"
    )]
    _shell_environment_policy: (),
}

/// Validates only the shell-environment filter representation in a raw config overlay.
pub fn validate_shell_environment_policy_filter_config(
    value: &TomlValue,
) -> Result<(), toml::de::Error> {
    let _: ShellEnvironmentPolicyFilterConfigToml = value.clone().try_into()?;
    Ok(())
}

fn deserialize_shell_environment_policy_filters<'de, D>(deserializer: D) -> Result<(), D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = TomlValue::deserialize(deserializer)?;
    let Some(policy) = value.as_table() else {
        return Ok(());
    };
    let filter_fields = ["exclude", "include_only", "filters"]
        .into_iter()
        .filter_map(|field| {
            policy
                .get(field)
                .cloned()
                .map(|value| (field.to_string(), value))
        })
        .collect();
    let _: ShellEnvironmentPolicyToml = TomlValue::Table(filter_fields)
        .try_into()
        .map_err(|error: toml::de::Error| serde::de::Error::custom(error.message()))?;
    Ok(())
}

impl<'de> Deserialize<'de> for ShellEnvironmentPolicyToml {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let ShellEnvironmentPolicyTomlRaw {
            inherit,
            ignore_default_excludes,
            exclude,
            r#set,
            include_only,
            filters,
            experimental_use_profile,
            forward_client_env,
        } = ShellEnvironmentPolicyTomlRaw::deserialize(deserializer)?;
        if filters.is_some() && (exclude.is_some() || include_only.is_some()) {
            return Err(serde::de::Error::custom(
                "cannot mix `filters` with legacy `exclude` or `include_only`",
            ));
        }
        if let Some(filters) = filters.as_ref() {
            let mut patterns = std::collections::HashSet::new();
            for pattern in filters.keys() {
                if !patterns.insert(pattern.to_lowercase()) {
                    return Err(serde::de::Error::custom(format!(
                        "duplicate shell environment filter `{pattern}` ignoring case"
                    )));
                }
            }
        }
        if let Some(forward_client_env) = forward_client_env.as_ref() {
            for pattern in forward_client_env {
                if !is_valid_forward_client_env_pattern(pattern) {
                    return Err(serde::de::Error::custom(
                        "invalid `forward_client_env` pattern: patterns must be non-empty and cannot contain `=` or NUL",
                    ));
                }
            }
        }
        Ok(Self {
            inherit,
            ignore_default_excludes,
            exclude,
            r#set,
            include_only,
            filters,
            experimental_use_profile,
            forward_client_env,
        })
    }
}

impl From<ShellEnvironmentPolicyToml> for ShellEnvironmentPolicy {
    fn from(toml: ShellEnvironmentPolicyToml) -> Self {
        let inherit = toml.inherit.unwrap_or(ShellEnvironmentPolicyInherit::All);
        let ignore_default_excludes = toml.ignore_default_excludes.unwrap_or(true);
        let (exclude, include_only) = match toml.filters {
            Some(filters) => filters.into_iter().fold(
                (Vec::new(), Vec::new()),
                |(mut exclude, mut include_only), (pattern, filter)| {
                    match filter {
                        ShellEnvironmentPolicyFilter::Include => include_only.push(pattern),
                        ShellEnvironmentPolicyFilter::Exclude => exclude.push(pattern),
                    }
                    (exclude, include_only)
                },
            ),
            None => (
                toml.exclude.unwrap_or_default(),
                toml.include_only.unwrap_or_default(),
            ),
        };

        Self {
            inherit,
            ignore_default_excludes,
            exclude: exclude
                .into_iter()
                .map(|pattern| EnvironmentVariablePattern::new_case_insensitive(&pattern))
                .collect(),
            r#set: toml.r#set.unwrap_or_default(),
            include_only: include_only
                .into_iter()
                .map(|pattern| EnvironmentVariablePattern::new_case_insensitive(&pattern))
                .collect(),
            use_profile: toml.experimental_use_profile.unwrap_or(false),
        }
    }
}

/// Snapshot of client environment variables captured according to
/// `shell_environment_policy.forward_client_env`.
#[derive(Clone, PartialEq, Eq)]
pub struct CapturedClientEnvironment {
    pub patterns: Vec<String>,
    pub values: BTreeMap<String, String>,
}

impl std::fmt::Debug for CapturedClientEnvironment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CapturedClientEnvironment")
            .field("patterns_count", &self.patterns.len())
            .field("values_count", &self.values.len())
            .finish()
    }
}

fn is_valid_forward_client_env_pattern(pattern: &str) -> bool {
    !pattern.trim().is_empty() && !pattern.contains('=') && !pattern.contains('\0')
}

pub fn forward_client_env_patterns_from_config(config: &TomlValue) -> Vec<String> {
    let Some(patterns) = config
        .get("shell_environment_policy")
        .and_then(TomlValue::as_table)
        .and_then(|policy| policy.get("forward_client_env"))
        .and_then(TomlValue::as_array)
    else {
        return Vec::new();
    };
    patterns
        .iter()
        .filter_map(TomlValue::as_str)
        .filter(|pattern| is_valid_forward_client_env_pattern(pattern))
        .map(ToString::to_string)
        .collect()
}

pub fn forward_client_env_patterns(layers: &crate::ConfigLayerStack) -> Vec<String> {
    forward_client_env_patterns_from_config(&layers.effective_config())
}

pub fn resolve_forward_client_env_patterns_from_config(
    config: &TomlValue,
) -> Result<Vec<String>, toml::de::Error> {
    let Some(policy) = config.get("shell_environment_policy") else {
        return Ok(Vec::new());
    };
    let Some(policy_table) = policy.as_table() else {
        let _: toml::Table = policy.clone().try_into()?;
        unreachable!("non-table TomlValue::try_into::<toml::Table>() must fail");
    };
    let Some(forward_val) = policy_table.get("forward_client_env") else {
        return Ok(Vec::new());
    };

    let mut only_forward = toml::map::Map::new();
    only_forward.insert("forward_client_env".to_string(), forward_val.clone());
    let parsed: ShellEnvironmentPolicyToml = TomlValue::Table(only_forward).try_into()?;
    Ok(parsed.forward_client_env.unwrap_or_default())
}

pub fn resolve_forward_client_env_patterns(
    layers: &crate::ConfigLayerStack,
) -> Result<Vec<String>, toml::de::Error> {
    resolve_forward_client_env_patterns_from_config(&layers.effective_config())
}

pub fn capture_client_environment_from_os<F, I>(
    patterns: &[String],
    read_vars: F,
) -> Option<CapturedClientEnvironment>
where
    F: FnOnce() -> I,
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    if !patterns
        .iter()
        .any(|pattern| is_valid_forward_client_env_pattern(pattern))
    {
        return None;
    }

    let vars = read_vars();
    capture_client_environment(
        patterns,
        vars.into_iter().filter_map(|(name, value)| {
            Some((name.into_string().ok()?, value.into_string().ok()?))
        }),
    )
}

pub fn capture_client_environment<I>(
    patterns: &[String],
    vars: I,
) -> Option<CapturedClientEnvironment>
where
    I: IntoIterator<Item = (String, String)>,
{
    let patterns: Vec<String> = patterns
        .iter()
        .filter(|pattern| is_valid_forward_client_env_pattern(pattern))
        .cloned()
        .collect();
    if patterns.is_empty() {
        return None;
    }

    let compiled_patterns: Vec<EnvironmentVariablePattern> = patterns
        .iter()
        .map(|pattern| EnvironmentVariablePattern::new_case_insensitive(pattern))
        .collect();

    let mut values = BTreeMap::new();
    for (name, value) in vars {
        if name.is_empty()
            || name.contains('=')
            || name.contains('\0')
            || value.contains('\0')
            || codex_protocol::shell_environment::is_non_inheritable_env_var(&name)
        {
            continue;
        }
        if compiled_patterns
            .iter()
            .any(|pattern| pattern.matches(&name))
        {
            values.insert(name, value);
        }
    }

    Some(CapturedClientEnvironment { patterns, values })
}

pub fn capture_client_environment_os<I>(
    patterns: &[String],
    vars: I,
) -> Option<CapturedClientEnvironment>
where
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    capture_client_environment_from_os(patterns, move || vars)
}

pub fn capture_process_client_environment(
    patterns: &[String],
) -> Option<CapturedClientEnvironment> {
    capture_client_environment_from_os(patterns, std::env::vars_os)
}

#[cfg(test)]
#[path = "shell_environment_policy_tests.rs"]
mod tests;
