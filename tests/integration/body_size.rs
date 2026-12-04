//! How large a body `toon send` carries: one packet holds about 2 MiB, and a larger body is
//! refused before anything is paid.

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::probe::{node_on, peer_with, Node};
use crate::send::app;
use crate::support::anvil_chain::AnvilChain;

const KIB: usize = 1024;
const INBOX: &str = "g.toon.inbox";
/// What `far` charges for one packet to its app. Flat: `toon add --price` writes no price per
/// KiB, so a route `toon` hosts cannot charge by size.
const PRICE: u64 = 500;

/// `near`, peered with `far`, which sells an app that records what it receives at `INBOX`.
struct Paid {
    near: Node,
    far: Node,
    seen: Arc<Mutex<Vec<Vec<u8>>>>,
    _chain: AnvilChain,
}

fn beside_a_paid_app() -> Paid {
    let chain = AnvilChain::start();
    let (url, seen) = app();
    let near = node_on(&chain);
    let far = node_on(&chain);
    let status = far.machine.toon(&["status", "--json"]).json();
    let toon_app = status["agent_node"]["toon_apps"][0]["name"]
        .as_str()
        .expect("a TOON app")
        .to_owned();
    let added = far.toon(&[
        "add",
        "inbox",
        "--to",
        &toon_app,
        "--url",
        &url,
        "--address",
        INBOX,
        "--price",
        &PRICE.to_string(),
        "--yes",
    ]);
    assert_eq!(added.exit_code, 0, "{}{}", added.stdout, added.stderr);
    peer_with(&near, &far, "far");
    let routed = near.toon(&["route", "add", INBOX, "--peer", "far"]);
    assert_eq!(routed.exit_code, 0, "{}{}", routed.stdout, routed.stderr);
    Paid {
        near,
        far,
        seen,
        _chain: chain,
    }
}

/// A file of `len` bytes that are not text.
fn file_of(node: &Node, len: usize) -> (PathBuf, Vec<u8>) {
    let bytes: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
    let path = node.machine.home().join("file.bin");
    fs::write(&path, &bytes).unwrap();
    (path, bytes)
}

/// The body of a request the app saw.
fn body_of(request: &[u8]) -> &[u8] {
    let head = request
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a head");
    &request[head + 4..]
}

#[test]
fn a_body_just_under_the_limit_reaches_a_paid_app_byte_for_byte_for_the_price_probe_quoted() {
    let paid = beside_a_paid_app();
    // The limit is 2 MiB on the packet; 2040 KiB leaves 8 KiB for what wraps the body.
    let (file, bytes) = file_of(&paid.near, 2040 * KIB);
    let sealed = paid.far.url();
    let request = [
        INBOX,
        "--seal-to",
        &sealed,
        "--header",
        "content-type: application/octet-stream",
        "--body",
        file.to_str().unwrap(),
        "--json",
    ];
    let before = paid.near.remaining();

    // What a maintainer does: ask what this body costs, then send exactly that.
    let quote = paid.near.toon(&[&["probe"], &request[..]].concat()).json();
    assert_eq!(quote["outcome"], "rejected", "{quote}");
    assert_eq!(quote["complete"], true, "{quote}");
    assert_eq!(quote["cost"], PRICE.to_string(), "{quote}");
    assert_eq!(quote["paid"], 0, "{quote}");
    assert!(paid.seen.lock().unwrap().is_empty());

    let cost = quote["cost"].as_str().expect("a cost");
    let run = paid
        .near
        .toon(&[&["send"], &request[..], &["--amount", cost, "--yes"]].concat());

    let report = run.json();
    assert_eq!(report["outcome"], "fulfilled", "{report}");
    assert_eq!(report["response"]["status"], 201, "{report}");
    assert_eq!(report["paid"], PRICE, "{report}");
    assert_eq!(run.exit_code, 0, "{}{}", run.stdout, run.stderr);
    assert_eq!(paid.near.remaining(), before - u128::from(PRICE));
    assert_eq!(paid.near.outbound_watermark(), u128::from(PRICE));
    let seen = paid.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert!(body_of(&seen[0]) == bytes, "the body arrived changed");
}

#[test]
fn a_body_over_the_limit_is_refused_before_anything_is_paid_and_the_error_states_the_limit() {
    let paid = beside_a_paid_app();
    let (file, _) = file_of(&paid.near, 2100 * KIB);
    let sealed = paid.far.url();
    let before = paid.near.remaining();

    let run = paid.near.toon(&[
        "send",
        INBOX,
        "--seal-to",
        &sealed,
        "--header",
        "content-type: application/octet-stream",
        "--body",
        file.to_str().unwrap(),
        "--amount",
        &PRICE.to_string(),
        "--yes",
        "--json",
    ]);

    let error = run.json()["error"].clone();
    assert_eq!(error["code"], "send_failed", "{}", run.stdout);
    assert_eq!(
        error["message"],
        "The packet is too large to send: the connector refused it with 413 Payload Too Large. \
         One packet carries about 2 MiB (2097152 bytes) in all: the body and a few hundred bytes \
         around it. Nothing was sent or paid. Send a smaller body, or split it across several \
         sends if the app takes it in parts."
    );
    assert_eq!(run.exit_code, 1);
    assert_eq!(run.stderr, "");
    assert_eq!(paid.near.remaining(), before);
    assert_eq!(paid.near.outbound_watermark(), 0);
    assert!(paid.seen.lock().unwrap().is_empty());
}

#[test]
fn a_signed_event_holding_a_1_mib_chunk_as_base64_reaches_a_paid_app_in_one_packet() {
    let paid = beside_a_paid_app();
    // 1 MiB of a file as base64, about 1.3 MiB: far past what one argument may hold.
    let chunk = "QUJD".repeat(1024 * KIB / 3 + 1);
    let tags = serde_json::json!([["i", chunk, "blob"], ["param", "chunkIndex", "0"]]);
    let tags_file = paid.near.machine.home().join("tags.json");
    fs::write(&tags_file, tags.to_string()).unwrap();
    let signed = paid.near.toon(&[
        "event",
        "sign",
        "--kind",
        "5094",
        "--tags-file",
        tags_file.to_str().unwrap(),
    ]);
    assert_eq!(signed.exit_code, 0, "{}", signed.stderr);
    // As `toon event sign ... > event.json` leaves it.
    let event_file = paid.near.machine.home().join("event.json");
    fs::write(&event_file, &signed.stdout).unwrap();
    let sealed = paid.far.url();

    let run = paid.near.toon(&[
        "send",
        INBOX,
        "--seal-to",
        &sealed,
        "--body",
        event_file.to_str().unwrap(),
        "--amount",
        &PRICE.to_string(),
        "--yes",
        "--json",
    ]);

    let report = run.json();
    assert_eq!(report["outcome"], "fulfilled", "{report}");
    assert_eq!(report["paid"], PRICE, "{report}");
    let seen = paid.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert!(
        body_of(&seen[0]) == signed.stdout.as_bytes(),
        "the event arrived changed"
    );
    let arrived: serde_json::Value = serde_json::from_slice(body_of(&seen[0])).unwrap();
    assert_eq!(arrived["tags"], tags);
}

#[test]
fn the_help_of_send_and_probe_states_how_much_one_packet_carries() {
    let machine = crate::support::Machine::new();

    for command in ["send", "probe"] {
        let help = machine.toon(&[command, "--help"]).stdout;
        let words = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            words.contains("One packet carries about 2 MiB, body included"),
            "{help}"
        );
    }
}
