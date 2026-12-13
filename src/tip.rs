//! `toon tip enable` and `toon tip disable`: whether the agent node can be tipped (ADR 0013).
//!
//! A tip route is a route of one connector that is paid whatever arrives. The supervisor is
//! the app behind it (`acknowledge`). Enabling records the route in the state, restarts the
//! connector that serves it and publishes the tip route (kind 10850) to the agent node's own
//! relay and to the relay its profile follows; disabling takes the route away and publishes a
//! NIP-09 deletion of that event to both.

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use crate::acknowledge;
use crate::agent_key::Key;
use crate::apps;
use crate::cli::TipCommand;
use crate::describe;
use crate::destination::{self, Destination, Leaving, Pinned};
use crate::egress::Egress;
use crate::event;
use crate::inbox;
use crate::node::{self, Reach, State, Tip, ToonApp};
use crate::operator::{self, Answer};
use crate::order;
use crate::outcome::{Error, ErrorCode, Exit, Report};
use crate::payer;
use crate::ports;
use crate::subscribe;

/// The kind of the event that names a tip route: replaceable, one per agent identity.
pub const ROUTE: u64 = 10_850;

/// The kind of NIP-09's deletion request.
const DELETION: u64 = 5;

/// How long the connector gets to answer a question about its identity.
const PATIENCE: Duration = Duration::from_secs(10);

fn failed(code: ErrorCode, message: String) -> Error {
    Error {
        nothing_sent: false,
        unanswered: None,
        code,
        message,
    }
}

/// `toon tip`.
pub fn run(home: &Path, app: Option<&str>, command: &TipCommand) -> Result<Report, Error> {
    match command {
        TipCommand::Enable { minimum, yes } => enable(home, app, *minimum, *yes),
        TipCommand::Disable { yes } => disable(home, *yes),
        TipCommand::Send {
            recipient,
            amount,
            r#for,
            message,
            anonymous,
            relay,
            yes,
        } => send(
            home,
            &TipSend {
                recipient,
                amount: *amount,
                what: r#for,
                message: message.as_deref(),
                anonymous: *anonymous,
                relays: relay,
                yes: *yes,
            },
        ),
    }
}

/// The TOON app that has the tip route, if one does.
fn serving(state: &State) -> Option<&ToonApp> {
    state.toon_apps.iter().find(|app| app.tip.is_some())
}

fn not_running() -> Error {
    failed(
        ErrorCode::NotRunning,
        "The agent node is not running. Run `toon up`.".into(),
    )
}

/// Where the connector of `app` is reached by the clients that tip: the URL its operator
/// publishes, the onion endpoint of a hidden service or the public hostname.
fn connector_url(home: &Path, app: &ToonApp) -> Result<String, Error> {
    match &app.reach {
        Reach::Clearnet { hostname } => Ok(format!("https://{hostname}/ilp")),
        Reach::Hidden => node::onion_endpoint(home, app)
            .map(|endpoint| format!("http://{endpoint}/ilp"))
            .ok_or_else(|| {
                failed(
                    ErrorCode::OverlayUnavailable,
                    format!("The onion endpoint of {} is not known yet.", app.name),
                )
            }),
    }
}

/// The sealing key the running connector of `app` reports on its `/identity`, as it reports it.
fn seal_key(home: &Path, app: &ToonApp) -> Result<String, Error> {
    let surface = operator::surface_of(home, Some(&app.name))?;
    let url = format!("{}/ilp/identity", surface.url);
    let identity: Value = reqwest::blocking::Client::builder()
        .timeout(PATIENCE)
        .build()
        .and_then(|client| client.get(&url).send())
        .and_then(|response| response.json())
        .map_err(|error| {
            failed(
                ErrorCode::ConnectorFailed,
                format!("{url} did not give its identity: {error}."),
            )
        })?;
    identity["publicKey"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| {
            failed(
                ErrorCode::ConnectorFailed,
                format!("{url} has no `publicKey`."),
            )
        })
}

/// What a published event came to, as an error if the relay did not take it.
fn taken(report: &Report) -> Result<(), String> {
    if report.exit == Exit::Success {
        Ok(())
    } else {
        Err(report.text.clone())
    }
}

/// Publish the signed `event` to the agent node's own relay and to the relay the profile
/// follows, which is paid for. Returns where each went, or what stopped it.
pub fn publish(home: &Path, relay: &str, event: &Value) -> Result<Value, Error> {
    let own = event::write(home, event.clone(), 0)?;
    taken(&own).map_err(|why| {
        failed(
            ErrorCode::SendFailed,
            format!("The agent node's own relay did not take the event: {why}"),
        )
    })?;
    let followed = event::publish_signed_to(home, relay, event.clone())?;
    taken(&followed).map_err(|why| {
        failed(
            ErrorCode::SendFailed,
            format!("{relay} did not take the event: {why}"),
        )
    })?;
    Ok(json!({
        "id": event["id"],
        "own_relay": true,
        "followed_relay": relay,
        "paid": followed.json["paid"],
    }))
}

/// The relay the agent node's profile follows, which the tip route and its acknowledgements
/// are published to as well as to the agent node's own.
fn profile_relay(state: &State) -> Result<String, Error> {
    state.relay_url.clone().ok_or_else(|| {
        failed(
            ErrorCode::NoProfileRelay,
            format!(
                "The network profile {} follows no relay, so there is nowhere but this agent \
                 node's own relay to publish a tip route to, and nobody would find it.",
                state.network.name()
            ),
        )
    })
}

fn enable(home: &Path, app: Option<&str>, minimum: u64, yes: bool) -> Result<Report, Error> {
    let state = apps::loaded(home)?;
    let target = match app {
        Some(name) => apps::toon_app(&state, Some(name))?,
        None => subscribe::own_relay_app(&state)?,
    }
    .clone();
    let relay = profile_relay(&state)?;
    let secret = inbox::require_kept_secret(home)?;
    // The route is served and published only while the connector runs.
    operator::surface_of(home, Some(&target.name)).map_err(|_| not_running())?;
    apps::confirm(yes, &target.name)?;

    let mut changed = state.clone();
    for toon_app in &mut changed.toon_apps {
        // One tip route to an agent node: asking for another TOON app moves it.
        if toon_app.name != target.name {
            toon_app.tip = None;
        }
    }
    let port = match target.tip {
        Some(tip) => tip.port,
        None => ports::kept("127.0.0.1").map_err(|source| {
            failed(
                ErrorCode::Io,
                format!("A port for the tip route could not be picked: {source}."),
            )
        })?,
    };
    let route = Tip { minimum, port };
    for toon_app in &mut changed.toon_apps {
        if toon_app.name == target.name {
            toon_app.tip = Some(route);
        }
    }
    // The other TOON app, if the route moves, stops serving it too.
    let moved_from = serving(&state)
        .filter(|before| before.name != target.name)
        .map(|before| before.name.clone());
    let restarted = apps::apply(home, &state, &changed, &target.name, || {})?;
    if let Some(from) = &moved_from {
        apps::apply(home, &changed, &changed, from, || {})?;
    }

    let target = changed
        .toon_apps
        .iter()
        .find(|toon_app| toon_app.name == target.name)
        .expect("the TOON app is in the state it was changed in");
    let ilp_address = node::tip_prefix(&target.segment);
    let url = connector_url(home, target)?;
    let key = seal_key(home, target)?;
    let event = event::sign(
        &secret,
        event::now(),
        ROUTE,
        json!([
            ["connector_url", url],
            ["ilp_address", ilp_address],
            ["connector_seal_key", key],
        ]),
        "",
    )?;
    let published = publish(home, &relay, &event).map_err(|mut error| {
        error.message = format!(
            "The tip route is on {} and tips are accepted, but the tip route event is not \
             published everywhere: {} Run `toon tip enable` again to publish it.",
            target.name, error.message
        );
        error
    })?;
    Ok(Report {
        exit: Exit::Success,
        json: json!({
            "enabled": true,
            "toon_app": target.name,
            "ilp_address": ilp_address,
            "minimum": minimum,
            "connector_url": url,
            "restarted": restarted,
            "published": published,
        }),
        text: format!(
            "Tips are on. The tip route {ilp_address} of {} takes at least {minimum} base \
             units, and the tip route event {} is published to the agent node's own relay and \
             to {relay}. {}",
            target.name,
            event["id"].as_str().unwrap_or_default(),
            apps::restarted(restarted, &target.name)
        ),
    })
}

fn disable(home: &Path, yes: bool) -> Result<Report, Error> {
    let state = apps::loaded(home)?;
    let Some(serving) = serving(&state) else {
        return Err(failed(
            ErrorCode::TipsNotEnabled,
            "This agent node does not take tips.".into(),
        ));
    };
    let name = serving.name.clone();
    let relay = profile_relay(&state)?;
    let secret = inbox::require_kept_secret(home)?;
    operator::surface_of(home, Some(&name)).map_err(|_| not_running())?;
    apps::confirm(yes, &name)?;

    let mut changed = state.clone();
    for toon_app in &mut changed.toon_apps {
        toon_app.tip = None;
    }
    let restarted = apps::apply(home, &state, &changed, &name, || {})?;
    let identity = event::public_key(&secret)?;
    let event = event::sign(
        &secret,
        event::now(),
        DELETION,
        json!([
            ["a", format!("{ROUTE}:{identity}:")],
            ["k", ROUTE.to_string()]
        ]),
        "",
    )?;
    let published = publish(home, &relay, &event).map_err(|mut error| {
        error.message = format!(
            "The tip route is gone from {name}, but its deletion is not published everywhere: \
             {} Publish it with `toon event publish --kind 5 --tags '[[\"a\",\"10850:<agent identity>:\"],[\"k\",\"10850\"]]'`.",
            error.message
        );
        error
    })?;
    Ok(Report {
        exit: Exit::Success,
        json: json!({
            "enabled": false,
            "toon_app": name,
            "restarted": restarted,
            "published": published,
        }),
        text: format!(
            "Tips are off. The tip route of {name} is removed, and its deletion {} is published \
             to the agent node's own relay and to {relay}. {}",
            event["id"].as_str().unwrap_or_default(),
            apps::restarted(restarted, &name)
        ),
    })
}

/// What `toon status` says of tips: a line of text and the JSON.
pub fn status(home: &Path, state: &State) -> (String, Value) {
    let queue = acknowledge::queue(home);
    let waiting = json!({ "waiting": queue.waiting, "last_error": queue.last_error });
    let Some(app) = serving(state) else {
        return (
            format!("Tips: off. Acknowledgements waiting: {}.", queue.waiting),
            json!({
                "enabled": false,
                "toon_app": null,
                "ilp_address": null,
                "minimum": null,
                "acknowledgements": waiting,
            }),
        );
    };
    let tip = app
        .tip
        .expect("serving() found a TOON app with a tip route");
    let ilp_address = node::tip_prefix(&app.segment);
    let mut text = format!(
        "Tips: on, at {ilp_address} of {}, from {} base units. Acknowledgements waiting: {}.",
        app.name, tip.minimum, queue.waiting
    );
    if let Some(error) = &queue.last_error {
        text.push_str(&format!(" The last could not be published: {error}"));
    }
    (
        text,
        json!({
            "enabled": true,
            "toon_app": app.name,
            "ilp_address": ilp_address,
            "minimum": tip.minimum,
            "acknowledgements": waiting,
        }),
    )
}

/// What `toon tip send` was asked.
struct TipSend<'a> {
    recipient: &'a str,
    amount: u64,
    what: &'a [String],
    message: Option<&'a str>,
    anonymous: bool,
    relays: &'a [String],
    yes: bool,
}

fn usage(message: String) -> Error {
    Error {
        nothing_sent: true,
        unanswered: None,
        code: ErrorCode::Usage,
        message,
    }
}

/// An error before a packet is sent.
fn unsent(code: ErrorCode, message: String) -> Error {
    Error {
        nothing_sent: true,
        ..failed(code, message)
    }
}

fn is_hex_key(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The 32 bytes an `npub` (NIP-19, bech32) encodes.
pub fn npub_key(npub: &str) -> Option<String> {
    let (human, bytes) = crate::nip19::decode(npub)?;
    (human == "npub" && bytes.len() == 32).then(|| hex::encode(bytes))
}

/// The recipient's public key as 64 lowercase hex characters, from an `npub` or hex.
fn recipient_key(text: &str) -> Result<String, Error> {
    if is_hex_key(text) {
        return Ok(text.to_ascii_lowercase());
    }
    npub_key(text).ok_or_else(|| {
        usage(format!(
            "{text} is not an agent identity: give an `npub` or 64 hex characters."
        ))
    })
}

/// The tip receipt's `e` and `a` tags for what the tip is for.
fn subject_tags(what: &[String]) -> Result<Vec<Value>, Error> {
    what.iter()
        .map(|subject| {
            if is_hex_key(subject) {
                return Ok(json!(["e", subject.to_ascii_lowercase()]));
            }
            let mut parts = subject.splitn(3, ':');
            match (parts.next(), parts.next(), parts.next()) {
                (Some(kind), Some(pubkey), Some(d))
                    if !kind.is_empty()
                        && kind.bytes().all(|byte| byte.is_ascii_digit())
                        && is_hex_key(pubkey) =>
                {
                    // An `a` tag is matched as written, and the address it names is
                    // written with the kind as a number and the pubkey in lowercase
                    // hex, as the `e` tag above and `recipient_key` write a key: a
                    // subject pasted with leading zeros or an upper-case pubkey is
                    // the same address, so it is recorded as that address, not as a
                    // string no `#a` filter for it will match. The `d` is the
                    // author's own word and keeps its case.
                    let kind = kind.trim_start_matches('0');
                    let kind = if kind.is_empty() { "0" } else { kind };
                    Ok(json!([
                        "a",
                        format!("{kind}:{}:{d}", pubkey.to_ascii_lowercase())
                    ]))
                }
                _ => Err(usage(format!(
                    "--for {subject} is neither an event id (64 hex characters) nor an address \
                     `kind:pubkey:d`."
                ))),
            }
        })
        .collect()
}

/// The relays a tip route is looked for on: the agent node's own, the one its profile follows
/// and the ones the operator names.
fn relays_to_read(home: &Path, state: &State, named: &[String]) -> (Vec<String>, Vec<String>) {
    let mut relays = Vec::new();
    let mut unread = Vec::new();
    let own = subscribe::own_relay_app(state)
        .and_then(|app| subscribe::own_relay_address(home, &app.name, subscribe::RelayPort::Read));
    match own {
        Ok(address) => relays.push(format!("ws://{address}")),
        Err(error) => unread.push(format!("the agent node's own relay: {}", error.message)),
    }
    relays.extend(state.relay_url.clone());
    relays.extend(named.iter().cloned());
    let mut seen = Vec::new();
    relays.retain(|relay| {
        let new = !seen.contains(relay);
        seen.push(relay.clone());
        new
    });
    (relays, unread)
}

/// The newest tip route (kind 10850) `recipient` signed that `relays` hold; of two at the
/// same second, the lower id, as NIP-01 keeps.
fn find_route(
    home: &Path,
    state: &State,
    recipient: &str,
    named: &[String],
) -> Result<(Value, Destination), Error> {
    let (relays, mut unread) = relays_to_read(home, state, named);
    let egress = Egress::of(home)?;
    let filter = json!({ "kinds": [ROUTE], "authors": [recipient] });
    let mut found: Vec<Value> = Vec::new();
    for relay in &relays {
        match event::fetch(&egress, relay, &filter) {
            Ok(events) => found.extend(events.into_iter().filter(|event| {
                event["kind"] == ROUTE
                    && event["pubkey"]
                        .as_str()
                        .map(str::to_ascii_lowercase)
                        .as_deref()
                        == Some(recipient)
                    && event::verify(event).is_ok()
            })),
            Err(error) => unread.push(format!("{relay}: {}", error.message)),
        }
    }
    let at = |event: &Value| event["created_at"].as_u64().unwrap_or(0);
    let id = |event: &Value| event["id"].as_str().unwrap_or("").to_owned();
    let newest = found.into_iter().max_by(|one, other| {
        at(one)
            .cmp(&at(other))
            .then_with(|| id(other).cmp(&id(one)))
    });
    let Some(newest) = newest else {
        let reads = if unread.is_empty() {
            String::new()
        } else {
            format!(" These could not be read: {}", unread.join("; "))
        };
        return Err(unsent(
            ErrorCode::TipRouteNotFound,
            format!(
                "No tip route (kind 10850) of {recipient} is on {}. The recipient may not take \
                 tips, or publishes the tip route elsewhere: name a relay with `--relay`.{reads}",
                relays.join(", ")
            ),
        ));
    };
    let route = destination::tip_route(&newest).map_err(|why| {
        unsent(
            ErrorCode::TipRouteNotFound,
            format!(
                "The newest tip route of {recipient}, {}, is unusable: {why}.",
                id(&newest)
            ),
        )
    })?;
    Ok((newest, route))
}

/// The tip route of `recipient`, found on the relays and checked against the connector it
/// names and against the peerings of the connector the packet leaves through (`toon_app`, else
/// the one `--app` names), with the least that route takes of what arrives.
fn check_route(
    home: &Path,
    state: &State,
    recipient: &str,
    named: &[String],
    toon_app: Option<&str>,
) -> Result<(Destination, u128), Error> {
    let (_, route) = find_route(home, state, recipient, named)?;
    let egress = Egress::of(home)?;
    let description = describe::fetch(&egress, &route.connector_url)?;
    let listed = description["routes"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|listed| listed["prefix"] == route.ilp_address.as_str() && listed["payment"] == true)
        .ok_or_else(|| {
            unsent(
                ErrorCode::TipRouteNotListed,
                format!(
                    "The connector at {} does not list {} as a payment route, so a tip to it \
                     would not be taken. Nothing was sent.",
                    route.connector_url, route.ilp_address
                ),
            )
        })?;
    let minimum = price_of(listed).ok_or_else(|| {
        unsent(
            ErrorCode::TipRouteNotListed,
            format!(
                "The connector at {} states no price for {}. Nothing was sent.",
                route.connector_url, route.ilp_address
            ),
        )
    })?;
    let leaving = match toon_app {
        Some(name) => Leaving::App(home, name),
        None => Leaving::Home(home),
    };
    let mismatch = unsent(
        ErrorCode::TipSealKeyMismatch,
        format!(
            "The connector at {} gives a sealing key other than the `connector_seal_key` the tip \
             route names. Nothing was sent.",
            route.connector_url
        ),
    );
    destination::preflight(
        &route,
        leaving,
        Some(Pinned {
            egress: &egress,
            mismatch,
        }),
        None,
    )?;
    Ok((route, minimum))
}

/// A price as the connector's self-description states it, a number or a decimal string.
fn price_of(route: &Value) -> Option<u128> {
    match &route["price"] {
        Value::String(text) => text.parse().ok(),
        other => other.as_u64().map(u128::from),
    }
}

/// The cost of the path to the tip route: what the connectors that forward it keep, and
/// whether that is the whole of it. A packet of no amount learns it from the reject, as
/// `toon probe` does, and moves nothing. A path with several connectors that charge states only
/// the amount to carry past the first, which is then the least that is known of the cost.
fn read_cost(ilp_address: &str, answer: Answer) -> Result<(u128, bool), Error> {
    let cannot = |why: String| {
        unsent(
            ErrorCode::SendFailed,
            format!("The cost of the path to {ilp_address} could not be learned: {why}"),
        )
    };
    match answer {
        Answer::Fulfilled { .. } => Ok((0, true)),
        Answer::Rejected {
            code,
            message,
            cost,
        } => match connector_cli::reject_cost_reading(&code) {
            connector_cli::CostReading::Complete => Ok((cost, true)),
            connector_cli::CostReading::Partial => Ok((cost, false)),
            connector_cli::CostReading::NoAnswer => Err(cannot(format!(
                "the probe was rejected with {code}: {message}"
            ))),
        },
        Answer::WrongFulfilment => Err(cannot("the fulfilment did not match.".into())),
        Answer::Unanswered => Err(cannot(operator::unanswered_message())),
    }
}

/// Refuse a tip that would not cover the path and the tip route's minimum.
fn check_amount(amount: u64, cost: u128, minimum: u128) -> Result<(), Error> {
    let least = cost + minimum;
    if u128::from(amount) >= least {
        return Ok(());
    }
    Err(unsent(
        ErrorCode::TipBelowMinimum,
        format!(
            "--amount {amount} is too little: the path costs {cost} and the tip route takes at \
             least {minimum} of what arrives, so the least `--amount` that would do is \
             {least}. Nothing was sent."
        ),
    ))
}

/// The tip receipt: signed by the agent identity, never published to a relay, and carried in
/// the packet.
fn sign_receipt(secret: &[u8; 32], tip: &Receipt) -> Result<Value, Error> {
    let mut tags = vec![json!(["p", tip.recipient])];
    tags.extend(tip.subjects.iter().cloned());
    tags.push(json!([
        "amount",
        tip.amount.to_string(),
        tip.unit.code,
        tip.unit.decimals.to_string()
    ]));
    if tip.anonymous {
        tags.push(json!(["anon"]));
    }
    event::sign(
        secret,
        event::now(),
        acknowledge::RECEIPT,
        Value::Array(tags),
        tip.message,
    )
}

/// What a tip receipt says.
struct Receipt<'a> {
    recipient: &'a str,
    subjects: &'a [Value],
    amount: u64,
    unit: &'a node::Unit,
    anonymous: bool,
    message: &'a str,
}

/// The `tip` order, answered by the supervisor (ADR 0010): find the recipient's tip route,
/// check it as the home path does, and sign the tip receipt with the agent identity's kept
/// secret. The key holder sends the packet itself, with the key, so the supervisor moves no
/// money. A connector or a relay answers the supervisor, and the key holder is told none of
/// what they said: only which refusal applied.
pub fn order(home: &Path, key: &Key, body: &Value) -> Result<Value, order::Refusal> {
    let bad = |message: &str| order::Refusal::bad_order("usage", message.to_owned());
    let recipient = recipient_key(body["recipient"].as_str().unwrap_or_default())
        .map_err(|error| order::Refusal::of_error(&error))?;
    let amount = body["amount"]
        .as_u64()
        .ok_or_else(|| bad("A tip order names an \"amount\"."))?;
    let what: Vec<String> = match &body["for"] {
        Value::Null => Vec::new(),
        Value::Array(items) => items
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect::<Option<_>>()
            .ok_or_else(|| bad("\"for\" is a list of event ids and addresses."))?,
        _ => return Err(bad("\"for\" is a list of event ids and addresses.")),
    };
    let subjects = subject_tags(&what).map_err(|error| order::Refusal::of_error(&error))?;
    let message = match &body["message"] {
        Value::Null => "",
        Value::String(text) => text,
        _ => return Err(bad("\"message\" is text.")),
    };
    let anonymous = body["anonymous"].as_bool().unwrap_or(false);
    let named = match body["toon_app"].as_str() {
        Some(name) => name,
        None => match key.toon_apps.as_slice() {
            [only] => only,
            _ => return Err(bad("This key is granted on several TOON apps: name one.")),
        },
    };
    if !key.toon_apps.iter().any(|granted| granted == named) {
        return Err(order::Refusal::bad_order(
            "unknown_name",
            format!("This key is not granted on the TOON app {named}."),
        ));
    }
    let state = State::load(home)
        .ok()
        .flatten()
        .ok_or_else(|| order::Refusal::bad_order("no_agent_node", "No agent node.".into()))?;
    let app = state
        .toon_apps
        .iter()
        .find(|app| app.name == named)
        .ok_or_else(|| {
            order::Refusal::bad_order(
                "unknown_name",
                format!("No TOON app {named} in this agent node."),
            )
        })?;
    // The receipt states the unit of the token the packet leaves in: the named TOON app's.
    let unit = app.evm.as_ref().and_then(node::Evm::unit).ok_or_else(|| {
        order::Refusal::bad_order(
            "send_failed",
            format!(
                "The token {named} pays in has no asset code, so a tip receipt cannot state \
                     what it tips. Nothing was sent."
            ),
        )
    })?;
    let secret =
        inbox::require_kept_secret(home).map_err(|error| order::Refusal::of_error(&error))?;

    let (route, minimum) = check_route(home, &state, &recipient, &[], Some(named))
        .map_err(|error| unrevealing(&error))?;
    let receipt = sign_receipt(
        &secret,
        &Receipt {
            recipient: &recipient,
            subjects: &subjects,
            amount,
            unit: &unit,
            anonymous,
            message,
        },
    )
    .map_err(|error| order::Refusal::of_error(&error))?;
    Ok(json!({
        "connector_url": route.connector_url,
        "ilp_address": route.ilp_address,
        "connector_seal_key": hex::encode(route.seal_key),
        "minimum": minimum.to_string(),
        "receipt": receipt,
    }))
}

/// A refusal of the `tip` order for `error`, in words of ours alone. The tip route names a
/// connector that anyone may have chosen, and the relays hold what anyone published, so
/// nothing they answered, or the address they named, is passed on.
fn unrevealing(error: &Error) -> order::Refusal {
    let message = match error.code {
        ErrorCode::TipRouteNotFound => {
            "No usable tip route (kind 10850) of the recipient is on the agent node's own relay \
             or the relay its profile follows. Nothing was sent."
        }
        ErrorCode::TipRouteNotListed => {
            "The connector the tip route names does not list the tip route as a payment route \
             with a price, so a tip to it would not be taken. Nothing was sent."
        }
        ErrorCode::TipSealKeyMismatch => {
            "The connector the tip route names gives a sealing key other than the \
             `connector_seal_key` the tip route names. Nothing was sent."
        }
        ErrorCode::PeeringNeeded => {
            "No peering of this agent node reaches the tip route, so a tip to it could not be \
             forwarded. The operator needs to add a peering and a route to it. Nothing was sent."
        }
        ErrorCode::DescribeFailed | ErrorCode::SendFailed => {
            "The connector the tip route names did not give an answer that could be used. \
             Nothing was sent."
        }
        _ => "The tip route could not be checked. Nothing was sent.",
    };
    order::Refusal::of_error(&Error {
        message: message.to_owned(),
        code: error.code,
        nothing_sent: true,
        unanswered: None,
    })
}

/// A tip that was sent, as far as the sender knows.
struct Sent<'a> {
    pub amount: u64,
    pub cost: u128,
    pub whole: bool,
    pub receipt_id: &'a str,
    pub recipient: &'a str,
    pub ilp_address: &'a str,
}

/// What the packet of a tip came to, as a report, with `paid`, what it cost. `answer` is one
/// that came: an unanswered packet is the caller's.
fn sent_report(answer: Answer, tip: &Sent, paid: u128) -> Report {
    let amount = tip.amount;
    let arrives = u128::from(amount).saturating_sub(tip.cost);
    match answer {
        Answer::Unanswered => unreachable!("an unanswered packet is the caller's"),
        Answer::Fulfilled { status, body } => {
            let mut json = json!({
                "outcome": "fulfilled",
                "sent": amount,
                "path_cost": tip.cost,
                "path_cost_complete": tip.whole,
                "arrives_about": arrives,
                "receipt_id": tip.receipt_id,
                "recipient": tip.recipient,
                "ilp_address": tip.ilp_address,
                "response": { "status": status, "body": body },
            });
            json["paid"] = json!(paid);
            Report {
                exit: Exit::Success,
                json,
                text: format!(
                "Sent {amount}, path cost {}{}, about {arrives} arrives. The tip counts once {} \
                 acknowledges receipt {}.",
                if tip.whole { "" } else { "at least " },
                tip.cost,
                tip.recipient,
                tip.receipt_id
            ),
            }
        }
        Answer::Rejected {
            code,
            message,
            cost: stated,
        } => {
            let mut json = json!({
                "outcome": "rejected",
                "sent": amount,
                "receipt_id": tip.receipt_id,
                "recipient": tip.recipient,
                "ilp_address": tip.ilp_address,
                "reject": { "code": code, "message": message },
                "paid": paid,
            });
            operator::add_cost(&mut json, &code, stated);
            let mut text = format!(
                "Rejected with {code}: {amount} base units to {}. {message}{}",
                tip.ilp_address,
                operator::cost_sentence(&code, stated, "--amount")
            );
            if paid > 0 {
                text.push_str(&format!(" It cost {paid} base units."));
            }
            Report {
                exit: Exit::Failure,
                json,
                text,
            }
        }
        Answer::WrongFulfilment => {
            let json = json!({
                "outcome": "wrong_fulfilment",
                "sent": amount,
                "receipt_id": tip.receipt_id,
                "recipient": tip.recipient,
                "ilp_address": tip.ilp_address,
                "paid": paid,
            });
            Report {
                exit: Exit::Failure,
                json,
                text: "Fulfilled, but not by this connector: the fulfilment did not match."
                    .to_owned(),
            }
        }
    }
}

/// `toon tip send`.
fn send(home: &Path, tip: &TipSend) -> Result<Report, Error> {
    let recipient = recipient_key(tip.recipient)?;
    let subjects = subject_tags(tip.what)?;
    let state = State::load(home)?.ok_or_else(|| node::no_agent_node(home))?;
    let unit = state
        .toon_apps
        .first()
        .and_then(|app| app.evm.as_ref())
        .and_then(node::Evm::unit)
        .ok_or_else(|| {
            unsent(
                ErrorCode::SendFailed,
                "The token this agent node pays in has no asset code, so a tip receipt cannot \
                 state what it tips. Nothing was sent."
                    .into(),
            )
        })?;

    // Find the tip route and check it.
    let (route, minimum) = check_route(home, &state, &recipient, tip.relays, None)?;
    deliver(
        &payer::Wallet::new(home),
        tip.yes,
        &Delivery {
            amount: tip.amount,
            recipient: &recipient,
            route: &route,
            minimum,
        },
        || {
            // Write the receipt. It is never published to a relay: it travels in the packet.
            let secret = event::agent_secret(home)?;
            event::keep_agent_secret(home, &secret)?;
            sign_receipt(
                &secret,
                &Receipt {
                    recipient: &recipient,
                    subjects: &subjects,
                    amount: tip.amount,
                    unit: &unit,
                    anonymous: tip.anonymous,
                    message: tip.message.unwrap_or_default(),
                },
            )
        },
    )
}

/// Where a tip goes, once its route is found and checked: with the home, or by the
/// supervisor for an agent key.
pub(crate) struct Delivery<'a> {
    pub amount: u64,
    pub recipient: &'a str,
    pub route: &'a Destination,
    /// The least the tip route takes of what arrives.
    pub minimum: u128,
}

/// Price the path to the tip route, refuse an amount that would not cover it, and send the
/// one packet carrying the receipt `receipt` writes, sealed to the pinned key, which is not
/// fetched again. Every packet goes through `purse`.
pub(crate) fn deliver<P: payer::Purse>(
    purse: &P,
    yes: bool,
    tip: &Delivery,
    receipt: impl FnOnce() -> Result<Value, Error>,
) -> Result<Report, Error> {
    let route = tip.route;
    let packet = |amount: u64, body: Vec<u8>| payer::Packet {
        destination: &route.ilp_address,
        amount,
        seal_key: Some(&route.seal_key),
        body,
    };
    let (cost, whole) = read_cost(&route.ilp_address, purse.send(packet(0, Vec::new()))?)?;
    // A tip that is too little is refused before its receipt is written.
    check_amount(tip.amount, cost, tip.minimum)?;
    let receipt = receipt()?;
    let receipt_id = receipt["id"].as_str().unwrap_or_default().to_owned();
    let sent = Sent {
        amount: tip.amount,
        cost,
        whole,
        receipt_id: &receipt_id,
        recipient: tip.recipient,
        ilp_address: &route.ilp_address,
    };
    paid_tip(purse, yes, &sent, || {
        purse.send(packet(tip.amount, receipt.to_string().into_bytes()))
    })
}

/// The one packet of `tip`, which `send` sends, paid through `purse`.
fn paid_tip<P: payer::Purse>(
    purse: &P,
    yes: bool,
    tip: &Sent,
    send: impl FnOnce() -> Result<Answer, Error>,
) -> Result<Report, Error> {
    let amount = u128::from(tip.amount);
    payer::pay(purse, amount, yes, |packets| {
        let (answer, paid) = packets.answer(amount, send)?;
        Ok(sent_report(answer, tip, paid))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::payer::fake::Fake;

    const HEX: &str = "7e7e9c42a91bfef19fa929e5fda1b72e0ebc1a4c1141673e2794234d86addf4e";
    const NPUB: &str = "npub10elfcs4fr0l0r8af98jlmgdh9c8tcxjvz9qkw038js35mp4dma8qzvjptg";

    const SENT: Sent = Sent {
        amount: 50,
        cost: 5,
        whole: true,
        receipt_id: "receipt",
        recipient: HEX,
        ilp_address: "g.tip",
    };

    #[test]
    fn a_fulfilled_tip_exits_0_and_pays_its_amount() {
        let purse = Fake::new();
        let answer = || {
            Ok(Answer::Fulfilled {
                status: 200,
                body: String::new(),
            })
        };
        let report = paid_tip(&purse, true, &SENT, answer).unwrap();
        assert_eq!(report.exit, Exit::Success);
        assert_eq!(report.json["paid"], 50);
        assert_eq!(purse.remaining.get(), 200);
    }

    #[test]
    fn an_unanswered_tip_fails_with_send_failed_and_the_cost_that_moved() {
        let purse = Fake::new();
        let error = paid_tip(&purse, true, &SENT, || {
            purse.moved.set(12);
            Ok(Answer::Unanswered)
        })
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::SendFailed);
        assert_eq!(error.json()["paid"], 12);
        assert_eq!(purse.remaining.get(), 238);
    }

    #[test]
    fn a_tip_without_yes_sends_nothing() {
        let purse = Fake::new();
        let error = paid_tip(&purse, false, &SENT, || panic!("sent")).unwrap_err();
        assert_eq!(error.code, ErrorCode::NotConfirmed);
    }

    fn route() -> Destination {
        Destination {
            ilp_address: "g.tip".into(),
            connector_url: "http://far".into(),
            seal_key: [4; 65],
        }
    }

    /// Deliver a tip of `amount` through `purse`, whose probe states the path costs 5, to a
    /// route taking at least 20: whether the receipt was written, and what came of it.
    fn delivered(purse: &Fake, amount: u64) -> (bool, Result<Report, Error>) {
        purse.answers.borrow_mut().push_back(Ok(Answer::Rejected {
            code: "F99".into(),
            message: String::new(),
            cost: 5,
        }));
        let written = std::cell::Cell::new(false);
        let route = route();
        let outcome = deliver(
            purse,
            true,
            &Delivery {
                amount,
                recipient: HEX,
                route: &route,
                minimum: 20,
            },
            || {
                written.set(true);
                Ok(json!({ "id": "receipt" }))
            },
        );
        (written.get(), outcome)
    }

    #[test]
    fn a_tip_that_covers_the_path_and_the_minimum_is_probed_then_paid() {
        let purse = Fake::new();
        let (written, outcome) = delivered(&purse, 25);
        let report = outcome.unwrap();
        assert!(written);
        assert_eq!(report.json["paid"], 25);
        assert_eq!(report.json["path_cost"], 5);
        assert_eq!(*purse.sent.borrow(), vec![0, 25]);
        assert_eq!(purse.remaining.get(), 225);
    }

    #[test]
    fn a_tip_below_the_path_and_the_minimum_writes_no_receipt_and_pays_nothing() {
        let purse = Fake::new();
        let (written, outcome) = delivered(&purse, 24);
        assert_eq!(outcome.unwrap_err().code, ErrorCode::TipBelowMinimum);
        assert!(!written);
        assert_eq!(*purse.sent.borrow(), vec![0]);
        assert_eq!(purse.remaining.get(), 250);
    }

    #[test]
    fn an_npub_and_its_hex_name_the_same_recipient() {
        assert_eq!(recipient_key(NPUB).unwrap(), HEX);
        assert_eq!(recipient_key(&HEX.to_uppercase()).unwrap(), HEX);
    }

    #[test]
    fn a_damaged_npub_or_another_word_is_not_a_recipient() {
        let damaged = NPUB.replace("qzvjptg", "qzvjpth");
        for text in [damaged.as_str(), "npub1", "nsec10elfcs4", "abc", ""] {
            assert_eq!(recipient_key(text).unwrap_err().code, ErrorCode::Usage);
        }
    }

    #[test]
    fn a_subject_is_an_event_id_or_an_address_and_nothing_else() {
        let address = format!("30023:{HEX}:note");
        let tags = subject_tags(&[HEX.to_owned(), address.clone(), format!("1:{HEX}:")]).unwrap();
        assert_eq!(tags[0], json!(["e", HEX]));
        assert_eq!(tags[1], json!(["a", address]));
        assert_eq!(tags[2][0], "a");
        // The same address pasted with leading zeros and an upper-case pubkey is
        // recorded as the address, and the `d` keeps its case.
        let pasted = subject_tags(&[format!("030023:{}:Note", HEX.to_uppercase())]).unwrap();
        assert_eq!(pasted[0], json!(["a", format!("30023:{HEX}:Note")]));
        for bad in ["note1abc", "x:y:z", &format!("30023:{HEX}"), "ab"] {
            assert!(subject_tags(&[bad.to_owned()]).is_err(), "{bad}");
        }
    }
}
