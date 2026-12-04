//! The command-line test harness: the one seam the spec names.
//!
//! A test runs the built `toon` binary the way an operator does, against a home
//! directory of its own, and asserts on what the operator could observe: the output,
//! the exit code, and the files left under that home.

// `Machine::root` is held only to keep the temporary home alive, and
// `FakeRemoteRelay::refused_feeds` is a helper no test reads yet.
#![allow(dead_code)]

pub mod anvil_chain;
pub mod fake_chain;
pub mod fake_directory;
pub mod fake_faucet;
pub mod fake_provider;
pub mod fake_remote_relay;
pub mod fake_solana;
pub mod local_chain;
pub mod spy;
pub mod unpeerable;

use std::collections::hash_map::RandomState;
use std::fs::{self, File};
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader};
use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

/// How long a foreground `toon` gets to print a line or to exit. A connector binds to
/// its chain before it listens, so this is generous.
const TIMEOUT: Duration = Duration::from_secs(60);

/// The sealing key the connector at `url` answers with for its identity, as it gives it.
pub fn seal_key(url: &str) -> String {
    let identity: Value = reqwest::blocking::get(format!("{url}/identity"))
        .and_then(|response| response.json())
        .expect("the connector's identity");
    identity["publicKey"]
        .as_str()
        .expect("a publicKey")
        .to_owned()
}

/// Tags that carry `bytes` bytes of a file as base64 in one tag, a third longer than the
/// file, as an app that takes a file in parts is sent one; and the file in `machine`'s home
/// that holds them, for `--tags-file`.
pub fn chunk_tags_file(machine: &Machine, bytes: usize) -> (PathBuf, Value) {
    let chunk = "QUJD".repeat(bytes.div_ceil(3));
    let tags = serde_json::json!([["i", chunk, "blob"], ["param", "chunkIndex", "0"]]);
    let file = machine.home().join("tags.json");
    std::fs::write(&file, tags.to_string()).expect("the tags file");
    (file, tags)
}

/// A `connector_seal_key` that is 65 bytes beginning `04`, so it is read as a key, and is
/// no point on the curve, so nothing can be sealed to it.
pub const UNSEALABLE_KEY: &str =
    "04abababababababababababababababababababababababababababababababab\
                                  abababababababababababababababababababababababababababababababab";

/// What the fake relay, like the relay's image, answers a packet whose body is no JSON:
/// a `send` carries no event, so a test that sends one to a relay sees this when the
/// packet arrived.
pub const NOT_A_WRITE: &str = r#"{"error":"Invalid request body"}"#;

/// The EIP-155 chain id of every chain the tests run: `FakeChain`'s and `anvil`'s.
pub const TEST_CHAIN_ID: u64 = 31_337;

/// The wallet passphrase the tests use.
pub const PASSPHRASE: &str = "correct horse battery staple";

/// The fake relay of `examples/fake_relay.rs`, which cargo builds for the tests.
///
/// Where Cargo puts it depends on its version and on whether the build directory is apart
/// from the target directory, so look at every level above the test binary for each form
/// Cargo uses, and take the newest:
/// - `<profile>/examples/fake_relay`, the copy Cargo hands out;
/// - `<profile>/examples/fake_relay-<hash>`, the build's own before Rust 1.100;
/// - `<profile>/build/<crate>/<hash>/out/fake_relay`, the build's own since Rust 1.100;
/// - `examples/fake_relay` beside the `toon` Cargo builds for the tests.
pub fn fake_relay() -> PathBuf {
    let tests = std::env::current_exe().expect("the test binary's path");
    let entries = |dir: &Path| {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect::<Vec<_>>()
    };
    let mut candidates = vec![Path::new(env!("CARGO_BIN_EXE_toon"))
        .parent()
        .expect("target/<profile>/toon")
        .join("examples")
        .join("fake_relay")];
    for dir in tests.ancestors().skip(1) {
        let examples = dir.join("examples");
        candidates.push(examples.join("fake_relay"));
        candidates.extend(entries(&examples).into_iter().filter(|path| {
            path.extension().is_none()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("fake_relay-"))
        }));
        if dir.parent().and_then(Path::file_name) == Some("build".as_ref()) {
            candidates.extend(
                entries(dir)
                    .into_iter()
                    .map(|unit| unit.join("out").join("fake_relay")),
            );
        }
    }
    candidates
        .into_iter()
        .filter_map(|path| {
            Some((
                path.metadata()
                    .ok()
                    .filter(|m| m.is_file())?
                    .modified()
                    .ok()?,
                path,
            ))
        })
        .max()
        .map(|(_, path)| path)
        .unwrap_or_else(|| panic!("examples/fake_relay is not built near {}", tests.display()))
}

/// The ports a machine's connector is given: below the ones `toon` picks by itself
/// (`src/ports.rs`) and, unless the system was told otherwise, below the ones the system
/// hands out by itself. So nothing takes one except by its number.
const CONNECTOR_PORTS: Range<u16> = 1_024..10_000;

/// A loopback TCP port that is one machine's alone, for its connector to listen on.
///
/// `toon init` writes the connector's port down and `toon up` binds it later. Left to pick
/// for itself, `init` takes a port that is free at that moment, and between the two another
/// test's `init` can take the same one: one of the two connectors then refuses to start,
/// and its test sees an agent node that is not running. A test knows no better moment, but
/// it can hold a claim for as long as it runs. The claim is the UDP port of the same
/// number: binding it takes nothing from the TCP port, and no two tests can hold it at
/// once, in this process or in another.
struct ConnectorPort {
    port: u16,
    _claim: UdpSocket,
}

impl ConnectorPort {
    fn claim() -> Self {
        let ports = u64::from(CONNECTOR_PORTS.end - CONNECTOR_PORTS.start);
        for _ in 0..10_000 {
            let random = RandomState::new().build_hasher().finish();
            let port = CONNECTOR_PORTS.start + (random % ports) as u16;
            let Ok(claim) = UdpSocket::bind((Ipv4Addr::LOCALHOST, port)) else {
                continue;
            };
            // Free of whatever is not a test of this crate, too.
            if TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok() {
                return Self {
                    port,
                    _claim: claim,
                };
            }
        }
        panic!("no port is free for a connector");
    }
}

/// One operator's machine: an empty home directory that is deleted on drop.
pub struct Machine {
    root: TempDir,
    home: PathBuf,
    connector_port: ConnectorPort,
}

/// What one run of `toon` printed and how it exited.
#[derive(Debug)]
pub struct Run {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Machine {
    pub fn new() -> Self {
        let root = tempfile::tempdir().expect("create a temporary home directory");
        let home = root.path().to_path_buf();
        Self {
            root,
            home,
            connector_port: ConnectorPort::claim(),
        }
    }

    /// A machine whose home path is long enough that the agent node's control socket,
    /// `<home>/.toon/agent-node/supervisor.sock`, is well over the 107 bytes a Unix
    /// socket address holds.
    pub fn with_long_home() -> Self {
        let root = tempfile::tempdir().expect("create a temporary home directory");
        let mut home = root.path().to_path_buf();
        while home
            .join(".toon/agent-node/supervisor.sock")
            .as_os_str()
            .len()
            < 200
        {
            home.push("a-directory-with-a-rather-long-name");
        }
        std::fs::create_dir_all(&home).expect("create a home with a long path");
        Self {
            root,
            home,
            connector_port: ConnectorPort::claim(),
        }
    }

    /// The operator's home directory (`$HOME`).
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Where `toon` keeps this machine's agent node.
    pub fn agent_node_home(&self) -> PathBuf {
        self.home().join(".toon").join("agent-node")
    }

    /// The events of `kinds` that the agent node's own relay holds, read from its data
    /// directory: the relay serves a gift wrap only to the key it is addressed to, so a
    /// reader that authenticates as no one cannot ask for them.
    pub fn stored_events(&self, kinds: &[u64]) -> Vec<serde_json::Value> {
        std::fs::read_to_string(self.agent_node_home().join("apps/relay/data/events.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|event| kinds.iter().any(|kind| event["kind"] == *kind))
            .collect()
    }

    /// The address segment of the TOON app `name`, as the agent node's state holds it.
    pub fn segment(&self, name: &str) -> String {
        let state: Value = serde_json::from_slice(
            &std::fs::read(self.agent_node_home().join("state.json")).unwrap(),
        )
        .unwrap();
        state["toon_apps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|app| app["name"] == name)
            .and_then(|app| app["segment"].as_str())
            .unwrap_or_else(|| panic!("no TOON app {name}"))
            .to_owned()
    }

    /// The address of the first TOON app's relay: `g.toon.<segment>.relay`.
    pub fn relay_prefix(&self) -> String {
        format!("g.toon.{}.relay", self.segment("relay"))
    }

    /// The address of the relay's free ephemeral write.
    pub fn ephemeral_prefix(&self) -> String {
        format!("{}.ephemeral", self.relay_prefix())
    }

    /// Run `toon` with `args`.
    pub fn toon(&self, args: &[&str]) -> Run {
        self.toon_with(args, |_| {})
    }

    /// Run `toon` with `args`, after `configure` has adjusted the command.
    ///
    /// The environment is empty apart from `HOME`, so nothing leaks in from the
    /// machine the tests run on. Standard input is closed: a command that prompts
    /// fails here instead of hanging.
    pub fn toon_with(&self, args: &[&str], configure: impl FnOnce(&mut Command)) -> Run {
        let mut command = self.command(args);
        configure(&mut command);
        let output = command.output().expect("run the toon binary");
        Run {
            exit_code: output
                .status
                .code()
                .expect("toon exited without being killed by a signal"),
            stdout: String::from_utf8(output.stdout).expect("stdout is UTF-8"),
            stderr: String::from_utf8(output.stderr).expect("stderr is UTF-8"),
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_toon"));
        command
            .args(args)
            .env_clear()
            .env("HOME", self.home())
            // Apps run as local processes of the fake relay, never as containers.
            .env("TOON_APP_COMMAND", fake_relay())
            // The overlay is the loopback stand-in, never the Anyone daemon.
            .env("TOON_OVERLAY", "loopback")
            .current_dir(self.home())
            .stdin(Stdio::null());
        command
    }

    /// Where this machine's first connector listens: a loopback port that is this
    /// machine's alone, which `init_with` and `init_on` give `toon init` as `--listen`.
    fn listen(&self) -> String {
        format!("127.0.0.1:{}", self.connector_port.port)
    }

    /// Run `toon init --json` with `args` after it, and the passphrase every test uses.
    /// The connector listens on this machine's own port unless `args` say where, and a chain
    /// a test names with `--evm-rpc-url` is one of the tests' own, whose chain id is
    /// `TEST_CHAIN_ID`, unless `args` say otherwise.
    pub fn init_with(&self, args: &[&str]) -> Run {
        let listen = self.listen();
        let chain_id = TEST_CHAIN_ID.to_string();
        let mut all = vec!["init", "--json", "--accept-anyone-terms"];
        if !args.contains(&"--listen") {
            all.extend_from_slice(&["--listen", &listen]);
        }
        if args.contains(&"--evm-rpc-url") && !args.contains(&"--evm-chain-id") {
            all.extend_from_slice(&["--evm-chain-id", &chain_id]);
        }
        all.extend_from_slice(args);
        self.toon_with(&all, |command| {
            command.env("TOON_PASSPHRASE", PASSPHRASE);
        })
    }

    /// Run `toon init` for an agent node that settles on `chain`, with the passphrase
    /// every test uses.
    pub fn init_on(&self, chain: &fake_chain::FakeChain) -> Run {
        self.init_with(&[
            "--evm-rpc-url",
            &chain.rpc_url(),
            "--evm-token",
            fake_chain::TOKEN,
            "--evm-decimals",
            &fake_chain::TOKEN_DECIMALS.to_string(),
            "--evm-asset-name",
            "USDC",
            "--evm-asset-version",
            "2",
            "--evm-transfer-method",
            "permit2",
        ])
    }

    /// Like `init_on`, for a connector that is reached on clearnet: a connector peers over
    /// plain HTTP at the address it listens on, which a hidden service does not.
    pub fn init_on_clearnet(&self, chain: &fake_chain::FakeChain) -> Run {
        self.init_with(&[
            "--clearnet",
            "toon.example.com",
            "--evm-rpc-url",
            &chain.rpc_url(),
            "--evm-token",
            fake_chain::TOKEN,
            "--evm-decimals",
            &fake_chain::TOKEN_DECIMALS.to_string(),
            "--evm-asset-name",
            "USDC",
            "--evm-asset-version",
            "2",
            "--evm-transfer-method",
            "permit2",
        ])
    }

    /// Like `init_on`, on the local chain `anvil`: its token moves by ERC-3009, as the
    /// profile's does. The chain and the connectors share one machine, so a connector
    /// that peers needs `plaintext_peers`.
    pub fn init_on_anvil(&self, chain: &anvil_chain::AnvilChain, plaintext_peers: bool) -> Run {
        let decimals = anvil_chain::TOKEN_DECIMALS.to_string();
        let rpc_url = chain.rpc_url();
        let token = chain.token();
        let mut args = vec![
            "--clearnet",
            "toon.example.com",
            "--evm-rpc-url",
            &rpc_url,
            "--evm-token",
            &token,
            "--evm-decimals",
            &decimals,
        ];
        if plaintext_peers {
            args.push("--allow-plaintext-peers");
        }
        self.init_with(&args)
    }

    /// Run `toon init` for an agent node that settles in USDC on a local chain, paying
    /// into a channel with ERC-3009 as on Base.
    pub fn init_on_local(&self, chain: &local_chain::LocalChain) -> Run {
        let decimals = local_chain::TOKEN_DECIMALS.to_string();
        let token = chain.token();
        self.init_with(&[
            "--clearnet",
            "toon.example.com",
            "--evm-rpc-url",
            chain.rpc_url(),
            "--evm-token",
            &token,
            "--evm-decimals",
            &decimals,
        ])
    }

    /// Write `contents` to `name` in the agent node's home, and return its path.
    pub fn write_agent_node_file(&self, name: &str, contents: impl AsRef<[u8]>) -> PathBuf {
        let path = self.agent_node_home().join(name);
        fs::create_dir_all(self.agent_node_home()).expect("create the agent node's home");
        fs::write(&path, contents).expect("write a file in the agent node's home");
        path
    }

    /// Start `toon` with `args` and leave it running, for a command that stays in the
    /// foreground. It is killed when the returned value is dropped.
    pub fn start(&self, args: &[&str]) -> Foreground {
        self.start_with(args, |_| {})
    }

    /// Like `start`, after `configure` has adjusted the command.
    pub fn start_with(&self, args: &[&str], configure: impl FnOnce(&mut Command)) -> Foreground {
        let stderr = self.home().join("toon.stderr");
        let mut command = self.command(args);
        configure(&mut command);
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(File::create(&stderr).expect("create a file for stderr"))
            .spawn()
            .expect("start the toon binary");
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        let (sender, lines) = mpsc::channel();
        // Read on a thread of its own, so a `toon` that prints nothing fails the test
        // instead of hanging it.
        thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Foreground {
            child,
            lines,
            stderr,
        }
    }
}

/// A `toon` that was started and left running.
pub struct Foreground {
    child: Child,
    lines: Receiver<String>,
    stderr: PathBuf,
}

impl Foreground {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The next line of standard output as the one JSON document `--json` promises,
    /// which a foreground command prints once what it runs is up.
    pub fn report(&self) -> Value {
        let line = self.line();
        serde_json::from_str(&line)
            .unwrap_or_else(|error| panic!("the report is not a JSON document ({error}):\n{line}"))
    }

    /// The next line of standard output, for a command that prints text.
    pub fn line(&self) -> String {
        self.lines
            .recv_timeout(TIMEOUT)
            .unwrap_or_else(|_| panic!("toon printed nothing; stderr:\n{}", self.stderr()))
    }

    /// The next line of standard output, if one comes within `wait`.
    pub fn try_line(&self, wait: Duration) -> Option<String> {
        self.lines.recv_timeout(wait).ok()
    }

    /// Wait for it to exit by itself, and return its exit code.
    pub fn exit_code(&mut self) -> i32 {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().expect("wait for toon") {
                return status
                    .code()
                    .expect("toon exited without being killed by a signal");
            }
            assert!(Instant::now() < deadline, "toon is still running");
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// What it has written to standard error so far.
    pub fn stderr(&self) -> String {
        fs::read_to_string(&self.stderr).expect("read stderr")
    }

    /// Kill it the way a crash or `kill -9` would: with no chance to clean up.
    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Foreground {
    fn drop(&mut self) {
        self.kill();
    }
}

impl Run {
    /// Standard output as the one JSON document `--json` promises.
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|error| {
            panic!(
                "stdout is not one JSON document ({error}):\n{}",
                self.stdout
            )
        })
    }
}
