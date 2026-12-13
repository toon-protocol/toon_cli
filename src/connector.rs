//! The embedded connector (ADR 0001): this binary is the connector.
//!
//! `toon connector <config>` is what the supervisor starts as a child process. It does
//! what the connector's own binary does and nothing more: `connector_cli::run` loads the
//! config, builds the runtime and merges the routers, and this serves them.
//!
//! The child speaks to its supervisor on two pipes. On standard output it writes one
//! line, a [`Startup`]. Standard input carries nothing; it is how the child learns the
//! supervisor is gone, because the pipe closes when the supervisor exits, however it
//! exits. Logs go to standard error.

use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{self, ExitCode};
use std::thread;

use serde_json::{json, Value};

/// The name of the command that serves a connector, as the supervisor spells it.
pub const COMMAND: &str = "connector";

/// The connector revision this binary embeds: the `rev` in `Cargo.toml`, read by
/// `build.rs`.
pub const REVISION: &str = env!("TOON_CONNECTOR_REVISION");

/// The one thing a starting connector tells its supervisor.
pub enum Startup {
    /// The socket is bound, at this address.
    Listening(String),
    /// The connector refused to start, and why.
    Refused(String),
}

impl Startup {
    fn line(&self) -> Value {
        match self {
            Startup::Listening(address) => json!({ "listening": address }),
            Startup::Refused(why) => json!({ "refused": why }),
        }
    }

    /// What the connector said, or `None` if it died without saying anything. A line
    /// that says both, or names no socket it could be listening on, or refuses without
    /// a reason, said nothing the supervisor can act on: it is read as a connector
    /// that died without saying why, so the supervisor reports the log instead of
    /// recording an empty address as started.
    pub fn heard(line: &str) -> Option<Self> {
        let said: Value = serde_json::from_str(line).ok()?;
        match (said["listening"].as_str(), said["refused"].as_str()) {
            (Some(address), None)
                if address
                    .parse::<std::net::SocketAddr>()
                    .is_ok_and(|socket| socket.port() != 0) =>
            {
                Some(Startup::Listening(address.to_string()))
            }
            (None, Some(why)) if !why.trim().is_empty() => {
                Some(Startup::Refused(why.to_string()))
            }
            _ => None,
        }
    }
}

/// Serve the connector `config` describes until the supervisor is gone.
pub fn serve(config: &Path) -> ExitCode {
    exit_when_the_supervisor_is_gone();
    tracing_subscriber::fmt()
        .json()
        .with_writer(io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    match run(config) {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            tell_supervisor(Startup::Refused(why));
            ExitCode::FAILURE
        }
    }
}

fn run(config: &Path) -> Result<(), String> {
    let config = config
        .to_str()
        .ok_or_else(|| format!("the config path is not UTF-8: {}", config.display()))?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("the async runtime did not start: {error}"))?;

    runtime.block_on(async {
        // `connector_cli::run` takes a process's arguments: the program name, then the
        // config file.
        let connector = match connector_cli::run(&["toon connector", config]).await {
            Ok(connector_cli::Command::Serve(connector)) => connector,
            Ok(connector_cli::Command::Finished { .. }) => {
                return Err(format!(
                    "{config} names a connector verb, not a config file"
                ))
            }
            Err(error) => return Err(error.to_string()),
        };
        let server = axum::Server::try_bind(&connector.client_edge_addr)
            .map_err(|error| format!("{} could not be bound: {error}", connector.client_edge_addr))?
            .serve(connector.router.into_make_service());

        tracing::info!(addr = %server.local_addr(), "connector listening");
        tell_supervisor(Startup::Listening(server.local_addr().to_string()));

        server.await.map_err(|error| error.to_string())
    })
}

fn tell_supervisor(startup: Startup) {
    // A supervisor that is no longer reading is one this process is about to follow.
    let _ = writeln!(io::stdout().lock(), "{}", startup.line());
}

/// A connector must not outlive its supervisor. Nothing is ever written to standard
/// input, so a read returns only when the supervisor's end of the pipe has closed.
fn exit_when_the_supervisor_is_gone() {
    thread::spawn(|| {
        let mut ignored = [0u8; 64];
        let mut stdin = io::stdin().lock();
        while matches!(stdin.read(&mut ignored), Ok(read) if read > 0) {}
        process::exit(0);
    });
}

#[cfg(test)]
mod tests {
    use super::Startup;

    #[test]
    fn a_startup_line_says_one_thing_the_supervisor_can_act_on() {
        assert!(matches!(
            Startup::heard(r#"{"listening":"127.0.0.1:3200"}"#),
            Some(Startup::Listening(address)) if address == "127.0.0.1:3200"
        ));
        assert!(matches!(
            Startup::heard(r#"{"listening":"[::1]:3200"}"#),
            Some(Startup::Listening(_))
        ));
        assert!(matches!(
            Startup::heard(r#"{"refused":"bad config"}"#),
            Some(Startup::Refused(why)) if why == "bad config"
        ));
        for line in [
            r#"{"listening":""}"#,
            r#"{"listening":"  "}"#,
            r#"{"listening":"not-an-address"}"#,
            r#"{"listening":"127.0.0.1:0"}"#,
            r#"{"listening":"127.0.0.1:3200","refused":"bad config"}"#,
            r#"{"refused":""}"#,
            r#"{"refused":"  "}"#,
            "{}",
            "not json",
        ] {
            assert!(Startup::heard(line).is_none(), "{line}");
        }
    }
}
