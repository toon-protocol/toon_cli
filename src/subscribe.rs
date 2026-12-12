//! `toon relay subscribe` and `toon relay subscriptions`: the operator buys another
//! relay's live feed (ADR 0005, `nips/paid-subscription.md`).
//!
//! Every payment is a packet to the relay's subscribe route, authorized by NIP-98 with the
//! subscriber key, a key the wallet derives for this and not the agent identity. The route
//! credits its price once per packet, so an amount is paid as whole packets. What the
//! relay answered is kept in `subscriptions.json`; `subscriptions` asks each relay for its
//! balance again and shows what was last kept for one that does not answer.

use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::control;
use crate::derive;
use crate::destination::{self, Destination, Leaving};
use crate::egress::Egress;
use crate::event;
use crate::node;
use crate::operator::{self, Answer};
use crate::outcome::{Error, ErrorCode, Exit, Report};
use crate::payer;

/// How long a relay gets to answer a read of a balance.
const PATIENCE: Duration = Duration::from_secs(30);

/// NIP-98: a kind of event that authorizes one HTTP request.
const HTTP_AUTH: u64 = 27235;

fn usage(message: impl Into<String>) -> Error {
    Error {
        nothing_sent: false,
        unanswered: None,
        code: ErrorCode::Usage,
        message: message.into(),
    }
}

/// What a relay says it sells its feed for, from its information document.
struct Sale {
    /// Where a subscribe packet is paid: the subscribe route, the key it is sealed to and
    /// where the relay's connector is reached, for the peering the subscriber needs.
    destination: Destination,
    /// What one packet costs and credits.
    price: u64,
    /// What the relay debits for each event it broadcasts.
    broadcast_price: u64,
}

/// What a relay that sells its live feed charges for it, from its information document.
pub struct Feed {
    /// The subscribe route.
    pub address: String,
    /// What one subscribe packet costs and credits.
    pub price: u64,
    /// What each broadcast event debits.
    pub broadcast_price: u64,
}

/// The feed a relay's information document sells, or `None` when it does not sell one.
pub fn feed_terms(document: &Value) -> Option<Feed> {
    let subscription = &document["toon_subscription"];
    let positive = |value: &Value| value.as_u64().filter(|number| *number > 0);
    let address = subscription["ilp_address"]
        .as_str()
        .filter(|text| !text.is_empty())?;
    Some(Feed {
        address: address.to_owned(),
        price: positive(&subscription["price"])?,
        broadcast_price: positive(&subscription["broadcast_price"])?,
    })
}

fn sale(egress: &Egress, relay: &str) -> Result<Sale, Error> {
    let document = event::information_document(egress, relay)?;
    let (write_edge, _) = destination::relay_document(&document["toon"])
        .map_err(|missing| destination::unpayable_document(relay, &missing))?;
    match feed_terms(&document) {
        Some(feed) => Ok(Sale {
            destination: Destination {
                ilp_address: feed.address,
                ..write_edge
            },
            price: feed.price,
            broadcast_price: feed.broadcast_price,
        }),
        None => Err(event::unpayable(format!(
            "The information document of {relay} has no `toon_subscription` with an \
             `ilp_address`, a `price` and a `broadcast_price` above 0, so it does not sell \
             its feed."
        ))),
    }
}

/// Where the subscriber key's secret is kept for the supervisor, which has no passphrase
/// to open the wallet with, as it keeps the relay's identity key (ADR 0004).
fn key_path(home: &Path) -> PathBuf {
    home.join("subscriber.key")
}

/// The subscriber key's secret as `subscribe` kept it, if it has.
fn kept_secret(home: &Path) -> Option<[u8; 32]> {
    std::fs::read(key_path(home)).ok()?.try_into().ok()
}

/// What the supervisor reads a feed with: the kept secret, and nothing without one.
pub fn receiving_secret(home: &Path) -> Option<[u8; 32]> {
    kept_secret(home)
}

/// The subscriber key's secret, opened with the passphrase.
fn subscriber_secret(home: &Path) -> Result<zeroize::Zeroizing<[u8; 32]>, Error> {
    derive::subscriber_secret(&*event::wallet_seed(home)?).map_err(|source| Error {
        nothing_sent: false,
        unanswered: None,
        code: ErrorCode::KeystoreCorrupt,
        message: source.0,
    })
}

/// The `Authorization` header of a request: NIP-98 authorization signed with `secret`. A
/// request inside a packet has no URL of its own, so `url` names the relay it is meant for.
fn authorization(
    secret: &[u8; 32],
    method: &str,
    url: &str,
    body: Option<&[u8]>,
) -> Result<String, Error> {
    let mut tags = vec![json!(["u", url]), json!(["method", method])];
    if let Some(body) = body {
        tags.push(json!(["payload", hex::encode(Sha256::digest(body))]));
    }
    let signed = event::sign(secret, event::now(), HTTP_AUTH, Value::Array(tags), "")?;
    Ok(format!(
        "Nostr {}",
        base64::engine::general_purpose::STANDARD.encode(signed.to_string())
    ))
}

/// What the operator holds at one relay, as that relay last said.
#[derive(Clone, Debug, PartialEq)]
pub struct Kept {
    pub relay: String,
    pub subscriber_key: String,
    pub filter: Value,
    pub balance: u64,
    pub broadcast_price: u64,
    /// When a relay last stated the balance, in Unix seconds. None for an entry kept before
    /// the time was kept.
    pub read_at: Option<u64>,
}

impl Kept {
    /// Whether the balance no longer buys an event: the relay stops the feed.
    pub fn exhausted(&self) -> bool {
        self.balance < self.broadcast_price
    }

    fn json(&self) -> Value {
        json!({
            "relay": self.relay,
            "subscriber_key": self.subscriber_key,
            "filter": self.filter,
            "balance": self.balance,
            "broadcast_price": self.broadcast_price,
            "read_at": self.read_at,
        })
    }

    fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            relay: value["relay"].as_str()?.to_owned(),
            subscriber_key: value["subscriber_key"].as_str()?.to_owned(),
            filter: value["filter"].clone(),
            balance: value["balance"].as_u64()?,
            // As in `from_answer`: a price of 0 is no answer, and kept it would
            // never read as exhausted.
            broadcast_price: value["broadcast_price"]
                .as_u64()
                .filter(|price| *price > 0)?,
            read_at: value["read_at"].as_u64(),
        })
    }

    /// Read a relay's answer about a subscription, a payment's or a balance's.
    fn from_answer(relay: &str, answer: &str) -> Option<Self> {
        let answer: Value = serde_json::from_str(answer).ok()?;
        Some(Self {
            relay: relay.to_owned(),
            subscriber_key: answer["pubkey"].as_str()?.to_owned(),
            filter: answer["filter"].clone(),
            balance: answer["balance"].as_u64()?,
            // What the events a balance buys are counted with: a price of 0 is no answer.
            broadcast_price: answer["broadcast_price"]
                .as_u64()
                .filter(|price| *price > 0)?,
            read_at: Some(event::now()),
        })
    }
}

fn kept_path(home: &Path) -> PathBuf {
    home.join("subscriptions.json")
}

pub fn load(home: &Path) -> Result<Vec<Kept>, Error> {
    let text = match std::fs::read_to_string(kept_path(home)) {
        Ok(text) => text,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(Error {
                nothing_sent: false,
                unanswered: None,
                code: ErrorCode::Io,
                message: format!("{}: {source}.", kept_path(home).display()),
            })
        }
    };
    let value: Value = serde_json::from_str(&text).map_err(|source| Error {
        nothing_sent: false,
        unanswered: None,
        code: ErrorCode::Io,
        message: format!("{}: {source}.", kept_path(home).display()),
    })?;
    // A list that cannot be read whole is an error, not the part of it that can:
    // what loads here is saved back by `subscriptions` and `keep`, so an entry
    // quietly dropped on the way in is erased from the file on the way out, with
    // the balance and filter it held.
    let unreadable = || Error {
        nothing_sent: false,
        unanswered: None,
        code: ErrorCode::Io,
        message: format!(
            "{} does not hold the subscriptions this version reads.",
            kept_path(home).display()
        ),
    };
    value["subscriptions"]
        .as_array()
        .ok_or_else(unreadable)?
        .iter()
        .map(|kept| Kept::from_json(kept).ok_or_else(unreadable))
        .collect()
}

fn save(home: &Path, kept: &[Kept]) -> Result<(), Error> {
    let value = json!({ "subscriptions": kept.iter().map(Kept::json).collect::<Vec<_>>() });
    node::write(&kept_path(home), value.to_string().as_bytes(), 0o600)
}

/// Keep `now` in place of what was kept for its relay.
fn keep(home: &Path, now: Kept) -> Result<(), Error> {
    let mut kept = load(home)?;
    kept.retain(|other| other.relay != now.relay);
    kept.push(now);
    save(home, &kept)
}

/// `toon relay subscribe`: pay `amount` to `relay`'s subscribe route, as whole packets of
/// `packet_amount`, which is the relay's subscribe price unless the operator states more
/// (a connector in between may charge to forward).
pub fn subscribe(
    home: &Path,
    relay: &str,
    filter: Option<&str>,
    following: bool,
    amount: u64,
    packet_amount: Option<u64>,
    yes: bool,
) -> Result<Report, Error> {
    let filter = filter.map(event::parse_filter).transpose()?;
    if node::State::load(home)?.is_none() {
        return Err(node::no_agent_node(home));
    }
    // The keys followed now, fixed in the filter until the command is run again.
    let (filter, followed) = if following {
        let (filter, count) = event::following(home, filter)?;
        (Some(filter), Some(count))
    } else {
        (filter, None)
    };
    let sale = sale(&Egress::of(home)?, relay)?;
    // A top-up sends the filter last kept again: the relay may have forgotten an exhausted
    // subscription, and the draft says to send `filter` when that may be so.
    let filter = match filter {
        Some(filter) => filter,
        None => load(home)?
            .into_iter()
            .find(|kept| kept.relay == relay)
            .map(|kept| kept.filter)
            .filter(Value::is_object)
            .ok_or_else(|| {
                usage(format!(
                    "A first subscription to {relay} needs a filter: add --filter."
                ))
            })?,
    };
    let packet_amount = packet_amount.unwrap_or(sale.price);
    if packet_amount < sale.price {
        return Err(usage(format!(
            "--packet-amount {packet_amount} is less than {}, the subscribe price of {relay}: \
             its connector would reject the packet.",
            sale.price
        )));
    }
    let packets = amount / packet_amount;
    if packets == 0 {
        return Err(usage(format!(
            "--amount {amount} is less than {packet_amount}, what one packet to {relay} is \
             sent for."
        )));
    }
    let paid = packets as u128 * packet_amount as u128;
    let credit = packets as u128 * sale.price as u128;
    destination::preflight(&sale.destination, Leaving::Home(home), None, Some(paid))?;
    if !yes {
        return Err(Error {
            nothing_sent: false,
            unanswered: None,
            code: ErrorCode::NotConfirmed,
            message: format!(
                "{relay} charges {} per subscribe packet and {} for each event it broadcasts. \
                 {amount} is paid as {packets} packets of {packet_amount}: {paid} base units{}, \
                 which buy {} events. Add `--yes` to say that you mean it.",
                sale.price,
                sale.broadcast_price,
                if packet_amount == sale.price {
                    String::new()
                } else {
                    format!(", of which {credit} is credited")
                },
                credit / sale.broadcast_price as u128
            ),
        });
    }

    let secret = subscriber_secret(home)?;
    node::write(&key_path(home), &*secret, 0o600)?;
    let url = format!("{}/", event::http_url(relay)?);
    let subscriber_key = derive::nostr_public_key(&secret);
    let body = json!({ "filter": filter }).to_string().into_bytes();

    let paying = Paying {
        relay,
        packets,
        packet_amount,
        price: sale.price,
        followed,
        subscriber_key: &subscriber_key,
    };
    paid_packets(
        &payer::Wallet::new(home),
        yes,
        &paying,
        || {
            let authorization =
                authorization(&secret, "POST", &url, Some(&body)).map_err(|error| Error {
                    nothing_sent: true,
                    ..error
                })?;
            let headers = vec![
                ("content-type".to_owned(), "application/json".to_owned()),
                ("authorization".to_owned(), authorization),
            ];
            operator::dispatch(
                home,
                &sale.destination.ilp_address,
                packet_amount,
                operator::Seal::Key(&sale.destination.seal_key),
                operator::Request {
                    method: "POST",
                    target: "/",
                    headers: &headers,
                    body: body.clone(),
                },
            )
        },
        |kept| keep(home, kept.clone()),
    )
}

/// What a subscribe pays for: its packets, and what its report says of them.
struct Paying<'a> {
    relay: &'a str,
    packets: u64,
    packet_amount: u64,
    /// The relay's subscribe price.
    price: u64,
    /// How many followed keys the filter holds, when it holds them.
    followed: Option<usize>,
    subscriber_key: &'a str,
}

/// Send `paying`'s packets with `send`, paid through `purse`, until one is not credited, and
/// `keep` what the relay last said it holds.
fn paid_packets<P: payer::Purse>(
    purse: &P,
    yes: bool,
    paying: &Paying,
    mut send: impl FnMut() -> Result<Answer, Error>,
    keep: impl FnOnce(&Kept) -> Result<(), Error>,
) -> Result<Report, Error> {
    let Paying {
        relay,
        packets,
        packet_amount,
        price,
        followed,
        subscriber_key,
    } = *paying;
    let total = u128::from(packets) * u128::from(packet_amount);
    payer::pay(purse, total, yes, |meter| {
        let mut credited = 0;
        let mut now: Option<Kept> = None;
        let mut stopped: Option<(&str, Value, String)> = None;
        for _ in 0..packets {
            let paid_before = meter.paid();
            let answer = match meter.answer(packet_amount.into(), &mut send) {
                Ok((answer, _)) => answer,
                Err(error) if paid_before == 0 => return Err(error),
                // The packets that were answered were paid for; this one cost what the
                // channels moved by beyond them.
                Err(error) if error.unanswered.is_some() => {
                    stopped = Some(("unanswered", Value::Null, operator::unanswered_message()));
                    break;
                }
                Err(error) => {
                    stopped = Some(("failed", json!({ "message": error.message }), error.message));
                    break;
                }
            };
            match answer {
                Answer::Fulfilled { status, body } => {
                    // A fulfilled packet is paid for, whatever the relay answered.
                    let credit = (200..300).contains(&status).then(|| {
                        let answer: Value = serde_json::from_str(&body).unwrap_or_default();
                        (
                            answer["credited"].as_u64(),
                            Kept::from_answer(relay, &body)
                                .filter(|kept| kept.subscriber_key == subscriber_key),
                        )
                    });
                    match credit {
                        Some((Some(added), Some(kept))) => {
                            credited += added;
                            now = Some(kept);
                        }
                        _ => {
                            let text =
                                format!("{relay} answered {status} to a subscribe packet: {body}");
                            stopped =
                                Some(("refused", json!({ "status": status, "body": body }), text));
                            break;
                        }
                    }
                }
                Answer::Rejected {
                    code,
                    message,
                    cost,
                } => {
                    let text = format!(
                        "A subscribe packet was rejected with {code}. {message}{}",
                        operator::cost_sentence(&code, cost, "--packet-amount")
                    );
                    let mut detail = json!({ "code": code, "message": message });
                    operator::add_cost(&mut detail, &code, cost);
                    stopped = Some(("rejected", detail, text));
                    break;
                }
                Answer::Unanswered => unreachable!("the payer makes it an error"),
                Answer::WrongFulfilment => {
                    stopped = Some((
                        "wrong_fulfilment",
                        Value::Null,
                        "A subscribe packet was fulfilled, but not by the relay's connector."
                            .into(),
                    ));
                    break;
                }
            }
        }
        if let Some(kept) = &now {
            keep(kept)?;
        }
        let paid = meter.paid();
        let mut json = json!({
            "relay": relay,
            "packets": packets,
            "paid": paid,
            "credited": credited,
            "price": price,
            "packet_amount": packet_amount,
        });
        if let Some(count) = followed {
            json["following"] = json!(count);
        }
        let (exit, text) = match (&now, stopped) {
            (_, None) => {
                let kept = now.as_ref().expect("a packet was credited");
                let events = kept.balance / kept.broadcast_price;
                json["outcome"] = json!("subscribed");
                (
                    Exit::Success,
                    format!(
                        "Subscribed to {relay}: paid {paid} base units in {packets} \
                         packets and credited {credited}. The balance is {}, which buys {events} \
                         events at {} each.",
                        kept.balance, kept.broadcast_price
                    ) + &followed.map_or_else(String::new, |count| {
                        format!(
                            " The filter holds {count} followed keys as `authors`, a snapshot \
                             that stays fixed until `toon relay subscribe --following` is run again."
                        )
                    }),
                )
            }
            (_, Some((outcome, detail, text))) => {
                let hint =
                    if outcome == "rejected" && detail["code"] == "F03" && detail["cost"].is_null()
                    {
                        format!(
                            " A connector on the path to {relay} refused a packet of \
                         {packet_amount} base units: state the path's exact cost with \
                         `--packet-amount`."
                        )
                    } else {
                        String::new()
                    };
                json["outcome"] = json!(outcome);
                json["response"] = detail;
                (
                    Exit::Failure,
                    format!("{text} Paid {paid} base units, credited {credited}.{hint}"),
                )
            }
        };
        if let Some(kept) = &now {
            json["subscriber_key"] = json!(kept.subscriber_key);
            json["balance"] = json!(kept.balance);
            json["broadcast_price"] = json!(kept.broadcast_price);
            json["filter"] = kept.filter.clone();
        }
        Ok(Report { exit, json, text })
    })
}

/// What a relay answered to a read of a balance.
enum Read {
    /// The subscription as the relay holds it now.
    Held(Kept),
    /// `404`: the relay holds no subscription for the key, so the balance is 0.
    NotSubscribed,
    /// No answer that could be read.
    Unanswered,
}

/// A relay's answer to a read of the balance of the subscriber key `secret`.
/// An overlay that is not there is an error, and not a relay that did not answer: nothing
/// is dialled in its place.
fn read_balance(egress: &Egress, relay: &str, secret: &[u8; 32]) -> Result<Read, Error> {
    let Some(response) = balance_response(egress, relay, secret)? else {
        return Ok(Read::Unanswered);
    };
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(Read::NotSubscribed);
    }
    Ok(response
        .error_for_status()
        .ok()
        .and_then(|response| response.text().ok())
        .and_then(|text| Kept::from_answer(relay, &text))
        .filter(|kept| kept.subscriber_key == derive::nostr_public_key(secret))
        .map_or(Read::Unanswered, Read::Held))
}

fn balance_response(
    egress: &Egress,
    relay: &str,
    secret: &[u8; 32],
) -> Result<Option<reqwest::blocking::Response>, Error> {
    let Ok(base) = event::http_url(relay) else {
        return Ok(None);
    };
    let url = format!("{base}/");
    let client = egress.relay_client(&url, PATIENCE)?;
    let Ok(authorization) = authorization(secret, "GET", &url, None) else {
        return Ok(None);
    };
    Ok(client
        .get(&url)
        .header("accept", "application/toon-subscription+json")
        .header("authorization", authorization)
        .send()
        .ok())
}

/// `toon relay subscriptions`: the balance and filter at each relay the operator
/// subscribed to, as each relay says now, or as it last said when it does not answer.
pub fn subscriptions(home: &Path) -> Result<Report, Error> {
    if node::State::load(home)?.is_none() {
        return Err(node::no_agent_node(home));
    }
    let egress = Egress::of(home)?;
    let mut kept = load(home)?;
    // The secret `subscribe` kept needs no passphrase; the wallet is opened only without it.
    let secret = if kept.is_empty() {
        None
    } else {
        Some(match kept_secret(home) {
            Some(secret) => zeroize::Zeroizing::new(secret),
            None => subscriber_secret(home)?,
        })
    };
    let reply = control::ask(home, "status");
    let mut shown = Vec::new();
    let mut lines = Vec::new();
    for entry in &mut kept {
        let read = match secret.as_deref() {
            Some(secret) => read_balance(&egress, &entry.relay, secret)?,
            None => Read::Unanswered,
        };
        let current = !matches!(read, Read::Unanswered);
        match read {
            Read::Held(fresh) => *entry = fresh,
            // The filter is kept, for the next payment to open the subscription again with.
            Read::NotSubscribed => {
                entry.balance = 0;
                entry.read_at = Some(event::now());
            }
            Read::Unanswered => {}
        }
        let mut item = entry.json();
        item["feed"] = crate::receive::feed_of(reply.as_ref(), &entry.relay);
        let feed_text = crate::receive::describe_feed(&item["feed"]);
        item["current"] = json!(current);
        item["exhausted"] = json!(entry.exhausted());
        shown.push(item);
        lines.push(format!(
            "{}: {}; balance {}, {} per event, filter {}{}{}",
            entry.relay,
            feed_text,
            entry.balance,
            entry.broadcast_price,
            entry.filter,
            if current { "" } else { " (as last answered)" },
            if entry.exhausted() {
                " (exhausted: `toon relay subscribe` tops it up)"
            } else {
                ""
            }
        ));
    }
    save(home, &kept)?;
    let (active, exhausted) = totals(&kept);
    if lines.is_empty() {
        lines.push("No subscriptions.".to_owned());
    }
    lines.push(format!("{active} with a balance, {exhausted} exhausted."));
    Ok(Report {
        exit: Exit::Success,
        json: json!({
            "subscriptions": shown,
            "totals": { "active": active, "exhausted": exhausted },
        }),
        text: lines.join("\n"),
    })
}

/// How many of `kept` have a balance and how many are exhausted.
pub fn totals(kept: &[Kept]) -> (usize, usize) {
    let exhausted = kept.iter().filter(|kept| kept.exhausted()).count();
    (kept.len() - exhausted, exhausted)
}

/// Note that the relay of `dialled`, the subscription a feed was dialled for, closed that
/// feed with `payment-required`: its balance is below the broadcast price, whatever was
/// last kept. What is left is not known here, and `toon relay subscriptions` asks the relay.
/// A balance kept since the feed was dialled is a top-up the relay had not seen, and stays.
pub fn mark_exhausted(home: &Path, dialled: &Kept) -> Result<(), Error> {
    let mut kept = load(home)?;
    match kept.iter_mut().find(|kept| kept.relay == dialled.relay) {
        Some(entry) if !entry.exhausted() && entry.balance == dialled.balance => {
            entry.balance = 0;
            save(home, &kept)
        }
        _ => Ok(()),
    }
}

/// The TOON app of this agent node that runs its own relay. None is `unknown_name`.
pub fn own_relay_app(state: &node::State) -> Result<&node::ToonApp, Error> {
    state
        .toon_apps
        .iter()
        .find(|app| {
            app.apps
                .iter()
                .any(|behind| behind.name == node::RELAY && behind.source == node::Source::Relay)
        })
        .ok_or_else(|| Error {
            nothing_sent: false,
            unanswered: None,
            code: ErrorCode::UnknownName,
            message: "No TOON app of this agent node has a relay.".into(),
        })
}

/// Which of the two loopback ports of the own relay (ADR 0006) a caller means.
#[derive(Clone, Copy)]
pub enum RelayPort {
    /// The write port, `address`: the operator's HTTP, such as the list of subscribers.
    Write,
    /// The read port, `read_address`: the NIP-01 websocket.
    Read,
}

/// Where the running relay of the TOON app `app` listens on `port`, `host:port`, as the
/// agent node's supervisor reports it. The relay not running, or reporting no such port, is
/// `not_running`.
pub fn own_relay_address(home: &Path, app: &str, port: RelayPort) -> Result<String, Error> {
    let field = match port {
        RelayPort::Write => "address",
        RelayPort::Read => "read_address",
    };
    let not_running = || Error {
        nothing_sent: false,
        unanswered: None,
        code: ErrorCode::NotRunning,
        message: "The relay is not running: `toon up` starts it.".into(),
    };
    let reply = control::ask(home, "status").ok_or_else(not_running)?;
    reply["toon_apps"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|reported| reported["name"] == app)
        .and_then(|reported| reported["apps"].as_array())
        .into_iter()
        .flatten()
        .find(|reported| reported["name"] == node::RELAY)
        .filter(|reported| reported["running"] == true)
        .and_then(|reported| reported[field].as_str())
        .map(str::to_owned)
        .ok_or_else(not_running)
}

/// `toon relay subscriptions --incoming`: who subscribed to the feed of this agent node's
/// own relay, and what each has left, as the running relay lists them on its write port,
/// which nothing but the operator reaches.
pub fn incoming(home: &Path) -> Result<Report, Error> {
    let state = node::State::load(home)?.ok_or_else(|| node::no_agent_node(home))?;
    let body = own_subscribers(home, selling_relay(&state)?)?;
    let subscribers = body["subscribers"]
        .as_array()
        .ok_or_else(|| unreadable_list("it answered no list".into()))?;
    let with_balance = holding_a_balance(subscribers);
    let mut lines: Vec<String> = subscribers
        .iter()
        .map(|subscriber| {
            format!(
                "{}: balance {}, {} per event, filter {}",
                subscriber["pubkey"].as_str().unwrap_or("?"),
                subscriber["balance"],
                subscriber["broadcast_price"],
                subscriber["filter"],
            )
        })
        .collect();
    if lines.is_empty() {
        lines.push("No one subscribes to this agent node's relay.".to_owned());
    }
    lines.push(format!("Subscriber keys with a balance: {with_balance}."));
    Ok(Report {
        exit: Exit::Success,
        json: json!({
            "broadcast_price": body["broadcast_price"],
            "subscribers": subscribers,
            "totals": { "subscribers": with_balance },
        }),
        text: lines.join("\n"),
    })
}

fn unreadable_list(why: String) -> Error {
    relay_error(
        ErrorCode::QueryFailed,
        format!("The relay's list of subscribers could not be read: {why}."),
    )
}

/// How many subscriber keys of `subscribers` hold a balance.
fn holding_a_balance(subscribers: &[Value]) -> usize {
    subscribers
        .iter()
        .filter(|subscriber| subscriber["balance"].as_u64().is_some_and(|b| b > 0))
        .count()
}

/// How many subscriber keys hold a balance at the relay of `state`: none when it sells no
/// live feed, and `None` when it does but the running relay does not say.
pub fn incoming_with_balance(home: &Path, state: &node::State) -> Option<usize> {
    let Ok(app) = selling_relay(state) else {
        return Some(0);
    };
    let body = own_subscribers(home, app).ok()?;
    Some(holding_a_balance(body["subscribers"].as_array()?))
}

fn relay_error(code: ErrorCode, message: String) -> Error {
    Error {
        nothing_sent: false,
        unanswered: None,
        code,
        message,
    }
}

/// The TOON app of `state` whose relay sells its live feed.
fn selling_relay(state: &node::State) -> Result<&node::ToonApp, Error> {
    let app = own_relay_app(state)?;
    if app.relay.selling().is_none() {
        return Err(relay_error(
            ErrorCode::QueryFailed,
            "This agent node's relay does not sell its live feed: `toon relay price --subscribe \
             <amount> --broadcast <amount>` starts."
                .into(),
        ));
    }
    Ok(app)
}

/// The answer of the running relay of `app` to `GET /subscribers`.
fn own_subscribers(home: &Path, app: &node::ToonApp) -> Result<Value, Error> {
    let address = own_relay_address(home, &app.name, RelayPort::Write).map_err(|mut error| {
        error.message =
            "The relay is not running: `toon up` starts it, and it lists its subscribers.".into();
        error
    })?;
    let url = format!("http://{address}/subscribers");
    reqwest::blocking::Client::builder()
        .timeout(PATIENCE)
        .no_proxy()
        .build()
        .and_then(|client| client.get(&url).send())
        .and_then(reqwest::blocking::Response::error_for_status)
        .and_then(|response| response.json::<Value>())
        .map_err(|error| unreadable_list(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::payer::fake::Fake;

    const KEY: &str = "7e7e9c42a91bfef19fa929e5fda1b72e0ebc1a4c1141673e2794234d86addf4e";

    const PAYING: Paying = Paying {
        relay: "wss://feed",
        packets: 3,
        packet_amount: 20,
        price: 20,
        followed: None,
        subscriber_key: KEY,
    };

    fn credited(balance: u64) -> Result<Answer, Error> {
        Ok(Answer::Fulfilled {
            status: 200,
            body: json!({
                "pubkey": KEY,
                "credited": 20,
                "balance": balance,
                "broadcast_price": 2,
                "filter": {},
            })
            .to_string(),
        })
    }

    /// Subscribe through `purse`, each packet answered as `answers` says, moving the fake's
    /// watermarks by what it moved.
    fn subscribe(
        purse: &Fake,
        answers: Vec<(u128, Result<Answer, Error>)>,
    ) -> Result<Report, Error> {
        let mut answers = answers.into_iter();
        paid_packets(
            purse,
            true,
            &PAYING,
            || {
                let (moves, answer) = answers.next().expect("an answer for every packet");
                purse.moved.set(purse.moved.get() + moves);
                answer
            },
            |_| Ok(()),
        )
    }

    #[test]
    fn three_credited_packets_subscribe_and_pay_their_amounts() {
        let purse = Fake::new();
        let report = subscribe(
            &purse,
            vec![(20, credited(20)), (20, credited(40)), (20, credited(60))],
        )
        .unwrap();
        assert_eq!(report.exit, Exit::Success);
        assert_eq!(report.json["outcome"], "subscribed");
        assert_eq!(report.json["paid"], 60);
        assert_eq!(report.json["credited"], 60);
        assert_eq!(purse.remaining.get(), 190);
    }

    #[test]
    fn a_packet_unanswered_after_two_fulfilled_pays_two_amounts_and_what_it_moved() {
        let purse = Fake::new();
        let report = subscribe(
            &purse,
            vec![
                (20, credited(20)),
                (20, credited(40)),
                (6, Ok(Answer::Unanswered)),
            ],
        )
        .unwrap();
        assert_eq!(report.exit, Exit::Failure);
        assert_eq!(report.json["outcome"], "unanswered");
        assert_eq!(report.json["paid"], 46);
        assert_eq!(report.json["credited"], 40);
        assert_eq!(purse.remaining.get(), 204);
    }

    #[test]
    fn a_first_packet_unanswered_fails_with_what_it_moved() {
        let purse = Fake::new();
        let error = subscribe(&purse, vec![(9, Ok(Answer::Unanswered))]).unwrap_err();
        assert_eq!(error.code, ErrorCode::SendFailed);
        assert_eq!(error.json()["paid"], 9);
        assert_eq!(purse.remaining.get(), 241);
    }

    #[test]
    fn a_failure_after_a_credited_packet_stays_counted_in_full() {
        let failed = Error {
            nothing_sent: false,
            unanswered: None,
            code: ErrorCode::SendFailed,
            message: "lost".into(),
        };
        let purse = Fake::new();
        let report = subscribe(&purse, vec![(20, credited(20)), (0, Err(failed))]).unwrap();
        assert_eq!(report.json["outcome"], "failed");
        assert_eq!(report.json["paid"], 20);
        assert_eq!(purse.remaining.get(), 210);
    }
    #[test]
    fn a_malformed_kept_subscription_is_an_error_not_a_quiet_erasure() {
        let home = tempfile::tempdir().unwrap();
        let good = json!({
            "relay": "wss://feed", "subscriber_key": KEY, "filter": {},
            "balance": 40, "broadcast_price": 2, "read_at": 1,
        });
        // One entry the reader cannot make sense of, beside a good one. Read as
        // "drop it", the next save — `subscriptions` saves what it loaded — writes
        // the list back without it, and the balance and filter it held are gone.
        let mut bad = good.clone();
        bad["balance"] = json!("forty");
        std::fs::write(
            kept_path(home.path()),
            json!({ "subscriptions": [good.clone(), bad] }).to_string(),
        )
        .unwrap();
        assert!(load(home.path()).is_err());

        // A broadcast price of 0 is no answer, as `from_answer` already holds: kept,
        // it would never read as exhausted.
        let mut free = good.clone();
        free["broadcast_price"] = json!(0);
        std::fs::write(
            kept_path(home.path()),
            json!({ "subscriptions": [free] }).to_string(),
        )
        .unwrap();
        assert!(load(home.path()).is_err());

        // And a file that is not the list at all is not an empty list to save over.
        std::fs::write(
            kept_path(home.path()),
            json!({ "subscriptions": {} }).to_string(),
        )
        .unwrap();
        assert!(load(home.path()).is_err());

        std::fs::write(
            kept_path(home.path()),
            json!({ "subscriptions": [good] }).to_string(),
        )
        .unwrap();
        assert_eq!(load(home.path()).unwrap().len(), 1);
    }
}
