//! Run-time variables: `--set NAME=VALUE`, and `RUNWAY_SET_<NAME>` from the
//! environment, for runs configured by a container's environment (a
//! Kubernetes Job's ConfigMap or Secret). `--set` wins over the environment.

use std::collections::BTreeMap;

/// The prefix of environment variables that set run-time variables.
pub const ENV_PREFIX: &str = "RUNWAY_SET_";

/// Parses one `--set`.
pub fn parse(text: &str) -> Result<(String, String), String> {
    text.split_once('=')
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .ok_or_else(|| format!("expected NAME=VALUE, got `{text}`"))
}

/// The variables for a run: the environment's, then `--set`'s over them.
pub fn collect(set: &[(String, String)]) -> BTreeMap<String, String> {
    merge(
        std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))),
        set,
    )
}

fn merge(
    env: impl IntoIterator<Item = (String, String)>,
    set: &[(String, String)],
) -> BTreeMap<String, String> {
    let mut vars: BTreeMap<String, String> = env
        .into_iter()
        .filter_map(|(key, value)| {
            let name = key.strip_prefix(ENV_PREFIX)?;
            (!name.is_empty()).then(|| (name.to_string(), value))
        })
        .collect();
    vars.extend(set.iter().cloned());
    vars
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_wins_over_the_environment() {
        let env = [
            ("RUNWAY_SET_app_role", "web"),
            ("RUNWAY_SET_label", "from env"),
            ("RUNWAY_SET_", "ignored"),
            ("DATABASE_URL", "ignored"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()));
        let vars = merge(env, &[("label".into(), "from --set".into())]);
        assert_eq!(
            vars.into_iter().collect::<Vec<_>>(),
            [
                ("app_role".to_string(), "web".to_string()),
                ("label".to_string(), "from --set".to_string()),
            ]
        );
    }

    #[test]
    fn parses_name_value() {
        assert_eq!(parse("a=b=c"), Ok(("a".into(), "b=c".into())));
        assert!(parse("a").is_err());
    }
}
