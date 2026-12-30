use super::*;
use pretty_assertions::assert_eq;

#[test]
fn shell_environment_policy_accepts_legacy_lists_or_filters() {
    let legacy: ShellEnvironmentPolicyToml = toml::from_str(
        r#"
exclude = ["LEGACY_*", "SHARED_*"]
include_only = ["PATH", "HOME"]
"#,
    )
    .expect("legacy arrays should remain valid in config.toml");
    assert_eq!(
        legacy,
        ShellEnvironmentPolicyToml {
            exclude: Some(vec!["LEGACY_*".to_string(), "SHARED_*".to_string()]),
            include_only: Some(vec!["PATH".to_string(), "HOME".to_string()]),
            ..Default::default()
        }
    );

    let filtered: ShellEnvironmentPolicyToml = toml::from_str(
        r#"
[filters]
"FLIP_TO_EXCLUDE" = "exclude"
"FLIP_TO_INCLUDE" = "include"
"#,
    )
    .expect("filters should be valid in config.toml");
    assert_eq!(
        filtered,
        ShellEnvironmentPolicyToml {
            filters: Some(BTreeMap::from([
                (
                    "FLIP_TO_EXCLUDE".to_string(),
                    ShellEnvironmentPolicyFilter::Exclude,
                ),
                (
                    "FLIP_TO_INCLUDE".to_string(),
                    ShellEnvironmentPolicyFilter::Include,
                ),
            ])),
            ..Default::default()
        }
    );
    assert_eq!(
        ShellEnvironmentPolicy::from(filtered),
        ShellEnvironmentPolicy::from(ShellEnvironmentPolicyToml {
            exclude: Some(vec!["FLIP_TO_EXCLUDE".to_string()]),
            include_only: Some(vec!["FLIP_TO_INCLUDE".to_string()]),
            ..Default::default()
        })
    );
}

#[test]
fn shell_environment_policy_rejects_mixed_legacy_lists_and_filters() {
    let error = toml::from_str::<ShellEnvironmentPolicyToml>(
        r#"
exclude = ["LEGACY_*"]

[filters]
"CANONICAL_*" = "include"
"#,
    )
    .expect_err("one config layer must not mix legacy lists and filters");

    assert!(
        error
            .to_string()
            .contains("cannot mix `filters` with legacy `exclude` or `include_only`")
    );
}

#[test]
fn shell_environment_policy_rejects_case_variant_filters_within_layer() {
    let error = toml::from_str::<ShellEnvironmentPolicyToml>(
        r#"
[filters]
"AWS_*" = "exclude"
"aws_*" = "include"
"#,
    )
    .expect_err("case-variant filters in one layer should be rejected");

    assert!(
        error
            .to_string()
            .contains("duplicate shell environment filter")
    );
}

#[test]
fn shell_environment_policy_rejects_unicode_case_variant_filters_within_layer() {
    let error = toml::from_str::<ShellEnvironmentPolicyToml>(
        r#"
[filters]
"СЕКРЕТ_*" = "exclude"
"секрет_*" = "include"
"#,
    )
    .expect_err("Unicode case-variant filters in one layer should be rejected");

    assert!(
        error
            .to_string()
            .contains("duplicate shell environment filter")
    );
}

#[test]
fn shell_environment_policy_accepts_forward_client_env_with_legacy_or_filters() {
    let with_legacy: ShellEnvironmentPolicyToml = toml::from_str(
        r#"
exclude = ["LEGACY_*"]
forward_client_env = ["HERDR_*", "MY_VAR"]
"#,
    )
    .expect("forward_client_env should be valid alongside legacy lists");
    assert_eq!(
        with_legacy.forward_client_env,
        Some(vec!["HERDR_*".to_string(), "MY_VAR".to_string()])
    );

    let with_filters: ShellEnvironmentPolicyToml = toml::from_str(
        r#"
forward_client_env = ["HERDR_*", "EXACT_KEY"]

[filters]
"CANONICAL_*" = "include"
"#,
    )
    .expect("forward_client_env should be valid alongside filters");
    assert_eq!(
        with_filters.forward_client_env,
        Some(vec!["HERDR_*".to_string(), "EXACT_KEY".to_string()])
    );

    let overlay: TomlValue = toml::from_str(
        r#"
[shell_environment_policy]
forward_client_env = ["HERDR_*"]

[shell_environment_policy.filters]
"CANONICAL_*" = "include"
"#,
    )
    .expect("overlay TOML should parse");
    validate_shell_environment_policy_filter_config(&overlay)
        .expect("forward_client_env must not break filter validation");
}

#[test]
fn shell_environment_policy_rejects_invalid_forward_client_env_patterns() {
    for invalid in ["", "   ", "FOO=BAR", "FOO\0BAR"] {
        let toml_str = format!(
            "forward_client_env = [{}]",
            toml::Value::String(invalid.to_string())
        );
        let err = toml::from_str::<ShellEnvironmentPolicyToml>(&toml_str)
            .expect_err("invalid forward_client_env pattern should be rejected");
        assert!(
            err.to_string().contains("forward_client_env"),
            "unexpected error for {invalid:?}: {err}"
        );
    }
}

#[test]
fn config_schema_json_exposes_forward_client_env() {
    let schema_bytes = crate::schema::config_schema_json().expect("schema should render");
    let schema: serde_json::Value =
        serde_json::from_slice(&schema_bytes).expect("schema should be valid JSON");
    let forward_client_env = schema
        .pointer("/definitions/ShellEnvironmentPolicyToml/properties/forward_client_env")
        .or_else(|| {
            schema.pointer("/$defs/ShellEnvironmentPolicyToml/properties/forward_client_env")
        });
    assert!(
        forward_client_env.is_some(),
        "ShellEnvironmentPolicyToml.properties.forward_client_env should exist in config schema"
    );
}

#[test]
fn forward_client_env_patterns_from_config_reads_and_filters_patterns() {
    let empty_config: TomlValue = toml::from_str("").expect("empty TOML should parse");
    assert_eq!(
        forward_client_env_patterns_from_config(&empty_config),
        Vec::<String>::new()
    );

    let config: TomlValue = toml::from_str(
        r#"
[shell_environment_policy]
forward_client_env = ["HERDR_*", "", "   ", "BAD=PAT", "EXACT"]
"#,
    )
    .expect("TOML should parse");
    assert_eq!(
        forward_client_env_patterns_from_config(&config),
        vec!["HERDR_*".to_string(), "EXACT".to_string()]
    );
}

#[test]
fn capture_client_environment_filters_and_redacts_debug() {
    assert_eq!(
        capture_client_environment(&[], vec![("HERDR_LANE".to_string(), "1".to_string())]),
        None
    );
    assert_eq!(
        capture_client_environment(
            &["  ".to_string(), "A=B".to_string()],
            vec![("HERDR_LANE".to_string(), "1".to_string())]
        ),
        None
    );

    let patterns = vec!["herdr_*".to_string(), "Exact_Name".to_string()];
    let vars = vec![
        ("HERDR_LANE".to_string(), "alpha".to_string()),
        ("EXACT_NAME".to_string(), "beta".to_string()),
        ("UNRELATED".to_string(), "gamma".to_string()),
        ("NODE_REPL_AUTH_TOKEN".to_string(), "secret1".to_string()),
        (
            "OPENAI_IDENTITY_TOKEN_FILE".to_string(),
            "/tmp/tok".to_string(),
        ),
    ];
    let captured =
        capture_client_environment(&patterns, vars).expect("non-empty patterns should return Some");
    assert_eq!(captured.patterns, patterns);
    assert_eq!(
        captured.values,
        BTreeMap::from([
            ("EXACT_NAME".to_string(), "beta".to_string()),
            ("HERDR_LANE".to_string(), "alpha".to_string()),
        ])
    );

    let debug_output = format!("{captured:?}");
    assert!(debug_output.contains("patterns_count: 2"));
    assert!(debug_output.contains("values_count: 2"));
    assert!(!debug_output.contains("HERDR_LANE"));
    assert!(!debug_output.contains("EXACT_NAME"));
    assert!(!debug_output.contains("alpha"));
    assert!(!debug_output.contains("beta"));
    assert!(!debug_output.contains("herdr_*"));

    let wildcard_captured = capture_client_environment(
        &["*".to_string()],
        vec![
            ("SAFE_VAR".to_string(), "ok".to_string()),
            ("NODE_REPL_AUTH_TOKEN".to_string(), "secret1".to_string()),
            (
                "OPENAI_IDENTITY_TOKEN_FILE".to_string(),
                "/tmp/tok".to_string(),
            ),
            (
                "CODEX_EXEC_SERVER_NOISE_AUTH_TOKEN".to_string(),
                "secret2".to_string(),
            ),
        ],
    )
    .expect("wildcard pattern should return Some");
    assert_eq!(
        wildcard_captured.values,
        BTreeMap::from([("SAFE_VAR".to_string(), "ok".to_string())])
    );

    let empty_match = capture_client_environment(
        &["NO_SUCH_*".to_string()],
        vec![("OTHER".to_string(), "val".to_string())],
    )
    .expect("non-empty patterns with zero matching vars should still return Some");
    assert!(empty_match.values.is_empty());
}

#[cfg(unix)]
#[test]
fn capture_client_environment_os_skips_non_utf8_and_short_circuits_empty_patterns() {
    use std::cell::Cell;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let iterated = Cell::new(false);
    let vars = std::iter::once_with(|| {
        iterated.set(true);
        (OsString::from("HERDR_LANE"), OsString::from("alpha"))
    });
    assert_eq!(capture_client_environment_os(&[], vars), None);
    assert!(
        !iterated.get(),
        "empty patterns must short-circuit without consuming vars iterator"
    );

    let patterns = vec!["herdr_*".to_string()];
    let mixed_vars = vec![
        (OsString::from("HERDR_LANE"), OsString::from("alpha")),
        (
            OsString::from("HERDR_BAD_VAL"),
            OsString::from_vec(vec![0xff, 0xfe]),
        ),
        (
            OsString::from_vec(b"HERDR_\xff".to_vec()),
            OsString::from("bad_name"),
        ),
        (
            OsString::from_vec(vec![0x80]),
            OsString::from_vec(vec![0x81]),
        ),
    ];
    let captured = capture_client_environment_os(&patterns, mixed_vars)
        .expect("non-empty patterns should return Some");
    assert_eq!(captured.patterns, patterns);
    assert_eq!(
        captured.values,
        BTreeMap::from([("HERDR_LANE".to_string(), "alpha".to_string())])
    );
}

#[test]
fn resolve_forward_client_env_patterns_from_config_validates_independently() {
    let disabled_with_invalid_model: toml::Value = toml::from_str("model = 1").expect("parse toml");
    assert_eq!(
        resolve_forward_client_env_patterns_from_config(&disabled_with_invalid_model)
            .expect("unrelated invalid model should not fail forward_client_env"),
        Vec::<String>::new()
    );

    let enabled_with_invalid_siblings: toml::Value = toml::from_str(
        r#"
model = 1

[shell_environment_policy]
inherit = 123
forward_client_env = ["HERDR_*", "FOO"]
"#,
    )
    .expect("parse toml");
    assert_eq!(
        resolve_forward_client_env_patterns_from_config(&enabled_with_invalid_siblings)
            .expect("unrelated invalid siblings should not fail forward_client_env"),
        vec!["HERDR_*".to_string(), "FOO".to_string()]
    );

    let invalid_cases = [
        r#"[shell_environment_policy]
forward_client_env = [""]"#,
        r#"[shell_environment_policy]
forward_client_env = ["   "]"#,
        r#"[shell_environment_policy]
forward_client_env = ["FOO=BAR"]"#,
        "[shell_environment_policy]\nforward_client_env = [\"FOO\\u0000BAR\"]",
        r#"[shell_environment_policy]
forward_client_env = [123]"#,
        r#"[shell_environment_policy]
forward_client_env = "FOO""#,
        r#"shell_environment_policy = "bad""#,
    ];
    for raw in invalid_cases {
        let value: toml::Value = toml::from_str(raw).expect("parse invalid toml");
        assert!(
            resolve_forward_client_env_patterns_from_config(&value).is_err(),
            "expected error for:\n{raw}"
        );
    }
}

#[test]
fn capture_client_environment_from_os_is_lazy_and_filters_vars() {
    use std::cell::Cell;
    use std::ffi::OsString;

    // Empty patterns -> read_vars not called, returns None.
    let called = Cell::new(false);
    let result = capture_client_environment_from_os(&[], || {
        called.set(true);
        Vec::<(OsString, OsString)>::new()
    });
    assert_eq!(result, None);
    assert!(!called.get(), "read_vars must not run when patterns empty");

    // Only invalid patterns -> read_vars not called, returns None.
    let called_invalid = Cell::new(false);
    let result_invalid = capture_client_environment_from_os(
        &[
            "".to_string(),
            "   ".to_string(),
            "A=B".to_string(),
            "A\0B".to_string(),
        ],
        || {
            called_invalid.set(true);
            Vec::<(OsString, OsString)>::new()
        },
    );
    assert_eq!(result_invalid, None);
    assert!(
        !called_invalid.get(),
        "read_vars must not run when all patterns are invalid"
    );

    // Selected absent names -> read_vars called, returns Some with empty values.
    let called_absent = Cell::new(false);
    let absent_result = capture_client_environment_from_os(&["MISSING_VAR".to_string()], || {
        called_absent.set(true);
        vec![(OsString::from("OTHER"), OsString::from("1"))]
    })
    .expect("valid pattern with no matching vars should return Some");
    assert!(called_absent.get());
    assert_eq!(absent_result.patterns, vec!["MISSING_VAR".to_string()]);
    assert!(absent_result.values.is_empty());

    // Exact + glob matching, skipping non-inheritable vars.
    let captured = capture_client_environment_from_os(
        &[
            "EXACT_VAR".to_string(),
            "CODEX_*".to_string(),
            "HERDR_*".to_string(),
        ],
        || {
            vec![
                (OsString::from("EXACT_VAR"), OsString::from("yes")),
                (OsString::from("HERDR_LANE"), OsString::from("one")),
                (
                    OsString::from("CODEX_EXEC_SERVER_NOISE_AUTH_TOKEN"),
                    OsString::from("secret"),
                ),
                (OsString::from("UNRELATED"), OsString::from("no")),
            ]
        },
    )
    .expect("valid patterns should return Some");
    assert_eq!(
        captured.values,
        BTreeMap::from([
            ("EXACT_VAR".to_string(), "yes".to_string()),
            ("HERDR_LANE".to_string(), "one".to_string()),
        ])
    );

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let unix_captured = capture_client_environment_from_os(&["HERDR_*".to_string()], || {
            vec![
                (OsString::from("HERDR_OK"), OsString::from("ok")),
                (
                    OsString::from("HERDR_BAD_VAL"),
                    OsString::from_vec(vec![0xff, 0xfe]),
                ),
            ]
        })
        .expect("valid pattern should return Some");
        assert_eq!(
            unix_captured.values,
            BTreeMap::from([("HERDR_OK".to_string(), "ok".to_string())])
        );
    }
}
