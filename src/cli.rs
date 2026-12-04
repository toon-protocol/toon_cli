//! The command surface.

use std::path::PathBuf;

use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};

use crate::node::{Expiry, Options, Reach};
use crate::outcome::Exit;
use crate::profile::Profile;
use crate::relay;
use crate::spending;

/// What `--version` prints after the name: this release, the connector it embeds and the
/// relay image it runs.
const VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (connector ",
    env!("TOON_CONNECTOR_REVISION"),
    ", relay ",
    env!("TOON_RELAY_IMAGE"),
    ")"
);

#[derive(Debug, Parser)]
#[command(
    name = "toon",
    version = VERSION,
    about = "Runs and manages an agent node",
    // `--help` is the one way to ask for help, so that `help` is not a command that
    // would have to accept `--json` like every other.
    disable_help_subcommand = true
)]
pub struct Cli {
    /// Print one JSON document instead of text
    #[arg(long, global = true)]
    pub json: bool,

    /// The TOON app a command that talks to a connector is about: the first one if omitted.
    /// For `create`, the TOON app the new one is created from
    #[arg(long = "app", id = "toon_app", value_name = "TOON_APP", global = true)]
    pub app: Option<String>,

    /// Run with an agent key and no home: the key file `toon agent-key create` wrote. Also
    /// read from `TOON_AGENT_KEY`. `toon` then never looks for a home or a keystore, and a
    /// command that needs one answers `needs_home`
    #[arg(long = "agent-key", value_name = "FILE", global = true)]
    pub agent_key: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Show the agent node on this machine
    Status,
    /// Create the wallet and the first TOON app: the mnemonic is shown once
    Init(InitArgs),
    /// Manage the wallet
    Wallet {
        #[command(subcommand)]
        command: WalletCommand,
    },
    /// Send one packet to an address and say whether it was fulfilled or rejected
    Send(SendArgs),
    /// Send a packet to learn what a path costs: with no amount it pays nothing, and says
    /// what the path costs or, if a connector charges to forward, how much to carry past it
    Probe(ProbeArgs),
    /// Manage peerings: the connectors this one forwards packets to
    Peer {
        #[command(subcommand)]
        command: PeerCommand,
    },
    /// Print what a connector offers, free: its addresses, settlement terms and routes with their prices and the request each states
    Describe {
        /// The `/ilp` URL of the connector; this agent node's own connector if omitted
        url: Option<String>,
    },
    /// Join a network: peer toward its connector and read its relay
    Join(JoinArgs),
    /// Let this agent node be tipped, or stop: a route that is paid whatever arrives, and the
    /// event that names it
    Tip {
        #[command(subcommand)]
        command: TipCommand,
    },
    /// Make a TOON app's connector a zk edge, or stop: it takes packets paid from zk
    /// allowances, priced in MINA (ADR 0016)
    Zk {
        #[command(subcommand)]
        command: ZkCommand,
    },
    /// Show or change the spending limit
    Limit {
        #[command(subcommand)]
        command: LimitCommand,
    },
    /// Create and manage agent keys: operator write keys with a scope and a spending limit
    AgentKey {
        #[command(subcommand)]
        command: AgentKeyCommand,
    },
    /// Count, list or show the history of the packets the connector has carried, free: needs no passphrase
    Packet {
        #[command(subcommand)]
        command: PacketCommand,
    },
    /// Manage the connector's forwarding routes
    Route {
        #[command(subcommand)]
        command: RouteCommand,
    },
    /// Put an app behind the connector of a TOON app: this restarts that connector
    Add(AddArgs),
    /// Create a second TOON app: a new connector with its own keys, and an app behind it
    Create(CreateArgs),
    /// Stop and remove a TOON app, unless one of its channels still holds funds
    Destroy {
        /// The TOON app's name
        name: String,
    },
    /// Give an app that is added other variables, secrets or allowances, and keep the rest
    /// of it: this restarts the app and its connector
    Change(ChangeArgs),
    /// Take an app, and its route, away from its connector: this restarts that connector
    Remove {
        /// The app's name
        app: String,
        /// Go ahead although the connector restarts and drops packets in flight
        #[arg(long)]
        yes: bool,
    },
    /// Add a pending app, exactly as the agent key asked for it, with a file for each secret it
    /// names: this restarts the connector
    Approve {
        /// The pending app's name, as `toon status` shows it
        app: String,
        /// A file for the secret the app names as the variable NAME, as `toon add --secret`
        /// takes it; the approval gives exactly the secrets the app names; repeatable
        #[arg(long, value_name = "NAME=FILE")]
        secret: Vec<String>,
        /// A file for the secret the app names at PATH in the container, as
        /// `toon add --secret-file` takes it; repeatable
        #[arg(long, value_name = "PATH=FILE")]
        secret_file: Vec<String>,
    },
    /// Refuse a pending app: it is not added, and the agent key's `toon status` says so
    Refuse {
        /// The pending app's name, as `toon status` shows it
        app: String,
        /// Why, for the agent key to read
        #[arg(long)]
        reason: Option<String>,
    },
    /// Publish and read Nostr events under the agent identity
    Event {
        #[command(subcommand)]
        command: EventCommand,
    },
    /// Send private messages under the agent identity
    Message {
        #[command(subcommand)]
        command: MessageCommand,
    },
    /// Scaffold a draft NIP and publish it as an event under the agent identity
    Nip {
        #[command(subcommand)]
        command: NipCommand,
    },
    /// Publish and maintain a TOON Compute Deployment (kind 30437): an optional, public claim
    /// that one environment of a repository is served by a lease. It ties the agent identity
    /// to the workload id and so to its gateway name, and to the public URL if you give one
    Deployment {
        #[command(subcommand)]
        command: DeploymentCommand,
    },
    /// Rent TOON Compute: spawn a workload on a provider's Listing, read its status and end it.
    /// A lease is paid per Lease Interval and nothing is refunded, not even for the time left
    /// when you terminate it. Everything that controls a lease is its root secret, kept in a
    /// lease file (`leases/` in the home, or beside the agent key file): lose the file and you
    /// lose control of the lease
    Compute {
        #[command(subcommand)]
        command: ComputeCommand,
    },
    /// Manage the channels the connector pays and is paid on
    Channel {
        #[command(subcommand)]
        command: ChannelCommand,
    },
    /// Set the relay and what a write to it costs, or read what another relay charges
    Relay {
        #[command(subcommand)]
        command: RelayCommand,
    },
    /// Install, list or show the skills shipped in this binary
    Skill {
        #[command(subcommand)]
        command: SkillCommand,
    },
    /// Start the agent node as a `systemd --user` unit that outlives this session
    Up {
        /// Run the supervisor in this process instead of installing the unit
        #[arg(long)]
        foreground: bool,
    },
    /// Stop the agent node, and the unit that `up` installed
    Down,
    /// Show the log of an app, or of the connector of a TOON app
    ///
    /// An app's name shows what the app wrote to its standard output and standard error.
    /// A TOON app's name that is not an app's shows its connector's log. A name that is
    /// both, as the default `relay` is, shows the app's. `--connector` shows the connector's
    /// log of the TOON app the name belongs to.
    Logs {
        /// The name of a TOON app, or of an app behind one
        name: String,
        /// Show the connector's log of the TOON app the name belongs to
        #[arg(long)]
        connector: bool,
        /// How many of the last lines to show
        #[arg(long, short = 'n', default_value_t = crate::status::DEFAULT_LINES)]
        lines: usize,
    },
    /// Serve one connector from its config file: what `up` starts as a child process
    #[command(hide = true)]
    Connector { config: PathBuf },
}

#[derive(Debug, Subcommand)]
pub enum SkillCommand {
    /// Write the shipped skills where an agent harness loads them, replacing an earlier
    /// release's: safe to run again after an upgrade
    Install {
        /// The directory the skills go under, instead of `~/.claude/skills`
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// List the shipped skills, and under each the references it has
    List,
    /// Print a shipped skill's SKILL.md, or one of its references, from the binary
    ///
    /// Needs no agent node: for an agent whose harness cannot open a file beside SKILL.md,
    /// or whose installed copy is older than the binary.
    Show {
        /// The skill, such as `social`
        skill: String,
        /// A reference of the skill as the skill names it, such as `references/nip-02.md`
        reference: Option<String>,
    },
}

/// What an app run from an image may do beyond the confinement every app has (ADR 0011).
#[derive(Debug, Args)]
pub struct AllowanceArgs {
    /// Allow the app to open connections out: it gets an ordinary network of its own
    #[arg(long)]
    pub allow_egress: bool,
    /// A further writable path in the container, emptied on every restart; repeatable
    #[arg(long, value_name = "PATH")]
    pub scratch: Vec<String>,
    /// The app's memory limit, such as 1g, in place of 512m
    #[arg(long, value_name = "SIZE")]
    pub memory: Option<String>,
    /// The app's CPU limit, in place of 1
    #[arg(long, value_name = "NUMBER")]
    pub cpus: Option<String>,
    /// The app's limit on processes, in place of 256
    #[arg(long, value_name = "NUMBER")]
    pub pids: Option<String>,
}

/// The variables and secrets an app is started with (ADR 0012).
#[derive(Debug, Args)]
pub struct SecretArgs {
    /// A variable the app is started with, as NAME=value; repeatable
    #[arg(long, value_name = "NAME=VALUE")]
    pub env: Vec<String>,
    /// A secret the app is started with as the variable NAME, set to the contents of FILE
    /// less one trailing newline; repeatable. With an agent key, `toon add` takes just NAME: it
    /// names a secret the app needs, and the operator gives the file on `toon approve`
    #[arg(long, value_name = "NAME=FILE")]
    pub secret: Vec<String>,
    /// A secret mounted read-only at PATH in the container, holding the bytes of FILE;
    /// repeatable. With an agent key, `toon add` takes just PATH: it names a secret the app
    /// needs, and the operator gives the file on `toon approve`
    #[arg(long, value_name = "PATH=FILE")]
    pub secret_file: Vec<String>,
}

#[derive(Debug, Args)]
pub struct AddArgs {
    /// A name for the app, unique in this agent node
    pub app: String,
    /// The TOON app whose connector the app goes behind
    #[arg(long)]
    pub to: String,
    /// A container image to run as the app
    #[arg(long, conflicts_with = "url", required_unless_present = "url")]
    pub image: Option<String>,
    /// The URL of an app you already serve: nothing is run
    #[arg(long)]
    pub url: Option<String>,
    /// The ILP address prefix the connector delivers to the app; `g.toon.<segment>.<app>` if omitted
    #[arg(long)]
    pub address: Option<String>,
    /// What a client pays the connector for a packet to the app
    #[arg(long, default_value_t = 0)]
    pub price: u64,
    /// A file holding one JSON object that says what a client should send the app: the
    /// connector publishes it on the route, and never reads it
    #[arg(long, value_name = "FILE")]
    pub request: Option<std::path::PathBuf>,
    /// The runtime docker starts the app's container under, such as `runsc`; `default` is
    /// docker's own. Not an allowance: it lets the app do nothing more
    #[arg(long, value_name = "NAME")]
    pub runtime: Option<String>,
    #[command(flatten)]
    pub allow: AllowanceArgs,
    #[command(flatten)]
    pub secrets: SecretArgs,
    /// Go ahead although the connector restarts and drops packets in flight
    #[arg(long)]
    pub yes: bool,
}

#[derive(Debug, Args)]
pub struct ChangeArgs {
    /// The app's name
    pub app: String,
    /// Start the app under another runtime from now on, or `default` for docker's own
    #[arg(long, value_name = "NAME")]
    pub runtime: Option<String>,
    #[command(flatten)]
    pub allow: AllowanceArgs,
    #[command(flatten)]
    pub secrets: SecretArgs,
    /// Take away the app's permission to open connections out
    #[arg(long, conflicts_with = "allow_egress")]
    pub no_allow_egress: bool,
    /// Take a scratch path away; repeatable. `--memory`, `--cpus` and `--pids` take
    /// `default` to return to the default limit
    #[arg(long, value_name = "PATH")]
    pub unset_scratch: Vec<String>,
    /// Take a variable away; repeatable
    #[arg(long, value_name = "NAME")]
    pub unset_env: Vec<String>,
    /// Take a secret given as a variable away; repeatable
    #[arg(long, value_name = "NAME")]
    pub unset_secret: Vec<String>,
    /// Take a secret mounted as a file away; repeatable
    #[arg(long, value_name = "PATH")]
    pub unset_secret_file: Vec<String>,
    /// Go ahead although the app and its connector restart and drop packets in flight
    #[arg(long)]
    pub yes: bool,
}

#[derive(Debug, Args)]
pub struct CreateArgs {
    /// The runtime docker starts the app's container under, such as `runsc`; `default` is
    /// docker's own. Not an allowance: it lets the app do nothing more
    #[arg(long, value_name = "NAME")]
    pub runtime: Option<String>,
    #[command(flatten)]
    pub allow: AllowanceArgs,
    #[command(flatten)]
    pub secrets: SecretArgs,
    /// A name for the TOON app, and for the app behind it, unique in this agent node
    pub name: String,
    /// A container image to run as the app behind the new connector
    #[arg(long, conflicts_with = "url", required_unless_present = "url")]
    pub image: Option<String>,
    /// The URL of an app you already serve: nothing is run
    #[arg(long)]
    pub url: Option<String>,
    /// What a client pays the connector for a packet to the app
    #[arg(long, default_value_t = 0)]
    pub price: u64,
    /// What each of the two channels toward the TOON app it was created from is opened
    /// with, in the token's base units
    #[arg(long, conflicts_with = "no_peer", required_unless_present = "no_peer")]
    pub deposit: Option<u128>,
    /// Create no peerings
    #[arg(long)]
    pub no_peer: bool,
    /// The settlement chain both peerings are made on: needed when the two connectors settle
    /// on more than one, and never chosen for you
    #[arg(long, value_enum, requires = "deposit")]
    pub chain: Option<Chain>,
    /// Agree to the Anyone Protocol's terms, which a hidden service needs
    #[arg(long)]
    pub accept_anyone_terms: bool,
    /// Make the TOON app reachable at this public hostname instead of as a hidden service
    #[arg(long, value_name = "HOSTNAME")]
    pub clearnet: Option<String>,
    /// Where the connector listens; a free port is picked when it is 0
    #[arg(long, default_value = "127.0.0.1:0")]
    pub listen: String,
    /// Confirm that the peerings move money: without it nothing is deposited
    #[arg(long)]
    pub yes: bool,
}

#[derive(Debug, Args)]
pub struct InitArgs {
    /// Restore the wallet from the mnemonic in `TOON_MNEMONIC_FILE`, else `TOON_MNEMONIC`:
    /// the onion endpoints are new, since a mnemonic does not hold them
    #[arg(long)]
    pub from_mnemonic: bool,
    /// Agree to the Anyone Protocol's terms, which a hidden service needs
    #[arg(long)]
    pub accept_anyone_terms: bool,
    /// Make the TOON app reachable at this public hostname instead of as a hidden service
    #[arg(long, value_name = "HOSTNAME")]
    pub clearnet: Option<String>,
    /// Where the connector listens; a free port is picked when it is 0
    #[arg(long, default_value = "127.0.0.1:0")]
    pub listen: String,
    /// The network profile the chain settings come from
    #[arg(long, value_enum, default_value_t = Profile::Devnet)]
    pub network: Profile,
    /// Settle on Solana too: its key then needs SOL before `up`
    #[arg(long)]
    pub solana: bool,
    /// Where `wallet fund` asks for funds, instead of the profile's faucet
    #[arg(long)]
    pub faucet_url: Option<String>,
    /// The `/ilp` URL of the network's connector, which `join` peers toward, instead of the profile's
    #[arg(long)]
    pub connector_url: Option<String>,
    /// The websocket URL of the network's relay, which `join` reads, instead of the profile's
    #[arg(long)]
    pub relay_url: Option<String>,
    /// The EVM chain's JSON-RPC endpoint, instead of the profile's
    #[arg(long)]
    pub evm_rpc_url: Option<String>,
    /// The token the connector is paid in on that chain, instead of the profile's
    #[arg(long)]
    pub evm_token: Option<String>,
    /// The EVM chain's EIP-155 id, instead of the profile's. The connector checks it against
    /// `eth_chainId` when it starts
    #[arg(long)]
    pub evm_chain_id: Option<u64>,
    /// The Solana chain's JSON-RPC endpoint, instead of the profile's; with `--solana`
    #[arg(long, requires = "solana")]
    pub solana_rpc_url: Option<String>,
    /// Let the connector peer toward a plain `http://` address, for a trial on one machine
    #[arg(long)]
    pub allow_plaintext_peers: bool,
    /// The token's decimals, at most 18
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=18))]
    pub evm_decimals: Option<u8>,
    /// The token's asset code: 1-12 upper-case ASCII letters and digits, such as `USDC`
    #[arg(long, value_parser = asset_code)]
    pub evm_asset_code: Option<String>,
    /// The token's EIP-712 domain name
    #[arg(long)]
    pub evm_asset_name: Option<String>,
    /// The token's EIP-712 domain version
    #[arg(long)]
    pub evm_asset_version: Option<String>,
    /// How the token is transferred: `eip3009` or `permit2`
    #[arg(long)]
    pub evm_transfer_method: Option<String>,
    /// The most one command that moves money may pay, in the token's base units
    #[arg(long, default_value_t = spending::DEFAULT_PER_COMMAND)]
    pub max_per_command: u128,
    /// The most the commands of one UTC day may pay together, in the token's base units
    #[arg(long, default_value_t = spending::DEFAULT_PER_DAY)]
    pub max_per_day: u128,
}

fn asset_code(value: &str) -> Result<String, String> {
    let valid = (1..=12).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit());
    if valid {
        Ok(value.to_owned())
    } else {
        Err("an asset code is 1-12 upper-case ASCII letters and digits".into())
    }
}

impl InitArgs {
    pub fn options(&self) -> Options {
        let mut evm = self.network.evm();
        if let Some(rpc_url) = &self.evm_rpc_url {
            evm.rpc_url = rpc_url.clone();
        }
        if let Some(token) = &self.evm_token {
            evm.token = token.clone();
        }
        if let Some(chain_id) = self.evm_chain_id {
            evm.chain_id = chain_id;
        }
        if let Some(decimals) = self.evm_decimals {
            evm.decimals = decimals;
        }
        if let Some(code) = &self.evm_asset_code {
            evm.asset_code = Some(code.clone());
        } else if self.evm_token.is_some() {
            // A token of the operator's own has no code the profile could state for it.
            evm.asset_code = None;
        }
        if let Some(name) = &self.evm_asset_name {
            evm.asset_name = name.clone();
        }
        if let Some(version) = &self.evm_asset_version {
            evm.asset_version = version.clone();
        }
        if let Some(method) = &self.evm_transfer_method {
            evm.transfer_method = method.clone();
        }
        Options {
            reach: match &self.clearnet {
                Some(hostname) => Reach::Clearnet {
                    hostname: hostname.clone(),
                },
                None => Reach::Hidden,
            },
            accept_anyone_terms: self.accept_anyone_terms,
            listen: self.listen.clone(),
            network: self.network,
            evm: Some(evm),
            solana: self.solana.then(|| {
                let mut solana = self.network.solana();
                if let Some(rpc_url) = &self.solana_rpc_url {
                    solana.rpc_url = rpc_url.clone();
                }
                solana
            }),
            plaintext_peers: self.allow_plaintext_peers || self.network.plaintext_peers(),
            limits: spending::Limits {
                per_command: self.max_per_command,
                per_day: self.max_per_day,
            },
            connector_url: self.connector_url.clone().or_else(|| {
                self.network
                    .default_connector_url(self.clearnet.is_none())
                    .map(str::to_owned)
            }),
            relay_url: self
                .relay_url
                .clone()
                .or_else(|| self.network.relay_url().map(str::to_owned)),
            faucet_url: self
                .faucet_url
                .clone()
                .or_else(|| self.network.faucet_url().map(str::to_owned)),
        }
    }
}

#[derive(Debug, Args)]
pub struct SendArgs {
    /// The ILP address the packet is bound for
    pub address: String,
    /// The amount, in the token's base units: a send always states it
    #[arg(long)]
    pub amount: u64,
    /// The `/ilp` URL of the connector that terminates the packet, when it is not this
    /// one: the payload is sealed to that connector's identity
    #[arg(long)]
    pub seal_to: Option<String>,
    /// The request's method
    #[arg(long, default_value = "POST")]
    pub method: String,
    /// The path and query the app receives, joined beneath the route's own path: the default
    /// `/` is the route's path itself, so on a route that maps to `/upload`, leave `--path`
    /// unset (`--path /upload` asks for `/upload/upload`)
    #[arg(long, default_value = "/")]
    pub path: String,
    /// A request header, `'Name: value'`, put on the request the app receives; repeat it for
    /// more. A `content-type` header replaces the default `application/json`
    #[arg(long = "header", value_name = "NAME: VALUE")]
    pub header: Vec<String>,
    /// A file whose bytes are sent unchanged as the request's body, as `application/json`
    /// unless a `content-type` header is given. One packet carries about 2 MiB, body
    /// included: keep the file under 2,000 KiB, and send a larger one in parts
    #[arg(long)]
    pub body: Option<std::path::PathBuf>,
    /// Confirm that this command moves money: without it nothing is sent
    #[arg(long)]
    pub yes: bool,
}

#[derive(Debug, Args)]
pub struct ProbeArgs {
    /// The ILP address the packet is bound for
    pub address: String,
    /// The amount the probe carries, in the token's base units: the most it can cost. With
    /// none it carries nothing, and a route that charges nothing still receives the request
    #[arg(long, default_value_t = 0)]
    pub amount: u64,
    /// The `/ilp` URL of the connector that terminates the packet, when it is not this
    /// one: the payload is sealed to that connector's identity
    #[arg(long)]
    pub seal_to: Option<String>,
    /// The request's method
    #[arg(long, default_value = "POST")]
    pub method: String,
    /// The path and query the app receives, joined beneath the route's own path: the default
    /// `/` is the route's path itself, so on a route that maps to `/upload`, leave `--path`
    /// unset (`--path /upload` asks for `/upload/upload`)
    #[arg(long, default_value = "/")]
    pub path: String,
    /// A request header, `'Name: value'`, put on the request the app receives; repeat it for
    /// more. A `content-type` header replaces the default `application/json`
    #[arg(long = "header", value_name = "NAME: VALUE")]
    pub header: Vec<String>,
    /// A file whose bytes are sent unchanged as the request's body, as `application/json`
    /// unless a `content-type` header is given. One packet carries about 2 MiB, body
    /// included: keep the file under 2,000 KiB, and send a larger one in parts
    #[arg(long)]
    pub body: Option<std::path::PathBuf>,
    /// Confirm that a probe with an amount moves money: without it nothing is sent
    #[arg(long)]
    pub yes: bool,
}

/// A settlement chain a peering is made on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Chain {
    Evm,
    Solana,
}

impl Chain {
    /// The string the connector reads as `chain`.
    pub fn name(self) -> &'static str {
        match self {
            Chain::Evm => "evm",
            Chain::Solana => "solana",
        }
    }
}

#[derive(Debug, Args)]
pub struct JoinArgs {
    /// The network to join: the one this agent node was initialised for
    #[arg(value_enum)]
    pub network: Profile,
    /// What the channel toward the network's connector is opened with, in the token's base units
    #[arg(long)]
    pub deposit: u128,
    /// The settlement chain to peer on: needed when this connector and the other settle on
    /// more than one, and never chosen for you
    #[arg(long, value_enum)]
    pub chain: Option<Chain>,
    /// Confirm that this command moves money: without it nothing is deposited
    #[arg(long)]
    pub yes: bool,
}

#[derive(Debug, Subcommand)]
pub enum PeerCommand {
    /// Peer toward another connector: open and fund the channel it is paid on
    Add(PeerAddArgs),
    /// List the peerings
    List,
    /// Remove a peering
    Remove {
        /// The peering's label, as `peer list` shows it
        id: String,
    },
}

#[derive(Debug, Args)]
pub struct PeerAddArgs {
    /// The other connector's address: the URL of its `/ilp` endpoint
    pub address: String,
    /// What the channel is opened with, in the token's base units
    #[arg(long)]
    pub deposit: u128,
    /// A label for the peering; the address, reduced to letters and digits, if omitted
    #[arg(long)]
    pub id: Option<String>,
    /// What this connector keeps of each packet it forwards over the peering
    #[arg(long, default_value_t = 0)]
    pub fee: u64,
    /// The most one forwarded packet may carry; the connector's default if omitted
    #[arg(long, default_value_t = 0)]
    pub max_packet_amount: u64,
    /// The settlement chain to peer on: needed when this connector and the other settle on
    /// more than one, and never chosen for you
    #[arg(long, value_enum)]
    pub chain: Option<Chain>,
    /// Confirm that this command moves money: without it nothing is deposited
    #[arg(long)]
    pub yes: bool,
}

#[derive(Debug, Subcommand)]
pub enum EventCommand {
    /// Sign an event with the agent identity and publish it to the agent node's own relay
    Publish {
        /// The event's kind
        #[arg(long)]
        kind: u64,
        /// The event's content
        #[arg(long, default_value = "")]
        content: String,
        /// The event's tags, as a JSON array of arrays of strings
        #[arg(long, default_value = "[]")]
        tags: String,
        /// A file holding the event's tags, as the same JSON: for tags too long for a command
        /// line, which holds about 128 KiB in one argument
        #[arg(long, value_name = "FILE", conflicts_with = "tags")]
        tags_file: Option<std::path::PathBuf>,
        /// What the write is paid, in the token's base units. To the agent node's own relay
        /// it defaults to 0. With `--relay` it defaults to the relay's price, and is exactly
        /// what is sent: state it when a connector between you and the relay charges to
        /// forward the write; below the relay's price it is refused
        #[arg(long)]
        amount: Option<u64>,
        /// Publish to this relay instead (`ws://host:port` or `wss://host:port`), a write
        /// the relay's information document says is paid at its price
        #[arg(long)]
        relay: Option<String>,
        /// Confirm that this command moves money: without it nothing is paid
        #[arg(long, requires = "relay")]
        yes: bool,
    },
    /// Sign an event with the agent identity and print it: nothing is published or paid
    Sign {
        /// The event's kind
        #[arg(long)]
        kind: u64,
        /// The event's content
        #[arg(long, default_value = "")]
        content: String,
        /// The event's tags, as a JSON array of arrays of strings
        #[arg(long, default_value = "[]")]
        tags: String,
        /// A file holding the event's tags, as the same JSON: for tags too long for a command
        /// line, which holds about 128 KiB in one argument
        #[arg(long, value_name = "FILE", conflicts_with = "tags")]
        tags_file: Option<std::path::PathBuf>,
    },
    /// Read the stored events of a relay that match a filter
    Query {
        /// The relay's websocket URL, `ws://host:port` or `wss://host:port`
        relay: String,
        /// A NIP-01 filter, as one JSON object
        #[arg(long, required_unless_present = "following")]
        filter: Option<String>,
        /// Set the filter's `authors` to the keys in the agent's follow list, the newest
        /// kind 3 event on the agent node's own relay (which must be running)
        #[arg(long)]
        following: bool,
    },
    /// Print the live events of the agent node's own relay, one JSON document to a line, as
    /// they arrive: it needs no subscription and pays nothing
    Watch {
        /// A NIP-01 filter, as one JSON object; its `limit` is dropped. Without it, and
        /// without --following, every live event is printed
        #[arg(long)]
        filter: Option<String>,
        /// Set the filter's `authors` to the keys in the agent's follow list, read once
        /// when the command starts
        #[arg(long)]
        following: bool,
    },
    /// Removed: `toon event watch` reads the agent node's own relay
    #[command(hide = true)]
    Follow {
        /// Whatever it was given
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        ignored: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum MessageCommand {
    /// Send a private message (NIP-17) from the agent identity to one or more public keys
    Send {
        /// The recipients' public keys, in hex
        recipients: Vec<String>,
        /// The message
        #[arg(long)]
        content: String,
        /// The id of the message this one replies to
        #[arg(long)]
        reply_to: Option<String>,
        /// The conversation's subject
        #[arg(long)]
        subject: Option<String>,
        /// Send the recipients' wraps to this relay instead (`ws://host:port` or
        /// `wss://host:port`), paying its write price for each; the sender's copy still
        /// goes to the agent node's own relay
        #[arg(long)]
        relay: Option<String>,
        /// Confirm that this command moves money: without it nothing is paid
        #[arg(long, requires = "relay")]
        yes: bool,
    },
    /// List the private messages the supervisor has opened, oldest first; needs no passphrase
    List {
        /// Keep the one conversation among the agent identity and these public keys
        #[arg(long = "with", num_args = 1.., value_name = "PUBKEY")]
        with: Vec<String>,
        /// Keep the messages sent at or after this unix time
        #[arg(long)]
        since: Option<u64>,
        /// Keep the newest N messages
        #[arg(long)]
        limit: Option<usize>,
    },
}

#[derive(Debug, Subcommand)]
pub enum NipCommand {
    /// Write a draft NIP from the template, named after its title, into the current directory
    New {
        /// The draft's title
        title: String,
    },
    /// Publish a draft as a kind 30817 event, replacing the earlier revision of it
    Publish {
        /// The draft's file, named after its identifier: `<identifier>.md`
        draft: PathBuf,
        /// The agent node's own relay, `ws://host:port` or `wss://host:port`, which the draft
        /// is written to: asked first for the draft's current revision
        #[arg(long)]
        relay: String,
        /// A topic of the draft, in lower case; may be repeated
        #[arg(long = "topic")]
        topics: Vec<String>,
        /// Publish although the relay holds a draft of this identifier under another title
        #[arg(long)]
        title_changed: bool,
        /// What the write is paid, in the token's base units
        #[arg(long, default_value_t = 0)]
        amount: u64,
    },
}

#[derive(Debug, Subcommand)]
pub enum ComputeCommand {
    /// Rent a Listing: resolve it and its provider's Profile, ask the provider whether the
    /// spawn would run (free), write the lease file, pay the spawn and print the access
    /// details and `expires_at`. One Lease Interval is bought unless `--intervals` or `--for`
    /// says more, which pays the spawn and then an `.extend` packet for each interval after
    /// the first, in this command. Every interval is paid up front and not refunded
    Spawn(Box<ComputeSpawnArgs>),
    /// Prepay more Lease Intervals of a lease this node holds, one `.extend` packet each, all
    /// in this command: nothing extends a lease in the background, and there is no
    /// `--until-done`: an agent extends by calling `extend` again before `expires_at`. The
    /// intervals are paid up front and not refunded
    Extend(ComputeExtendArgs),
    /// Ask a provider about a lease this node holds, free: its state, `expires_at` and
    /// access details. It settles a lease whose spawn nobody answered
    Status {
        /// The lease's workload id, as `list` shows it
        workload: String,
    },
    /// End a lease this node holds, free. The time paid until `expires_at` is lost: nothing
    /// is refunded
    Terminate {
        /// The lease's workload id
        workload: String,
        /// Go ahead and lose the paid time that is left
        #[arg(long)]
        yes: bool,
    },
    /// Replace a lease's token, free: mint a fresh root secret, keep it in the lease file beside
    /// the old one, and send each member of the lease the `rotate` request. The old secret is
    /// dropped once every member has confirmed; run it again to finish a rotation that stopped
    Rotate {
        /// The lease's workload id
        workload: String,
    },
    /// List the leases this node holds, from their files: provider, Listing, version, role,
    /// `expires_at`, what was paid, the lease limit and whether the spawn failed or went
    /// unanswered
    List {
        /// Also ask each provider for the lease's status, free
        #[arg(long)]
        check: bool,
    },
    /// Remove a lease's file. That is not ending the lease: if it is still live, its root
    /// secret goes with the file, and nobody can read, extend or end it any more
    Forget {
        /// The lease's workload id
        workload: String,
    },
}

#[derive(Debug, Args)]
pub struct ComputeSpawnArgs {
    /// The Listing: an `naddr` or `30432:<provider pubkey>:<listing name>`
    pub listing: String,
    /// The image, pinned by digest: `<repository>@sha256:<64 hex>`, or `sha256:<64 hex>` alone
    /// or with `--registry-entry`. A tag is refused
    #[arg(long)]
    pub image: String,
    /// Where an image given by digest alone is listed: `30434:<pubkey>:<name>:<tag>`, an Image
    /// Registry entry
    #[arg(long, value_name = "ADDRESS")]
    pub registry_entry: Option<String>,
    /// A relay to find the Image Registry entry at: a hint for the provider
    #[arg(long, value_name = "URL", requires = "registry_entry")]
    pub registry_relay: Option<String>,
    /// A port to publish, `<n>`, `<n>/tcp` or `<n>/udp`; repeatable
    #[arg(long = "port", value_name = "PORT")]
    pub ports: Vec<String>,
    /// An environment variable, `NAME=value`; repeatable
    #[arg(long = "env", value_name = "NAME=VALUE")]
    pub env: Vec<String>,
    /// Replace the image's own entrypoint: one word per flag, in order, repeatable. Word 0 is
    /// the executable. Words are not split by a shell
    #[arg(long = "entrypoint", value_name = "WORD", allow_hyphen_values = true)]
    pub entrypoint: Vec<String>,
    /// Replace the image's own command (its arguments): one word per flag, in order,
    /// repeatable. Words are not split by a shell
    #[arg(long = "arg", value_name = "WORD", allow_hyphen_values = true)]
    pub args: Vec<String>,
    /// The SSH public key that may log in: the key itself or a file that holds it
    #[arg(long, value_name = "FILE_OR_KEY")]
    pub ssh_key: String,
    /// A persistent volume, in GB, no more than the Listing's storage
    #[arg(long, value_name = "GB")]
    pub volume_gb: Option<u64>,
    /// A Warm Standby for the workload, a Listing that states a `standby_price`: an `naddr` or
    /// `30432:<provider pubkey>:<listing name>`; repeatable. The set is the primary and each
    /// standby, in this order, with one provider each; the standbys are paid on `.standby` and
    /// every total and limit counts every member
    #[arg(long = "standby", value_name = "LISTING")]
    pub standbys: Vec<String>,
    /// The lease limit: the most this lease may pay in total, in base units. None if omitted
    #[arg(long, value_name = "BASE_UNITS")]
    pub max: Option<u64>,
    /// How many Lease Intervals to pay now: the spawn and then `n-1` extends. Default 1.
    /// There is no `--until-done`: nothing runs in the background, and an agent extends by
    /// calling `extend`
    #[arg(long, value_name = "N", conflicts_with = "for_duration", value_parser = clap::value_parser!(u64).range(1..))]
    pub intervals: Option<u64>,
    /// How long the lease should run, `<n>s`, `<n>m`, `<n>h`, `<n>d` or `<n>w`, rounded up to
    /// whole Lease Intervals; the rounded count and the total are printed before paying
    #[arg(long = "for", value_name = "DURATION")]
    pub for_duration: Option<String>,
    /// Publish this lease's Deployment (kind 30437) for the environment once the spawn has
    /// succeeded, and again on every `extend` with the new expiry. The environment is kept in
    /// the lease file. A publish that fails only warns, naming the `toon deployment` command
    /// that retries it: the lease is bought either way. With an agent key it needs the `sign`
    /// scope
    #[arg(long, value_name = "ENVIRONMENT", requires_all = ["repo", "commit"])]
    pub deployment: Option<String>,
    /// The repository the Deployment names: `30617:<owner pubkey>:<repository>`
    #[arg(long, value_name = "ADDRESS", requires = "deployment")]
    pub repo: Option<String>,
    /// The commit the image was built from, which the Deployment names: 40 or 64 hex characters
    #[arg(long, value_name = "COMMIT", requires = "deployment")]
    pub commit: Option<String>,
    /// Where people reach the workload, for the Deployment: an `https` URL
    #[arg(long, value_name = "URL", requires = "deployment")]
    pub url: Option<String>,
    /// Read the Listing and Profile from this relay as well; repeatable
    #[arg(long = "relay", value_name = "URL")]
    pub relays: Vec<String>,
    /// Do not ask the free availability route before paying
    #[arg(long)]
    pub no_check: bool,
    /// Go ahead and pay
    #[arg(long)]
    pub yes: bool,
}

#[derive(Debug, Args)]
pub struct ComputeExtendArgs {
    /// The lease's workload id, as `list` shows it
    pub workload: String,
    /// How many Lease Intervals to prepay, one `.extend` packet each
    #[arg(long, value_name = "N", default_value_t = 1, value_parser = clap::value_parser!(u64).range(1..))]
    pub intervals: u64,
    /// Change the lease limit: the most this lease may pay in total, counting what it has paid
    /// already, in base units
    #[arg(long, value_name = "BASE_UNITS")]
    pub max: Option<u64>,
    /// Go ahead and pay
    #[arg(long)]
    pub yes: bool,
}

#[derive(Debug, Subcommand)]
pub enum DeploymentCommand {
    /// Publish a Deployment for an environment, signed with the agent identity, to the agent
    /// node's own relay and to the relay its network profile follows (paid), or to `--relay`
    /// instead of the second. A Deployment is optional and public: it ties the agent identity
    /// to the workload id and its gateway name, and to the public URL if you give one. Nothing
    /// is sent if any input breaks the Deployment NIP's shape
    Publish {
        /// The environment's name, the Deployment's `d` tag: `production`, `preview-42`
        environment: String,
        /// The repository: its NIP-34 address, `30617:<owner pubkey>:<repository>`
        #[arg(long)]
        repo: String,
        /// The full commit id (40 or 64 hex characters) the image was built from
        #[arg(long)]
        commit: String,
        /// The Listing the lease was bought on: `30432:<provider pubkey>:<listing name>`
        #[arg(long)]
        listing: String,
        /// The provider serving the lease: 64 hex characters or an `npub`
        #[arg(long)]
        primary: String,
        /// A standby provider, in the Standby Set's order; may be repeated
        #[arg(long = "standby")]
        standby: Vec<String>,
        /// The workload id: 64 lower-case hex characters
        #[arg(long)]
        workload: String,
        /// The image digest: 64 hex characters, with or without a leading `sha256:`
        #[arg(long)]
        image: Option<String>,
        /// Where people reach the workload: an `https` URL
        #[arg(long)]
        url: Option<String>,
        /// The lease's `expires_at`, in unix time, as the Spawn or last Extension returned it
        #[arg(long)]
        expires_at: u64,
        /// When the Deployment expires, in unix time; it defaults to `--expires-at` and may not
        /// be later
        #[arg(long)]
        expiration: Option<u64>,
        /// A short note for people, the event's content
        #[arg(long, default_value = "")]
        note: String,
        /// Publish to this relay (`ws://host:port` or `wss://host`) instead of the one the
        /// network profile follows
        #[arg(long)]
        relay: Option<String>,
    },
    /// Re-sign an environment's Deployment, found as the latest one on the agent node's own
    /// relay, changing only what the flags name: `--expires-at` (an Extension), `--primary`,
    /// `--standby` and `--listing` (a Takeover) or `--commit` and `--image` (a new build)
    Update {
        /// The environment's name
        environment: String,
        /// The lease's new `expires_at` after an Extension, in unix time
        #[arg(long)]
        expires_at: Option<u64>,
        /// The new expiration; it needs `--expires-at` and defaults to it
        #[arg(long, requires = "expires_at")]
        expiration: Option<u64>,
        /// The new primary provider after a Takeover: 64 hex characters or an `npub`
        #[arg(long)]
        primary: Option<String>,
        /// The standby providers after a Takeover, replacing the old ones; may be repeated
        #[arg(long = "standby")]
        standby: Vec<String>,
        /// The Listing the new lease was bought on: `30432:<provider pubkey>:<listing name>`
        #[arg(long)]
        listing: Option<String>,
        /// The commit of a new build: 40 or 64 hex characters
        #[arg(long)]
        commit: Option<String>,
        /// The image digest of a new build: 64 hex characters, with or without `sha256:`
        #[arg(long)]
        image: Option<String>,
        /// A new note; `--note ""` clears it, and without the flag the old one is kept
        #[arg(long)]
        note: Option<String>,
        /// Publish to this relay instead of the one the network profile follows
        #[arg(long)]
        relay: Option<String>,
    },
    /// Take an environment's Deployment down: publish a NIP-09 deletion naming its address
    Delete {
        /// The environment's name
        environment: String,
        /// Publish to this relay instead of the one the network profile follows
        #[arg(long)]
        relay: Option<String>,
    },
    /// List the Deployments the agent node's own relay holds for the agent identity: each one's
    /// environment, repository, primary and time left. Those that end within 24 hours are marked
    /// expiring. A lapsed Deployment is not listed: relays stop serving it (NIP-40). Nothing is
    /// kept locally. A `/repo` page shows a Deployment only when its signer is the repository's
    /// owner or a maintainer; this command does not check that
    List,
}

#[derive(Debug, Subcommand)]
pub enum RouteCommand {
    /// List the connector's routes: the ones it terminates and the ones it forwards
    List,
    /// Forward packets for a prefix to a peering
    Add {
        /// The ILP address prefix to forward
        prefix: String,
        /// The peering's label, as `peer list` shows it
        #[arg(long)]
        peer: String,
        /// What a client pays the connector for a packet on this route
        #[arg(long, default_value_t = 0)]
        price: u64,
    },
    /// Set what a client pays for a packet on the route to an app: this restarts the connector
    Price {
        /// The ILP address prefix the route terminates at
        prefix: String,
        /// The price, in the token's base units
        price: u64,
        /// Go ahead although the connector restarts and drops packets in flight
        #[arg(long)]
        yes: bool,
    },
    /// Stop forwarding a prefix
    Remove {
        /// The ILP address prefix
        prefix: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum ZkCommand {
    /// Make the connector of a TOON app a zk edge, or change its settings: write the zk-note
    /// table, check it with the connector's own validation, and restart the connector. The TOON
    /// app is the first unless `--app` names another. Run again to change the settings: name
    /// every one again. A collector and a challenger have to run beside it, and `toon` runs
    /// neither
    Enable(ZkEnableArgs),
    /// Stop the connector of a TOON app being a zk edge: remove the zk-note table and restart
    /// the connector
    Disable {
        /// Go ahead although the connector restarts and drops packets in flight
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Args)]
pub struct ZkEnableArgs {
    /// The vault's zkApp address, `B62…`: what payers deposit into
    #[arg(long)]
    pub vault: String,
    /// The vault's Mina network: `mina:devnet` or `mina:mainnet`
    #[arg(long)]
    pub network: String,
    /// A Mina daemon's GraphQL endpoint, where the vault's account is read
    #[arg(long)]
    pub graphql_url: String,
    /// A Mina archive node's GraphQL endpoint, where the vault's actions are read
    #[arg(long)]
    pub archive_url: String,
    /// A zk allowance budget offered, in nanomina: one zk_toon publishes. Repeat it for more
    #[arg(long = "tier", value_name = "NANOMINA", required = true)]
    pub tiers: Vec<u64>,
    /// The most the budgets of all open zk allowances may add up to, in nanomina
    #[arg(long, value_name = "NANOMINA")]
    pub open_budget_cap: u64,
    /// The longest a zk allowance lives, in seconds; at most a quarter of zk_toon's challenge
    /// window
    #[arg(long, value_name = "SECONDS", default_value_t = 3600)]
    pub zk_allowance_lifetime: u64,
    /// Nanomina per subsidy period for subsidised zk allowances; 0 offers none
    #[arg(long, value_name = "NANOMINA", default_value_t = 0)]
    pub subsidy_budget: u64,
    /// Whole settlement tokens per MINA, as a decimal (`0.40`) or a fraction (`2/5`): the
    /// static rate forwards cross at. Build your spread into it. Required when the TOON app
    /// settles on a chain
    #[arg(long, value_name = "TOKENS_PER_MINA", value_parser = crate::node::Rate::parse)]
    pub rate: Option<crate::node::Rate>,
    /// Go ahead although the connector restarts and drops packets in flight
    #[arg(long)]
    pub yes: bool,
}

#[derive(Debug, Subcommand)]
pub enum TipCommand {
    /// Turn tips on: add the tip route to a TOON app, restart its connector, and publish the
    /// tip route event to the agent node's own relay and to the relay its profile follows. The
    /// TOON app is the relay's unless `--app` names another. Run again with another `--minimum`
    /// to change the price
    Enable {
        /// The least a tip has to carry, in the token's base units; 0 takes any amount
        #[arg(long, default_value_t = 0)]
        minimum: u64,
        /// Go ahead although the connector restarts and drops packets in flight
        #[arg(long)]
        yes: bool,
    },
    /// Turn tips off: remove the tip route, restart its connector, and publish a deletion of the
    /// tip route event
    Disable {
        /// Go ahead although the connector restarts and drops packets in flight
        #[arg(long)]
        yes: bool,
    },
    /// Tip an agent identity: find its tip route, check it against its connector, and send one
    /// packet sealed to the key the tip route pins, carrying a signed tip receipt. `--amount` is
    /// what is sent; the connectors on the path keep their fees, and the recipient's
    /// acknowledgement is the record of what arrived
    Send {
        /// The recipient's agent identity: an `npub` or 64 hex characters
        recipient: String,
        /// What to send, in the token's base units: the amount sent, not the amount that arrives
        #[arg(long)]
        amount: u64,
        /// What the tip is for: an event id (64 hex characters) or an address `kind:pubkey:d`;
        /// repeat it for more
        #[arg(long = "for", value_name = "EVENT ID | KIND:PUBKEY:D")]
        r#for: Vec<String>,
        /// A message to the recipient, in the tip receipt
        #[arg(long)]
        message: Option<String>,
        /// Ask the recipient not to name this agent identity in its acknowledgement
        #[arg(long)]
        anonymous: bool,
        /// Also look for the recipient's tip route on this relay (`ws://host:port` or
        /// `wss://host`); repeat it for more
        #[arg(long = "relay", value_name = "URL")]
        relay: Vec<String>,
        /// Confirm that this command moves money: without it nothing is sent
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum LimitCommand {
    /// Show the spending limit and what is left of today's
    Show,
    /// Change the spending limit; needs the wallet passphrase
    Set {
        /// The most one command that moves money may pay, in the token's base units
        #[arg(long)]
        max_per_command: Option<u128>,
        /// The most the commands of one UTC day may pay together
        #[arg(long)]
        max_per_day: Option<u128>,
    },
}

#[derive(Debug, Subcommand)]
pub enum AgentKeyCommand {
    /// Make an agent key and write its key file; needs the wallet passphrase
    Create(AgentKeyCreateArgs),
    /// Show each agent key's public half, scope, limits, expiry and TOON apps; never a private key
    List,
    /// Change an agent key's scope, limits, expiry or TOON apps; needs the wallet passphrase
    Set(AgentKeySetArgs),
    /// Remove an agent key from the record and from every connector; needs no passphrase
    Revoke {
        /// The key's public half, as `toon agent-key list` shows it
        public_key: String,
    },
}

#[derive(Debug, Args)]
pub struct AgentKeyCreateArgs {
    /// What the key may do, comma-separated or repeated: the orders `status`, `logs`, `apps`,
    /// `route-price`, `sign`, `read-messages`, `tip`, and the connector's writes `send`, `peer`,
    /// `routes`, `channels-open`, `channels-fund`, `channels-withdraw`, `channels-land`.
    /// By default every order and `send`, `peer` and `routes`: nothing that withdraws from or
    /// closes a channel
    #[arg(long, value_delimiter = ',')]
    pub scope: Vec<String>,
    /// The most one command may pay, in the token's base units; the wallet's limit if omitted
    #[arg(long)]
    pub max_per_command: Option<u64>,
    /// The most a UTC day's commands may pay together; the wallet's limit if omitted
    #[arg(long)]
    pub max_per_day: Option<u64>,
    /// How many times an hour the key may restart a connector, by setting a route's price; 6
    /// if omitted
    #[arg(long)]
    pub max_restarts: Option<u32>,
    /// When the key stops working, as an RFC 3339 time; never if omitted
    #[arg(long)]
    pub expires: Option<String>,
    /// A TOON app the key is granted on, repeated for several; the relay TOON app if omitted
    #[arg(long = "toon-app")]
    pub toon_app: Vec<String>,
    /// Where to write the key file; `agent-key-<public key prefix>.json` here if omitted
    #[arg(long)]
    pub out: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct AgentKeySetArgs {
    /// The key's public half, as `toon agent-key list` shows it
    pub public_key: String,
    /// Replace the scope (see `create`)
    #[arg(long, value_delimiter = ',')]
    pub scope: Vec<String>,
    /// The most one command may pay, in the token's base units
    #[arg(long)]
    pub max_per_command: Option<u64>,
    /// The most a UTC day's commands may pay together
    #[arg(long)]
    pub max_per_day: Option<u64>,
    /// How many times an hour the key may restart a connector, by setting a route's price
    #[arg(long)]
    pub max_restarts: Option<u32>,
    /// When the key stops working, as an RFC 3339 time
    #[arg(long, conflicts_with = "no_expiry")]
    pub expires: Option<String>,
    /// The key does not expire
    #[arg(long)]
    pub no_expiry: bool,
    /// Replace the TOON apps the key is granted on, repeated for several
    #[arg(long = "toon-app")]
    pub toon_app: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub enum RelayCommand {
    /// Show the relay's settings and prices, or change them and restart the relay
    Config(RelayConfigArgs),
    /// Set the price of a write, and of the live feed, which restarts the connector
    Price {
        /// The price of one write, in the token's base units
        amount: Option<u64>,
        /// What a subscribe packet costs, on the connector's subscribe route; it credits
        /// exactly this. Sold together with `--broadcast`; 0 stops selling the live feed
        #[arg(long)]
        subscribe: Option<u64>,
        /// What the relay debits for each event it broadcasts to a subscriber; 0 stops
        /// selling the live feed
        #[arg(long)]
        broadcast: Option<u64>,
        /// Restart a running connector without asking: a restart drops the packets it holds
        #[arg(long)]
        yes: bool,
    },
    /// Print what another relay charges, from its information document, and pay nothing
    Describe {
        /// The relay's websocket URL, `ws://host:port` or `wss://host:port`
        relay: String,
    },
    /// Subscribe to another relay's paid live feed, or top a subscription up
    Subscribe {
        /// The relay's websocket URL, `ws://host:port` or `wss://host:port`
        relay: String,
        /// The NIP-01 filter the subscription pays for; a first subscription needs one, and
        /// a later one replaces the old filter
        #[arg(long)]
        filter: Option<String>,
        /// Set the filter's `authors` to the keys in the agent's follow list as it is now: the
        /// filter is a snapshot, and stays fixed until this command is run again
        #[arg(long)]
        following: bool,
        /// The most to pay, in the token's base units: paid as whole packets of the packet
        /// amount, so it buys its quotient rounded down
        #[arg(long)]
        amount: u64,
        /// What each packet is sent for, when a connector in between charges to forward it
        /// and rejects any other amount (`F03`); the relay's subscribe price when absent, and
        /// not below it. A packet credits the subscribe price, not this
        #[arg(long)]
        packet_amount: Option<u64>,
        /// Confirm that this command moves money: without it nothing is paid
        #[arg(long)]
        yes: bool,
    },
    /// List the balance and filter at each relay subscribed to, read from each relay now,
    /// or with `--incoming` who subscribed to this agent node's own relay and what they have
    /// left. It needs no passphrase while `toon relay subscribe` has kept the subscriber key
    Subscriptions {
        /// The subscribers of the agent node's own relay, which must be running
        #[arg(long)]
        incoming: bool,
    },
}

#[derive(Debug, Args)]
pub struct RelayConfigArgs {
    /// The relay's name; empty unsets it
    #[arg(long)]
    pub name: Option<String>,
    /// The relay's description; empty unsets it
    #[arg(long)]
    pub description: Option<String>,
    /// Whether the relay drops an event once it has expired (`honour`) or keeps it (`ignore`)
    #[arg(long, value_parser = parse_expiry)]
    pub expiry: Option<Expiry>,
    /// Refuse the event with this id, in hex; repeat it for several
    #[arg(long, value_parser = relay::event_id)]
    pub block: Vec<String>,
    /// Stop refusing the event with this id; repeat it for several
    #[arg(long, value_parser = relay::event_id)]
    pub unblock: Vec<String>,
    /// Restart a running relay and its connector without asking: a restart drops the
    /// packets the connector holds
    #[arg(long)]
    pub yes: bool,
}

fn parse_expiry(text: &str) -> Result<Expiry, String> {
    Expiry::from_name(text).ok_or_else(|| "expected `honour` or `ignore`".into())
}

impl RelayConfigArgs {
    pub fn change(&self) -> relay::Change {
        relay::Change {
            name: self.name.clone(),
            description: self.description.clone(),
            expiry: self.expiry,
            block: self.block.clone(),
            unblock: self.unblock.clone(),
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum WalletCommand {
    /// List the wallet's addresses by chain
    Show,
    /// Fund the wallet's addresses from the devnet faucet
    Fund,
    /// Show the balance of every address by TOON app and chain
    Balances,
    /// Seal the keystore and every onion endpoint's address key into one file
    Backup {
        /// The file to write; it must not exist
        #[arg(long)]
        out: PathBuf,
    },
    /// Recreate the wallet and the address keys from a backup, in a home with no wallet
    Restore {
        /// The backup `wallet backup` wrote
        file: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
pub enum PacketCommand {
    /// Print how many packets the connector fulfilled and rejected, the rejects by code and the
    /// fees earned, since it last started. Free: needs no passphrase and moves no money
    Count,
    /// List the last packets the connector rejected, newest first, from its log: only
    /// rejected packets are listed, `toon packet count` has the totals. Free: needs no
    /// passphrase and moves no money; works while the agent node is stopped
    List {
        /// How many packets to show
        #[arg(long, short = 'n', default_value_t = crate::status::DEFAULT_PACKETS)]
        limit: usize,
    },
    /// List the connector's recent packets, newest first, each delivered, forwarded or sent,
    /// fulfilled or rejected: the connector's packet history, which holds recent packets
    /// only and is forgotten when it restarts; `toon packet count` has the totals. Free:
    /// needs no passphrase and moves no money; needs the agent node running
    History {
        /// How many packets to show
        #[arg(long, short = 'n', default_value_t = crate::status::DEFAULT_PACKETS)]
        limit: usize,
    },
}

#[derive(Debug, Subcommand)]
pub enum ChannelCommand {
    /// List the channels in both directions, with collateral and status
    List,
    /// Open an outbound channel toward a counterparty and deposit into it
    Open {
        /// A file holding the counterparty's `batchSettlements` entry for one chain, as its
        /// self-description publishes it
        #[arg(long)]
        terms: PathBuf,
        /// The opening deposit, in the token's base units
        #[arg(long)]
        deposit: u128,
        /// The counterparty's URL, which a Solana sponsor endpoint published as a path resolves against
        #[arg(long)]
        url: Option<String>,
    },
    /// Deposit more into an outbound channel
    Fund {
        /// The channel's id, as `channel list` shows it
        id: String,
        /// The amount to add, in the token's base units
        #[arg(long)]
        amount: u128,
    },
    /// Start or finish withdrawing an outbound channel's collateral; the chain decides which
    Withdraw {
        /// The channel's id, as `channel list` shows it
        id: String,
    },
    /// Land the latest voucher held on an inbound channel now
    Land {
        /// The channel's id, as `channel list` shows it
        id: String,
    },
}

impl Cli {
    /// Parse this process's command line. `--help` ends with the exit codes.
    pub fn from_command_line() -> Result<Self, clap::Error> {
        let exit_codes: String = Exit::ALL
            .iter()
            .map(|exit| format!("\n  {}  {}", *exit as u8, exit.meaning()))
            .collect();
        let matches = Self::command()
            .after_help(format!("Exit codes:{exit_codes}"))
            .try_get_matches()?;
        Self::from_arg_matches(&matches)
    }
}
