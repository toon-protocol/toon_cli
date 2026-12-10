//! The agent node's own state, and the connector config rendered from it.
//!
//! The CLI owns the connector's config. What the operator asked for is recorded in
//! `state.json`; `connector.toml` is rendered from that and from nothing else, every time
//! a connector is about to start, so a hand edit of it does not survive. The keys a
//! connector reads are files the wallet's keys are written to, once, at `init`.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::outcome::{Error, ErrorCode};
use crate::profile::Profile;
use crate::runner::Allowances;
use crate::{derive, keystore, overlay, ports};

/// The name of the first TOON app, the one whose connector fronts the relay, and of the
/// relay app behind it.
pub const RELAY: &str = "relay";

/// The price per write on the relay's paid write route.
pub const RELAY_WRITE_PRICE: u64 = 1;
/// The price of the relay's free ephemeral write.
pub const RELAY_EPHEMERAL_PRICE: u64 = 0;

/// The address segment of the connector whose identity public key is `identity`, in
/// lowercase hex as `toon wallet show` reports it: the first 16 characters (ADR 0006).
pub fn segment(identity: &str) -> String {
    identity.chars().take(16).collect::<String>().to_lowercase()
}

/// The connector's own address, `g.toon.<segment>`.
pub fn connector_address(segment: &str) -> String {
    format!("g.toon.{segment}")
}

/// How many recent packets every connector keeps for `toon packet history`. Not a setting.
const PACKET_HISTORY: usize = 1_000;

/// The address of an app behind the connector with `segment`, when the operator gave none.
pub fn app_address(segment: &str, app: &str) -> String {
    format!("{}.{app}", connector_address(segment))
}

/// The connector's route to the relay's paid write endpoint. This and
/// `relay_ephemeral_prefix` are the one place a relay's addresses are computed.
pub fn relay_write_prefix(segment: &str) -> String {
    app_address(segment, RELAY)
}

/// The connector's route to the relay's subscribe endpoint, beside the write route at
/// `write_prefix`.
pub fn relay_subscribe_prefix(write_prefix: &str) -> String {
    format!("{write_prefix}.subscribe")
}

/// The connector's route to the relay's free ephemeral write endpoint.
pub fn relay_ephemeral_prefix(segment: &str) -> String {
    format!("{}.ephemeral", relay_write_prefix(segment))
}

/// The route that is paid whatever arrives, beside the relay's: where a tip is delivered
/// (ADR 0013).
pub fn tip_prefix(segment: &str) -> String {
    format!("{}.tip", connector_address(segment))
}

/// How a TOON app is reached (ADR 0003).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reach {
    /// Only at its onion endpoint. The default.
    Hidden,
    /// At a public hostname the operator asked for. The certificate and the reverse
    /// proxy that answer there are the operator's.
    Clearnet { hostname: String },
}

/// What `init` was asked for, for the first TOON app.
#[derive(Clone, Debug)]
pub struct Options {
    /// How it is reached.
    pub reach: Reach,
    /// The operator agreed to the Anyone Protocol's terms, which a hidden service needs.
    pub accept_anyone_terms: bool,
    /// Where the connector listens.
    pub listen: String,
    /// The network profile the chain settings come from.
    pub network: Profile,
    /// The EVM chain it settles on, if any.
    pub evm: Option<Evm>,
    /// The Solana chain it settles on, if the operator opted in.
    pub solana: Option<Solana>,
    /// Whether the connector may peer toward a plain `http://` address, which it refuses
    /// by default: a trial on one machine, where nothing is encrypted.
    pub plaintext_peers: bool,
    /// The faucet `toon wallet fund` asks, if the network has one.
    pub faucet_url: Option<String>,
    /// The `/ilp` URL of the network's connector, which `toon join` peers toward.
    pub connector_url: Option<String>,
    /// The websocket URL of the network's relay, which `toon join` makes one the agent reads.
    pub relay_url: Option<String>,
    /// The spending limit, signed into `limits.json` at `init`.
    pub limits: crate::spending::Limits,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evm {
    /// The EIP-155 chain id, which names the connector's settlement table and which the
    /// connector checks against `eth_chainId` when it starts (connector ADR 0086).
    pub chain_id: u64,
    pub rpc_url: String,
    pub token: String,
    pub decimals: u8,
    /// The short code of the token, such as `USDC`; none for a custom token with no stated code.
    pub asset_code: Option<String>,
    pub asset_name: String,
    pub asset_version: String,
    pub transfer_method: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Solana {
    pub rpc_url: String,
    pub token: String,
    pub decimals: u8,
}

/// What the relay does with an event that carries an expiration (NIP-40).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Expiry {
    /// Drop it once it has expired.
    #[default]
    Honour,
    /// Keep it for ever.
    Ignore,
}

impl Expiry {
    pub fn as_str(self) -> &'static str {
        match self {
            Expiry::Honour => "honour",
            Expiry::Ignore => "ignore",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "honour" => Some(Expiry::Honour),
            "ignore" => Some(Expiry::Ignore),
            _ => None,
        }
    }
}

/// What the operator set for the relay. The relay reads them when it starts. The price of
/// a write is the connector's, on the relay's route: the relay's `App`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RelaySettings {
    pub name: Option<String>,
    pub description: Option<String>,
    pub expiry: Expiry,
    /// Ids of events, in hex, that the relay refuses and sweeps from storage.
    pub blocklist: Vec<String>,
    /// What the connector's subscribe route charges for a packet, which is what a packet
    /// credits (ADR 0005). Set together with `broadcast_price`, or not at all: the relay
    /// sells its live feed when it has both.
    pub subscribe_price: Option<u64>,
    /// What the relay debits for each event it broadcasts to a subscriber.
    pub broadcast_price: Option<u64>,
}

impl RelaySettings {
    /// The subscribe price and the broadcast price, when the relay sells its live feed.
    pub fn selling(&self) -> Option<(u64, u64)> {
        self.subscribe_price.zip(self.broadcast_price)
    }

    /// The environment the relay is started with, besides its identity key. A setting
    /// the operator never made is not passed, so the relay keeps its own default.
    /// `subscribe_address` is where the connector's subscribe route is, passed when the
    /// relay sells its feed.
    pub fn env(&self, subscribe_address: &str) -> Vec<(String, String)> {
        // A wrap is served only to the key it is addressed to, on
        // every agent node's relay and whatever the operator has set.
        let mut env = vec![("TOON_NIP17_RECIPIENT_ONLY".into(), "true".into())];
        if let Some(name) = &self.name {
            env.push(("TOON_RELAY_NAME".into(), name.clone()));
        }
        if let Some(description) = &self.description {
            env.push(("TOON_RELAY_DESCRIPTION".into(), description.clone()));
        }
        // The relay enforces expiry unless this is exactly `false`.
        if self.expiry == Expiry::Ignore {
            env.push(("TOON_ENFORCE_EXPIRATION".into(), "false".into()));
        }
        if !self.blocklist.is_empty() {
            env.push(("TOON_BLOCKED_EVENT_IDS".into(), self.blocklist.join(",")));
        }
        if let Some((_, broadcast)) = self.selling() {
            env.push((
                "TOON_SUBSCRIBE_ILP_ADDRESS".into(),
                subscribe_address.into(),
            ));
            env.push(("TOON_BROADCAST_PRICE".into(), broadcast.to_string()));
        }
        env
    }

    fn json(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "expiry": self.expiry.as_str(),
            // Not `blocklist`: a state written when that held public keys must not hand
            // them to the relay as event ids.
            "blocked_event_ids": self.blocklist,
            "subscribe_price": self.subscribe_price,
            "broadcast_price": self.broadcast_price,
        })
    }

    fn from_json(value: &Value) -> Option<Self> {
        let optional = |key: &str| match &value[key] {
            Value::Null => Some(None),
            text => text.as_str().map(|text| Some(text.to_owned())),
        };
        Some(Self {
            name: optional("name")?,
            description: optional("description")?,
            expiry: Expiry::from_name(value["expiry"].as_str()?)?,
            // Absent in a state written before the blocklist held event ids.
            blocklist: match value.get("blocked_event_ids") {
                None => Vec::new(),
                Some(ids) => ids
                    .as_array()?
                    .iter()
                    .map(|id| id.as_str().map(str::to_owned))
                    .collect::<Option<_>>()?,
            },
            // Absent in a state written before the live feed could be sold.
            subscribe_price: value["subscribe_price"].as_u64(),
            broadcast_price: value["broadcast_price"].as_u64(),
        })
    }
}

/// One TOON app as the operator asked for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToonApp {
    pub name: String,
    /// The index of the wallet's keys this app's connector uses.
    pub connector: u32,
    /// The address segment of the connector, from its identity public key (ADR 0006).
    pub segment: String,
    pub reach: Reach,
    pub listen: String,
    pub evm: Option<Evm>,
    pub solana: Option<Solana>,
    /// Whether the connector may peer toward a plain `http://` address.
    pub plaintext_peers: bool,
    /// The apps behind the connector.
    pub apps: Vec<App>,
    /// How the relay behind it is set, if it has one.
    pub relay: RelaySettings,
    /// The tip route of this TOON app's connector, if the operator turned tips on here.
    pub tip: Option<Tip>,
    /// The zk edge settings of this TOON app's connector, if the operator made it one.
    pub zk_edge: Option<ZkEdge>,
}

/// The asset code a vault's native MINA has under SLIP-44, in the connector's spelling of it.
const MINA_SLIP44: u32 = 12_586;

/// Native MINA's decimals: what a zk edge prices in is nanomina.
const MINA_DECIMALS: u32 = 9;

/// The genesis prefix of the Solana clusters whose token a profile names, which the connector
/// reads a Solana token's network from. The sandbox's cluster has none that is fixed.
const SOLANA_CLUSTERS: [(&str, &str); 2] = [
    // Devnet's test USDC.
    (
        "34eSxY7qxQ4GzyhDJ8GpUcTz1WWzruGbJbR8q6TtxfQU",
        "EtWTRABZaYq6iMfeYKouRu166VU2xqa1",
    ),
    // USDC on mainnet-beta.
    (
        "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
        "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp",
    ),
];

/// A TOON app's connector as a zk edge (ADR 0016): the `[zk_note]` table as the operator set it,
/// and the rate out of MINA its forwards cross at. The connector validates every field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZkEdge {
    /// The vault's zkApp address, `B62…`.
    pub vault: String,
    /// `mina:devnet` or `mina:mainnet`.
    pub network: String,
    pub graphql_url: String,
    pub archive_url: String,
    /// The zk allowance budgets offered, in nanomina.
    pub tiers: Vec<u64>,
    /// The longest a zk allowance lives, in seconds.
    pub zk_allowance_lifetime_secs: u64,
    /// The most the budgets of all open zk allowances may add up to, in nanomina.
    pub open_budget_cap: u64,
    /// Nanomina per subsidy period for subsidised zk allowances; 0 offers none.
    pub subsidy_budget: u64,
    /// Whole settlement tokens per MINA; none for a TOON app that settles on no chain.
    pub rate: Option<Rate>,
}

/// A rate as the operator writes it: whole settlement tokens per MINA, in lowest terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rate {
    pub numerator: u64,
    pub denominator: u64,
}

fn gcd(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

impl Rate {
    /// A decimal such as `0.40` or a fraction such as `2/5`, above zero.
    pub fn parse(text: &str) -> Result<Self, String> {
        let bad = || {
            format!(
                "{text:?} is not a rate: write whole settlement tokens per MINA, above zero, as \
                 a decimal such as 0.40 or a fraction such as 2/5"
            )
        };
        let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
        let (numerator, denominator) = match text.split_once('/') {
            Some((n, d)) if digits(n) && digits(d) => (n.parse().ok(), d.parse().ok()),
            Some(_) => (None, None),
            None => {
                let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
                let whole = if whole.is_empty() && !fraction.is_empty() {
                    "0"
                } else {
                    whole
                };
                if !digits(whole) || !(fraction.is_empty() || digits(fraction)) {
                    (None, None)
                } else {
                    let scale = u32::try_from(fraction.len()).ok();
                    (
                        format!("{whole}{fraction}").parse::<u64>().ok(),
                        scale.and_then(|scale| 10u64.checked_pow(scale)),
                    )
                }
            }
        };
        match (numerator, denominator) {
            (Some(n), Some(d)) if n > 0 && d > 0 => {
                let common = gcd(u128::from(n), u128::from(d)) as u64;
                Ok(Self {
                    numerator: n / common,
                    denominator: d / common,
                })
            }
            _ => Err(bad()),
        }
    }

    /// The rate in base units of a token with `decimals` per nanomina, in lowest terms: what a
    /// `[[rates]]` row says. None if it does not fit the connector's numbers.
    fn per_base_unit(self, decimals: u8) -> Option<(u64, u64)> {
        let numerator = u128::from(self.numerator) * 10u128.checked_pow(decimals.into())?;
        let denominator = u128::from(self.denominator) * 10u128.pow(MINA_DECIMALS);
        let common = gcd(numerator, denominator);
        Some((
            u64::try_from(numerator / common).ok()?,
            u64::try_from(denominator / common).ok()?,
        ))
    }
}

impl std::fmt::Display for Rate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.numerator, self.denominator)
    }
}

impl ZkEdge {
    fn json(&self) -> Value {
        json!({
            "vault": self.vault,
            "network": self.network,
            "graphql_url": self.graphql_url,
            "archive_url": self.archive_url,
            "tiers": self.tiers,
            "zk_allowance_lifetime_secs": self.zk_allowance_lifetime_secs,
            "open_budget_cap": self.open_budget_cap,
            "subsidy_budget": self.subsidy_budget,
            "rate": self.rate.map(|rate| rate.to_string()),
        })
    }

    fn from_json(value: &Value) -> Option<Self> {
        let text = |key: &str| value[key].as_str().map(str::to_owned);
        Some(Self {
            vault: text("vault")?,
            network: text("network")?,
            graphql_url: text("graphql_url")?,
            archive_url: text("archive_url")?,
            tiers: value["tiers"]
                .as_array()?
                .iter()
                .map(Value::as_u64)
                .collect::<Option<_>>()?,
            zk_allowance_lifetime_secs: value["zk_allowance_lifetime_secs"].as_u64()?,
            open_budget_cap: value["open_budget_cap"].as_u64()?,
            subsidy_budget: value["subsidy_budget"].as_u64()?,
            rate: match &value["rate"] {
                Value::Null => None,
                rate => Some(Rate::parse(rate.as_str()?).ok()?),
            },
        })
    }

    /// The vault's asset, as the connector spells it.
    fn asset(&self) -> String {
        format!("{}/slip44:{MINA_SLIP44}", self.network)
    }
}

/// What a zk edge setting the connector cannot be given says.
fn zk_invalid(message: String) -> Error {
    Error {
        nothing_sent: false,
        unanswered: None,
        code: ErrorCode::ZkEdgeInvalid,
        message,
    }
}

/// The tables that make the connector of `app` a zk edge: `[zk_note]`, and the rate out of
/// MINA into each settlement table's token with the `[[tokens]]` and `[rate_guards]` the
/// connector reads a rate with. Nothing for a TOON app that is not one.
fn zk_tables(
    zk: &ZkEdge,
    app: &ToonApp,
    files: &ConnectorFiles,
    overlay: Option<&Overlay>,
) -> Result<String, Error> {
    let key_hash = connector_zk_note_mina::carried_key_hash().map_err(|error| Error {
        nothing_sent: false,
        unanswered: None,
        code: ErrorCode::ConnectorFailed,
        message: format!("This build has no request key for a zk edge: {error}."),
    })?;
    // One transport for both endpoints: through the overlay unless both are plain HTTP on
    // this machine, as a settlement table's RPC is.
    let via = overlay.is_some()
        && !(overlay::is_local_plain(&zk.graphql_url) && overlay::is_local_plain(&zk.archive_url));
    let tiers: Vec<String> = zk.tiers.iter().map(u64::to_string).collect();
    let mut out = format!(
        "\n[zk_note]\nvault = {}\nnetwork = {}\ngraphql_url = {}\narchive_url = {}\n{}\
         state_key_file = {}\nverification_key_hash = {}\ntiers = [{}]\n\
         allowance_lifetime_secs = {}\nopen_budget_cap = {}\nsubsidy_budget = {}\n",
        string(&zk.vault),
        string(&zk.network),
        string(&zk.graphql_url),
        string(&zk.archive_url),
        if via {
            "rpc_via_socks_proxy = true\n"
        } else {
            ""
        },
        string(&files.zk_state_key.to_string_lossy()),
        string(&key_hash),
        tiers.join(", "),
        zk.zk_allowance_lifetime_secs,
        zk.open_budget_cap,
        zk.subsidy_budget,
    );
    let Some(rate) = zk.rate else {
        // A TOON app that settles somewhere is refused by the connector, naming the pair.
        return Ok(out);
    };
    let mut tokens = Vec::new();
    if let Some(evm) = &app.evm {
        tokens.push((
            format!("eip155:{}/erc20:{}", evm.chain_id, evm.token),
            evm.decimals,
        ));
    }
    if let Some(solana) = &app.solana {
        let Some((_, genesis)) = SOLANA_CLUSTERS
            .iter()
            .find(|(mint, _)| *mint == solana.token)
        else {
            return Err(zk_invalid(format!(
                "{} settles in the Solana token {}, on a cluster with no genesis hash `toon` \
                 knows to name it by, so no rate out of MINA can be declared into it. A zk edge \
                 settles on Solana only in a profile's own token.",
                app.name, solana.token
            )));
        };
        tokens.push((
            format!("solana:{genesis}/token:{}", solana.token),
            solana.decimals,
        ));
    }
    if tokens.is_empty() {
        return Ok(out);
    }
    for (asset, _) in &tokens {
        out.push_str(&format!("\n[[tokens]]\nasset = {}\n", string(asset)));
    }
    for (asset, decimals) in &tokens {
        let (numerator, denominator) = rate.per_base_unit(*decimals).ok_or_else(|| {
            zk_invalid(format!(
                "The rate {rate} tokens per MINA is too fine to write in base units of {asset}."
            ))
        })?;
        out.push_str(&format!(
            "\n[[rates]]\nfrom = {}\nto = {}\nrate = {{ numerator = {numerator}, denominator = \
             {denominator} }}\n",
            string(&zk.asset()),
            string(asset),
        ));
    }
    // The rate is static, so the guards keep no spread of their own: the operator builds it
    // into the rate (ADR 0016). They bound only what nothing here produces, a quoted rate.
    out.push_str(
        "\n[rate_guards]\nspread = { numerator = 0, denominator = 1 }\nttl_secs = 60\n\
         max_move = { numerator = 1, denominator = 10 }\n",
    );
    Ok(out)
}

/// The tip route of a TOON app (ADR 0013): a route the supervisor itself is the app behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tip {
    /// What a packet to the route has to carry at least.
    pub minimum: u64,
    /// The loopback port the supervisor serves the route's app on. Picked when tips are turned
    /// on, and bound again by every supervisor, as a connector's port is.
    pub port: u16,
}

impl Tip {
    fn json(self) -> Value {
        json!({ "minimum": self.minimum, "port": self.port })
    }

    fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            minimum: value["minimum"].as_u64()?,
            port: u16::try_from(value["port"].as_u64()?).ok()?,
        })
    }
}

impl ToonApp {
    /// The address of the TOON app's connector.
    pub fn address(&self) -> String {
        connector_address(&self.segment)
    }

    /// The CAIP-2 networks the TOON app's connector settles on, which a peering names one of.
    pub fn networks(&self) -> crate::operator::Networks {
        use crate::operator::Settles;
        crate::operator::Networks {
            evm: self.evm.as_ref().map_or(Settles::Nowhere, |evm| {
                Settles::On(format!("eip155:{}", evm.chain_id))
            }),
            solana: self.solana.as_ref().map_or(Settles::Nowhere, |solana| {
                SOLANA_CLUSTERS
                    .iter()
                    .find(|(mint, _)| *mint == solana.token)
                    .map_or(Settles::Unnamed, |(_, genesis)| {
                        Settles::On(format!("solana:{genesis}"))
                    })
            }),
        }
    }

    /// The prefix of the relay's paid write: its route if it has a relay, else where the
    /// route would be.
    pub fn relay_prefix(&self) -> String {
        self.apps
            .iter()
            .find(|app| app.source == Source::Relay)
            .map_or_else(
                || relay_write_prefix(&self.segment),
                |relay| relay.prefix.clone(),
            )
    }
}

/// Where an app comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// The relay, run from the relay image the CLI ships with.
    Relay,
    /// A container image the supervisor runs.
    Image(String),
    /// A URL the operator already serves: the supervisor runs nothing.
    Url(String),
}

/// One app behind a connector, and the route that delivers to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct App {
    pub name: String,
    pub source: Source,
    /// The ILP address prefix the connector terminates at this app.
    pub prefix: String,
    /// What a client pays the connector for a packet on that route.
    pub price: u64,
    /// What a client should send the app, as the operator wrote it. The connector publishes
    /// it on the route and never reads it.
    pub request: Option<Value>,
    /// What the operator allowed the app when adding it (ADR 0011).
    pub allowances: Allowances,
    /// The runtime docker starts the app's container under, `None` for docker's own. Settled
    /// when the app is added (ADR 0011). Not an allowance, so it is kept beside them.
    pub runtime: Option<String>,
    /// The variables the operator gave the app (ADR 0012).
    pub variables: BTreeMap<String, String>,
    /// The names of the secrets given as variables. Their contents are in the home, in
    /// `AppFiles::secrets_dir`, and never here.
    pub secret_variables: Vec<String>,
    /// The paths in the container of the secrets given as files, in the order the copies
    /// are numbered.
    pub secret_files: Vec<String>,
    /// How many times the operator has given the app secrets since it was added. A secret's
    /// contents are never compared, so this is how a reload tells that one was given again.
    pub secret_revision: u64,
}

impl App {
    /// The relay, with the price and the address it has when nothing is changed.
    pub fn relay(segment: &str) -> Self {
        Self {
            name: RELAY.into(),
            source: Source::Relay,
            prefix: relay_write_prefix(segment),
            price: RELAY_WRITE_PRICE,
            request: None,
            allowances: Allowances::default(),
            runtime: None,
            variables: BTreeMap::new(),
            secret_variables: Vec::new(),
            secret_files: Vec::new(),
            secret_revision: 0,
        }
    }

    /// The prefix of the route that delivers to the relay's subscribe endpoint.
    pub fn subscribe_prefix(&self) -> String {
        relay_subscribe_prefix(&self.prefix)
    }

    fn json(&self) -> Value {
        let mut value = self.source_json();
        if let Some(request) = &self.request {
            value["request"] = request.clone();
        }
        if !self.allowances.is_default() {
            let allowed = &self.allowances;
            let mut allow = json!({});
            if allowed.egress {
                allow["egress"] = json!(true);
            }
            if !allowed.scratch.is_empty() {
                allow["scratch"] = json!(allowed.scratch);
            }
            if let Some(memory) = allowed.memory {
                allow["memory"] = json!(memory);
            }
            if let Some(cpus) = allowed.cpus {
                allow["cpus"] = json!(cpus);
            }
            if let Some(pids) = allowed.pids {
                allow["pids"] = json!(pids);
            }
            value["allow"] = allow;
        }
        if let Some(runtime) = &self.runtime {
            value["runtime"] = json!(runtime);
        }
        if !self.variables.is_empty() {
            value["env"] = json!(self.variables);
        }
        if !self.secret_variables.is_empty() || !self.secret_files.is_empty() {
            value["secrets"] = json!({
                "variables": self.secret_variables, "files": self.secret_files,
            });
            if self.secret_revision > 0 {
                value["secrets"]["revision"] = json!(self.secret_revision);
            }
        }
        value
    }

    fn source_json(&self) -> Value {
        match &self.source {
            Source::Relay => {
                json!({ "name": self.name, "price": self.price, "prefix": self.prefix })
            }
            Source::Image(image) => json!({
                "name": self.name, "image": image, "prefix": self.prefix, "price": self.price,
            }),
            Source::Url(url) => json!({
                "name": self.name, "url": url, "prefix": self.prefix, "price": self.price,
            }),
        }
    }

    fn from_json(value: &Value) -> Option<Self> {
        let name = value["name"].as_str()?.to_owned();
        let price = value["price"].as_u64()?;
        let prefix = value["prefix"].as_str()?.to_owned();
        let source = if let Some(image) = value["image"].as_str() {
            Source::Image(image.to_owned())
        } else if let Some(url) = value["url"].as_str() {
            Source::Url(url.to_owned())
        } else {
            Source::Relay
        };
        Some(Self {
            name,
            source,
            prefix,
            price,
            request: value
                .get("request")
                .filter(|request| request.is_object())
                .cloned(),
            allowances: Allowances {
                egress: value["allow"]["egress"].as_bool().unwrap_or(false),
                scratch: value["allow"]["scratch"]
                    .as_array()
                    .map(|paths| {
                        paths
                            .iter()
                            .filter_map(|path| path.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default(),
                memory: value["allow"]["memory"].as_u64(),
                cpus: value["allow"]["cpus"].as_f64(),
                pids: value["allow"]["pids"].as_u64(),
            },
            runtime: value["runtime"].as_str().map(str::to_owned),
            variables: value["env"]
                .as_object()
                .map(|variables| {
                    variables
                        .iter()
                        .filter_map(|(name, value)| {
                            Some((name.clone(), value.as_str()?.to_owned()))
                        })
                        .collect()
                })
                .unwrap_or_default(),
            secret_variables: strings(&value["secrets"]["variables"]),
            secret_files: strings(&value["secrets"]["files"]),
            secret_revision: value["secrets"]["revision"].as_u64().unwrap_or(0),
        })
    }
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// `request` as the value of a TOML inline table, or why a TOML table cannot carry it.
pub fn request_toml(request: &Value) -> Result<String, String> {
    if !request.is_object() {
        return Err("it must be one JSON object".into());
    }
    toml_value(request)
}

fn toml_value(value: &Value) -> Result<String, String> {
    match value {
        Value::Null => Err("a TOML table cannot carry `null`".into()),
        Value::Bool(flag) => Ok(flag.to_string()),
        Value::Number(number) => {
            if number.is_u64() && number.as_u64() > Some(i64::MAX as u64) {
                return Err(format!("{number} is too large for a TOML integer"));
            }
            let text = number.to_string();
            let plain = number.is_i64() || number.is_u64();
            Ok(if plain || text.contains(['.', 'e', 'E']) {
                text
            } else {
                format!("{text}.0")
            })
        }
        Value::String(text) => Ok(string(text)),
        Value::Array(items) => Ok(format!(
            "[{}]",
            items
                .iter()
                .map(toml_value)
                .collect::<Result<Vec<_>, _>>()?
                .join(", ")
        )),
        Value::Object(members) => Ok(format!(
            "{{ {} }}",
            members
                .iter()
                .map(|(key, member)| Ok(format!("{} = {}", string(key), toml_value(member)?)))
                .collect::<Result<Vec<_>, String>>()?
                .join(", ")
        )),
    }
}

/// The agent node's state: every TOON app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub network: Profile,
    /// Where `toon wallet fund` asks for funds; the networks without a faucet have none.
    pub faucet_url: Option<String>,
    /// The network's connector, as the profile or `init` names it; none if it names none.
    pub connector_url: Option<String>,
    /// The network's relay, as the profile or `init` names it; none if it names none.
    pub relay_url: Option<String>,
    /// The network this agent node has joined: none until `toon join`.
    pub joined: Option<String>,
    /// The relays the agent reads: those of the networks it has joined.
    pub reads: Vec<String>,
    /// The connector URL each peering made by `toon peer add` reaches, by the peering's id.
    /// The connector's listing carries no URL, so this is how a custom id is recognised.
    pub peerings: BTreeMap<String, String>,
    pub toon_apps: Vec<ToonApp>,
}

fn io(path: &Path, source: std::io::Error) -> Error {
    Error {
        nothing_sent: false,
        unanswered: None,
        code: ErrorCode::Io,
        message: format!("{}: {source}.", path.display()),
    }
}

/// What a command that needs an agent node says when `home` has none.
pub fn no_agent_node(home: &Path) -> Error {
    Error {
        nothing_sent: false,
        unanswered: None,
        code: ErrorCode::NoAgentNode,
        message: format!("No agent node at {}. Run `toon init`.", home.display()),
    }
}

pub fn state_path(home: &Path) -> PathBuf {
    home.join("state.json")
}

/// The wallet's operator write key, written once by `init`. The connector verifies writes
/// with ed25519, and this file holds the 32 bytes the wallet derived, read as an ed25519
/// secret key.
pub fn operator_key(home: &Path) -> PathBuf {
    home.join("operator.key")
}

/// The files of one connector's key material, config, state directory and log.
pub struct ConnectorFiles {
    /// The bearer token the connector's operator surface wants on every read.
    pub bearer_token: PathBuf,
    /// The public keys it accepts a signed write from: the wallet's operator write key.
    pub write_keys: PathBuf,
    /// The agent keys granted on this connector, with their scope, limits and expiry. The
    /// connector reads it again on every signed request, so a change needs no restart.
    pub controller_keys: PathBuf,
    pub identity_key: PathBuf,
    pub settlement_key: PathBuf,
    pub solana_settlement_key: PathBuf,
    /// The key a hidden service's onion endpoint is made of.
    pub onion_key: PathBuf,
    /// The Mina secret key a zk edge signs successor states with, in base58.
    pub zk_state_key: PathBuf,
    pub config: PathBuf,
    pub state_dir: PathBuf,
    pub log: PathBuf,
}

impl ConnectorFiles {
    pub fn of(home: &Path, connector: u32) -> Self {
        let dir = home.join("connectors").join(connector.to_string());
        Self {
            bearer_token: dir.join("operator-bearer-token"),
            write_keys: dir.join("operator-write-keys"),
            controller_keys: dir.join("operator-controller-keys"),
            identity_key: dir.join("identity.key"),
            settlement_key: dir.join("settlement.key"),
            solana_settlement_key: dir.join("settlement-solana.key"),
            onion_key: dir.join("onion.key"),
            zk_state_key: dir.join("zk-state.key"),
            config: dir.join("connector.toml"),
            state_dir: dir.join("state"),
            log: dir.join("connector.log"),
        }
    }
}

/// The files of one app behind a connector: the identity key the wallet hands it, and
/// the directory it keeps its data in.
pub struct AppFiles {
    pub identity_key: PathBuf,
    pub data_dir: PathBuf,
    /// Where the copies of the app's secrets are kept: not under the data directory.
    pub secrets_dir: PathBuf,
}

impl AppFiles {
    pub fn of(home: &Path, app: &str) -> Self {
        let dir = home.join("apps").join(app);
        Self {
            identity_key: dir.join("identity.key"),
            data_dir: dir.join("data"),
            secrets_dir: dir.join("secrets"),
        }
    }
}

impl Reach {
    fn json(&self) -> Value {
        match self {
            Reach::Hidden => json!({ "mode": "hidden" }),
            Reach::Clearnet { hostname } => json!({ "mode": "clearnet", "hostname": hostname }),
        }
    }

    fn from_json(value: &Value) -> Option<Self> {
        match value["mode"].as_str()? {
            "hidden" => Some(Reach::Hidden),
            "clearnet" => Some(Reach::Clearnet {
                hostname: value["hostname"].as_str()?.to_owned(),
            }),
            _ => None,
        }
    }
}

/// The unit of a chain's settlement token: its asset code and its scale.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unit {
    pub code: String,
    pub decimals: u8,
}

impl Evm {
    /// The unit of this chain's settlement token, or none if the token has no stated code.
    pub fn unit(&self) -> Option<Unit> {
        Some(Unit {
            code: self.asset_code.clone()?,
            decimals: self.decimals,
        })
    }

    fn json(&self) -> Value {
        json!({
            "chain_id": self.chain_id,
            "rpc_url": self.rpc_url,
            "token": self.token,
            "decimals": self.decimals,
            "asset_code": self.asset_code,
            "asset_name": self.asset_name,
            "asset_version": self.asset_version,
            "transfer_method": self.transfer_method,
        })
    }

    /// `network` supplies the code of a state written before the asset code was kept,
    /// if that state settles in the profile's own token.
    fn from_json(value: &Value, network: Profile) -> Option<Self> {
        let text = |key: &str| value[key].as_str().map(str::to_owned);
        let token = text("token")?;
        Some(Self {
            // A state written before the chain id was kept settles on its profile's chain.
            chain_id: match &value["chain_id"] {
                Value::Null => network.evm().chain_id,
                id => id.as_u64()?,
            },
            rpc_url: text("rpc_url")?,
            decimals: u8::try_from(value["decimals"].as_u64()?).ok()?,
            asset_code: match &value["asset_code"] {
                Value::Null if value.get("asset_code").is_none() => {
                    let profile = network.evm();
                    profile
                        .token
                        .eq_ignore_ascii_case(&token)
                        .then_some(profile.asset_code)
                        .flatten()
                }
                Value::Null => None,
                code => Some(code.as_str()?.to_owned()),
            },
            token,
            asset_name: text("asset_name")?,
            asset_version: text("asset_version")?,
            transfer_method: text("transfer_method")?,
        })
    }
}

impl Solana {
    fn json(&self) -> Value {
        json!({ "rpc_url": self.rpc_url, "token": self.token, "decimals": self.decimals })
    }

    fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            rpc_url: value["rpc_url"].as_str()?.to_owned(),
            token: value["token"].as_str()?.to_owned(),
            decimals: u8::try_from(value["decimals"].as_u64()?).ok()?,
        })
    }
}

impl State {
    /// The state `init` records: one TOON app, the relay's, with the relay behind it.
    pub fn first(options: &Options, segment: &str) -> Self {
        Self {
            network: options.network,
            faucet_url: options.faucet_url.clone(),
            connector_url: options.connector_url.clone(),
            relay_url: options.relay_url.clone(),
            joined: None,
            reads: Vec::new(),
            peerings: BTreeMap::new(),
            toon_apps: vec![ToonApp {
                name: RELAY.into(),
                connector: 0,
                segment: segment.to_owned(),
                reach: options.reach.clone(),
                listen: options.listen.clone(),
                evm: options.evm.clone(),
                solana: options.solana.clone(),
                plaintext_peers: options.plaintext_peers,
                apps: vec![App::relay(segment)],
                relay: RelaySettings::default(),
                tip: None,
                zk_edge: None,
            }],
        }
    }

    fn json(&self) -> Value {
        let apps: Vec<Value> = self
            .toon_apps
            .iter()
            .map(|app| {
                json!({
                    "name": app.name,
                    "connector": app.connector,
                    "segment": app.segment,
                    "reach": app.reach.json(),
                    "listen": app.listen,
                    "evm": app.evm.as_ref().map(Evm::json),
                    "solana": app.solana.as_ref().map(Solana::json),
                    "plaintext_peers": app.plaintext_peers,
                    "apps": app.apps.iter().map(App::json).collect::<Vec<_>>(),
                    "relay": app.relay.json(),
                    "tip": app.tip.map(Tip::json),
                    "zk_edge": app.zk_edge.as_ref().map(ZkEdge::json),
                })
            })
            .collect();
        let mut value = json!({
            "version": 1,
            "network": self.network.name(),
            "faucet_url": self.faucet_url,
            "joined": self.joined,
            "reads": self.reads,
            "peerings": self.peerings,
            "toon_apps": apps,
        });
        // Only an override is recorded, so that the rest follows the profile of the release
        // that runs. `null` is kept: it means none.
        let object = value.as_object_mut().expect("a JSON object");
        if self.connector_url.as_deref() != self.network.connector_url() {
            object.insert("connector_url".into(), json!(self.connector_url));
        }
        if self.relay_url.as_deref() != self.network.relay_url() {
            object.insert("relay_url".into(), json!(self.relay_url));
        }
        value
    }

    fn from_json(value: &Value) -> Option<Self> {
        if value["version"] != 1 {
            return None;
        }
        let network = match &value["network"] {
            Value::Null => Profile::default(),
            network => Profile::from_name(network.as_str()?)?,
        };
        let toon_apps = value["toon_apps"]
            .as_array()?
            .iter()
            .map(|app| {
                Some(ToonApp {
                    name: app["name"].as_str()?.to_owned(),
                    connector: u32::try_from(app["connector"].as_u64()?).ok()?,
                    segment: app["segment"].as_str()?.to_owned(),
                    reach: Reach::from_json(&app["reach"])?,
                    listen: app["listen"].as_str()?.to_owned(),
                    evm: match &app["evm"] {
                        Value::Null => None,
                        evm => Some(Evm::from_json(evm, network)?),
                    },
                    solana: match &app["solana"] {
                        Value::Null => None,
                        solana => Some(Solana::from_json(solana)?),
                    },
                    // A state from before peerings has none.
                    plaintext_peers: app["plaintext_peers"].as_bool().unwrap_or(false),
                    apps: app["apps"]
                        .as_array()?
                        .iter()
                        .map(App::from_json)
                        .collect::<Option<_>>()?,
                    // A state written before the relay had settings has none.
                    relay: match &app["relay"] {
                        Value::Null => RelaySettings::default(),
                        relay => RelaySettings::from_json(relay)?,
                    },
                    // A state written before tips has none.
                    tip: match &app["tip"] {
                        Value::Null => None,
                        tip => Some(Tip::from_json(tip)?),
                    },
                    // A state written before zk edges has none.
                    zk_edge: match &app["zk_edge"] {
                        Value::Null => None,
                        zk_edge => Some(ZkEdge::from_json(zk_edge)?),
                    },
                })
            })
            .collect::<Option<Vec<_>>>()?;
        // An agent node starts as one TOON app, so a state with none is not one.
        if toon_apps.is_empty() {
            return None;
        }
        let faucet_url = match &value["faucet_url"] {
            Value::Null => None,
            url => Some(url.as_str()?.to_owned()),
        };
        // A state from before `join` names the profile's own connector and relay.
        // One that is `null` names none: a network with no connector or relay.
        let text = |name: &str, default: Option<&str>| match value.get(name) {
            None => Some(default.map(str::to_owned)),
            Some(Value::Null) => Some(None),
            Some(url) => url.as_str().map(|url| Some(url.to_owned())),
        };
        let joined = match &value["joined"] {
            Value::Null => None,
            name => Some(name.as_str()?.to_owned()),
        };
        // A URL the profile retired is read as the profile's current one.
        let current = |url: String, retired: &[&str], now: Option<&str>| match now {
            Some(now) if retired.contains(&url.as_str()) => now.to_owned(),
            _ => url,
        };
        let mut reads: Vec<String> = Vec::new();
        if let Value::Array(urls) = &value["reads"] {
            for url in urls {
                let url = current(
                    url.as_str()?.to_owned(),
                    network.retired_relay_urls(),
                    network.relay_url(),
                );
                if !reads.contains(&url) {
                    reads.push(url);
                }
            }
        } else if !value["reads"].is_null() {
            return None;
        }
        // A state written before peerings were recorded has none.
        let mut peerings = BTreeMap::new();
        match &value["peerings"] {
            Value::Null => {}
            Value::Object(members) => {
                for (id, url) in members {
                    peerings.insert(id.clone(), url.as_str()?.to_owned());
                }
            }
            _ => return None,
        }
        Some(Self {
            network,
            faucet_url,
            connector_url: text("connector_url", network.connector_url())?.map(|url| {
                current(
                    url,
                    network.retired_connector_urls(),
                    network.connector_url(),
                )
            }),
            relay_url: text("relay_url", network.relay_url())?
                .map(|url| current(url, network.retired_relay_urls(), network.relay_url())),
            joined,
            reads,
            peerings,
            toon_apps,
        })
    }

    /// The state in `home`, or `None` if there is no agent node there.
    pub fn load(home: &Path) -> Result<Option<Self>, Error> {
        let file = state_path(home);
        let text = match fs::read_to_string(&file) {
            Ok(text) => text,
            Err(source) if source.kind() == ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(io(&file, source)),
        };
        serde_json::from_str(&text)
            .ok()
            .and_then(|value| Self::from_json(&value))
            .map(Some)
            .ok_or_else(|| Error {
                nothing_sent: false,
                unanswered: None,
                code: ErrorCode::Io,
                message: format!("{} is not a state file this version reads.", file.display()),
            })
    }

    /// Record the state, replacing what was there.
    pub fn save(&self, home: &Path) -> Result<(), Error> {
        write(
            &state_path(home),
            format!("{:#}\n", self.json()).as_bytes(),
            0o600,
        )
    }
}

/// Write `bytes` to `path` in full or not at all, readable by this user only.
pub fn write(path: &Path, bytes: &[u8], mode: u32) -> Result<(), Error> {
    if let Some(parent) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(|source| io(parent, source))?;
    }
    let staged = path.with_extension(format!("{}.tmp", hex::encode(keystore::random::<8>()?)));
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&staged)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&staged, path));
    if let Err(source) = written {
        let _ = fs::remove_file(&staged);
        return Err(io(path, source));
    }
    Ok(())
}

/// The line that puts a settlement table's RPC on the overlay's proxy, if there is one.
/// The connector refuses plain http through a circuit, where an exit relay could rewrite the
/// answers, so a plain-http endpoint on this machine, which has nothing to hide from a
/// relay, is the one RPC that is dialed directly.
fn via_proxy(overlay: Option<&Overlay>, rpc_url: &str) -> &'static str {
    if overlay.is_some() && !overlay::is_local_plain(rpc_url) {
        "rpc_via_socks_proxy = true\n"
    } else {
        ""
    }
}

/// A TOML basic string. JSON's escapes are the ones TOML reads.
fn string(text: &str) -> String {
    // JSON leaves DEL raw, and a TOML basic string may not hold it.
    Value::from(text).to_string().replace('\u{7f}', "\\u007f")
}

/// The onion endpoint of `app`, if it is a hidden service whose key is there.
pub fn onion_endpoint(home: &Path, app: &ToonApp) -> Option<String> {
    if app.reach != Reach::Hidden {
        return None;
    }
    let key = fs::read(ConnectorFiles::of(home, app.connector).onion_key).ok()?;
    Some(overlay::address_of(key.as_slice().try_into().ok()?))
}

/// The URL clients reach a relay at, which a relay that sells its feed checks the `relay`
/// tag of an `AUTH` against: the public hostname, or the onion endpoint of a hidden
/// service with the port its relay is read on. None for a hidden service whose endpoint is
/// not known.
pub fn reached_at(reach: &Reach, onion: Option<&str>) -> Option<String> {
    match (reach, onion) {
        (Reach::Clearnet { hostname }, _) => Some(format!("wss://{hostname}")),
        (Reach::Hidden, Some(endpoint)) => {
            Some(format!("ws://{endpoint}:{}", overlay::RELAY_READ_PORT))
        }
        (Reach::Hidden, None) => None,
    }
}

/// What a hidden service's connector is told about the overlay.
pub struct Overlay {
    /// The SOCKS proxy all of its outbound traffic goes through.
    pub proxy: SocketAddr,
    /// Its onion endpoint, a host.
    pub endpoint: String,
}

/// `listen` with a port: a connector publishes where it can be paid, so it cannot be left
/// to the system to pick one when it binds. Port 0 is replaced by a port that is free now
/// and that the system does not hand out by itself (`ports::kept`), because it is bound
/// later, by every `toon up`.
pub fn concrete(listen: &str) -> Result<String, Error> {
    let Some((host, "0")) = listen.rsplit_once(':') else {
        return Ok(listen.to_owned());
    };
    let free = ports::kept(host).map_err(|source| Error {
        nothing_sent: false,
        unanswered: None,
        code: ErrorCode::Io,
        message: format!("{listen}: no free port: {source}."),
    })?;
    Ok(format!("{host}:{free}"))
}

/// The text of the connector config of `app`: a pure function of what it is given. It reads
/// no file, writes none and opens no port. `listen` is the concrete address the connector
/// binds, `operator` whether the operator surface is rendered, and `overlay` is the
/// overlay of a hidden service, none for any other. See `render` for `addresses`.
pub fn config_text(
    app: &ToonApp,
    addresses: &Addresses,
    overlay: Option<&Overlay>,
    files: &ConnectorFiles,
    listen: &str,
    operator: bool,
) -> Result<String, Error> {
    // `socks_proxy` is one top-level key, so it goes before the first table: all the
    // connector dials out goes through it, and `socks5h` because no local resolver
    // resolves an onion name.
    let socks = overlay
        .map(|overlay| {
            format!(
                "socks_proxy = {}\n",
                string(&format!("socks5h://{}", overlay.proxy))
            )
        })
        .unwrap_or_default();
    // A hidden service is paid at its onion endpoint, over HTTP and BTP. A clearnet
    // app is paid at its hostname over HTTPS: the certificate and the reverse proxy
    // that answer there are the operator's, and its loopback listen address is not
    // reachable from outside (and is plain http, which a TLS-only connector refuses).
    // Any other connector is paid at the address it listens on.
    let (http_endpoint, btp_endpoint) = match (overlay, &app.reach) {
        (Some(overlay), _) => (
            format!("http://{}/ilp", overlay.endpoint),
            format!(
                "btp_endpoint = {}\n",
                string(&format!("ws://{}/ilp/btp", overlay.endpoint))
            ),
        ),
        (None, Reach::Clearnet { hostname }) => {
            (format!("https://{hostname}/ilp"), String::new())
        }
        (None, _) => (format!("http://{listen}/ilp"), String::new()),
    };
    // Every connector is peerable: another operator can peer toward it. A peer reads
    // where to pay it from the connector's self-description, so the connector must be
    // told its own address, and `peer_expose` is a root key, which TOML wants first.
    let mut config = format!(
        "# Rendered by `toon` from state.json. Edits here are overwritten.\n\
         client_edge_addr = {}\nstate_dir = {}\npeer_expose = \"http\"\n{}{socks}\n\
         [node]\naddresses = [{}]\nhttp_endpoint = {}\n{btp_endpoint}\n\
         [signer]\nkey_file = {}\n",
        string(listen),
        string(&files.state_dir.to_string_lossy()),
        if app.plaintext_peers {
            "peer_allow_plaintext_endpoints = true\n"
        } else {
            ""
        },
        string(&app.address()),
        string(&http_endpoint),
        string(&files.identity_key.to_string_lossy()),
    );
    for behind in &app.apps {
        let reached = addresses
            .iter()
            .find(|(name, _)| *name == behind.name)
            .map(|(_, address)| address);
        let (handler, ephemeral) = match (&behind.source, reached) {
            (Source::Url(url), _) => (url.clone(), None),
            // The relay is paid to write to, and takes a free ephemeral write beside it.
            (Source::Relay, Some(relay)) => (
                format!("http://{relay}/write"),
                Some(format!("http://{relay}/write-ephemeral")),
            ),
            (Source::Image(_), Some(address)) => (format!("http://{address}/"), None),
            (_, None) => continue,
        };
        config.push_str(&format!(
            "\n[[routes]]\nprefix = {}\nhandler_url = {}\nprice = {}\n",
            string(&behind.prefix),
            string(&handler),
            behind.price,
        ));
        if let Some(request) = &behind.request {
            let table = request_toml(request).map_err(|why| Error {
                code: ErrorCode::Usage,
                message: format!("The request of {} cannot be written: {why}.", behind.name),
                nothing_sent: false,
                unanswered: None,
            })?;
            config.push_str(&format!("request = {table}\n"));
        }
        if let Some(ephemeral) = ephemeral {
            config.push_str(&format!(
                "\n[[routes]]\nprefix = {}\nhandler_url = {}\nprice = 0\n",
                string(&relay_ephemeral_prefix(&app.segment)),
                string(&ephemeral),
            ));
        }
        // A relay that sells its live feed has a third route, at a flat price: one packet
        // credits exactly that.
        if let (Source::Relay, Some((price, _)), Some(relay)) =
            (&behind.source, app.relay.selling(), reached)
        {
            config.push_str(&format!(
                "\n[[routes]]\nprefix = {}\nhandler_url = {}\nprice = {price}\n",
                string(&behind.subscribe_prefix()),
                string(&format!("http://{relay}/subscribe")),
            ));
        }
    }
    // The tip route ends at the supervisor itself, on loopback, and is paid whatever arrives.
    if let Some(tip) = app.tip {
        config.push_str(&format!(
            "\n[[routes]]\nprefix = {}\nhandler_url = {}\nprice = {}\npayment = true\n",
            string(&tip_prefix(&app.segment)),
            string(&format!("http://127.0.0.1:{}/", tip.port)),
            tip.minimum,
        ));
    }
    if operator {
        config.push_str(&format!(
            "\n[operator]\nbearer_token_file = {}\nwrite_keys_file = {}\n\
             controller_keys_file = {}\npacket_history = {PACKET_HISTORY}\n",
            string(&files.bearer_token.to_string_lossy()),
            string(&files.write_keys.to_string_lossy()),
            string(&files.controller_keys.to_string_lossy()),
        ));
    }
    if let Some(evm) = &app.evm {
        config.push_str(&format!(
            "\n[settlement.eip155.{chain}]\nrpc_url = {}\ntoken_address = {}\ndecimals = {}\n\
             asset_eip712_name = {}\nasset_eip712_version = {}\nasset_transfer_method = {}\n{}\n\
             [settlement.eip155.{chain}.key]\nkey_file = {}\n",
            string(&evm.rpc_url),
            string(&evm.token),
            evm.decimals,
            string(&evm.asset_name),
            string(&evm.asset_version),
            string(&evm.transfer_method),
            via_proxy(overlay, &evm.rpc_url),
            string(&files.settlement_key.to_string_lossy()),
            chain = evm.chain_id,
        ));
    }
    if let Some(solana) = &app.solana {
        config.push_str(&format!(
            "\n[settlement.solana]\nrpc_url = {}\ntoken_address = {}\ndecimals = {}\n\
             min_sponsored_deposit = {}\n{}\n[settlement.solana.key]\nkey_file = {}\n",
            string(&solana.rpc_url),
            string(&solana.token),
            solana.decimals,
            10u64.pow(u32::from(solana.decimals)),
            via_proxy(overlay, &solana.rpc_url),
            string(&files.solana_settlement_key.to_string_lossy()),
        ));
    }
    if let Some(zk) = &app.zk_edge {
        config.push_str(&zk_tables(zk, app, files, overlay)?);
    }
    Ok(config)
}

/// Where an app's write port is reached, by the app's name.
pub type Addresses = [(String, SocketAddr)];

/// Render the connector config of `app` into `home` and check it with the connector's
/// own validation. `addresses` is where each app that runs is reached; a route is
/// rendered for an app that has no address yet only if the operator serves it. `overlay` is
/// what a hidden service is rendered with: an app that is one has no config without it, and
/// one that is not ignores it. The config is written whether or not it validates, so that the
/// error can be read against it; a caller that gets `Err` starts nothing.
pub fn render(
    home: &Path,
    app: &ToonApp,
    addresses: &Addresses,
    overlay: Option<&Overlay>,
) -> Result<ConnectorFiles, Error> {
    let overlay = match (&app.reach, overlay) {
        (Reach::Hidden, Some(overlay)) => Some(overlay),
        (Reach::Hidden, None) => {
            return Err(Error {
                nothing_sent: false,
                unanswered: None,
                code: ErrorCode::OverlayUnavailable,
                message: format!(
                    "{} is a hidden service and the overlay is not there to render it with.",
                    app.name
                ),
            })
        }
        (Reach::Clearnet { .. }, _) => None,
    };
    let files = ConnectorFiles::of(home, app.connector);
    let operator = write_operator_files(home, &files, &app.name)?;
    let listen = concrete(&app.listen)?;
    let config = config_text(app, addresses, overlay, &files, &listen, operator)?;
    write(&files.config, config.as_bytes(), 0o600)?;
    fs::create_dir_all(&files.state_dir).map_err(|source| io(&files.state_dir, source))?;
    connector_cli::load_config(&["toon connector", &files.config.to_string_lossy()]).map_err(
        |error| Error {
            nothing_sent: false,
            unanswered: None,
            code: ErrorCode::ConnectorFailed,
            message: format!("The connector would not accept its config: {error}"),
        },
    )?;
    Ok(files)
}

/// The files the connector's operator surface reads: a bearer token, made once and kept,
/// the allowlist of write keys, which is the public half of the wallet's operator
/// write key, and the list of agent keys granted on this TOON app; both are written again
/// every time. An agent node made before `init` wrote the
/// operator write key has none, and its connector runs without an operator surface, as it
/// did then: `false`.
fn write_operator_files(
    home: &Path,
    files: &ConnectorFiles,
    toon_app: &str,
) -> Result<bool, Error> {
    let key = operator_key(home);
    if !key.exists() {
        return Ok(false);
    }
    if !files.bearer_token.exists() {
        let token = hex::encode(keystore::random::<32>()?);
        write(&files.bearer_token, token.as_bytes(), 0o600)?;
    }
    let bytes = zeroize::Zeroizing::new(fs::read(&key).map_err(|source| io(&key, source))?);
    let secret: zeroize::Zeroizing<[u8; 32]> =
        zeroize::Zeroizing::new(bytes.as_slice().try_into().map_err(|_| Error {
            nothing_sent: false,
            unanswered: None,
            code: ErrorCode::Io,
            message: format!("{} is not a 32-byte key.", key.display()),
        })?);
    write(
        &files.write_keys,
        format!("{}\n", derive::operator_write_public_key(&secret)).as_bytes(),
        0o600,
    )?;
    crate::agent_key::write_connector_list(home, files, toon_app)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_plain_http_rpc_on_this_machine_skips_the_proxy() {
        let overlay = Overlay {
            proxy: "127.0.0.1:9050".parse().unwrap(),
            endpoint: "example.anon".into(),
        };
        for local in [
            "http://localhost:8545",
            "http://127.0.0.1:8545/",
            "http://[::1]:8545",
            "http://[::1]",
        ] {
            assert_eq!(via_proxy(Some(&overlay), local), "", "{local}");
        }
        for remote in [
            "https://localhost:8545",
            "http://rpc.example:8545",
            "http://[::2]:8545",
        ] {
            assert_ne!(via_proxy(Some(&overlay), remote), "", "{remote}");
        }
        assert_eq!(via_proxy(None, "https://rpc.example"), "");
    }

    /// A state as `value` writes the connector, relay and reads of a network.
    fn state_of(network: &str, extra: Value) -> Value {
        let mut value = json!({
            "version": 1,
            "network": network,
            "toon_apps": [{
                "name": "relay", "connector": 0, "segment": "relay",
                "reach": { "mode": "hidden" }, "listen": "127.0.0.1:1",
                "evm": null, "solana": null, "apps": [],
            }],
        });
        value
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        value
    }

    #[test]
    fn retired_devnet_urls_load_as_the_current_ones_and_are_not_saved_again() {
        let old = state_of(
            "devnet",
            json!({
                "connector_url": "https://proxy.relay.devnet.toonprotocol.dev/ilp",
                "relay_url": "wss://relay-ws.devnet.toonprotocol.dev",
                "reads": [
                    "wss://relay-ws.devnet.toonprotocol.dev",
                    "wss://relay.toonprotocol.dev",
                ],
            }),
        );

        let state = State::from_json(&old).unwrap();

        assert_eq!(
            state.connector_url.as_deref(),
            Some("https://toonprotocol.dev/ilp")
        );
        assert_eq!(
            state.relay_url.as_deref(),
            Some("wss://relay.toonprotocol.dev")
        );
        assert_eq!(state.reads, ["wss://relay.toonprotocol.dev"]);
        let saved = state.json();
        assert!(saved.get("connector_url").is_none(), "{saved}");
        assert!(saved.get("relay_url").is_none(), "{saved}");
        assert!(!saved.to_string().contains("relay-ws"), "{saved}");
    }

    #[test]
    fn an_override_is_saved_and_null_stays_none() {
        let other = state_of(
            "devnet",
            json!({ "connector_url": "https://other.example/ilp" }),
        );
        let state = State::from_json(&other).unwrap();
        assert_eq!(
            state.connector_url.as_deref(),
            Some("https://other.example/ilp")
        );
        assert_eq!(state.json()["connector_url"], "https://other.example/ilp");

        let hidden = state_of("sandbox", json!({ "connector_url": null }));
        let state = State::from_json(&hidden).unwrap();
        assert_eq!(state.connector_url, None);
        assert!(state.json()["connector_url"].is_null());
        assert_eq!(State::from_json(&state.json()).unwrap(), state);
    }

    #[test]
    fn a_state_from_before_chain_ids_settles_on_its_profiles_chain_and_saves_it() {
        let evm = |chain_id: Option<u64>| {
            let mut evm = json!({
                "rpc_url": "https://rpc.example", "token": "0xabc", "decimals": 6,
                "asset_name": "USDC", "asset_version": "2", "transfer_method": "eip3009",
            });
            if let Some(id) = chain_id {
                evm["chain_id"] = json!(id);
            }
            evm
        };
        let with = |network: &str, chain_id: Option<u64>| {
            let mut value = state_of(network, json!({}));
            value["toon_apps"][0]["evm"] = evm(chain_id);
            State::from_json(&value).unwrap()
        };
        let chain = |state: &State| state.toon_apps[0].evm.as_ref().unwrap().chain_id;

        assert_eq!(chain(&with("devnet", None)), 84_532);
        assert_eq!(chain(&with("mainnet", None)), 8_453);
        assert_eq!(chain(&with("sandbox", None)), 31_337);
        let kept = with("devnet", Some(31_337));
        assert_eq!(chain(&kept), 31_337);
        assert_eq!(kept.json()["toon_apps"][0]["evm"]["chain_id"], 31_337);
        assert_eq!(State::from_json(&kept.json()).unwrap(), kept);
    }

    #[test]
    fn peerings_are_saved_and_a_state_without_them_loads() {
        let state = State::from_json(&state_of("devnet", json!({}))).unwrap();
        assert!(state.peerings.is_empty());
        assert!(state.json()["peerings"].as_object().unwrap().is_empty());

        let recorded = state_of(
            "devnet",
            json!({ "peerings": { "first": "http://127.0.0.1:1/ilp" } }),
        );
        let state = State::from_json(&recorded).unwrap();
        assert_eq!(state.peerings["first"], "http://127.0.0.1:1/ilp");
        assert_eq!(State::from_json(&state.json()).unwrap(), state);
    }

    #[test]
    fn a_clearnet_app_advertises_its_hostname_over_https_not_its_listen_address() {
        let mut value = state_of("devnet", json!({}));
        value["toon_apps"][0]["reach"] =
            json!({ "mode": "clearnet", "hostname": "node.example" });
        value["toon_apps"][0]["listen"] = json!("127.0.0.1:7768");
        let state = State::from_json(&value).unwrap();
        let app = &state.toon_apps[0];

        let home = tempfile::tempdir().unwrap();
        let files = render(home.path(), app, &[], None).unwrap();
        let config = fs::read_to_string(&files.config).unwrap();

        assert!(
            config.contains("http_endpoint = \"https://node.example/ilp\""),
            "{config}"
        );
        assert!(!config.contains("http://127.0.0.1:7768/ilp"), "{config}");
    }

    #[test]
    fn a_hidden_app_still_advertises_its_onion_endpoint() {
        let state = State::from_json(&state_of("devnet", json!({}))).unwrap();
        let app = &state.toon_apps[0];
        let overlay = Overlay {
            proxy: "127.0.0.1:9050".parse().unwrap(),
            endpoint: "example.anon".into(),
        };

        let home = tempfile::tempdir().unwrap();
        let files = render(home.path(), app, &[], Some(&overlay)).unwrap();
        let config = fs::read_to_string(&files.config).unwrap();

        assert!(
            config.contains("http_endpoint = \"http://example.anon/ilp\""),
            "{config}"
        );
    }
}

#[cfg(test)]
mod render_tests {
    use super::*;

    /// One kind of TOON app, with where its apps are reached and what it is rendered with.
    struct Kind {
        name: &'static str,
        app: ToonApp,
        addresses: Vec<(String, SocketAddr)>,
        overlay: Option<Overlay>,
        operator: bool,
    }

    fn app(name: &str, reach: Reach) -> ToonApp {
        ToonApp {
            name: name.into(),
            connector: 0,
            segment: "seg".into(),
            reach,
            listen: "127.0.0.1:4100".into(),
            evm: None,
            solana: None,
            plaintext_peers: false,
            apps: Vec::new(),
            relay: RelaySettings::default(),
            tip: None,
            zk_edge: None,
        }
    }

    fn clearnet() -> Reach {
        Reach::Clearnet {
            hostname: "toon.example".into(),
        }
    }

    fn image(name: &str, prefix: &str) -> App {
        App {
            source: Source::Image("registry.example/shop:1".into()),
            name: name.into(),
            prefix: prefix.into(),
            price: 7,
            ..App::relay("seg")
        }
    }

    fn evm() -> Evm {
        Evm {
            chain_id: 31337,
            rpc_url: "http://127.0.0.1:8545".into(),
            token: "0x5FbDB2315678afecb367f032d93F642f64180aa3".into(),
            decimals: 6,
            asset_code: Some("USDC".into()),
            asset_name: "USD Coin".into(),
            asset_version: "2".into(),
            transfer_method: "eip3009".into(),
        }
    }

    fn solana() -> Solana {
        Solana {
            rpc_url: "http://127.0.0.1:8899".into(),
            token: "34eSxY7qxQ4GzyhDJ8GpUcTz1WWzruGbJbR8q6TtxfQU".into(),
            decimals: 6,
        }
    }

    fn at(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    #[test]
    fn a_toon_app_names_the_caip_2_network_of_each_chain_it_settles_on() {
        use crate::operator::Settles;
        let devnet = ToonApp {
            evm: Some(crate::profile::Profile::Devnet.evm()),
            solana: Some(crate::profile::Profile::Devnet.solana()),
            ..app("relay", clearnet())
        };
        let networks = devnet.networks();
        assert_eq!(networks.evm, Settles::On("eip155:84532".into()));
        assert_eq!(
            networks.solana,
            Settles::On("solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1".into())
        );
        // A sandbox's Solana cluster has a genesis of its own each time it starts.
        let sandbox = ToonApp {
            solana: Some(crate::profile::Profile::Sandbox.solana()),
            ..app("relay", clearnet())
        };
        let networks = sandbox.networks();
        assert_eq!(networks.evm, Settles::Nowhere);
        assert_eq!(networks.solana, Settles::Unnamed);
    }

    fn overlay() -> Overlay {
        Overlay {
            proxy: at(9050),
            endpoint: "abcdefghijklmnop.anon".into(),
        }
    }

    fn kinds() -> Vec<Kind> {
        let kind = |name, app, addresses, overlay, operator| Kind {
            name,
            app,
            addresses,
            overlay,
            operator,
        };
        let mut shop = app("shop", clearnet());
        shop.apps = vec![image("shop", "g.toon.seg.shop")];
        let mut hidden = app("hidden", Reach::Hidden);
        hidden.apps = vec![image("shop", "g.toon.seg.shop")];
        let mut relay = app("relay", clearnet());
        relay.apps = vec![App::relay("seg")];
        let mut selling = relay.clone();
        selling.relay.subscribe_price = Some(3);
        selling.relay.broadcast_price = Some(1);
        let mut tip = app("tip", clearnet());
        tip.tip = Some(Tip {
            minimum: 5,
            port: 4200,
        });
        let mut settling_evm = app("evm", clearnet());
        settling_evm.evm = Some(evm());
        let mut settling_solana = app("solana", clearnet());
        settling_solana.solana = Some(solana());
        let mut zk = app("zk", clearnet());
        zk.evm = Some(evm());
        zk.zk_edge = Some(ZkEdge {
            vault: "B62qkYa1o6Mj6uTTjDQCob7FYZspuhkm4RRQhgJg9j4koEBWiSrTQrS".into(),
            network: "mina:devnet".into(),
            graphql_url: "http://127.0.0.1:8080/graphql".into(),
            archive_url: "http://127.0.0.1:8081/graphql".into(),
            tiers: vec![100_000_000, 1_000_000_000],
            zk_allowance_lifetime_secs: 3600,
            open_budget_cap: 10_000_000_000,
            subsidy_budget: 0,
            rate: Some(Rate::parse("0.40").unwrap()),
        });
        vec![
            kind(
                "clearnet-image",
                shop,
                vec![("shop".into(), at(4101))],
                None,
                false,
            ),
            kind(
                "hidden",
                hidden,
                vec![("shop".into(), at(4101))],
                Some(overlay()),
                false,
            ),
            kind(
                "relay",
                relay,
                vec![("relay".into(), at(4102))],
                None,
                false,
            ),
            kind(
                "relay-selling",
                selling,
                vec![("relay".into(), at(4102))],
                None,
                false,
            ),
            kind("tip", tip, Vec::new(), None, false),
            kind(
                "operator",
                app("operator", clearnet()),
                Vec::new(),
                None,
                true,
            ),
            kind("evm", settling_evm, Vec::new(), None, false),
            kind("solana", settling_solana, Vec::new(), None, false),
            kind("zk-edge", zk, Vec::new(), None, false),
        ]
    }

    /// The text of `kind` for a home at `home`.
    fn text(kind: &Kind, home: &Path) -> String {
        let files = ConnectorFiles::of(home, kind.app.connector);
        config_text(
            &kind.app,
            &kind.addresses,
            kind.overlay.as_ref(),
            &files,
            &kind.app.listen,
            kind.operator,
        )
        .unwrap()
    }

    /// The table of `kind` that its test is about: removing it must fail the test.
    fn table(name: &str) -> &'static str {
        match name {
            "clearnet-image" | "hidden" => "[[routes]]",
            "relay" => "/write-ephemeral",
            "relay-selling" => "/subscribe",
            "tip" => "payment = true",
            "operator" => "[operator]",
            "evm" => "[settlement.eip155.31337]",
            "solana" => "[settlement.solana]",
            _ => "[zk_note]",
        }
    }

    /// Whether `connector_cli::load_config` accepts `text` written beside the key files it
    /// names.
    fn loads(kind: &Kind, text: &str) -> Result<(), String> {
        let home = tempfile::tempdir().unwrap();
        let files = ConnectorFiles::of(home.path(), kind.app.connector);
        let text = text.replace("{HOME}", &home.path().to_string_lossy());
        fs::create_dir_all(&files.state_dir).unwrap();
        for key in [
            &files.identity_key,
            &files.settlement_key,
            &files.solana_settlement_key,
        ] {
            fs::write(key, [7u8; 32]).unwrap();
        }
        fs::write(
            &files.zk_state_key,
            "EKEQc95PPQZnMY9d9p1vWjCqRNv5mP6ApwX2vWYvwEiGEEhVvkB8",
        )
        .unwrap();
        fs::write(&files.bearer_token, "token").unwrap();
        fs::write(&files.write_keys, format!("{}\n", "ab".repeat(32))).unwrap();
        fs::write(&files.controller_keys, "").unwrap();
        fs::write(&files.config, text).unwrap();
        connector_cli::load_config(&["toon connector", &files.config.to_string_lossy()])
            .map(drop)
            .map_err(|error| error.to_string())
    }

    fn check(name: &str) {
        let kind = kinds().into_iter().find(|kind| kind.name == name).unwrap();
        let text = text(&kind, Path::new("{HOME}"));
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/vectors/render")
            .join(format!("{name}.toml"));
        assert_eq!(
            text,
            fs::read_to_string(fixture).unwrap(),
            "the text of {name} changed"
        );
        loads(&kind, &text).unwrap_or_else(|error| panic!("{name}: {error}\n{text}"));
        // The test fails if the table it is about is gone, from the fixture or from the text.
        assert!(text.contains(table(name)), "{name}: no {}", table(name));
    }

    #[test]
    fn render_a_clearnet_connector_with_one_image_app() {
        check("clearnet-image");
    }

    #[test]
    fn render_a_hidden_service() {
        check("hidden");
    }

    #[test]
    fn render_a_relay_with_its_ephemeral_route() {
        check("relay");
    }

    #[test]
    fn render_a_relay_that_sells_its_feed() {
        check("relay-selling");
    }

    #[test]
    fn render_a_tip_route() {
        check("tip");
    }

    #[test]
    fn render_an_operator_surface() {
        check("operator");
    }

    #[test]
    fn render_evm_settlement() {
        check("evm");
    }

    #[test]
    fn render_solana_settlement() {
        check("solana");
    }

    #[test]
    fn render_a_zk_edge() {
        check("zk-edge");
    }
}
