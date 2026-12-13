use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(untagged)]
pub enum CommandSpec {
    Shell(String),
    Exec(ExecCommand),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(try_from = "ExecCommandWire")]
pub struct ExecCommand {
    executable: String,
    args: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecCommandWire {
    executable: String,
    #[serde(default)]
    args: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    #[error("command.executable must be nonempty and contain no NUL bytes")]
    Executable,
    #[error(
        "command.args[{index}] contains a NUL byte; arguments must be process-compatible strings"
    )]
    Argument { index: usize },
}

impl TryFrom<ExecCommandWire> for ExecCommand {
    type Error = CommandError;

    fn try_from(value: ExecCommandWire) -> Result<Self, Self::Error> {
        if value.executable.is_empty() || value.executable.contains('\0') {
            return Err(CommandError::Executable);
        }
        if let Some(index) = value.args.iter().position(|arg| arg.contains('\0')) {
            return Err(CommandError::Argument { index });
        }
        Ok(Self {
            executable: value.executable,
            args: value.args,
        })
    }
}

impl ExecCommand {
    pub fn executable(&self) -> &str {
        &self.executable
    }
    pub fn args(&self) -> &[String] {
        &self.args
    }
}

impl<'de> Deserialize<'de> for CommandSpec {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = CommandSpec;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a shell string or an object with executable and args")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(CommandSpec::Shell(value.to_owned()))
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                map: M,
            ) -> Result<Self::Value, M::Error> {
                ExecCommand::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(CommandSpec::Exec)
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

impl Default for CommandSpec {
    fn default() -> Self {
        Self::Shell(String::new())
    }
}

impl From<String> for CommandSpec {
    fn from(value: String) -> Self {
        Self::Shell(value)
    }
}

impl From<&str> for CommandSpec {
    fn from(value: &str) -> Self {
        Self::Shell(value.to_owned())
    }
}

impl CommandSpec {
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Shell(value) if value.is_empty())
    }
}

impl fmt::Display for CommandSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Shell(script) => f.write_str(script),
            Self::Exec(command) => {
                write!(f, "{:?}", command.executable)?;
                for arg in &command.args {
                    write!(f, " {arg:?}")?;
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::command::CommandSpec;
    use serde_json::json;

    #[test]
    fn shell_and_exec_commands_round_trip_without_changing_argument_boundaries() {
        for value in [
            json!("echo '{}'"),
            json!({"executable":"printf", "args":["%s", "", "a b", "$(touch unwanted)", "--flag"]}),
        ] {
            let command: CommandSpec = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(command).unwrap(), value);
        }
        let command: CommandSpec = serde_json::from_value(json!({"executable":"true"})).unwrap();
        assert_eq!(
            serde_json::to_value(command).unwrap(),
            json!({"executable":"true","args":[]})
        );
    }

    #[test]
    fn malformed_exec_commands_name_the_invalid_field() {
        for (value, diagnostic) in [
            (json!({"executable":""}), "command.executable"),
            (json!({"executable":"tool\u{0}"}), "command.executable"),
            (
                json!({"executable":"tool", "args":["a\u{0}"]}),
                "command.args[0]",
            ),
            (json!({"executable":"tool", "argz":[]}), "unknown field"),
            (json!({"executable":"tool", "args":[1]}), "string"),
        ] {
            let error = serde_json::from_value::<CommandSpec>(value).unwrap_err();
            assert!(error.to_string().contains(diagnostic), "{error}");
        }
    }
}
