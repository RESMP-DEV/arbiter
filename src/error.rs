#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Usage(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Timeout(String),
    #[error("{0}")]
    NotOwner(String),
    #[error("{0}")]
    Superseded(String),
    #[error("{0}")]
    WaiterPrecedence(String),
    #[error("{0}")]
    Yielded(String),
    #[error("{0}")]
    Failed(String),
    #[error("{0}")]
    Env(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Db(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("{context}: {source}")]
    Config {
        context: String,
        source: toml::de::Error,
    },
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn exit_code(&self) -> i32 {
        match self {
            Error::Usage(_) => 2,
            Error::Conflict(_) => 3,
            Error::Superseded(_) => 3,
            Error::WaiterPrecedence(_) => 3,
            Error::Timeout(_) => 4,
            Error::NotOwner(_) | Error::Yielded(_) | Error::Failed(_) => 5,
            Error::Env(_) | Error::Config { .. } => 6,
            Error::Io(_) | Error::Db(_) | Error::Json(_) => 1,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Error::Usage(_) => "usage",
            Error::Conflict(_) => "conflict",
            Error::Timeout(_) => "timeout",
            Error::NotOwner(_) => "not_owner",
            Error::Superseded(_) => "superseded",
            Error::WaiterPrecedence(_) => "waiter_precedence",
            Error::Yielded(_) => "yielded",
            Error::Failed(_) => "failed",
            Error::Env(_) => "environment",
            Error::Config { .. } => "config",
            Error::Io(_) => "io",
            Error::Db(_) => "database",
            Error::Json(_) => "json",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_error() -> Error {
        let source = toml::from_str::<toml::Value>("this is not toml").unwrap_err();
        Error::Config {
            context: "loading config.toml".to_string(),
            source,
        }
    }

    #[test]
    fn exit_code_covers_every_variant() {
        let cases = vec![
            (Error::Usage("bad flag".to_string()), 2),
            (Error::Conflict("held by another agent".to_string()), 3),
            (Error::Superseded("older waiter".to_string()), 3),
            (Error::WaiterPrecedence("newer waiter".to_string()), 3),
            (Error::Timeout("deadline elapsed".to_string()), 4),
            (Error::NotOwner("not the owner".to_string()), 5),
            (Error::Yielded("yielded to another waiter".to_string()), 5),
            (Error::Failed("command failed".to_string()), 5),
            (Error::Env("ARBITER_AGENT is invalid".to_string()), 6),
            (config_error(), 6),
            (
                Error::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "missing lease file",
                )),
                1,
            ),
            (Error::Db(rusqlite::Error::InvalidQuery), 1),
            (
                Error::Json(serde_json::from_str::<serde_json::Value>("not json").unwrap_err()),
                1,
            ),
        ];

        for (error, expected) in cases {
            assert_eq!(error.exit_code(), expected, "{error}");
        }
    }

    #[test]
    fn display_covers_every_variant() {
        assert_eq!(Error::Usage("bad flag".to_string()).to_string(), "bad flag");
        assert_eq!(
            Error::Conflict("held by another agent".to_string()).to_string(),
            "held by another agent"
        );
        assert_eq!(
            Error::Superseded("older waiter".to_string()).to_string(),
            "older waiter"
        );
        assert_eq!(
            Error::WaiterPrecedence("newer waiter".to_string()).to_string(),
            "newer waiter"
        );
        assert_eq!(
            Error::Timeout("deadline elapsed".to_string()).to_string(),
            "deadline elapsed"
        );
        assert_eq!(
            Error::NotOwner("not the owner".to_string()).to_string(),
            "not the owner"
        );
        assert_eq!(
            Error::Yielded("yielded to another waiter".to_string()).to_string(),
            "yielded to another waiter"
        );
        assert_eq!(
            Error::Failed("command failed".to_string()).to_string(),
            "command failed"
        );
        assert_eq!(
            Error::Env("ARBITER_AGENT is invalid".to_string()).to_string(),
            "ARBITER_AGENT is invalid"
        );

        let io_source = std::io::Error::new(std::io::ErrorKind::NotFound, "missing lease file");
        let io_expected = io_source.to_string();
        assert_eq!(Error::Io(io_source).to_string(), io_expected);

        let db_source = rusqlite::Error::InvalidQuery;
        let db_expected = db_source.to_string();
        assert_eq!(Error::Db(db_source).to_string(), db_expected);

        let json_source = serde_json::from_str::<serde_json::Value>("not json").unwrap_err();
        let json_expected = json_source.to_string();
        assert_eq!(Error::Json(json_source).to_string(), json_expected);

        let source = toml::from_str::<toml::Value>("this is not toml").unwrap_err();
        let config_expected = format!("loading config.toml: {source}");
        let config = Error::Config {
            context: "loading config.toml".to_string(),
            source,
        };
        assert_eq!(config.to_string(), config_expected);
    }
}
