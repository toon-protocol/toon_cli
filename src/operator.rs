//! The connector's operator surface, used the way a remote operator would use it.
//!
//! Reads carry the connector's bearer token. A write is signed with the wallet's
//! operator write key, whose public half the connector's config lists. Both go over
//! loopback to the address the supervisor says its connector listens on.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::{json, Value};
use zeroize::Zeroizing;

use crate::cli::{Chain, ChannelCommand, JoinArgs, PacketCommand, PeerCommand, RouteCommand};
use crate::control;
use crate::egress::Egress;
use crate::funding::GasRefusal;
use crate::node::{self, ConnectorFiles, State};
use crate::outcome::{Error, ErrorCode, Exit, Report};
use crate::profile::Profile;
use crate::spending;

/// How long a read of the operator surface waits for the connector.
const PATIENCE: Duration = Duration::from_secs(30);

/// A running connector's operator surface.
pub struct Surface {
    /// `http://host:port`, with no trailing slash.
    pub url: String,
    /// The TOON app whose connector this is.
    toon_app: String,
    bearer_token: PathBuf,
    write_key: PathBuf,
    /// An agent key's secret (ADR 0010), when this surface is reached with one. It signs
    /// every write and every read, and there is no bearer token or write key file.
    held: Option<Zeroizing<[u8; 32]>>,
    /// Whether the connector may peer toward a plain `http://` address.
    plaintext_peers: bool,
    /// What the connector's key must hold for gas, to name when a write is refused for it.
    gas: Option<GasRefusal>,
    /// The CAIP-2 networks the connector settles on, as far as its TOON app's settings name
    /// them: what `--chain` is sent as.
    networks: Networks,
}

/// What a connector settles on for each chain, as far as it is known without asking the
/// connector.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Networks {
    pub evm: Settles,
    pub solana: Settles,
}

/// Whether a connector settles on a chain, and on which network of it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Settles {
    /// The connector does not settle on the chain.
    Nowhere,
    /// Not known here: an agent key holds no settings, and a sandbox's Solana cluster has no
    /// fixed genesis. The connector's refusal names the network.
    #[default]
    Unnamed,
    /// The CAIP-2 network: `eip155:<chain id>` or `solana:<genesis prefix>`.
    On(String),
}

impl Networks {
    fn on(&self, chain: Chain) -> &Settles {
        match chain {
            Chain::Evm => &self.evm,
            Chain::Solana => &self.solana,
        }
    }
}

fn failed(code: ErrorCode, message: String) -> Error {
    Error {
        code,
        message,
        nothing_sent: false,
        unanswered: None,
    }
}

/// The TOON app every command that talks to a connector is about, when the operator named
/// one with `--app`: the first TOON app's otherwise.
static TARGET: OnceLock<String> = OnceLock::new();

/// Name the TOON app this process's commands are about.
pub fn target(app: Option<&str>) {
    if let Some(app) = app {
        let _ = TARGET.set(app.to_owned());
    }
}

/// The operator surface of the TOON app named by `--app`, or the first one, whose
/// connector must be running.
fn surface(home: &Path) -> Result<Surface, Error> {
    surface_of(home, TARGET.get().map(String::as_str))
}

/// The operator surface of the connector of the TOON app `name`, or of the first TOON app,
/// which must be running.
pub fn surface_of(home: &Path, name: Option<&str>) -> Result<Surface, Error> {
    let Some(state) = State::load(home)? else {
        return Err(node::no_agent_node(home));
    };
    let app = crate::apps::toon_app(&state, name)?;
    let address = control::ask(home, "status")
        .and_then(|reply| {
            reply["toon_apps"]
                .as_array()?
                .iter()
                .find(|reported| reported["name"] == app.name.as_str())
                .and_then(|reported| reported["connector"]["address"].as_str().map(str::to_owned))
        })
        .ok_or_else(|| {
            failed(
                ErrorCode::NotRunning,
                "The agent node is not running. Run `toon up`.".into(),
            )
        })?;
    Ok(Surface {
        url: format!("http://{address}"),
        toon_app: app.name.clone(),
        bearer_token: ConnectorFiles::of(home, app.connector).bearer_token,
        write_key: node::operator_key(home),
        held: None,
        plaintext_peers: app.plaintext_peers,
        gas: GasRefusal::of(home, state.network, app),
        networks: app.networks(),
    })
}

/// A read of the connector's operator surface: `path`, with the bearer token.
fn read(surface: &Surface, path: &str) -> Result<Vec<Value>, Error> {
    get(surface, path, reqwest::blocking::Response::json)
}

/// `GET /write-keys`: every key that may sign a write, with its scope, its expiry and what its
/// limits have counted today (ADR 0078 decision 11).
pub fn write_keys(surface: &Surface) -> Result<Vec<Value>, Error> {
    read(surface, "/write-keys")
}

/// A read of the connector's operator surface that answers text: `path`, with the bearer token.
fn read_text(surface: &Surface, path: &str) -> Result<String, Error> {
    get(surface, path, reqwest::blocking::Response::text)
}

/// `GET path` on the operator surface with the bearer token, its answer taken by `body`.
fn get<T>(
    surface: &Surface,
    path: &str,
    body: impl FnOnce(reqwest::blocking::Response) -> reqwest::Result<T>,
) -> Result<T, Error> {
    let url = format!("{}{path}", surface.url);
    let request = |client: reqwest::blocking::Client| -> Result<_, Error> {
        if surface.held.is_some() {
            // The agent holds no bearer token: its read is signed, over the path alone.
            let keypair = surface.keypair()?;
            let created = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_secs());
            let (signature_input, signature, content_digest) =
                connector_operator::signing::sign_request(
                    &keypair,
                    "GET",
                    path.split('?').next().unwrap_or(path),
                    b"",
                    created,
                    Some(created + SIGNATURE_TTL),
                );
            return Ok(client
                .get(&url)
                .header("content-digest", content_digest)
                .header("signature-input", signature_input)
                .header("signature", signature)
                .send());
        }
        let token = std::fs::read_to_string(&surface.bearer_token).map_err(|source| {
            failed(
                ErrorCode::Io,
                format!("{}: {source}.", surface.bearer_token.display()),
            )
        })?;
        Ok(client.get(&url).bearer_auth(token.trim()).send())
    };
    let client = reqwest::blocking::Client::builder()
        .timeout(PATIENCE)
        .build()
        .map_err(|error| failed(ErrorCode::ConnectorFailed, format!("GET {url}: {error}.")))?;
    request(client)?
        .and_then(|response| response.error_for_status())
        .and_then(body)
        .map_err(|error| failed(ErrorCode::ConnectorFailed, format!("GET {url}: {error}.")))
}

/// How long a signed write stays valid, in seconds.
pub(crate) const SIGNATURE_TTL: u64 = 60;

/// How long a write waits for the connector: a peering opens and funds a channel, which
/// waits for the chain.
const WRITE_PATIENCE: Duration = Duration::from_secs(300);

/// What the connector says when it refuses a write for a signature it has accepted before.
/// The repeat of a write is keyed on it; pinned by a test against the connector the build
/// embeds.
pub(crate) const REPLAYED: &str = "signature has already been used";

/// How long a write that was refused as a replay waits before it is signed again: until the
/// clock's second has turned, which is at most a second, and a little over for the clock's
/// own slack.
const REPLAY_SLACK: Duration = Duration::from_millis(20);

/// Wait until the clock's second has turned, so that a write signed again is signed with
/// another `created` and so another signature.
pub(crate) fn wait_for_next_second() {
    let into_second = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(Duration::ZERO, |elapsed| {
            Duration::from_nanos(u64::from(elapsed.subsec_nanos()))
        });
    std::thread::sleep(Duration::from_secs(1) - into_second + REPLAY_SLACK);
}

/// What a write refused as a replay twice says in place of the connector's own text.
fn replayed_twice(first: &str) -> String {
    format!(
        "{}. The connector had already accepted this same write in this second, and \
         refused it again when it was signed in the next. Nothing was done. Run the command \
         again.",
        first.trim().trim_end_matches('.')
    )
}

/// Whether `status` and `text` are the connector refusing a write as a replay.
fn is_replay(status: u16, text: &str) -> bool {
    status == 401 && text.contains(REPLAYED)
}

/// A write to the connector's operator surface, signed with the wallet's operator write
/// key. `body` is JSON, or empty for a delete. Returns the status and the body.
fn write(
    surface: &Surface,
    method: reqwest::Method,
    path: &str,
    body: Option<&Value>,
) -> Result<(u16, String), Error> {
    write_text(
        surface,
        method,
        path,
        body.map(Value::to_string).unwrap_or_default(),
        WRITE_PATIENCE,
    )
}

/// [`write`] with the body as JSON text, which holds an amount above `u64::MAX` that a
/// `Value` does not, waiting `patience` for the connector.
///
/// A signature covers the method, the path, the body, the second it was made in and the
/// key, so the same write twice in one second has the same signature, and the connector
/// refuses the second as a replay. That refusal is waited out once: after the second has
/// turned the write is signed again and sent again. A connector's 401 is the first thing
/// it checks, so a write refused that way did nothing.
fn write_text(
    surface: &Surface,
    method: reqwest::Method,
    path: &str,
    body: String,
    patience: Duration,
) -> Result<(u16, String), Error> {
    let keypair = surface.keypair()?;
    let url = format!("{}{path}", surface.url);
    let client = reqwest::blocking::Client::builder()
        .timeout(patience)
        .build()
        .map_err(|error| {
            failed(
                ErrorCode::ConnectorFailed,
                format!("{method} {url}: {error}."),
            )
        })?;
    let sign_and_send = || -> Result<(u16, String), Error> {
        let created = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let (signature_input, signature, content_digest) =
            connector_operator::signing::sign_request(
                &keypair,
                method.as_str(),
                path,
                body.as_bytes(),
                created,
                Some(created + SIGNATURE_TTL),
            );
        let mut request = client
            .request(method.clone(), &url)
            .header("content-digest", content_digest)
            .header("signature-input", signature_input)
            .header("signature", signature);
        if !body.is_empty() {
            request = request
                .header("content-type", "application/json")
                .body(body.clone());
        }
        let response = request.send().map_err(|error| {
            failed(
                ErrorCode::ConnectorFailed,
                format!("{method} {url}: {error}."),
            )
        })?;
        let status = response.status().as_u16();
        let text = response.text().map_err(|error| {
            failed(
                ErrorCode::ConnectorFailed,
                format!("{method} {url}: {error}."),
            )
        })?;
        Ok((status, text))
    };
    let (status, text) = sign_and_send()?;
    if !is_replay(status, &text) {
        return Ok((status, text));
    }
    wait_for_next_second();
    let (status, again) = sign_and_send()?;
    if is_replay(status, &again) {
        return Ok((status, replayed_twice(&again)));
    }
    Ok((status, again))
}

/// `toon route list`: the connector's routing table, as it answers it: the routes it
/// terminates, then the routes it forwards.
pub fn route_list(home: &Path) -> Result<Report, Error> {
    let surface = surface(home)?;
    let mut routes = read(&surface, "/routes")?;
    let forwarding = read(&surface, "/routes/peers")?;
    // The operator surface lists a route without its `request`, which the state keeps.
    if let Some(state) = State::load(home)? {
        let toon_app = crate::apps::toon_app(&state, TARGET.get().map(String::as_str))?;
        for route in routes
            .iter_mut()
            .filter(|route| route.get("request").is_none())
        {
            let request = toon_app
                .apps
                .iter()
                .find(|app| route["prefix"].as_str() == Some(app.prefix.as_str()))
                .and_then(|app| app.request.clone());
            if let Some(request) = request {
                route["request"] = request;
            }
        }
    }
    let mut lines: Vec<String> = routes
        .iter()
        .map(|route| {
            let request = route
                .get("request")
                .map_or(String::new(), |request| format!(", request {request}"));
            format!(
                "{} -> {} (price {}{request})",
                route["prefix"].as_str().unwrap_or_default(),
                route["handler_url"].as_str().unwrap_or_default(),
                route["price"]
            )
        })
        .chain(forwarding.iter().map(|route| {
            format!(
                "{} -> peer {} (price {})",
                route["prefix"].as_str().unwrap_or_default(),
                route["peer_id"].as_str().unwrap_or_default(),
                route["price"]
            )
        }))
        .collect();
    if lines.is_empty() {
        lines.push("The connector has no routes.".into());
    }
    Ok(Report {
        exit: Exit::Success,
        json: json!({ "routes": routes, "forwarding_routes": forwarding }),
        text: lines.join("\n"),
    })
}

/// Whether `prefix` covers `address`: the same address, or one beneath it.
fn covers(prefix: &str, address: &str) -> bool {
    address == prefix
        || address
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('.'))
}

/// Whether a packet to `address` would leave through a peering: the longest route that
/// covers it forwards to a peer, and does not end at an app of this connector.
pub fn forwards(home: &Path, address: &str) -> Result<bool, Error> {
    forwards_on(&surface(home)?, address)
}

/// [`forwards`], on the connector of the TOON app `toon_app`: the one a packet sent with an
/// agent key leaves through, which `--app` did not name to this process.
pub fn forwards_through(home: &Path, toon_app: &str, address: &str) -> Result<bool, Error> {
    forwards_on(&surface_of(home, Some(toon_app))?, address)
}

fn forwards_on(surface: &Surface, address: &str) -> Result<bool, Error> {
    let prefix_of = |route: &Value| route["prefix"].as_str().unwrap_or_default().to_owned();
    let longest = |routes: &[Value]| {
        routes
            .iter()
            .map(prefix_of)
            .filter(|prefix| covers(prefix, address))
            .map(|prefix| prefix.len())
            .max()
    };
    let terminating = longest(&read(surface, "/routes")?);
    let forwarding = longest(&read(surface, "/routes/peers")?);
    Ok(match (forwarding, terminating) {
        (Some(forwarding), Some(terminating)) => forwarding >= terminating,
        (Some(_), None) => true,
        (None, _) => false,
    })
}

/// The id of the peering of this agent node that reaches the connector at `connector_url`,
/// if one is recognised. The connector's listing carries no URL, so a peering is known by
/// its id: the name of the network joined from that URL, the label `peer add` derives, or an
/// id `peer add` recorded for that URL.
pub fn peering_toward(home: &Path, connector_url: &str) -> Result<Option<String>, Error> {
    let surface = surface(home)?;
    let ids: Vec<String> = read(&surface, "/peers")?
        .iter()
        .filter_map(|peer| peer["id"].as_str().map(str::to_owned))
        .collect();
    let mut candidates = Vec::new();
    if let Some(state) = State::load(home)? {
        if let (Some(joined), Some(url)) = (&state.joined, &state.connector_url) {
            if url == connector_url {
                candidates.push(joined.clone());
            }
        }
        candidates.extend(
            state
                .peerings
                .iter()
                .filter(|(_, url)| url.as_str() == connector_url)
                .map(|(id, _)| id.clone()),
        );
    }
    candidates.push(label(connector_url));
    Ok(candidates.into_iter().find(|id| ids.contains(id)))
}

/// A channel's amount as the connector reports it, which is absent while it is opening or
/// when the chain could not be read.
fn amount(value: &Value) -> String {
    match value {
        Value::Null => "unknown".into(),
        other => other.to_string(),
    }
}

pub fn describe_channel(channel: &Value) -> String {
    format!(
        "{} {} {} {} (counterparty {}, collateral {}, landed {}, watermark {})",
        channel["id"].as_str().unwrap_or_default(),
        channel["chain"].as_str().unwrap_or_default(),
        channel["direction"].as_str().unwrap_or_default(),
        channel["status"].as_str().unwrap_or_default(),
        channel["counterparty"].as_str().unwrap_or_default(),
        amount(&channel["collateral"]),
        amount(&channel["landed"]),
        amount(&channel["watermark"]),
    )
}

/// Every channel the connector whose operator surface is `surface` holds.
pub fn channels_on(surface: &Surface) -> Result<Vec<Value>, Error> {
    read(surface, "/channels")
}

/// What the watermarks of the outbound channels of the connector add up to. An outbound
/// channel without a watermark counts as 0; one whose watermark is not a whole number is
/// `None`.
pub fn outbound_watermark(home: &Path) -> Result<Option<u128>, Error> {
    Ok(channels_on(&surface(home)?)?
        .iter()
        .filter(|channel| channel["direction"] == "outbound")
        .map(|channel| match &channel["watermark"] {
            Value::Null => Some(0),
            Value::Number(number) => number.as_u64().map(u128::from),
            Value::String(text) => text.parse().ok(),
            _ => None,
        })
        .sum())
}

/// `toon channel list`: every channel the connector holds, inbound and outbound.
pub fn channel_list(home: &Path) -> Result<Report, Error> {
    let channels = channels_on(&surface(home)?)?;
    let mut lines: Vec<String> = channels.iter().map(describe_channel).collect();
    if lines.is_empty() {
        lines.push("The connector has no channels.".into());
    }
    Ok(Report {
        exit: Exit::Success,
        json: json!({ "channels": channels }),
        text: lines.join("\n"),
    })
}

/// A label for a peering that names its address: the connector's URL without its scheme,
/// reduced to the characters a label can hold.
fn label(address: &str) -> String {
    let authority = address
        .split_once("://")
        .map_or(address, |(_, rest)| rest)
        .split('/')
        .next()
        .unwrap_or_default();
    authority
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// What the connector said about a refused write, for a person.
fn refusal(status: u16, text: &str) -> String {
    format!("The connector answered {status}: {}", text.trim())
}

/// A write the connector refused, as an error. A 401 comes from the connector checking
/// the write's signature before it does anything, so such a write moved nothing.
fn refused(code: ErrorCode, status: u16, text: &str) -> Error {
    Error {
        nothing_sent: status == 401 || limit_or_scope(status, text),
        ..failed(
            if limit_refused(status, text) {
                ErrorCode::SpendingLimit
            } else {
                code
            },
            refusal(status, text),
        )
    }
}

/// Whether the connector refused a write for an agent key's spending limit or deposit
/// limit (ADR 0078 decision 9): a `403` whose text starts with the reason.
fn limit_refused(status: u16, text: &str) -> bool {
    status == 403
        && ["spending-limit:", "deposit-limit:"]
            .iter()
            .any(|reason| text.trim().starts_with(reason))
}

/// Whether the connector refused a write before doing anything, for the key's scope, expiry
/// or limit: a `403` names the reason first (ADR 0078 decision 9).
fn limit_or_scope(status: u16, text: &str) -> bool {
    limit_refused(status, text)
        || (status == 403
            && ["scope:", "expiry:"]
                .iter()
                .any(|reason| text.trim().starts_with(reason)))
}

impl Surface {
    /// The TOON app whose connector this is.
    pub fn toon_app(&self) -> &str {
        &self.toon_app
    }

    /// The surface of the connector at `url` of the TOON app `toon_app`, reached with an
    /// agent key's `secret` and no home: reads and writes are signed, and nothing about the
    /// agent node is known beyond that.
    pub fn of_agent_key(url: &str, toon_app: &str, secret: [u8; 32]) -> Self {
        Self {
            url: url.trim_end_matches('/').to_owned(),
            toon_app: toon_app.to_owned(),
            bearer_token: PathBuf::new(),
            write_key: PathBuf::new(),
            held: Some(Zeroizing::new(secret)),
            plaintext_peers: false,
            gas: None,
            networks: Networks::default(),
        }
    }

    /// The keypair that signs this surface's writes: the agent key's, or the wallet's operator
    /// write key.
    fn keypair(&self) -> Result<ed25519_dalek_v1::Keypair, Error> {
        match &self.held {
            Some(secret) => keypair_of(&secret[..])
                .ok_or_else(|| failed(ErrorCode::Usage, "The agent key is not 32 bytes.".into())),
            None => write_keypair(&self.write_key),
        }
    }

    /// The `unfunded` refusal if the connector refused a write for lack of gas.
    fn refused_for_gas(&self, status: u16, text: &str) -> Option<Error> {
        self.gas
            .as_ref()
            .and_then(|gas| gas.of_answer(status, text))
    }

    /// A write the connector refused, as an error: `unfunded` when the answer is a refusal
    /// for lack of gas, else `code`.
    fn refused_write(&self, code: ErrorCode, status: u16, text: &str) -> Error {
        self.refused_for_gas(status, text)
            .unwrap_or_else(|| refused(code, status, text))
    }
}

/// The `toon peer add` command a message tells the reader to run: it takes the deposit
/// `peer add` requires and the `--yes` it needs to deposit it. `deposit` and `extra` are
/// printed as given, so a placeholder in angle brackets may stand for either.
pub fn peer_add_command(address: &str, deposit: &str, extra: &str) -> String {
    format!("toon peer add {address} --deposit {deposit} --yes{extra}")
}

/// What `toon peer add` was asked for.
pub struct PeerAdd<'a> {
    pub address: &'a str,
    pub deposit: u128,
    pub id: Option<&'a str>,
    pub fee: u64,
    pub max_packet_amount: u64,
    /// The settlement chain to peer on, when the operator names one.
    pub chain: Option<Chain>,
}

/// What the connector's answer to a peering is when this connector and the other settle on
/// more than one network and the request named none: the end of its refusal, which it makes
/// before any channel is opened. The CAIP-2 networks on offer sit between
/// [`AMBIGUOUS_CHAIN_LIST`] and this. Pinned by a test against the connector the build embeds.
pub(crate) const AMBIGUOUS_CHAIN: &str = "; name one as `network` (CAIP-2) in the request";
pub(crate) const AMBIGUOUS_CHAIN_LIST: &str = " share settlement on ";

/// The chains the connector listed in its ambiguous-chain refusal `text`, if it is one.
fn ambiguous_chains(text: &str) -> Option<&str> {
    let (before, _) = text.split_once(AMBIGUOUS_CHAIN)?;
    let (_, chains) = before.split_once(AMBIGUOUS_CHAIN_LIST)?;
    Some(chains.trim())
}

/// The one network of `chain` in the connector's `list` of CAIP-2 networks, if there is
/// exactly one.
fn only_on(chain: Chain, list: &str) -> Option<&str> {
    let namespace = match chain {
        Chain::Evm => "eip155:",
        Chain::Solana => "solana:",
    };
    let mut on = list
        .split(',')
        .map(str::trim)
        .filter(|network| network.starts_with(namespace));
    let network = on.next()?;
    on.next().is_none().then_some(network)
}

/// What the connector's answer to a peering is on the connector's own words: it confirmed
/// the opening deposit and then read no balance on the channel. The deposit is on chain, the
/// connector keeps its record of the channel, and the same request finds it. Pinned by a
/// test against the connector the build embeds.
pub(crate) const STALE_READ: &str = "confirmed, and the chain shows no balance there";

/// How many times a peering refused with [`STALE_READ`] is repeated, and how long to wait
/// before each. The wait is over a second so that no two requests are signed in the same
/// second, which the connector refuses as a replayed signature.
const STALE_READ_REPEATS: u32 = 3;
const STALE_READ_WAIT: Duration = Duration::from_millis(1_200);

/// What the connector's answer to a peering is when it could not read the other side's
/// self-description in time: the start of its refusal, which it has before any channel is
/// opened, and the reason a timed-out read gives. Nothing was deposited, and the connector
/// does not repeat the read, so this command does. A refusal for any other reason (no
/// proxy, a refused connection) has the first half of this and not the second. Pinned by
/// tests against the connector the build embeds.
pub(crate) const UNREAD: &str = "could not read the self-description at";
pub(crate) const UNREAD_TIMEOUT: &str = "operation timed out";

/// How many times a peering whose self-description read timed out is repeated. Each attempt
/// has taken the connector's 10 seconds, so no two are signed in the same second without
/// a pause.
const UNREAD_REPEATS: u32 = 3;

/// A peering made, and whether this command deposited into its channel.
pub struct Peered {
    pub report: Report,
    /// False when the channel was already open and nothing was deposited.
    pub deposited: bool,
    /// The id the peering was made under.
    pub id: String,
}

/// `toon peer add`: create a peering toward the connector at `address`, opening and
/// funding the channel it pays on with `deposit`.
pub fn peer_add(home: &Path, add: &PeerAdd) -> Result<Peered, Error> {
    let peered = peer_add_on(&surface(home)?, add)?;
    // The peering exists, and a deposit may be spent on it: a record that cannot be kept
    // only costs the recognition of a custom id, so it does not fail the command.
    if let Ok(Some(mut state)) = State::load(home) {
        if state.peerings.get(&peered.id).map(String::as_str) != Some(add.address) {
            state
                .peerings
                .insert(peered.id.clone(), add.address.to_owned());
            let _ = state.save(home);
        }
    }
    Ok(peered)
}

/// `peer_add`, on the connector whose operator surface is `surface`.
pub fn peer_add_on(surface: &Surface, add: &PeerAdd) -> Result<Peered, Error> {
    let id = add.id.map_or_else(|| label(add.address), str::to_owned);
    segment(ErrorCode::PeerFailed, "The peering's label", &id)?;
    let mut body = json!({
        "id": id,
        "url": add.address,
        "fee": add.fee,
        "max_packet_amount": add.max_packet_amount,
        "deposit": add.deposit,
    });
    // The connector takes no `chain` (its ADR 0086): a peering is on one network, named in
    // CAIP-2 form, so the chain is sent as the network this connector settles on for it.
    let named = add.chain.map(|chain| (chain, surface.networks.on(chain)));
    match named {
        Some((_, Settles::On(network))) => body["network"] = json!(network),
        Some((chain, Settles::Nowhere)) => {
            return Err(Error {
                nothing_sent: true,
                ..failed(
                    ErrorCode::PeerFailed,
                    format!(
                        "{} does not settle on {}, so no peering can be made on it.                          Nothing was sent.",
                        surface.toon_app,
                        chain.name()
                    ),
                )
            })
        }
        Some((_, Settles::Unnamed)) | None => {}
    }
    let (mut status, mut text) = write(surface, reqwest::Method::POST, "/peers", Some(&body))?;
    // The chain's network is not known here, and the connector refused to choose: its
    // refusal lists the networks on offer, and the chain's one among them is the answer.
    if let (400, Some((chain, Settles::Unnamed))) = (status, named) {
        if let Some(network) = ambiguous_chains(&text).and_then(|list| only_on(chain, list)) {
            body["network"] = json!(network);
            (status, text) = write(surface, reqwest::Method::POST, "/peers", Some(&body))?;
        }
    }
    // Set once the connector has said that the deposit this command sent confirmed.
    let mut deposit_confirmed = false;
    // However a repeat then fails, the deposit is on chain and the same command finds it.
    let unpeered = |why: &str| {
        failed(
            ErrorCode::PeerFailed,
            format!(
                "The deposit of {} confirmed on chain, but the peering was not created. \
                 Running the same command again finds the channel and deposits nothing \
                 more. {why}",
                add.deposit
            ),
        )
    };
    let (mut stale_repeats, mut unread_repeats) = (0, 0);
    loop {
        if status != 502 {
            break;
        }
        if text.contains(STALE_READ) && stale_repeats < STALE_READ_REPEATS {
            deposit_confirmed = true;
            stale_repeats += 1;
            std::thread::sleep(STALE_READ_WAIT);
        } else if text.contains(UNREAD)
            && text.contains(UNREAD_TIMEOUT)
            && unread_repeats < UNREAD_REPEATS
        {
            unread_repeats += 1;
        } else {
            break;
        }
        (status, text) =
            write(surface, reqwest::Method::POST, "/peers", Some(&body)).map_err(|error| {
                if deposit_confirmed {
                    unpeered(&error.message)
                } else {
                    error
                }
            })?;
    }
    if deposit_confirmed && status != 200 {
        return Err(unpeered(&refusal(status, &text)));
    }
    if status != 200 {
        if status == 400 {
            if let Some(chains) = ambiguous_chains(&text) {
                // Refused before any channel was opened: nothing was deposited.
                return Err(Error {
                    nothing_sent: true,
                    ..failed(
                        ErrorCode::PeerFailed,
                        format!(
                            "This connector and the other settle on more than one network \
                             ({chains}). Make the peering again with `--chain` naming one. {}",
                            refusal(status, &text)
                        ),
                    )
                });
            }
        }
        // The connector reads the other side's self-description first, and a connector
        // that is not peerable publishes none a peer can use. A connector that does not
        // peer over plain `http://` refuses such an address, and finds no endpoint it
        // can dial in a description that publishes only those: then the refusal is
        // this side's.
        let no_endpoint = status == 502 && text.contains("publishes no endpoint");
        let no_client_edge = status == 502 && text.contains("publishes no httpEndpoint");
        let plaintext = status == 502 && text.contains("peer_allow_plaintext_endpoints");
        if !surface.plaintext_peers && (no_endpoint || plaintext) {
            return Err(failed(
                ErrorCode::PeerFailed,
                format!(
                    "This connector does not peer over plain `http://`. To peer on one \
                     machine, run `toon init` with `--allow-plaintext-peers`. {}",
                    refusal(status, &text)
                ),
            ));
        }
        return Err(if no_endpoint || no_client_edge {
            failed(
                ErrorCode::PeerNotPeerable,
                format!(
                    "{} is not peerable: the refusal is on the other side. {}",
                    add.address,
                    refusal(status, &text)
                ),
            )
        } else {
            surface.refused_write(ErrorCode::PeerFailed, status, &text)
        });
    }
    let peering: Value = serde_json::from_str(&text).map_err(|error| {
        failed(
            ErrorCode::PeerFailed,
            format!("The connector's answer was not understood ({error}): {text}"),
        )
    })?;
    let channel = peering["channel"]["id"].as_str().unwrap_or_default();
    let channel_status = peering["channel"]["status"].as_str().unwrap_or_default();
    // What the connector says it did decides what was deposited: a channel it found
    // moved nothing, unless this command's own deposit confirmed before a repeat found it.
    let deposited = deposit_confirmed || channel_status != "found";
    let paid = if deposited {
        format!("deposit {}", add.deposit)
    } else {
        "already open, nothing deposited".to_owned()
    };
    Ok(Peered {
        report: Report {
            exit: Exit::Success,
            json: json!({ "peering": peering, "deposited": deposited }),
            text: format!(
                "Peered with {} as {id}, paying on channel {channel} ({channel_status}), {paid}.\n\
                 Packets forwarded to it are served by that connector. It forwards back to you \
                 only if its operator creates a peering toward you in return.",
                add.address
            ),
        },
        deposited,
        id,
    })
}

/// [`peer_add_on`], then forward `prefix` over the peering. A deposit the peering made is
/// added to `deposits` before the route is asked for, so a route that then fails, even
/// before anything is sent, does not give that deposit back.
pub fn peer_and_route_on(
    surface: &Surface,
    add: &PeerAdd,
    prefix: &str,
    deposits: &mut u128,
) -> Result<Peered, Error> {
    let id = add.id.map_or_else(|| label(add.address), str::to_owned);
    let peered = peer_add_on(surface, add)?;
    *deposits += u128::from(peered.deposited);
    route_add_on(surface, prefix, &id, 0)?;
    Ok(peered)
}

/// The ids of the peerings held by the connector of the TOON app `name`, or `None` when that
/// connector does not answer. Never an error: `status` reports what it cannot read as unknown.
pub fn peering_ids(home: &Path, name: &str) -> Option<Vec<String>> {
    let surface = surface_of(home, Some(name)).ok()?;
    let peers = read(&surface, "/peers").ok()?;
    Some(
        peers
            .iter()
            .filter_map(|peer| peer["id"].as_str().map(str::to_owned))
            .collect(),
    )
}

/// `toon peer list`: the connector's peerings.
pub fn peer_list(home: &Path) -> Result<Report, Error> {
    let surface = surface(home)?;
    let peers = read(&surface, "/peers")?;
    let mut lines: Vec<String> = peers
        .iter()
        .map(|peer| {
            format!(
                "{} (fee {}, cap {})",
                peer["id"].as_str().unwrap_or_default(),
                peer["fee"],
                peer["max_packet_amount"]
            )
        })
        .collect();
    if lines.is_empty() {
        lines.push("The connector has no peerings.".into());
    }
    Ok(Report {
        exit: Exit::Success,
        json: json!({ "peers": peers }),
        text: lines.join("\n"),
    })
}

/// The packet counters of a connector, read from its Prometheus text.
#[derive(Debug, Default, PartialEq, Eq)]
struct PacketCounts {
    fulfilled: u64,
    rejected: u64,
    /// Rejects by RFC-0027 code.
    rejects: std::collections::BTreeMap<String, u64>,
    /// In the token's base units.
    fees_earned: u128,
}

/// A sample's value as a whole number; Prometheus text may write one as a float.
fn whole(value: &str) -> Option<u128> {
    value.parse().ok().or_else(|| {
        let float: f64 = value.parse().ok()?;
        (float.is_finite() && float >= 0.0 && float.fract() == 0.0).then_some(float as u128)
    })
}

/// A count, which is held as a `u64` so that a JSON document can carry it as a number.
fn count(value: u128) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

/// The value of the label `name` in a sample's `{...}` part.
fn label_value<'a>(labels: &'a str, name: &str) -> Option<&'a str> {
    labels.split(',').find_map(|pair| {
        let (label, value) = pair.split_once('=')?;
        (label.trim() == name).then(|| value.trim().trim_matches('"'))
    })
}

/// A sample line split into its metric name, its `{...}` labels and its value; a timestamp
/// after the value is dropped.
fn sample(line: &str) -> Option<(&str, &str, &str)> {
    let (name, labels, rest) = match line.split_once('{') {
        Some((name, rest)) => {
            let (labels, rest) = rest.split_once('}')?;
            (name, labels, rest)
        }
        None => {
            let (name, rest) = line.split_once(char::is_whitespace)?;
            (name, "", rest)
        }
    };
    Some((name.trim(), labels, rest.split_whitespace().next()?))
}

/// Read the packet counters out of Prometheus text. A series that is absent is zero, and a
/// line this does not know is ignored.
fn parse_packet_counts(text: &str) -> PacketCounts {
    let mut counts = PacketCounts::default();
    for line in text.lines().map(str::trim) {
        if line.starts_with('#') {
            continue;
        }
        let Some((name, labels, value)) = sample(line) else {
            continue;
        };
        let Some(value) = whole(value) else { continue };
        match name {
            "toon_packets_total" => match label_value(labels, "outcome") {
                Some("fulfill") => counts.fulfilled = counts.fulfilled.saturating_add(count(value)),
                Some("reject") => counts.rejected = counts.rejected.saturating_add(count(value)),
                _ => {}
            },
            "toon_packets_rejected_total" => {
                if let Some(code) = label_value(labels, "code") {
                    let rejects = counts.rejects.entry(code.to_owned()).or_default();
                    *rejects = rejects.saturating_add(count(value));
                }
            }
            "toon_fees_earned_total" => {
                counts.fees_earned = counts.fees_earned.saturating_add(value)
            }
            _ => {}
        }
    }
    counts
}

/// `toon packet count`: the packets the connector has carried since it last started.
pub fn packet_count(home: &Path) -> Result<Report, Error> {
    let surface = surface(home)?;
    let text = read_text(&surface, "/metrics")?;
    let counts = parse_packet_counts(&text);
    let mut lines = vec![
        "Counted since the connector last started; a restart begins again at 0.".to_owned(),
        format!("Packets fulfilled: {}", counts.fulfilled),
        format!("Packets rejected: {}", counts.rejected),
    ];
    lines.extend(
        counts
            .rejects
            .iter()
            .map(|(code, count)| format!("  {code}: {count}")),
    );
    lines.push(format!("Fees earned: {} base units", counts.fees_earned));
    Ok(Report {
        exit: Exit::Success,
        json: json!({
            "toon_app": surface.toon_app,
            "packets": { "fulfilled": counts.fulfilled, "rejected": counts.rejected },
            "rejects": counts.rejects,
            "fees_earned": counts.fees_earned.to_string(),
        }),
        text: lines.join("\n"),
    })
}

/// `toon packet list`: the packets the connector rejected, read from its log, so it works
/// while the agent node is stopped.
pub fn packet_list(home: &Path, limit: usize) -> Result<Report, Error> {
    let Some(state) = State::load(home)? else {
        return Err(node::no_agent_node(home));
    };
    let app = crate::apps::toon_app(&state, TARGET.get().map(String::as_str))?;
    let log = ConnectorFiles::of(home, app.connector).log;
    let rejected = crate::status::rejected_packets(&crate::status::read_log(&log)?, limit);
    let mut lines =
        vec!["Only rejected packets are listed; `toon packet count` has the totals.".to_owned()];
    if rejected.is_empty() && limit > 0 {
        lines.push("No packet was rejected.".to_owned());
    }
    lines.extend(rejected.iter().map(|packet| {
        format!(
            "{} {} rejected {}: {}",
            packet.time,
            packet.destination,
            packet.code,
            // One packet to a line, whatever the reject's text holds.
            packet.message.replace(['\r', '\n'], " ")
        )
    }));
    let packets: Vec<Value> = rejected
        .iter()
        .map(|packet| {
            json!({
                "time": packet.time,
                "destination": packet.destination,
                "outcome": "rejected",
                "code": packet.code,
                "message": packet.message,
            })
        })
        .collect();
    Ok(Report {
        exit: Exit::Success,
        json: json!({ "toon_app": app.name, "packets": packets }),
        text: lines.join("\n"),
    })
}

/// A row's text field, when the connector gave one.
fn field(row: &Value, name: &str) -> Option<String> {
    row.get(name)?.as_str().map(str::to_owned)
}

/// A row's whole-number field as the other reports write an amount: a string.
fn amount_field(row: &Value, name: &str) -> Option<String> {
    match row.get(name)? {
        Value::Number(number) => Some(number.to_string()),
        Value::String(text) => Some(text.clone()),
        _ => None,
    }
}

/// One row of the connector's packet history as `toon` reports it. A field the connector
/// leaves out is left out, and a field `toon` does not know is not carried.
fn history_row(row: &Value) -> Value {
    let mut packet = serde_json::Map::new();
    let mut put = |name: &str, value: Option<String>| {
        if let Some(value) = value {
            packet.insert(name.to_owned(), Value::String(value));
        }
    };
    put("time", field(row, "time"));
    put("direction", field(row, "direction"));
    put("destination", field(row, "destination"));
    // The payer is a peering when one forwarded the packet, else the channel it paid over.
    put(
        "from",
        field(row, "from_peer").or_else(|| field(row, "from_channel")),
    );
    put("to", field(row, "to_peer"));
    put("amount", amount_field(row, "amount"));
    put("fee", amount_field(row, "fee"));
    put("outcome", field(row, "outcome"));
    put("code", field(row, "code"));
    put("message", field(row, "message"));
    Value::Object(packet)
}

/// A packet on one line of text: what the row has, in the order of the `--json` document.
fn history_line(packet: &Value) -> String {
    let text = |name: &str| packet.get(name).and_then(Value::as_str);
    let mut words: Vec<String> = Vec::new();
    words.extend(text("time").map(str::to_owned));
    words.extend(text("direction").map(str::to_owned));
    words.extend(text("destination").map(str::to_owned));
    match (text("from"), text("to")) {
        (Some(from), Some(to)) => words.push(format!("from {from} to {to}")),
        (Some(from), None) => words.push(format!("from {from}")),
        (None, Some(to)) => words.push(format!("to {to}")),
        (None, None) => {}
    }
    words.extend(text("amount").map(|amount| format!("amount {amount}")));
    words.extend(text("fee").map(|fee| format!("fee {fee}")));
    words.extend(text("outcome").map(str::to_owned));
    let mut line = words.join(" ");
    match (text("code"), text("message")) {
        (Some(code), Some(message)) => line.push_str(&format!(" {code}: {message}")),
        (Some(code), None) => line.push_str(&format!(" {code}")),
        (None, Some(message)) => line.push_str(&format!(" {message}")),
        (None, None) => {}
    }
    // One packet to a line, whatever the reject's text holds.
    line.replace(['\r', '\n'], " ")
}

/// The report of the connector's answer to `GET /packets`, its `limit` newest packets.
fn history_report(toon_app: &str, answer: &Value, limit: usize) -> Report {
    let packets: Vec<Value> = answer["packets"]
        .as_array()
        .map(|rows| rows.iter().take(limit).map(history_row).collect())
        .unwrap_or_default();
    let dropped = answer["dropped"].as_u64().unwrap_or(0);
    let mut lines = vec![
        "These are the connector's recent packets only, forgotten when it restarts; \
         `toon packet count` has the totals."
            .to_owned(),
    ];
    if dropped > 0 {
        lines.push(format!(
            "The connector dropped {dropped} {} it could not keep up with.",
            if dropped == 1 { "packet" } else { "packets" }
        ));
    }
    // A connector started from a config written before `toon` turned the history on answers
    // with it off: say so, rather than that it handled nothing.
    if answer["enabled"] == false {
        lines.push(
            "The connector keeps no packet history: its config predates it. \
             `toon down` and `toon up` start it with one."
                .to_owned(),
        );
    } else if packets.is_empty() && limit > 0 {
        lines.push("The connector has handled no packet.".to_owned());
    }
    lines.extend(packets.iter().map(history_line));
    Report {
        exit: Exit::Success,
        json: json!({ "toon_app": toon_app, "dropped": dropped, "packets": packets }),
        text: lines.join("\n"),
    }
}

/// `toon packet history`: the recent packets the connector handled, newest first, read from
/// its packet history.
pub fn packet_history(home: &Path, limit: usize) -> Result<Report, Error> {
    let surface = surface(home)?;
    let answer: Value = get(
        &surface,
        &format!("/packets?limit={limit}"),
        reqwest::blocking::Response::json,
    )?;
    Ok(history_report(&surface.toon_app, &answer, limit))
}

/// `toon packet`.
pub fn packet(home: &Path, command: &PacketCommand) -> Result<Report, Error> {
    match command {
        PacketCommand::Count => packet_count(home),
        PacketCommand::List { limit } => packet_list(home, *limit),
        PacketCommand::History { limit } => packet_history(home, *limit),
    }
}

/// `segment`, checked to be one path segment the connector reads as written: a peering's
/// label or an ILP address prefix, which hold nothing a URL would escape.
fn segment(code: ErrorCode, what: &str, segment: &str) -> Result<(), Error> {
    if !segment.is_empty()
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '~'))
    {
        return Ok(());
    }
    Err(failed(
        code,
        format!("{what} {segment:?} holds a character other than letters, digits, `.`, `-`, `_` and `~`."),
    ))
}

/// `toon peer remove`: remove the peering called `id`.
pub fn peer_remove(home: &Path, id: &str) -> Result<Report, Error> {
    segment(ErrorCode::PeerFailed, "The peering's label", id)?;
    let surface = surface(home)?;
    let (status, text) = write(
        &surface,
        reqwest::Method::DELETE,
        &format!("/peers/{id}"),
        None,
    )?;
    if status != 204 {
        return Err(refused(ErrorCode::PeerFailed, status, &text));
    }
    if let Ok(Some(mut state)) = State::load(home) {
        if state.peerings.remove(id).is_some() {
            let _ = state.save(home);
        }
    }
    Ok(Report {
        exit: Exit::Success,
        json: json!({ "removed": id }),
        text: format!("Removed the peering {id}."),
    })
}

/// `toon route add`: forward packets for `prefix` to the peering `peer`, at `price`.
pub fn route_add(home: &Path, prefix: &str, peer: &str, price: u64) -> Result<Report, Error> {
    route_add_on(&surface(home)?, prefix, peer, price)
}

/// `route_add`, on the connector whose operator surface is `surface`.
pub fn route_add_on(
    surface: &Surface,
    prefix: &str,
    peer: &str,
    price: u64,
) -> Result<Report, Error> {
    let body = json!({ "prefix": prefix, "peer_id": peer, "price": price });
    let (status, text) = write(surface, reqwest::Method::POST, "/routes/peers", Some(&body))?;
    if status != 200 {
        return Err(refused(ErrorCode::RouteFailed, status, &text));
    }
    let route: Value = serde_json::from_str(&text).map_err(|error| {
        failed(
            ErrorCode::RouteFailed,
            format!("The connector's answer was not understood ({error}): {text}"),
        )
    })?;
    Ok(Report {
        exit: Exit::Success,
        json: json!({ "route": route }),
        text: format!("Forwarding {prefix} to {peer} (price {price})."),
    })
}

/// `toon route remove`: stop forwarding `prefix`.
pub fn route_remove(home: &Path, prefix: &str) -> Result<Report, Error> {
    segment(ErrorCode::RouteFailed, "The prefix", prefix)?;
    let surface = surface(home)?;
    let (status, text) = write(
        &surface,
        reqwest::Method::DELETE,
        &format!("/routes/peers/{prefix}"),
        None,
    )?;
    if status != 204 {
        return Err(refused(ErrorCode::RouteFailed, status, &text));
    }
    Ok(Report {
        exit: Exit::Success,
        json: json!({ "removed": prefix }),
        text: format!("Stopped forwarding {prefix}."),
    })
}

/// 32 bytes of an ed25519 secret as the keypair the connector's request signing takes.
pub(crate) fn keypair_of(raw: &[u8]) -> Option<ed25519_dalek_v1::Keypair> {
    let secret = ed25519_dalek_v1::SecretKey::from_bytes(raw).ok()?;
    let public = ed25519_dalek_v1::PublicKey::from(&secret);
    Some(ed25519_dalek_v1::Keypair { secret, public })
}

/// The wallet's operator write key, the 32 bytes `init` wrote, as the keypair the
/// connector's request signing takes.
fn write_keypair(path: &Path) -> Result<ed25519_dalek_v1::Keypair, Error> {
    let unusable = |reason: String| failed(ErrorCode::Io, format!("{}: {reason}.", path.display()));
    let raw = Zeroizing::new(std::fs::read(path).map_err(|source| unusable(source.to_string()))?);
    let secret = ed25519_dalek_v1::SecretKey::from_bytes(&raw)
        .map_err(|_| unusable("the operator write key is not 32 bytes".into()))?;
    let public = ed25519_dalek_v1::PublicKey::from(&secret);
    Ok(ed25519_dalek_v1::Keypair { secret, public })
}

/// A channel write: `POST path` with `body`, JSON or empty, signed with the wallet's
/// operator write key. The connector's answer is the channel after the write.
///
/// The body is JSON text rather than a `Value`, because an amount is a `u128` and a
/// `Value` holds no number above `u64::MAX`.
fn channel_write(home: &Path, path: &str, body: String) -> Result<Value, Error> {
    let surface = surface(home)?;
    let url = format!("{}{path}", surface.url);
    let channel_failed = |message: String| failed(ErrorCode::ChannelFailed, message);
    let (status, text) = write_text(&surface, reqwest::Method::POST, path, body, PATIENCE)
        .map_err(|error| Error {
            code: match error.code {
                ErrorCode::ConnectorFailed => ErrorCode::ChannelFailed,
                other => other,
            },
            ..error
        })?;
    if !(200..300).contains(&status) {
        if let Some(unfunded) = surface.refused_for_gas(status, &text) {
            return Err(unfunded);
        }
        return Err(Error {
            // The connector authenticates a write before it does anything.
            nothing_sent: status == 401,
            ..channel_failed(format!("POST {url} answered {status}: {}", text.trim()))
        });
    }
    serde_json::from_str(&text).map_err(|error| {
        channel_failed(format!(
            "POST {url}: the answer was not understood ({error}): {text}"
        ))
    })
}

/// A channel id goes into the path the write is signed for, so it is only ever hex or base58.
fn channel_path(id: &str, action: &str) -> Result<String, Error> {
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return Err(failed(
            ErrorCode::ChannelFailed,
            format!("'{id}' is not a channel id."),
        ));
    }
    Ok(format!("/channels/{id}/{action}"))
}

fn channel_report(channel: Value, headline: &str) -> Report {
    Report {
        exit: Exit::Success,
        text: format!("{headline}: {}", describe_channel(&channel)),
        json: json!({ "channel": channel }),
    }
}

/// `toon channel open`: open an outbound channel toward the counterparty whose terms
/// `terms` holds, with `deposit` in it.
pub fn channel_open(
    home: &Path,
    terms: &Path,
    deposit: u128,
    url: Option<&str>,
) -> Result<Report, Error> {
    ensure_deposit(home, None, deposit)?;
    let contents = std::fs::read_to_string(terms).map_err(|source| {
        failed(
            ErrorCode::ChannelFailed,
            format!("{}: {source}.", terms.display()),
        )
    })?;
    let terms: Value = serde_json::from_str(&contents).map_err(|source| {
        failed(
            ErrorCode::ChannelFailed,
            format!("{}: the terms are not JSON ({source}).", terms.display()),
        )
    })?;
    let url = url.map_or(String::new(), |url| format!(r#","url":{}"#, json!(url)));
    let channel = channel_write(
        home,
        "/channels",
        format!(r#"{{"terms":{terms},"deposit":{deposit}{url}}}"#),
    )?;
    let headline = if channel["resumed"] == true {
        "Resumed an open"
    } else {
        "Opened"
    };
    Ok(channel_report(channel, headline))
}

/// `toon channel fund`: add `amount` to an outbound channel.
pub fn channel_fund(home: &Path, id: &str, amount: u128) -> Result<Report, Error> {
    ensure_deposit(home, None, amount)?;
    let channel = channel_write(
        home,
        &channel_path(id, "fund")?,
        format!(r#"{{"amount":{amount}}}"#),
    )?;
    Ok(channel_report(channel, &format!("Funded with {amount}")))
}

/// `toon channel withdraw`: the connector starts the withdrawal, or finishes it once it
/// is due, and says which.
pub fn channel_withdraw(home: &Path, id: &str) -> Result<Report, Error> {
    ensure_gas(home)?;
    let channel = channel_write(home, &channel_path(id, "withdraw")?, String::new())?;
    let step = channel["step"].as_str().unwrap_or("withdraw").to_owned();
    Ok(channel_report(channel, &format!("Withdrawal step {step}")))
}

/// The settlement transactions the connector's answer to a land names: `transaction`, one
/// hash or signature, or `transactions`, several. The connector at the pinned revision answers
/// with `transaction`, the one that landed the voucher (connector#1508); an answer naming
/// neither leaves this empty.
fn landed_transactions(channel: &Value) -> Vec<String> {
    let named = match (&channel["transaction"], &channel["transactions"]) {
        (Value::String(one), _) => vec![one.clone()],
        (_, Value::Array(many)) => many
            .iter()
            .filter_map(|hash| hash.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    };
    named.into_iter().filter(|hash| !hash.is_empty()).collect()
}

/// What `toon channel land` reports: the channel after the land, and each settlement
/// transaction with the chain and network it landed on.
fn land_report(channel: Value, network: Profile) -> Report {
    let chain = channel["chain"].as_str().unwrap_or_default().to_owned();
    let network = network.name();
    let hashes = landed_transactions(&channel);
    let mut text = format!("Landed: {}", describe_channel(&channel));
    if hashes.is_empty() {
        text.push_str(
            "\nThe connector did not report the settlement transaction; \
             `toon channel list` shows what has landed.",
        );
    }
    for hash in &hashes {
        text.push_str(&format!(
            "\nSettlement transaction on {chain} ({network}): {hash}"
        ));
    }
    let transactions: Vec<Value> = hashes
        .iter()
        .map(|hash| json!({ "chain": chain, "network": network, "hash": hash }))
        .collect();
    Report {
        exit: Exit::Success,
        text,
        json: json!({ "channel": channel, "transactions": transactions }),
    }
}

/// `toon channel land`: land the latest voucher held on an inbound channel.
pub fn channel_land(home: &Path, id: &str) -> Result<Report, Error> {
    ensure_gas(home)?;
    let Some(state) = State::load(home)? else {
        return Err(node::no_agent_node(home));
    };
    let channel = channel_write(home, &channel_path(id, "land")?, String::new())?;
    Ok(land_report(channel, state.network))
}

/// Refuse with `unfunded` unless the settlement key of the TOON app these commands are
/// about holds the gas a transaction spends. Nothing has been charged or sent yet.
fn ensure_gas(home: &Path) -> Result<(), Error> {
    let Some(state) = State::load(home)? else {
        return Err(node::no_agent_node(home));
    };
    let app = crate::apps::toon_app(&state, TARGET.get().map(String::as_str))?;
    crate::funding::ensure_gas(home, state.network, app)
}

/// Like [`ensure_gas`], and also refuse unless the key holds `amount` of the token to move.
fn ensure_deposit(
    home: &Path,
    chain: Option<crate::cli::Chain>,
    amount: u128,
) -> Result<(), Error> {
    let Some(state) = State::load(home)? else {
        return Err(node::no_agent_node(home));
    };
    let app = crate::apps::toon_app(&state, TARGET.get().map(String::as_str))?;
    crate::funding::ensure_deposit(home, state.network, app, chain, amount)
}

/// What a packet came to.
pub enum Answer {
    Fulfilled {
        status: u64,
        body: String,
    },
    Rejected {
        code: String,
        message: String,
        /// The accumulated cost the connector stated, in base units; 0 when it stated none.
        cost: u128,
    },
    WrongFulfilment,
    /// The connector did not answer within [`packet_wait`]. The packet has expired by now.
    Unanswered,
}

/// How long a packet lives before a connector must reject it. Every packet the command line
/// sends has this expiry, and is waited on for [`packet_wait`].
const PACKET_EXPIRY: Duration = Duration::from_secs(30);

/// How long the command line waits for its connector's answer to a packet: the packet's
/// expiry and a few seconds more, so that a packet that outlasts its expiry is answered
/// with the connector's own reject rather than given up on. The hidden
/// `TOON_PACKET_WAIT_MS` shortens it for a test of a wait that runs out; it is not
/// documented and an operator is not told of it.
fn packet_wait() -> Duration {
    std::env::var("TOON_PACKET_WAIT_MS")
        .ok()
        .and_then(|millis| millis.parse().ok())
        .map_or(
            PACKET_EXPIRY + Duration::from_secs(5),
            Duration::from_millis,
        )
}

fn spoken(wait: Duration) -> String {
    if wait.subsec_millis() != 0 {
        return format!("{} milliseconds", wait.as_millis());
    }
    match wait.as_secs() {
        1 => "1 second".to_owned(),
        seconds => format!("{seconds} seconds"),
    }
}

/// What a packet nobody answered within the wait came to, for the operator.
pub fn unanswered_message() -> String {
    format!(
        "The connector did not answer within {}. The packet has expired by now and will not \
         be delivered; the command can be run again.",
        spoken(packet_wait())
    )
}

/// `error`, if it is for a packet that went unanswered, with the cost the caller read from
/// the watermarks in place of the whole amount [`send`] and the like assume.
pub fn repriced(error: Error, paid: u128) -> Error {
    match error.unanswered {
        Some(unanswered) => unanswered_cost(paid, unanswered.event),
        None => error,
    }
}

/// The error for a packet that went unanswered, with what it cost and, if it carried one,
/// the event, whose id the text names so that the relay can be asked for it.
pub fn unanswered_cost(paid: u128, event: Option<Value>) -> Error {
    let sentence = if paid > 0 {
        format!(" It cost {paid} base units.")
    } else {
        String::new()
    };
    let id = event
        .as_ref()
        .and_then(|event| event["id"].as_str())
        .map(|id| format!(" Event {id} may be asked of the relay with `toon event query`."))
        .unwrap_or_default();
    let message = format!("{}{sentence}{id}", unanswered_message());
    Error {
        unanswered: Some(crate::outcome::Unanswered { paid, event }),
        ..failed(ErrorCode::SendFailed, message)
    }
}

/// What the connector's `send` says a packet came to, as its [`Answer`]. A packet the
/// connector did not send, which only a dry run answers, is an error that sent nothing.
fn answer_of(outcome: connector_cli::Outcome) -> Result<Answer, Error> {
    use connector_cli::Outcome;
    Ok(match outcome {
        Outcome::Fulfilled { status, body } => Answer::Fulfilled {
            status: status.into(),
            body: String::from_utf8_lossy(&body).into_owned(),
        },
        Outcome::FulfilledWithWrongFulfillment => Answer::WrongFulfilment,
        Outcome::Rejected {
            code,
            message,
            accumulated_cost,
        } => Answer::Rejected {
            code,
            message,
            cost: accumulated_cost.into(),
        },
        Outcome::Unanswered => Answer::Unanswered,
        Outcome::NotSent => {
            return Err(Error {
                nothing_sent: true,
                ..failed(ErrorCode::SendFailed, "The connector did not send.".into())
            })
        }
    })
}

/// Add the cost of a rejected packet to its report's `json`, beside `outcome`: `cost` as a
/// decimal string and `complete`, which is `false` for a partial cost, the amount to carry
/// past the connector that stopped the packet. The connector's rule, `reject_cost_reading`,
/// says what `code` states: a reject that states no cost adds nothing, and neither does a
/// cost of 0.
pub fn add_cost(json: &mut Value, code: &str, cost: u128) {
    if cost > 0 {
        add_stated_cost(json, code, cost);
    }
}

/// [`add_cost`] for a probe, which states a cost of 0 as well: the path costs nothing.
pub fn add_probe_cost(json: &mut Value, code: &str, cost: u128) {
    add_stated_cost(json, code, cost);
}

fn add_stated_cost(json: &mut Value, code: &str, cost: u128) {
    match connector_cli::reject_cost_reading(code) {
        connector_cli::CostReading::Complete => {
            json["cost"] = json!(cost.to_string());
            json["complete"] = json!(true);
        }
        connector_cli::CostReading::Partial => {
            json["cost"] = json!(cost.to_string());
            json["complete"] = json!(false);
        }
        connector_cli::CostReading::NoAnswer => {}
    }
}

/// The sentence that states a rejected packet's `cost`, or nothing for a cost of 0 or for a
/// reject that states none. `flag` is the option that states an amount: the whole cost for a
/// complete one, or, for a partial one, the amount to carry past the connector that stopped
/// the packet.
pub fn cost_sentence(code: &str, cost: u128, flag: &str) -> String {
    if cost == 0 {
        String::new()
    } else {
        stated_cost_sentence(code, cost, flag, false)
    }
}

/// [`cost_sentence`] for a probe: a cost of 0 is said too, a complete cost names the amount
/// to state on `toon send`, and a partial one the amount to probe again with.
pub fn probe_cost_sentence(code: &str, cost: u128) -> String {
    stated_cost_sentence(code, cost, "--amount", true)
}

fn stated_cost_sentence(code: &str, cost: u128, flag: &str, probe: bool) -> String {
    match connector_cli::reject_cost_reading(code) {
        connector_cli::CostReading::NoAnswer => String::new(),
        connector_cli::CostReading::Partial if probe => format!(
            " The probe stopped at a connector it could not pay: {cost} base units is the \
             amount to carry to get past it, not the whole cost. Probe again with \
             `{flag} {cost} --yes`, which spends it."
        ),
        connector_cli::CostReading::Partial => format!(
            " The packet stopped at a connector it could not pay: {cost} base units is the amount \
             to carry to get past it, not the whole cost."
        ),
        connector_cli::CostReading::Complete if cost == 0 => " The path costs nothing.".to_owned(),
        connector_cli::CostReading::Complete if probe => {
            format!(" The path costs {cost} base units: state `toon send {flag} {cost}`.")
        }
        connector_cli::CostReading::Complete => {
            format!(" The path costs {cost} base units: state `{flag} {cost}`.")
        }
    }
}

/// What a refusal with 400 adds to its message: the connector answers a packet write with 400
/// only when the packet did not decode, before it originates anything.
const NOTHING_SENT_400: &str = " Nothing was sent or paid.";

/// What a refusal with 413 says. The connector reads a packet up to its request limit before
/// it decodes it, so a packet over the limit is refused whole: nothing is originated. An
/// agent node's connector reads at the connector's default, which is the figure stated. Every
/// packet `toon` sends comes here (a body, an event, a wrap), so the words name none of them.
fn too_large() -> String {
    format!(
        "The packet is too large to send: the connector refused it with 413 Payload Too Large. \
         One packet carries about 2 MiB ({} bytes) in all: what it carries and a few hundred \
         bytes around it. Nothing was sent or paid. Send less in one packet, or split it across \
         several sends if what receives it takes it in parts.",
        connector_domain::RequestLimit::DEFAULT.bytes()
    )
}

/// Whether the connector's `send` failed before any packet was originated: the operator
/// key could not be read, the identity to seal to could not be fetched, the packet could not
/// be sealed, the operator surface could not be dialed, or the write was refused with 401 (its
/// signature), 400 (a packet that did not decode), 413 (a packet over the request limit, which
/// is not read) or a 403 naming the key's scope, expiry or
/// limit (ADR 0078 decision 9). The connector counts a wait that ran out while dialing as
/// unanswered, so a failed dial wrote nothing. Any other refusal and anything after the write
/// may follow a packet that left, so none of them is here.
fn refused_before_origin(error: &connector_cli::SendError) -> bool {
    use connector_cli::SendError;
    match error {
        SendError::KeyFile { .. } | SendError::Identity { .. } | SendError::Seal(_) => true,
        SendError::Transport { refusal: None, .. } => true,
        SendError::Transport {
            refusal: Some(refusal),
            ..
        } => matches!(refusal.status, 400 | 401 | 413) || refusal.reason.is_some(),
        SendError::AnswerLost { .. } | SendError::Undecodable(_) | SendError::NotFulfilled(_) => {
            false
        }
    }
}

/// The connector's `send` failing with `error`, as the command's error: `spending_limit` for
/// a 403 naming the key's spending or deposit limit, `send_failed` otherwise, and
/// `nothing_sent` for a failure before any packet was originated.
fn send_failure(error: connector_cli::SendError) -> Error {
    use connector_cli::RefusalReason;
    let refusal = error.refusal();
    let code = match refusal.and_then(|refusal| refusal.reason) {
        Some(RefusalReason::SpendingLimit | RefusalReason::DepositLimit) => {
            ErrorCode::SpendingLimit
        }
        _ => ErrorCode::SendFailed,
    };
    let message = match refusal {
        Some(refusal) if refusal.status == 413 => too_large(),
        Some(refusal) => {
            let status = reqwest::StatusCode::from_u16(refusal.status)
                .map_or_else(|_| refusal.status.to_string(), |status| status.to_string());
            let note = if refusal.status == 400 {
                NOTHING_SENT_400
            } else {
                ""
            };
            format!(
                "The connector refused the write with {status}: {}{note}",
                refusal.body
            )
        }
        None => error.to_string(),
    };
    Error {
        nothing_sent: refused_before_origin(&error),
        ..failed(code, message)
    }
}

/// What a packet is sealed to.
#[derive(Clone, Copy)]
pub enum Seal<'a> {
    /// The connector the packet is sent through.
    Own,
    /// The connector at this self-description URL, which is asked for its identity.
    Url(&'a str),
    /// A key the caller holds, which is not fetched from anywhere.
    Key(&'a [u8; 65]),
}

impl<'a> Seal<'a> {
    /// Sealed to the connector at `seal_to`, or to the one the packet is sent through.
    pub fn to(seal_to: Option<&'a str>) -> Self {
        seal_to.map_or(Seal::Own, Seal::Url)
    }
}

/// The request a packet carries to the app. `body` is sent as `application/json` unless
/// `headers` has a `content-type`.
pub struct Request<'a> {
    pub method: &'a str,
    pub target: &'a str,
    pub headers: &'a [(String, String)],
    pub body: Vec<u8>,
}

impl Request<'_> {
    /// A JSON `POST /` carrying `body`.
    pub fn json(body: Vec<u8>) -> Request<'static> {
        Request {
            method: "POST",
            target: "/",
            headers: &[],
            body,
        }
    }
}

/// What the connector's `send` is handed for one packet of `amount` to `destination`, signed
/// with the key that signs `surface`'s writes and sealed to `seal_key`, the key of the connector
/// at `seal_to`. The key is always pinned, so the connector's `send` never fetches an identity:
/// its fetch has no timeout, and a host that never answered it would hold the packets lock and
/// the charge forever.
fn send_options(
    surface: &Surface,
    destination: &str,
    amount: u64,
    (seal_to, seal_key): (String, [u8; 65]),
    request: Request,
) -> connector_cli::SendOptions {
    connector_cli::SendOptions {
        operator_url: surface.url.clone(),
        operator_key: match &surface.held {
            Some(secret) => connector_cli::OperatorKey::InMemory(**secret),
            None => {
                connector_cli::OperatorKey::File(surface.write_key.to_string_lossy().into_owned())
            }
        },
        destination: destination.to_owned(),
        amount,
        seal_to,
        seal_key: Some(seal_key),
        target: request.target.to_owned(),
        method: request.method.to_owned(),
        body: request.body,
        headers: request.headers.to_vec(),
        expires_in_seconds: PACKET_EXPIRY.as_secs() as i64,
        wait: Some(packet_wait()),
        // The write goes to the operator surface on this machine, never through the overlay.
        socks_proxy: None,
        proxy_scope: connector_cli::ProxyScope::OnionOnly,
        dry_run: false,
        expect_fulfill: false,
    }
}

/// Send one packet of `amount` to `destination` through the connector at `surface`, sealed to
/// `seal`, carrying `request`, with the connector's own `send`, and return what the connector
/// says it came to. A request this machine makes for an identity leaves the way `egress` says.
fn send_on(
    surface: &Surface,
    egress: &Egress,
    destination: &str,
    amount: u64,
    seal: Seal,
    request: Request,
) -> Result<Answer, Error> {
    // The identity is fetched here, bounded and the way the egress says, before anything is
    // sent or the connector's `send` is called.
    let own = format!("{}/ilp", surface.url);
    let (seal_to, seal_key) = match seal {
        Seal::Key(key) => (own, *key),
        Seal::Own => {
            let key = identity(egress, &own)?;
            (own, key)
        }
        Seal::Url(url) => (url.to_owned(), identity(egress, url)?),
    };
    let options = send_options(surface, destination, amount, (seal_to, seal_key), request);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| {
            failed(
                ErrorCode::SendFailed,
                format!("The async runtime did not start: {error}."),
            )
        })?;
    let sent = runtime
        .block_on(connector_cli::send(&options))
        .map_err(send_failure)?;
    answer_of(sent.outcome)
}

/// Send one packet from the operator surface of the agent node at `home` to `destination`, for
/// `amount`, sealed to `seal`, carrying `request`, and return what the connector says it came
/// to.
pub fn dispatch(
    home: &Path,
    destination: &str,
    amount: u64,
    seal: Seal,
    request: Request,
) -> Result<Answer, Error> {
    send_on(
        &surface(home)?,
        &Egress::of(home)?,
        destination,
        amount,
        seal,
        request,
    )
}

/// One `--header 'Name: value'` as a pair, or a usage error naming it. Nothing is sent or
/// paid for a header that is not a valid HTTP header.
pub fn parse_header(text: &str) -> Result<(String, String), Error> {
    let bad = |why: &str| {
        failed(
            ErrorCode::Usage,
            format!("The header `{text}` is not `Name: value`: {why}."),
        )
    };
    let (name, value) = text.split_once(':').ok_or_else(|| bad("it has no colon"))?;
    let (name, value) = (name.trim(), value.trim());
    if name.is_empty() {
        return Err(bad("its name is empty"));
    }
    reqwest::header::HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| bad("its name is not a valid HTTP header name"))?;
    reqwest::header::HeaderValue::from_str(value)
        .map_err(|_| bad("its value is not a valid HTTP header value"))?;
    Ok((name.to_owned(), value.to_owned()))
}

/// Every `--header` of a command, parsed.
pub fn parse_headers(texts: &[String]) -> Result<Vec<(String, String)>, Error> {
    texts.iter().map(|text| parse_header(text)).collect()
}

/// The sealing key the connector at `seal_to` gives as its identity, asked for the way
/// `egress` says a request leaves this machine. Nothing has been sent when it fails.
pub(crate) fn identity(egress: &Egress, seal_to: &str) -> Result<[u8; 65], Error> {
    let not_sent = |message: String| Error {
        nothing_sent: true,
        ..failed(ErrorCode::SendFailed, message)
    };
    let identity_url = format!("{}/identity", seal_to.trim_end_matches('/'));
    let identity: Value = egress
        .client(&identity_url, PATIENCE)
        .map_err(|error| Error {
            nothing_sent: true,
            ..error
        })?
        .get(&identity_url)
        .send()
        .and_then(|response| response.json())
        .map_err(|error| {
            not_sent(format!(
                "{identity_url} did not give its identity: {error}."
            ))
        })?;
    identity["publicKey"]
        .as_str()
        .and_then(|key| hex::decode(key.trim_start_matches("0x")).ok())
        .and_then(|key| key.try_into().ok())
        .ok_or_else(|| not_sent(format!("{identity_url} has no 65-byte `publicKey`.")))
}

/// `toon send`: one packet from the operator surface to `destination`, for `amount`,
/// sealed to the connector at `seal_to`, or to this one.
/// A packet that is not fulfilled is a report, not an error, and exits 1.
#[allow(clippy::too_many_arguments)]
pub fn send(
    home: &Path,
    destination: &str,
    amount: u64,
    seal_to: Option<&str>,
    method: &str,
    target: &str,
    headers: &[(String, String)],
    body: Option<&Path>,
) -> Result<Report, Error> {
    send_packet(
        home,
        destination,
        amount,
        seal_to,
        method,
        target,
        headers,
        body,
        false,
    )
}

/// `toon probe`: the packet of [`send`], read for what it says about cost. A reject that
/// states a cost, complete or partial, is a success, and a cost of 0 is stated.
#[allow(clippy::too_many_arguments)]
pub fn probe(
    home: &Path,
    destination: &str,
    amount: u64,
    seal_to: Option<&str>,
    method: &str,
    target: &str,
    headers: &[(String, String)],
    body: Option<&Path>,
) -> Result<Report, Error> {
    send_packet(
        home,
        destination,
        amount,
        seal_to,
        method,
        target,
        headers,
        body,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn send_packet(
    home: &Path,
    destination: &str,
    amount: u64,
    seal_to: Option<&str>,
    method: &str,
    target: &str,
    headers: &[(String, String)],
    body: Option<&Path>,
    probing: bool,
) -> Result<Report, Error> {
    // A body that cannot be read is found out before anything is sent.
    let body = match body {
        Some(path) => std::fs::read(path).map_err(|error| Error {
            nothing_sent: true,
            ..failed(
                ErrorCode::SendFailed,
                format!("{} could not be read: {error}.", path.display()),
            )
        })?,
        None => Vec::new(),
    };
    send_packet_with(destination, amount, target, probing, |target| {
        dispatch(
            home,
            destination,
            amount,
            Seal::to(seal_to),
            Request {
                method,
                target,
                headers,
                body,
            },
        )
    })
}

/// `toon send` through an agent key (ADR 0010): the packet is originated by a signed write of
/// the connector at `surface`, sealed to `seal_to` or to that connector. The agent node's home
/// is never read, and the request leaves directly.
#[allow(clippy::too_many_arguments)]
pub fn send_as_agent(
    surface: &Surface,
    destination: &str,
    amount: u64,
    seal_to: Option<&str>,
    (method, target): (&str, &str),
    headers: &[(String, String)],
    body: Option<&Path>,
) -> Result<Report, Error> {
    let body = match body {
        Some(path) => std::fs::read(path).map_err(|error| Error {
            nothing_sent: true,
            ..failed(
                ErrorCode::SendFailed,
                format!("{} could not be read: {error}.", path.display()),
            )
        })?,
        None => Vec::new(),
    };
    send_packet_with(destination, amount, target, false, |target| {
        send_on(
            surface,
            &Egress::direct(),
            destination,
            amount,
            Seal::to(seal_to),
            Request {
                method,
                target,
                headers,
                body,
            },
        )
    })
}

/// One packet of `amount` to `destination`, carrying `body` as a JSON `POST /` request,
/// originated by a signed write of the connector at `surface` and sealed to `seal`. The agent
/// node's home is never read, and the request leaves directly (ADR 0010).
pub fn write_as_agent(
    surface: &Surface,
    destination: &str,
    amount: u64,
    seal: Seal,
    body: Vec<u8>,
) -> Result<Answer, Error> {
    send_on(
        surface,
        &Egress::direct(),
        destination,
        amount,
        seal,
        Request::json(body),
    )
}

/// [`send_packet`], the packet sent by `dispatch` once the target is relative to the
/// route's handler.
fn send_packet_with(
    destination: &str,
    amount: u64,
    target: &str,
    probing: bool,
    dispatch: impl FnOnce(&str) -> Result<Answer, Error>,
) -> Result<Report, Error> {
    // The connector takes the target relative to the route's handler, and `--path` names
    // it from the handler's root.
    let target = match target.strip_prefix('/') {
        Some("") | None => target,
        Some(relative) => relative,
    };
    let answer = dispatch(target)?;
    if matches!(answer, Answer::Unanswered) {
        // `toon send` reads the watermarks, which only its caller can.
        return Err(unanswered_cost(u128::from(amount), None));
    }
    let sent = format!("{amount} base units to {destination}");
    Ok(match answer {
        Answer::Fulfilled { status, body } => Report {
            exit: Exit::Success,
            json: json!({
                "destination": destination,
                "amount": amount,
                "outcome": "fulfilled",
                "response": { "status": status, "body": body },
            }),
            text: format!("Fulfilled: {sent}. The app answered {status}."),
        },
        Answer::Rejected {
            code,
            message,
            cost,
        } => {
            let mut json = json!({
                "destination": destination,
                "amount": amount,
                "outcome": "rejected",
                "reject": { "code": code, "message": message },
            });
            let (exit, sentence) = if probing {
                add_probe_cost(&mut json, &code, cost);
                let states_cost = json.get("cost").is_some();
                (
                    if states_cost {
                        Exit::Success
                    } else {
                        Exit::Failure
                    },
                    probe_cost_sentence(&code, cost),
                )
            } else {
                add_cost(&mut json, &code, cost);
                (Exit::Failure, cost_sentence(&code, cost, "--amount"))
            };
            Report {
                exit,
                json,
                text: format!("Rejected with {code}: {sent}. {message}{sentence}"),
            }
        }
        Answer::Unanswered => unreachable!("handled above"),
        Answer::WrongFulfilment => Report {
            exit: Exit::Failure,
            json: json!({
                "destination": destination,
                "amount": amount,
                "outcome": "wrong_fulfilment",
            }),
            text: format!(
                "Fulfilled, but not by this connector: {sent}. The fulfilment did not match."
            ),
        },
    })
}

/// `toon channel`.
pub fn channel(home: &Path, command: ChannelCommand) -> Result<Report, Error> {
    match command {
        ChannelCommand::List => channel_list(home),
        ChannelCommand::Open {
            terms,
            deposit,
            url,
        } => channel_open(home, &terms, deposit, url.as_deref()),
        ChannelCommand::Fund { id, amount } => channel_fund(home, &id, amount),
        ChannelCommand::Withdraw { id } => channel_withdraw(home, &id),
        ChannelCommand::Land { id } => channel_land(home, &id),
    }
}

/// `toon peer`.
pub fn peer(home: &Path, command: &PeerCommand) -> Result<Report, Error> {
    match command {
        PeerCommand::Add(args) => {
            // Refused before the spending limit is charged: nothing is sent. A deposit over
            // the limit is refused as such, whatever the wallet holds.
            spending::check(home, args.deposit)?;
            ensure_deposit(home, args.chain, args.deposit)?;
            spending::spend(home, args.deposit, args.yes, || {
                let peered = peer_add(
                    home,
                    &PeerAdd {
                        address: &args.address,
                        deposit: args.deposit,
                        id: args.id.as_deref(),
                        fee: args.fee,
                        max_packet_amount: args.max_packet_amount,
                        chain: args.chain,
                    },
                )?;
                Ok((peered.report, peered.deposited))
            })
        }
        PeerCommand::List => peer_list(home),
        PeerCommand::Remove { id } => peer_remove(home, id),
    }
}

/// `toon route`.
pub fn route(home: &Path, command: &RouteCommand) -> Result<Report, Error> {
    match command {
        RouteCommand::List => route_list(home),
        RouteCommand::Add {
            prefix,
            peer,
            price,
        } => route_add(home, prefix, peer, *price),
        RouteCommand::Price { prefix, price, yes } => {
            crate::apps::route_price(home, prefix, *price, *yes)
        }
        RouteCommand::Remove { prefix } => route_remove(home, prefix),
    }
}

/// The prefix a joined network's packets are forwarded under.
const NETWORK_PREFIX: &str = "g.toon";

/// Forward over the peering `name` each address the connector at `connector_url` publishes
/// that the routes made so far do not cover. Returns every prefix forwarded, `g.toon`
/// first, and a sentence for the report when some address was left unrouted.
fn route_published(
    home: &Path,
    state: &State,
    connector_url: &str,
    name: &str,
) -> (Vec<String>, String) {
    let mut forwarded = vec![NETWORK_PREFIX.to_owned()];
    let by_hand = |what: String| {
        format!(" {what} Add a route by hand with `toon route add <address> --peer {name}`.")
    };
    let egress = Egress::of_state(home, state);
    let mut addresses = match crate::describe::published_addresses(&egress, connector_url) {
        Ok(addresses) => addresses,
        Err(error) => {
            return (
                forwarded,
                by_hand(format!(
                    "The connector's own addresses were not routed: its self-description \
                     could not be read ({}).",
                    error.message.trim_end_matches('.')
                )),
            )
        }
    };
    addresses.sort_by_key(String::len);
    let mut failed_routes = Vec::new();
    for address in addresses {
        if forwarded.iter().any(|prefix| covers(prefix, &address)) {
            continue;
        }
        match route_add(home, &address, name, 0) {
            Ok(_) => forwarded.push(address),
            Err(error) => failed_routes.push(format!("{address} ({})", error.message)),
        }
    }
    let note = if failed_routes.is_empty() {
        String::new()
    } else {
        by_hand(format!(
            "These addresses of the connector were not routed: {}.",
            failed_routes.join("; ")
        ))
    };
    (forwarded, note)
}

/// `toon join`: peer toward the network's connector for `deposit`, forward the network's
/// prefix over the peering, and read the network's relay. All of it is under the
/// spending limit, as the one deposit.
pub fn join(home: &Path, args: &JoinArgs) -> Result<Report, Error> {
    // Refused before the spending limit is charged: a refused join moves nothing.
    let Some(mut state) = State::load(home)? else {
        return Err(node::no_agent_node(home));
    };
    let name = args.network.name();
    if state.network != args.network {
        return Err(failed(
            ErrorCode::JoinRefused,
            format!(
                "This agent node was initialised for {}, whose chain it settles on: it cannot join {name}.",
                state.network.name()
            ),
        ));
    }
    if let Some(joined) = &state.joined {
        return Err(failed(
            ErrorCode::JoinRefused,
            format!("This agent node has already joined {joined}."),
        ));
    }
    let Some(connector_url) = state.connector_url.clone() else {
        if state.network == Profile::Sandbox {
            return Err(failed(
                ErrorCode::JoinRefused,
                crate::wallet::SANDBOX_HUB_NOTE.to_owned(),
            ));
        }
        return Err(failed(
            ErrorCode::JoinRefused,
            format!(
                "This agent node records no connector for {name}. \
                 Name one with `--connector-url` (and `--relay-url`) on `init`."
            ),
        ));
    };
    let app = crate::apps::toon_app(&state, TARGET.get().map(String::as_str))?;
    // A deposit over the limit is refused as such, whatever the wallet holds.
    spending::check(home, args.deposit)?;
    crate::funding::ensure_deposit(home, state.network, app, args.chain, args.deposit)?;
    spending::spend(home, args.deposit, args.yes, || {
        let peered = peer_add(
            home,
            &PeerAdd {
                address: &connector_url,
                deposit: args.deposit,
                id: Some(name),
                fee: 0,
                max_packet_amount: 0,
                chain: args.chain,
            },
        )
        .map_err(|mut error| {
            if state.connector_url.as_deref() != state.network.connector_url() {
                error.message = format!(
                    "{} The connector URL {connector_url} was set at `init` and is saved \
                     as `connector_url` in {}; change it there.",
                    error.message,
                    node::state_path(home).display()
                );
            }
            error
        })?;
        let deposited = peered.deposited;
        let peered = peered.report;
        let routed = route_add(home, NETWORK_PREFIX, name, 0)?;
        let (forwarded, unrouted) = route_published(home, &state, &connector_url, name);
        let relay = state.relay_url.clone();
        state.joined = Some(name.to_owned());
        // `peer_add` recorded the peering in the state on disk, which this copy predates.
        state
            .peerings
            .insert(name.to_owned(), connector_url.clone());
        if let Some(relay) = &relay {
            if !state.reads.contains(relay) {
                state.reads.push(relay.clone());
            }
        }
        state.save(home)?;
        let paid = if deposited {
            format!("deposit {}", args.deposit)
        } else {
            "its channel already open and nothing deposited".to_owned()
        };
        let reading = match &relay {
            Some(relay) => format!("Reading its relay at {relay}."),
            None => "It names no relay, so the agent reads no relay of it.".to_owned(),
        };
        Ok((
            Report {
                exit: Exit::Success,
                json: json!({
                    "network": name,
                    "peering": peered.json["peering"],
                    "route": routed.json["route"],
                    "routes": forwarded,
                    "relay": relay,
                    "deposited": deposited,
                }),
                text: format!(
                    "Joined {name}: peered with {connector_url} and forwarding {} to it, {paid}. \
                     {reading}{unrouted}\n\
                     Its connector forwards back to you only if its operator creates a peering toward you in return.",
                    forwarded.join(", "),
                ),
            },
            deposited,
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::parse_header;
    use super::{
        add_cost, add_probe_cost, answer_of, cost_sentence, packet_wait, peer_add_on,
        peer_and_route_on, probe_cost_sentence, send_failure, send_options, Answer, PeerAdd,
        Request, Surface, AMBIGUOUS_CHAIN, AMBIGUOUS_CHAIN_LIST, PACKET_EXPIRY, REPLAYED,
        STALE_READ, UNREAD, UNREAD_TIMEOUT,
    };
    use super::{history_report, land_report, parse_packet_counts, PacketCounts};
    use super::{Networks, Settles};
    use crate::cli::Chain;
    use crate::outcome::ErrorCode;
    use crate::profile::Profile;
    use std::io::{Read, Write};

    /// A connector that answers each `POST /peers` with the next of `answers`, and says
    /// when each arrived. The last answer repeats.
    fn connector(
        answers: Vec<(u16, String)>,
    ) -> (String, std::sync::mpsc::Receiver<std::time::Instant>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        let url = format!("http://{}", listener.local_addr().expect("an address"));
        let (arrived, seen) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for (index, stream) in listener.incoming().enumerate() {
                let mut stream = stream.expect("a connection");
                let mut buffer = [0u8; 8192];
                let _ = stream.read(&mut buffer);
                let _ = arrived.send(std::time::Instant::now());
                let (status, body) = &answers[index.min(answers.len() - 1)];
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (url, seen)
    }

    fn surface(home: &std::path::Path, url: String) -> Surface {
        let write_key = home.join("write.key");
        std::fs::write(&write_key, [7u8; 32]).expect("the key");
        Surface {
            url,
            toon_app: "relay".to_owned(),
            bearer_token: home.join("token"),
            write_key,
            held: None,
            plaintext_peers: true,
            gas: None,
            networks: Networks {
                evm: Settles::On("eip155:84532".to_owned()),
                solana: Settles::On("solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1".to_owned()),
            },
        }
    }

    fn add() -> PeerAdd<'static> {
        PeerAdd {
            address: "http://127.0.0.1:1/ilp",
            deposit: 5,
            id: Some("far"),
            fee: 0,
            max_packet_amount: 0,
            chain: None,
        }
    }

    fn stale() -> (u16, String) {
        (502, format!("the opening deposit into 'c' {STALE_READ}"))
    }

    fn unread() -> (u16, String) {
        (
            502,
            format!("{UNREAD} http://x.anyone/ilp: error sending request: {UNREAD_TIMEOUT}"),
        )
    }

    fn found() -> (u16, String) {
        (
            200,
            r#"{"id":"far","channel":{"id":"c","status":"found"}}"#.to_owned(),
        )
    }

    #[test]
    fn a_peering_refused_for_a_stale_read_is_repeated_a_second_apart_and_counts_the_deposit() {
        let home = tempfile::tempdir().expect("a directory");
        let (url, seen) = connector(vec![stale(), stale(), found()]);
        let peered = peer_add_on(&surface(home.path(), url), &add()).expect("peered");
        assert!(peered.deposited, "the deposit this command sent is counted");
        assert!(!peered.report.text.contains("nothing deposited"));
        let times: Vec<_> = seen.try_iter().collect();
        assert_eq!(times.len(), 3);
        for pair in times.windows(2) {
            assert!(pair[1] - pair[0] >= std::time::Duration::from_secs(1));
        }
    }

    #[test]
    fn a_502_about_gas_is_unfunded_and_any_other_stays_peer_failed_with_its_text() {
        let home = tempfile::tempdir().expect("a directory");
        let gas = (502, "out of gas: gas required exceeds: 66555".to_owned());
        let other = (502, "the peer refused the handshake".to_owned());
        for ((status, text), code) in [(gas, ErrorCode::Unfunded), (other, ErrorCode::PeerFailed)] {
            let (url, _) = connector(vec![(status, text.clone())]);
            let surface = Surface {
                gas: Some(super::GasRefusal::example()),
                ..surface(home.path(), url)
            };
            let Err(error) = peer_add_on(&surface, &add()) else {
                panic!("the peering was made");
            };
            assert_eq!(error.code, code, "{}", error.message);
            if code == ErrorCode::PeerFailed {
                assert_eq!(error.message, super::refusal(status, &text));
            } else {
                assert!(error.message.contains("0xabc"), "{}", error.message);
            }
        }
    }

    #[test]
    fn a_peering_refused_every_time_fails_and_says_to_run_it_again() {
        let home = tempfile::tempdir().expect("a directory");
        let (url, seen) = connector(vec![stale()]);
        let Err(error) = peer_add_on(&surface(home.path(), url), &add()) else {
            panic!("the peering was made");
        };
        assert_eq!(error.code, ErrorCode::PeerFailed);
        assert!(
            error.message.contains("confirmed on chain"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("same command again"),
            "{}",
            error.message
        );
        assert!(!crate::spending::failed_before_paying(&error));
        assert_eq!(
            seen.try_iter().count(),
            1 + super::STALE_READ_REPEATS as usize
        );
    }

    #[test]
    fn a_reject_with_a_cost_states_it_and_an_r01_is_a_floor() {
        let mut json = serde_json::json!({ "outcome": "rejected" });
        add_cost(&mut json, "F03", 101);
        assert_eq!(json["cost"], "101");
        assert_eq!(json["complete"], true);
        assert!(cost_sentence("F03", 101, "--amount").contains("`--amount 101`"));

        let mut json = serde_json::json!({ "outcome": "rejected" });
        add_cost(&mut json, "R01", 7);
        assert_eq!(json["cost"], "7");
        assert_eq!(json["complete"], false);
        let text = cost_sentence("R01", 7, "--packet-amount");
        assert!(
            text.contains("7 base units is the amount to carry to get past it"),
            "{text}"
        );
        assert!(text.contains("not the whole cost"), "{text}");

        let mut json = serde_json::json!({ "outcome": "rejected" });
        add_cost(&mut json, "F03", 0);
        assert_eq!(json, serde_json::json!({ "outcome": "rejected" }));
        assert_eq!(cost_sentence("F03", 0, "--amount"), "");
    }

    #[test]
    fn a_reject_that_states_no_cost_carries_none_whatever_figure_rode_on_it() {
        let mut json = serde_json::json!({ "outcome": "rejected" });
        add_cost(&mut json, "F02", 50);
        add_probe_cost(&mut json, "T01", 50);
        assert_eq!(json, serde_json::json!({ "outcome": "rejected" }));
        assert_eq!(cost_sentence("F02", 50, "--amount"), "");
        assert_eq!(probe_cost_sentence("F02", 50), "");
    }

    #[test]
    fn a_probe_states_a_cost_of_0_and_says_the_path_costs_nothing() {
        let mut json = serde_json::json!({ "outcome": "rejected" });
        add_probe_cost(&mut json, "F03", 0);
        assert_eq!(json["cost"], "0");
        assert_eq!(json["complete"], true);
        assert!(probe_cost_sentence("F03", 0).contains("costs nothing"));
    }

    #[test]
    fn a_probe_names_the_send_for_a_complete_cost_and_the_probe_again_for_a_partial_one() {
        assert!(probe_cost_sentence("F03", 1000).contains("`toon send --amount 1000`"));
        let partial = probe_cost_sentence("R01", 1100);
        assert!(partial.contains("`--amount 1100 --yes`"), "{partial}");
        assert!(partial.contains("not the whole cost"), "{partial}");
    }

    #[test]
    fn a_channel_found_on_the_first_answer_moved_nothing() {
        let home = tempfile::tempdir().expect("a directory");
        let (url, _) = connector(vec![found()]);
        let peered = peer_add_on(&surface(home.path(), url), &add()).expect("peered");
        assert!(!peered.deposited);
        assert!(peered.report.text.contains("nothing deposited"));
        assert!(!peered.report.text.contains("deposit 5"));
        assert_eq!(peered.report.json["deposited"], false);
    }

    #[test]
    fn a_repeat_refused_another_way_still_says_the_deposit_confirmed() {
        let home = tempfile::tempdir().expect("a directory");
        let (url, _) = connector(vec![
            stale(),
            (401, "signature has already been used".to_owned()),
        ]);
        let Err(error) = peer_add_on(&surface(home.path(), url), &add()) else {
            panic!("the peering was made");
        };
        assert_eq!(error.code, ErrorCode::PeerFailed);
        assert!(
            error.message.contains("confirmed on chain"),
            "{}",
            error.message
        );
        assert!(!crate::spending::failed_before_paying(&error));
    }

    fn replayed() -> (u16, String) {
        (401, super::REPLAYED.to_owned())
    }

    #[test]
    fn a_write_refused_as_a_replay_is_signed_again_once_the_second_has_turned() {
        let home = tempfile::tempdir().expect("a directory");
        let (url, seen) = connector(vec![replayed(), found()]);
        let peered = peer_add_on(&surface(home.path(), url), &add()).expect("peered");
        assert!(!peered.deposited, "the connector found the channel");
        let times: Vec<_> = seen.try_iter().collect();
        assert_eq!(times.len(), 2);
        let wait = times[1] - times[0];
        assert!(wait < std::time::Duration::from_millis(1_500), "{wait:?}");
    }

    #[test]
    fn a_write_refused_as_a_replay_twice_says_nothing_was_done_and_is_not_repeated_again() {
        let home = tempfile::tempdir().expect("a directory");
        let (url, seen) = connector(vec![replayed()]);
        let Err(error) = peer_add_on(&surface(home.path(), url), &add()) else {
            panic!("the peering was made");
        };
        assert_eq!(error.code, ErrorCode::PeerFailed);
        assert!(
            error.message.contains("Nothing was done"),
            "{}",
            error.message
        );
        assert!(error.message.contains("again"), "{}", error.message);
        assert!(crate::spending::failed_before_paying(&error));
        assert_eq!(seen.try_iter().count(), 2);
    }

    #[test]
    fn a_write_refused_with_401_for_another_reason_is_not_repeated_and_paid_nothing() {
        let home = tempfile::tempdir().expect("a directory");
        let (url, seen) = connector(vec![(401, "signature has expired".to_owned())]);
        let Err(error) = peer_add_on(&surface(home.path(), url), &add()) else {
            panic!("the peering was made");
        };
        assert_eq!(error.code, ErrorCode::PeerFailed);
        assert_eq!(
            error.message,
            "The connector answered 401: signature has expired"
        );
        assert!(crate::spending::failed_before_paying(&error));
        assert_eq!(seen.try_iter().count(), 1);
    }

    /// This test binary's bytes, with the connector `toon connector` serves linked in as it
    /// is in `toon`. The test harness never calls `main`, so nothing else here keeps the
    /// connector's node, and its wording, from being left out of the link.
    fn embedded_connector() -> Vec<u8> {
        std::hint::black_box(crate::connector::serve as fn(&std::path::Path) -> _);
        std::fs::read(std::env::current_exe().expect("this binary")).expect("read")
    }

    /// The repeat of a peering is keyed on the connector's wording, which the connector
    /// keeps in a string literal after the channel's quoted name. The connector's crates
    /// are linked into this binary, so a pin move that rewords the refusal fails here
    /// instead of ending the repeat. `STALE_READ` alone is in this binary whatever the
    /// connector says, so the search is for it as the connector's literal goes on.
    #[test]
    fn the_connectors_stale_read_wording_is_pinned() {
        let binary = embedded_connector();
        let wording = [b"' ".as_slice(), STALE_READ.as_bytes()].concat();
        let found = binary
            .windows(wording.len())
            .any(|window| window == wording.as_slice());
        assert!(
            found,
            "the embedded connector no longer says {STALE_READ:?}"
        );
    }

    /// The timeout repeat is keyed on the start of the connector's refusal, a string literal
    /// in its crates, and on the reason reqwest gives a read that outlasted its wait.
    /// `tests/integration/peer_unread.rs` pins the pair through the running connector.
    #[test]
    fn the_connectors_unread_wording_is_pinned() {
        let binary = embedded_connector();
        // A format string is kept in pieces, so the literal ends where `{url}` begins.
        let wording = [UNREAD.as_bytes(), b" "].concat();
        assert!(
            binary
                .windows(wording.len())
                .any(|window| window == wording.as_slice()),
            "the embedded connector no longer says {UNREAD:?}"
        );
    }

    /// The connector's refusal is a format string kept in pieces; the pieces the refusal is
    /// recognised by are searched for in the embedded connector.
    #[test]
    fn the_connectors_ambiguous_chain_wording_is_pinned() {
        let binary = embedded_connector();
        for wording in [AMBIGUOUS_CHAIN, AMBIGUOUS_CHAIN_LIST] {
            assert!(
                binary
                    .windows(wording.len())
                    .any(|window| window == wording.as_bytes()),
                "the embedded connector no longer says {wording:?}"
            );
        }
    }

    fn ambiguous() -> (u16, String) {
        (
            400,
            format!(
                "this connector and http://x/ilp{AMBIGUOUS_CHAIN_LIST}eip155:84532, \
                 solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1{AMBIGUOUS_CHAIN}"
            ),
        )
    }

    #[test]
    fn an_ambiguous_chain_refusal_names_the_chains_and_gives_the_amount_back() {
        let home = tempfile::tempdir().expect("a directory");
        let (url, seen) = connector(vec![ambiguous()]);
        let Err(error) = peer_add_on(&surface(home.path(), url), &add()) else {
            panic!("the peering was made");
        };
        assert_eq!(error.code, ErrorCode::PeerFailed);
        assert!(error.message.contains("--chain"), "{}", error.message);
        assert!(
            error
                .message
                .contains("eip155:84532, solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("name one as `network`"),
            "{}",
            error.message
        );
        assert!(crate::spending::failed_before_paying(&error));
        assert_eq!(seen.try_iter().count(), 1);
    }

    #[test]
    fn a_deposit_is_counted_though_the_route_after_it_is_refused_before_anything_is_sent() {
        let home = tempfile::tempdir().expect("a directory");
        let opened = r#"{"id":"far","channel":{"id":"c","status":"opened"}}"#.to_owned();
        let (url, _) = connector(vec![(200, opened), (401, "unauthorized".to_owned())]);
        let mut deposits = 0;
        let Err(error) =
            peer_and_route_on(&surface(home.path(), url), &add(), "g.far", &mut deposits)
        else {
            panic!("the route was made");
        };
        assert_eq!(error.code, ErrorCode::RouteFailed);
        assert!(crate::spending::failed_before_paying(&error));
        assert_eq!(deposits, 1, "the peering's deposit landed before the route");
    }

    #[test]
    fn any_other_400_stays_counted() {
        let home = tempfile::tempdir().expect("a directory");
        let (url, _) = connector(vec![(400, "the deposit is below the minimum".to_owned())]);
        let Err(error) = peer_add_on(&surface(home.path(), url), &add()) else {
            panic!("the peering was made");
        };
        assert_eq!(error.code, ErrorCode::PeerFailed);
        assert!(!crate::spending::failed_before_paying(&error));
    }

    /// What a request to a connector that answers once with a found channel carried.
    fn request_to_connector(add: &PeerAdd) -> String {
        let home = tempfile::tempdir().expect("a directory");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        let url = format!("http://{}", listener.local_addr().expect("an address"));
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("a connection");
            let mut buffer = [0u8; 8192];
            let read = stream.read(&mut buffer).expect("a request");
            let (_, body) = found();
            let _ = write!(
                stream,
                "HTTP/1.1 200 X\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            String::from_utf8_lossy(&buffer[..read]).into_owned()
        });
        peer_add_on(&surface(home.path(), url), add).expect("peered");
        handle.join().expect("the request")
    }

    /// The connector refuses `chain` by name (its ADR 0086): a peering is on one network.
    #[test]
    fn a_chain_is_sent_as_the_caip_2_network_this_node_settles_on_and_not_at_all_otherwise() {
        for (chain, expected) in [
            (
                Some(Chain::Solana),
                Some("\"network\":\"solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1\""),
            ),
            (Some(Chain::Evm), Some("\"network\":\"eip155:84532\"")),
            (None, None),
        ] {
            let request = request_to_connector(&PeerAdd { chain, ..add() });
            assert!(!request.contains("\"chain\""), "{request}");
            match expected {
                Some(member) => assert!(request.contains(member), "{request}"),
                None => assert!(!request.contains("\"network\""), "{request}"),
            }
        }
    }

    /// An agent key's surface knows no settings, and a sandbox's Solana cluster has no fixed
    /// genesis: the connector's own list of the networks on offer names the chain's.
    #[test]
    fn a_chain_whose_network_is_not_known_is_named_from_the_connectors_refusal() {
        let home = tempfile::tempdir().expect("a directory");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        let url = format!("http://{}", listener.local_addr().expect("an address"));
        let handle = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for (status, body) in [ambiguous(), found()] {
                let (mut stream, _) = listener.accept().expect("a connection");
                let mut buffer = [0u8; 8192];
                let read = stream.read(&mut buffer).expect("a request");
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                requests.push(String::from_utf8_lossy(&buffer[..read]).into_owned());
            }
            requests
        });
        let surface = Surface {
            networks: Networks::default(),
            ..surface(home.path(), url)
        };
        let chain = Some(Chain::Solana);
        peer_add_on(&surface, &PeerAdd { chain, ..add() }).expect("peered");
        let requests = handle.join().expect("the requests");
        assert!(!requests[0].contains("\"network\""), "{}", requests[0]);
        assert!(
            requests[1].contains("\"network\":\"solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1\""),
            "{}",
            requests[1]
        );
    }

    #[test]
    fn a_chain_this_node_does_not_settle_on_is_refused_before_anything_is_sent() {
        let home = tempfile::tempdir().expect("a directory");
        let (url, seen) = connector(vec![found()]);
        let surface = Surface {
            networks: Networks {
                evm: Settles::On("eip155:84532".to_owned()),
                solana: Settles::Nowhere,
            },
            ..surface(home.path(), url)
        };
        let chain = Some(Chain::Solana);
        let Err(error) = peer_add_on(&surface, &PeerAdd { chain, ..add() }) else {
            panic!("the peering was made");
        };
        assert_eq!(error.code, ErrorCode::PeerFailed);
        assert!(error.message.contains("solana"), "{}", error.message);
        assert!(crate::spending::failed_before_paying(&error));
        assert_eq!(seen.try_iter().count(), 0);
    }

    #[test]
    fn a_peering_whose_self_description_timed_out_is_repeated_and_reported_as_a_first_success() {
        let home = tempfile::tempdir().expect("a directory");
        let (url, seen) = connector(vec![unread(), unread(), found()]);
        let peered = peer_add_on(&surface(home.path(), url), &add()).expect("peered");
        assert!(!peered.deposited);
        assert!(peered.report.text.contains("nothing deposited"));
        assert_eq!(seen.try_iter().count(), 3);
    }

    #[test]
    fn a_peering_whose_self_description_always_timed_out_fails_with_the_refusal() {
        let home = tempfile::tempdir().expect("a directory");
        let (url, seen) = connector(vec![unread()]);
        let Err(error) = peer_add_on(&surface(home.path(), url), &add()) else {
            panic!("the peering was made");
        };
        assert_eq!(error.code, ErrorCode::PeerFailed);
        assert!(error.message.contains(UNREAD_TIMEOUT), "{}", error.message);
        assert_eq!(seen.try_iter().count(), 1 + super::UNREAD_REPEATS as usize);
    }

    #[test]
    fn a_self_description_unread_for_another_reason_is_attempted_once() {
        let home = tempfile::tempdir().expect("a directory");
        let refused = (502, format!("{UNREAD} http://x/ilp: connection refused"));
        let (url, seen) = connector(vec![refused]);
        assert!(peer_add_on(&surface(home.path(), url), &add()).is_err());
        assert_eq!(seen.try_iter().count(), 1);
    }

    #[test]
    fn a_stale_read_after_a_timeout_is_still_repeated() {
        let home = tempfile::tempdir().expect("a directory");
        let (url, seen) = connector(vec![unread(), stale(), found()]);
        let peered = peer_add_on(&surface(home.path(), url), &add()).expect("peered");
        assert!(peered.deposited);
        assert_eq!(seen.try_iter().count(), 3);
    }

    /// The connector keeps its wording for a replayed signature in a private type, so it is
    /// pinned through the running connector, by
    /// `the_connectors_replay_wording_is_pinned` in `tests/integration/peer.rs`. This keeps that test
    /// on the wording the repeat is keyed on.
    #[test]
    fn the_replay_wording_pinned_is_the_one_the_repeat_is_keyed_on() {
        let pinned = include_str!("../tests/integration/peer.rs");
        assert!(
            pinned.contains(&format!("text.contains({REPLAYED:?})")),
            "tests/integration/peer.rs no longer pins {REPLAYED:?}"
        );
    }

    #[test]
    fn each_outcome_of_the_connectors_send_is_its_answer() {
        use connector_cli::Outcome;
        match answer_of(Outcome::Fulfilled {
            status: 201,
            body: b"{\"ok\":true}".to_vec(),
        }) {
            Ok(Answer::Fulfilled { status, body }) => {
                assert_eq!(status, 201);
                assert_eq!(body, "{\"ok\":true}");
            }
            _ => panic!("not fulfilled"),
        }
        assert!(matches!(
            answer_of(Outcome::FulfilledWithWrongFulfillment),
            Ok(Answer::WrongFulfilment)
        ));
        match answer_of(Outcome::Rejected {
            code: "F02".into(),
            message: "No route to g.nobody.here.".into(),
            accumulated_cost: u64::MAX,
        }) {
            Ok(Answer::Rejected {
                code,
                message,
                cost,
            }) => {
                assert_eq!(code, "F02");
                assert_eq!(message, "No route to g.nobody.here.");
                assert_eq!(cost, 18_446_744_073_709_551_615);
            }
            _ => panic!("not a reject"),
        }
        assert!(matches!(
            answer_of(Outcome::Unanswered),
            Ok(Answer::Unanswered)
        ));
        let Err(error) = answer_of(Outcome::NotSent) else {
            panic!("a packet not sent is an answer");
        };
        assert_eq!(error.code, ErrorCode::SendFailed);
        assert!(error.nothing_sent);
    }

    fn refused(
        status: u16,
        reason: Option<connector_cli::RefusalReason>,
    ) -> connector_cli::SendError {
        connector_cli::SendError::Transport {
            url: "http://x/packets".into(),
            reason: format!("{status} -- nope"),
            refusal: Some(connector_cli::Refusal {
                status,
                reason,
                body: "nope".into(),
            }),
        }
    }

    #[test]
    fn each_refusal_before_the_packet_is_originated_sent_nothing() {
        use connector_cli::{RefusalReason, SendError};
        let before = [
            SendError::KeyFile {
                path: "/missing".into(),
                reason: "not found".into(),
            },
            SendError::Identity {
                url: "http://x/ilp".into(),
                reason: "refused".into(),
            },
            SendError::Seal("not on the curve".into()),
            // A failed dial wrote nothing: the connector counts a wait that ran out while
            // dialing as unanswered, so only a dial that certainly failed is here.
            SendError::Transport {
                url: "http://x/packets".into(),
                reason: "connection refused".into(),
                refusal: None,
            },
            refused(401, None),
            refused(400, None),
            refused(413, None),
            refused(403, Some(RefusalReason::Scope)),
            refused(403, Some(RefusalReason::Expiry)),
            refused(403, Some(RefusalReason::SpendingLimit)),
            refused(403, Some(RefusalReason::DepositLimit)),
        ];
        for error in before {
            let shown = error.to_string();
            let failure = send_failure(error);
            assert!(failure.nothing_sent, "{shown}");
        }
        let failure = send_failure(refused(400, None));
        assert_eq!(
            failure.message,
            "The connector refused the write with 400 Bad Request: nope Nothing was sent or paid."
        );
        assert_eq!(failure.code, ErrorCode::SendFailed);
        let failure = send_failure(refused(413, None));
        assert_eq!(
            failure.message,
            "The packet is too large to send: the connector refused it with 413 Payload Too \
             Large. One packet carries about 2 MiB (2097152 bytes) in all: what it carries and a \
             few hundred bytes around it. Nothing was sent or paid. Send less in one packet, or \
             split it across several sends if what receives it takes it in parts."
        );
        assert_eq!(failure.code, ErrorCode::SendFailed);
        assert_eq!(
            send_failure(refused(403, Some(RefusalReason::SpendingLimit))).code,
            ErrorCode::SpendingLimit
        );
        assert_eq!(
            send_failure(refused(403, Some(RefusalReason::Scope))).code,
            ErrorCode::SendFailed
        );
    }

    #[test]
    fn a_failure_after_the_write_or_a_refusal_that_names_no_reason_may_have_sent() {
        use connector_cli::SendError;
        let after = [
            SendError::AnswerLost {
                url: "http://x/packets".into(),
                reason: "connection closed".into(),
            },
            SendError::Undecodable("neither".into()),
            refused(403, None),
            refused(500, None),
            refused(502, None),
        ];
        for error in after {
            let shown = error.to_string();
            let failure = send_failure(error);
            assert!(!failure.nothing_sent, "{shown}");
            assert_eq!(failure.code, ErrorCode::SendFailed);
        }
        assert_eq!(
            send_failure(refused(403, None)).message,
            "The connector refused the write with 403 Forbidden: nope"
        );
        let lost = SendError::AnswerLost {
            url: "http://x/packets".into(),
            reason: "connection closed".into(),
        };
        let shown = lost.to_string();
        assert_eq!(send_failure(lost).message, shown);
    }

    #[test]
    fn a_packet_is_handed_to_the_connectors_send_with_its_signer_seal_request_and_wait() {
        let home = tempfile::tempdir().expect("a directory");
        let wallet = surface(home.path(), "http://127.0.0.1:1".into());
        let headers = [("authorization".to_owned(), "Nostr x".to_owned())];
        let far = [7u8; 65];
        let options = send_options(
            &wallet,
            "g.toon.relay",
            42,
            ("http://far:7100/ilp".into(), far),
            Request {
                method: "PUT",
                target: "inbox",
                headers: &headers,
                body: b"{}".to_vec(),
            },
        );
        assert_eq!(
            options.operator_key,
            connector_cli::OperatorKey::File(home.path().join("write.key").display().to_string())
        );
        assert_eq!(options.operator_url, "http://127.0.0.1:1");
        assert_eq!(
            (options.destination.as_str(), options.amount),
            ("g.toon.relay", 42)
        );
        assert_eq!(options.seal_to, "http://far:7100/ilp");
        // Pinned, so the connector's `send` never fetches an identity, which it does unbounded.
        assert_eq!(options.seal_key, Some(far));
        assert_eq!(
            (options.method.as_str(), options.target.as_str()),
            ("PUT", "inbox")
        );
        assert_eq!(options.headers, headers.to_vec());
        assert_eq!(options.body, b"{}".to_vec());
        assert_eq!(options.expires_in_seconds, 30);
        assert_eq!(options.wait, Some(packet_wait()));
        assert_eq!(options.socks_proxy, None);
        assert_eq!(options.proxy_scope, connector_cli::ProxyScope::OnionOnly);
        assert!(!options.dry_run && !options.expect_fulfill);

        let agent = Surface::of_agent_key("http://far:3000/", "relay", [9u8; 32]);
        let key = [4u8; 65];
        let options = send_options(
            &agent,
            "g.toon.relay",
            1,
            ("http://far:3000/ilp".into(), key),
            Request::json(Vec::new()),
        );
        assert_eq!(
            options.operator_key,
            connector_cli::OperatorKey::InMemory([9u8; 32])
        );
        assert_eq!(options.seal_key, Some(key));
        assert_eq!(
            (options.method.as_str(), options.target.as_str()),
            ("POST", "/")
        );
        assert!(options.headers.is_empty());
        assert_eq!(options.socks_proxy, None);
    }

    #[test]
    fn the_wait_for_a_packet_outlasts_its_expiry() {
        assert!(packet_wait() > PACKET_EXPIRY);
    }

    #[test]
    fn text_with_no_packet_series_counts_zero() {
        let text = "# TYPE toon_fees_earned_total counter\ntoon_fees_earned_total 0\ntoon_exposure 0\ntoon_settlement_total 0\n";
        assert_eq!(parse_packet_counts(text), PacketCounts::default());
    }

    #[test]
    fn text_with_both_outcomes_and_several_codes_is_counted() {
        let text = "toon_packets_total{outcome=\"fulfill\"} 12\n\
toon_packets_total{outcome=\"reject\"} 3\n\
toon_packets_rejected_total{code=\"F02\"} 2\n\
toon_packets_rejected_total{code=\"T04\"} 1\n\
toon_fees_earned_total 40\n";
        let counts = parse_packet_counts(text);
        assert_eq!(
            (counts.fulfilled, counts.rejected, counts.fees_earned),
            (12, 3, 40)
        );
        assert_eq!(counts.rejects.get("F02"), Some(&2));
        assert_eq!(counts.rejects.get("T04"), Some(&1));
        assert_eq!(counts.rejects.len(), 2);
    }

    #[test]
    fn an_unknown_metric_is_ignored() {
        let text = "toon_new_thing_total{kind=\"x\"} 9\ntoon_packets_total{outcome=\"fulfill\"} 1\nnot a metric\n";
        let counts = parse_packet_counts(text);
        assert_eq!(
            (counts.fulfilled, counts.rejected, counts.fees_earned),
            (1, 0, 0)
        );
        assert!(counts.rejects.is_empty());
    }

    #[test]
    fn a_timestamp_and_a_label_that_ends_in_another_name_are_read_as_written() {
        let text = "toon_packets_total{route=\"x\",xoutcome=\"reject\",outcome=\"fulfill\"} 5 1700000000000\n";
        let counts = parse_packet_counts(text);
        assert_eq!((counts.fulfilled, counts.rejected), (5, 0));
    }

    fn history(answer: serde_json::Value, limit: usize) -> (serde_json::Value, String) {
        let report = history_report("relay", &answer, limit);
        (report.json, report.text)
    }

    #[test]
    fn a_delivered_a_forwarded_and_a_sent_row_keep_their_direction() {
        let (json, text) = history(
            serde_json::json!({ "enabled": true, "capacity": 1000, "dropped": 0, "packets": [
                { "time": "t3", "direction": "delivered", "destination": "g.a", "from_channel": "evm:0x1",
                  "amount": 5, "outcome": "fulfilled" },
                { "time": "t2", "direction": "forwarded", "destination": "g.b", "from_peer": "p",
                  "to_peer": "q", "amount": 7, "outcome": "fulfilled" },
                { "time": "t1", "direction": "sent", "destination": "g.c", "amount": 0,
                  "outcome": "fulfilled" },
            ]}),
            20,
        );
        let directions: Vec<_> = json["packets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|packet| packet["direction"].as_str().unwrap())
            .collect();
        assert_eq!(directions, ["delivered", "forwarded", "sent"]);
        assert_eq!(json["toon_app"], "relay");
        assert_eq!(json["packets"][0]["from"], "evm:0x1");
        assert_eq!(json["packets"][1]["from"], "p");
        assert_eq!(json["packets"][1]["to"], "q");
        assert_eq!(json["packets"][1]["amount"], "7");
        assert!(text.contains("t2 forwarded g.b from p to q amount 7 fulfilled"));
        assert!(text.contains("t1 sent g.c amount 0 fulfilled"));
    }

    #[test]
    fn a_fulfilled_forward_shows_its_fee() {
        let (json, text) = history(
            serde_json::json!({ "dropped": 0, "packets": [
                { "time": "t", "direction": "forwarded", "destination": "g.b", "from_peer": "a",
                  "to_peer": "b", "amount": 1000, "fee": 10, "outcome": "fulfilled" },
            ]}),
            20,
        );
        assert_eq!(json["packets"][0]["fee"], "10");
        assert!(text.contains("amount 1000 fee 10 fulfilled"));
    }

    #[test]
    fn a_reject_shows_its_code_and_message() {
        let (json, text) = history(
            serde_json::json!({ "dropped": 0, "packets": [
                { "time": "t", "direction": "sent", "destination": "g.nowhere", "amount": 0,
                  "outcome": "rejected", "code": "F02", "message": "no route\nto destination" },
            ]}),
            20,
        );
        assert_eq!(json["packets"][0]["outcome"], "rejected");
        assert_eq!(json["packets"][0]["code"], "F02");
        assert_eq!(json["packets"][0]["message"], "no route\nto destination");
        assert!(text.contains("rejected F02: no route to destination"));
    }

    #[test]
    fn a_field_the_row_leaves_out_is_left_out_of_the_report() {
        let (json, text) = history(
            serde_json::json!({ "dropped": 0, "packets": [
                { "time": "t", "destination": "g.x", "amount": 3, "outcome": "rejected", "code": "R00" },
            ]}),
            20,
        );
        let packet = json["packets"][0].as_object().unwrap();
        for absent in ["direction", "from", "to", "fee", "message"] {
            assert!(!packet.contains_key(absent), "{absent}");
        }
        assert!(!text.contains("null"));
        assert!(text.contains("t g.x amount 3 rejected R00"));
    }

    #[test]
    fn a_row_with_a_field_toon_does_not_know_is_printed_without_it() {
        let (json, text) = history(
            serde_json::json!({ "dropped": 0, "packets": [
                { "time": "t", "direction": "sent", "destination": "g.x", "amount": 1,
                  "outcome": "fulfilled", "correlation_id": "abc", "later": { "a": 1 } },
            ]}),
            20,
        );
        assert_eq!(
            json["packets"][0],
            serde_json::json!({ "time": "t", "direction": "sent", "destination": "g.x",
                "amount": "1", "outcome": "fulfilled" })
        );
        assert!(!text.contains("abc"));
    }

    #[test]
    fn a_dropped_count_is_carried_and_said() {
        let (json, text) = history(serde_json::json!({ "dropped": 3, "packets": [] }), 20);
        assert_eq!(json["dropped"], 3);
        assert!(text.contains("dropped 3 packets"));
        let (_, one) = history(serde_json::json!({ "dropped": 1, "packets": [] }), 20);
        assert!(one.contains("dropped 1 packet "));
        let (_, none) = history(serde_json::json!({ "dropped": 0, "packets": [] }), 20);
        assert!(!none.contains("dropped"));
    }

    #[test]
    fn an_empty_history_is_an_empty_list() {
        let (json, text) = history(
            serde_json::json!({ "enabled": true, "capacity": 1000, "dropped": 0, "packets": [] }),
            20,
        );
        assert_eq!(json["packets"], serde_json::json!([]));
        assert!(text.contains("recent packets only, forgotten when it restarts"));
        assert!(text.contains("`toon packet count`"));
        assert!(text.contains("handled no packet"));
    }

    #[test]
    fn a_history_that_is_off_says_so_not_that_nothing_was_handled() {
        let (json, text) = history(
            serde_json::json!({ "enabled": false, "capacity": 0, "dropped": 0, "packets": [] }),
            20,
        );
        assert_eq!(json["packets"], serde_json::json!([]));
        assert!(text.contains("keeps no packet history"), "{text}");
        assert!(!text.contains("handled no packet"), "{text}");
    }

    #[test]
    fn the_limit_keeps_the_newest_rows() {
        let (json, _) = history(
            serde_json::json!({ "dropped": 0, "packets": [
                { "time": "new", "destination": "g.a", "amount": 1, "outcome": "fulfilled" },
                { "time": "old", "destination": "g.b", "amount": 1, "outcome": "fulfilled" },
            ]}),
            1,
        );
        assert_eq!(json["packets"].as_array().unwrap().len(), 1);
        assert_eq!(json["packets"][0]["time"], "new");
    }

    /// The connector's answer to `POST /channels/:id/land` for an EVM channel, with
    /// `extra` fields beside the view.
    fn landed_view(chain: &str, extra: serde_json::Value) -> serde_json::Value {
        let mut view = serde_json::json!({
            "id": "0xab",
            "scheme": "batch-settlement",
            "chain": chain,
            "direction": "inbound",
            "status": "open",
            "counterparty": "0xcd",
            "collateral": 1000,
            "landed": 300,
            "watermark": 300,
        });
        view.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        view
    }

    #[test]
    fn land_reports_the_settlement_transaction_the_connector_names() {
        let hash = format!("0x{}", "12".repeat(32));
        let view = landed_view("evm", serde_json::json!({ "transaction": hash }));

        let report = land_report(view, Profile::Devnet);

        assert_eq!(
            report.json["transactions"],
            serde_json::json!([{ "chain": "evm", "network": "devnet", "hash": hash }]),
            "{}",
            report.json
        );
        assert_eq!(report.json["channel"]["id"], "0xab");
        assert!(
            report.text.starts_with("Landed: 0xab evm inbound open"),
            "{}",
            report.text
        );
        assert!(
            report
                .text
                .contains(&format!("Settlement transaction on evm (devnet): {hash}")),
            "{}",
            report.text
        );
    }

    #[test]
    fn land_reports_each_settlement_transaction_the_connector_names() {
        let view = landed_view(
            "solana",
            serde_json::json!({ "transactions": ["5sig", "6sig"] }),
        );

        let report = land_report(view, Profile::Mainnet);

        assert_eq!(
            report.json["transactions"],
            serde_json::json!([
                { "chain": "solana", "network": "mainnet", "hash": "5sig" },
                { "chain": "solana", "network": "mainnet", "hash": "6sig" },
            ]),
            "{}",
            report.json
        );
        assert!(report.text.contains(": 5sig"), "{}", report.text);
        assert!(report.text.contains(": 6sig"), "{}", report.text);
    }

    #[test]
    fn land_says_so_when_the_connector_names_no_transaction() {
        let report = land_report(landed_view("evm", serde_json::json!({})), Profile::Devnet);

        assert_eq!(report.json["transactions"], serde_json::json!([]));
        assert!(
            report
                .text
                .contains("The connector did not report the settlement transaction"),
            "{}",
            report.text
        );
    }

    fn pair(name: &str, value: &str) -> (String, String) {
        (name.to_owned(), value.to_owned())
    }

    #[test]
    fn a_header_is_a_name_and_a_value() {
        assert_eq!(
            parse_header("X-Test: a: b").unwrap(),
            pair("X-Test", "a: b")
        );
        for bad in ["nope", ": v", "a b: v", "X: a\nb"] {
            let error = parse_header(bad).unwrap_err();
            assert_eq!(error.code, ErrorCode::Usage);
            assert!(error.message.contains(bad), "{}", error.message);
        }
    }
}
