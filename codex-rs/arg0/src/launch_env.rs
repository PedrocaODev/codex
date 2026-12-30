use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::OnceLock;

#[cfg(unix)]
type EnvKey = OsString;
#[cfg(not(unix))]
type EnvKey = String;

static LAUNCH_ENV_OVERRIDES: OnceLock<LaunchEnvironmentOverrides> = OnceLock::new();

#[derive(Clone, Default)]
pub struct LaunchEnvironmentOverrides {
    entries: HashMap<EnvKey, Option<(OsString, OsString)>>,
}

#[cfg(unix)]
fn normalize(key: &OsStr) -> EnvKey {
    key.to_os_string()
}

#[cfg(not(unix))]
fn normalize(key: &OsStr) -> EnvKey {
    key.to_string_lossy().to_ascii_uppercase()
}

impl std::fmt::Debug for LaunchEnvironmentOverrides {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchEnvironmentOverrides")
            .field("overrides_count", &self.entries.len())
            .finish()
    }
}

impl LaunchEnvironmentOverrides {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn record_before_set_var(&mut self, key: &OsStr) {
        self.record_before_set_var_with(key, |k| std::env::var_os(k));
    }

    pub fn record_before_set_var_with(
        &mut self,
        key: &OsStr,
        current_value: impl FnOnce(&OsStr) -> Option<OsString>,
    ) {
        self.entries
            .entry(normalize(key))
            .or_insert_with(|| current_value(key).map(|v| (key.to_os_string(), v)));
    }
}

pub(crate) fn record_launch_env_overrides(
    overrides: LaunchEnvironmentOverrides,
) -> Result<(), LaunchEnvironmentOverrides> {
    LAUNCH_ENV_OVERRIDES.set(overrides)
}

pub struct LaunchEnvironmentVarsOs<'a, I = std::env::VarsOs> {
    current_vars: I,
    overrides: Option<&'a LaunchEnvironmentOverrides>,
    seen: HashSet<EnvKey>,
    pending_unseen:
        Option<std::collections::hash_map::Iter<'a, EnvKey, Option<(OsString, OsString)>>>,
}

impl<'a, I> LaunchEnvironmentVarsOs<'a, I> {
    fn new(current_vars: I, overrides: Option<&'a LaunchEnvironmentOverrides>) -> Self {
        let overrides = overrides.filter(|o| !o.is_empty());
        Self {
            current_vars,
            overrides,
            seen: HashSet::new(),
            pending_unseen: None,
        }
    }
}

impl<'a, I> Iterator for LaunchEnvironmentVarsOs<'a, I>
where
    I: Iterator<Item = (OsString, OsString)>,
{
    type Item = (OsString, OsString);

    fn next(&mut self) -> Option<Self::Item> {
        let Some(overrides) = self.overrides else {
            return self.current_vars.next();
        };

        if self.pending_unseen.is_none() {
            for (k, v) in self.current_vars.by_ref() {
                #[cfg(unix)]
                match overrides.entries.get(k.as_os_str()) {
                    None => return Some((k, v)),
                    Some(None) => {
                        self.seen.insert(k);
                    }
                    Some(Some((orig_k, orig_v))) => {
                        if self.seen.insert(k) {
                            return Some((orig_k.clone(), orig_v.clone()));
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    let norm = normalize(&k);
                    match overrides.entries.get(&norm) {
                        None => return Some((k, v)),
                        Some(None) => {
                            self.seen.insert(norm);
                        }
                        Some(Some((orig_k, orig_v))) => {
                            if self.seen.insert(norm) {
                                return Some((orig_k.clone(), orig_v.clone()));
                            }
                        }
                    }
                }
            }
            self.pending_unseen = Some(overrides.entries.iter());
        }

        if let Some(pending) = self.pending_unseen.as_mut() {
            for (norm, entry) in pending.by_ref() {
                if let Some((orig_k, orig_v)) = entry
                    && !self.seen.contains(norm)
                {
                    return Some((orig_k.clone(), orig_v.clone()));
                }
            }
        }

        None
    }
}

pub fn launch_environment_vars_os() -> LaunchEnvironmentVarsOs<'static, std::env::VarsOs> {
    LaunchEnvironmentVarsOs::new(std::env::vars_os(), LAUNCH_ENV_OVERRIDES.get())
}

pub fn reconstruct_launch_vars_os<'a, I>(
    current_vars: I,
    overrides: &'a LaunchEnvironmentOverrides,
) -> LaunchEnvironmentVarsOs<'a, I>
where
    I: Iterator<Item = (OsString, OsString)>,
{
    LaunchEnvironmentVarsOs::new(current_vars, Some(overrides))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use std::collections::BTreeMap;

    fn collect_sorted(
        vars: impl Iterator<Item = (OsString, OsString)>,
    ) -> BTreeMap<OsString, OsString> {
        vars.collect()
    }

    #[test]
    fn dotenv_override_of_launch_present_var_restores_original_value() {
        let mut launch_env =
            BTreeMap::from([(OsString::from("FOO"), OsString::from("launch_val"))]);
        let mut overrides = LaunchEnvironmentOverrides::default();

        overrides.record_before_set_var_with(OsStr::new("FOO"), |k| launch_env.get(k).cloned());
        launch_env.insert(OsString::from("FOO"), OsString::from("dotenv_val"));

        let reconstructed = collect_sorted(reconstruct_launch_vars_os(
            launch_env.into_iter(),
            &overrides,
        ));
        assert_eq!(
            reconstructed,
            BTreeMap::from([(OsString::from("FOO"), OsString::from("launch_val"))])
        );
    }

    #[test]
    fn dotenv_introducing_launch_absent_var_is_omitted_from_reconstructed_env() {
        let mut launch_env = BTreeMap::from([(OsString::from("KEEP"), OsString::from("yes"))]);
        let mut overrides = LaunchEnvironmentOverrides::default();

        overrides.record_before_set_var_with(OsStr::new("ADDED"), |k| launch_env.get(k).cloned());
        launch_env.insert(OsString::from("ADDED"), OsString::from("dotenv_only"));

        let reconstructed = collect_sorted(reconstruct_launch_vars_os(
            launch_env.into_iter(),
            &overrides,
        ));
        assert_eq!(
            reconstructed,
            BTreeMap::from([(OsString::from("KEEP"), OsString::from("yes"))])
        );
    }

    #[test]
    fn duplicate_dotenv_assignments_preserve_first_pre_mutation_state() {
        // Case A: present at launch, overwritten twice
        let mut env_present = BTreeMap::from([(OsString::from("DUP"), OsString::from("initial"))]);
        let mut overrides_present = LaunchEnvironmentOverrides::default();
        overrides_present
            .record_before_set_var_with(OsStr::new("DUP"), |k| env_present.get(k).cloned());
        env_present.insert(OsString::from("DUP"), OsString::from("first"));
        overrides_present
            .record_before_set_var_with(OsStr::new("DUP"), |k| env_present.get(k).cloned());
        env_present.insert(OsString::from("DUP"), OsString::from("second"));

        assert_eq!(
            collect_sorted(reconstruct_launch_vars_os(
                env_present.into_iter(),
                &overrides_present
            )),
            BTreeMap::from([(OsString::from("DUP"), OsString::from("initial"))])
        );

        // Case B: absent at launch, set twice
        let mut env_absent = BTreeMap::new();
        let mut overrides_absent = LaunchEnvironmentOverrides::default();
        overrides_absent
            .record_before_set_var_with(OsStr::new("NEW_DUP"), |k| env_absent.get(k).cloned());
        env_absent.insert(OsString::from("NEW_DUP"), OsString::from("first"));
        overrides_absent
            .record_before_set_var_with(OsStr::new("NEW_DUP"), |k| env_absent.get(k).cloned());
        env_absent.insert(OsString::from("NEW_DUP"), OsString::from("second"));

        assert_eq!(
            collect_sorted(reconstruct_launch_vars_os(
                env_absent.into_iter(),
                &overrides_absent
            )),
            BTreeMap::new()
        );
    }

    #[test]
    fn path_bootstrap_preserves_launch_present_absent_and_dotenv_combined() {
        // Launch-present PATH
        let mut env_present =
            BTreeMap::from([(OsString::from("PATH"), OsString::from("/usr/bin"))]);
        let mut overrides_present = LaunchEnvironmentOverrides::default();
        overrides_present
            .record_before_set_var_with(OsStr::new("PATH"), |k| env_present.get(k).cloned());
        env_present.insert(OsString::from("PATH"), OsString::from("/tmp/arg0:/usr/bin"));
        assert_eq!(
            collect_sorted(reconstruct_launch_vars_os(
                env_present.into_iter(),
                &overrides_present
            )),
            BTreeMap::from([(OsString::from("PATH"), OsString::from("/usr/bin"))])
        );

        // Launch-absent PATH
        let mut env_absent = BTreeMap::new();
        let mut overrides_absent = LaunchEnvironmentOverrides::default();
        overrides_absent
            .record_before_set_var_with(OsStr::new("PATH"), |k| env_absent.get(k).cloned());
        env_absent.insert(OsString::from("PATH"), OsString::from("/tmp/arg0"));
        assert_eq!(
            collect_sorted(reconstruct_launch_vars_os(
                env_absent.into_iter(),
                &overrides_absent
            )),
            BTreeMap::new()
        );

        // .env sets PATH, then PATH bootstrap prepends alias dir
        let mut env_combined =
            BTreeMap::from([(OsString::from("PATH"), OsString::from("/launch/bin"))]);
        let mut overrides_combined = LaunchEnvironmentOverrides::default();
        overrides_combined
            .record_before_set_var_with(OsStr::new("PATH"), |k| env_combined.get(k).cloned());
        env_combined.insert(OsString::from("PATH"), OsString::from("/dotenv/bin"));
        overrides_combined
            .record_before_set_var_with(OsStr::new("PATH"), |k| env_combined.get(k).cloned());
        env_combined.insert(
            OsString::from("PATH"),
            OsString::from("/tmp/arg0:/dotenv/bin"),
        );
        assert_eq!(
            collect_sorted(reconstruct_launch_vars_os(
                env_combined.into_iter(),
                &overrides_combined
            )),
            BTreeMap::from([(OsString::from("PATH"), OsString::from("/launch/bin"))])
        );
    }

    #[test]
    fn set_filtered_skips_codex_and_resume_tokens_without_recording() {
        let env = std::cell::RefCell::new(BTreeMap::from([
            (OsString::from("ALLOWED"), OsString::from("orig")),
            (OsString::from("CODEX_SECRET"), OsString::from("keep")),
        ]));
        let mut overrides = LaunchEnvironmentOverrides::default();
        let entries = vec![
            Ok(("CODEX_SECRET".to_string(), "overwritten".to_string())),
            Ok(("OSC7577_TOKEN".to_string(), "tok1".to_string())),
            Ok(("PROGRAM_RESUME_TOKEN".to_string(), "tok2".to_string())),
            Ok(("ALLOWED".to_string(), "from_dotenv".to_string())),
        ];

        crate::set_filtered_with(
            entries,
            &mut overrides,
            |k| env.borrow().get(k).cloned(),
            |k, v| {
                env.borrow_mut().insert(k.to_os_string(), v.to_os_string());
            },
        );

        let env = env.into_inner();
        assert_eq!(
            env.get(OsStr::new("CODEX_SECRET")),
            Some(&OsString::from("keep"))
        );
        assert!(!env.contains_key(OsStr::new("OSC7577_TOKEN")));
        assert!(!env.contains_key(OsStr::new("PROGRAM_RESUME_TOKEN")));
        assert_eq!(
            env.get(OsStr::new("ALLOWED")),
            Some(&OsString::from("from_dotenv"))
        );

        let reconstructed = collect_sorted(reconstruct_launch_vars_os(env.into_iter(), &overrides));
        assert_eq!(
            reconstructed,
            BTreeMap::from([
                (OsString::from("ALLOWED"), OsString::from("orig")),
                (OsString::from("CODEX_SECRET"), OsString::from("keep")),
            ])
        );
        assert!(!format!("{overrides:?}").contains("ALLOWED"));
        assert!(!format!("{overrides:?}").contains("CODEX_SECRET"));
        assert!(!format!("{overrides:?}").contains("OSC7577_TOKEN"));
        assert!(!format!("{overrides:?}").contains("PROGRAM_RESUME_TOKEN"));
    }

    #[test]
    fn debug_output_redacts_keys_and_values() {
        let env = BTreeMap::from([(
            OsString::from("SUPER_SECRET_KEY"),
            OsString::from("super_secret_value"),
        )]);
        let mut overrides = LaunchEnvironmentOverrides::default();
        overrides
            .record_before_set_var_with(OsStr::new("SUPER_SECRET_KEY"), |k| env.get(k).cloned());
        overrides
            .record_before_set_var_with(OsStr::new("ABSENT_SECRET_KEY"), |k| env.get(k).cloned());

        let debug_str = format!("{overrides:?}");
        assert!(debug_str.contains("overrides_count: 2"));
        assert!(!debug_str.contains("SUPER_SECRET_KEY"));
        assert!(!debug_str.contains("super_secret_value"));
        assert!(!debug_str.contains("ABSENT_SECRET_KEY"));
    }
}
