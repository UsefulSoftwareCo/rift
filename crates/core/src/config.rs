use crate::{Error, Result};
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub(crate) struct Config {
    postcreate: Vec<Postcreate>,
    leave_out: Vec<PathBuf>,
}

impl Config {
    pub(crate) fn load(workspace: &Path) -> Result<Self> {
        let path = workspace.join(".rift.toml");
        if !path.exists() {
            return Ok(Self::default());
        }
        parse(&path, &fs::read_to_string(&path)?)
    }

    pub(crate) fn postcreate(&self) -> &[Postcreate] {
        &self.postcreate
    }

    /// Tracked directories that a task starts without.
    pub(crate) fn leave_out(&self) -> &[PathBuf] {
        &self.leave_out
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Postcreate {
    run: String,
}

impl Postcreate {
    pub(crate) fn run(&self) -> &str {
        &self.run
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    version: u32,
    #[serde(default)]
    hooks: RawHooks,
    #[serde(default)]
    tasks: RawTasks,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTasks {
    #[serde(default)]
    leave_out: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHooks {
    #[serde(default)]
    postcreate: Vec<RawPostcreate>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPostcreate {
    run: String,
}

fn parse(path: &Path, contents: &str) -> Result<Config> {
    let raw = toml::from_str::<RawConfig>(contents)
        .map_err(|error| invalid_config(path, error.to_string()))?;
    if raw.version != 1 {
        return Err(invalid_config(
            path,
            format!("unsupported config version {}", raw.version),
        ));
    }
    let leave_out = raw
        .tasks
        .leave_out
        .iter()
        .map(|directory| leave_out(path, directory))
        .collect::<Result<_>>()?;
    raw.hooks
        .postcreate
        .into_iter()
        .map(|step| {
            let run = step.run.trim().to_owned();
            if run.is_empty() {
                Err(invalid_config(path, "postcreate run cannot be empty"))
            } else {
                Ok(Postcreate { run })
            }
        })
        .collect::<Result<Vec<_>>>()
        .map(|postcreate| Config {
            postcreate,
            leave_out,
        })
}

/// It becomes a pattern of Git's sparse checkout, in which some characters have
/// a meaning.
fn leave_out(path: &Path, directory: &str) -> Result<PathBuf> {
    let plain = |part: &str| {
        !["", ".", "..", ".git"].contains(&part)
            && part
                .chars()
                .all(|c| c.is_alphanumeric() || "._-@+".contains(c))
    };
    if !directory.split('/').all(plain) {
        return Err(invalid_config(
            path,
            format!("cannot leave out `{directory}`: name a directory like `docs/old`"),
        ));
    }
    Ok(directory.into())
}

fn invalid_config(path: &Path, message: impl Into<String>) -> Error {
    Error::InvalidConfig {
        path: PathBuf::from(path),
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ordered_postcreate_steps() {
        let config = parse(
            Path::new(".rift.toml"),
            r#"
version = 1

[[hooks.postcreate]]
run = "echo one"

[[hooks.postcreate]]
run = "echo two"
"#,
        )
        .unwrap();

        assert_eq!(
            config
                .postcreate()
                .iter()
                .map(Postcreate::run)
                .collect::<Vec<_>>(),
            vec!["echo one", "echo two"]
        );
    }

    #[test]
    fn leaves_out_plain_directories_only() {
        let with = |directory: &str| {
            let text = format!("version = 1\n[tasks]\nleave_out = [{directory:?}]\n");
            parse(Path::new(".rift.toml"), &text)
        };
        assert_eq!(
            with("docs/.old").unwrap().leave_out(),
            [PathBuf::from("docs/.old")]
        );
        for wrong in [
            "", "/a", "a/", "../a", "a/./b", ".git", "a*", "!a", "a\nb", "a b",
        ] {
            assert!(
                matches!(with(wrong), Err(Error::InvalidConfig { .. })),
                "{wrong:?}"
            );
        }
    }

    #[test]
    fn rejects_empty_steps() {
        assert!(matches!(
            parse(
                Path::new(".rift.toml"),
                r#"
version = 1

[[hooks.postcreate]]
run = " "
"#,
            ),
            Err(Error::InvalidConfig { .. })
        ));
    }

    #[test]
    fn rejects_unknown_fields() {
        assert!(matches!(
            parse(
                Path::new(".rift.toml"),
                r#"
version = 1

[[hooks.postcreate]]
run = "echo ok"
shell = "sh"
"#,
            ),
            Err(Error::InvalidConfig { .. })
        ));
    }
}
