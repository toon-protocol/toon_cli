//! Where the agent node on this machine lives.

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;

use crate::outcome::{Error, ErrorCode};

/// The agent node's home directory: `~/.toon/agent-node`.
///
/// `toon-client` keeps its own files directly under `~/.toon`, so the agent node gets
/// a directory of its own beside them.
pub fn resolve() -> Result<PathBuf, Error> {
    user().map(|home| home.join(".toon").join("agent-node"))
}

/// The user's home directory: `$HOME`, when it names one. A relative `HOME`
/// (a quoted `~`, a stray `home`) names a different directory from every
/// working directory, so the node it finds — or the wallet `init` writes —
/// would move with the caller's cwd. It is no home at all, like an unset one.
pub fn user() -> Result<PathBuf, Error> {
    match absolute(env::var_os("HOME")) {
        Some(home) => Ok(home),
        None => Err(Error {
            nothing_sent: false,
            unanswered: None,
            code: ErrorCode::HomeUnresolved,
            message: "HOME is not set, is empty, or is not an absolute path, so there is \
                      nowhere to look for an agent node."
                .into(),
        }),
    }
}

fn absolute(home: Option<OsString>) -> Option<PathBuf> {
    home.map(PathBuf::from).filter(|home| home.is_absolute())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_absolute_home_is_a_home() {
        assert_eq!(
            absolute(Some("/home/agent".into())),
            Some(PathBuf::from("/home/agent"))
        );
        assert_eq!(absolute(Some("/".into())), Some(PathBuf::from("/")));
        for home in [
            None,
            Some("".into()),
            Some("~".into()),
            Some("home/agent".into()),
            Some("   ".into()),
        ] {
            assert_eq!(absolute(home), None);
        }
    }
}
