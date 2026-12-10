use crate::support;

use std::fs;

use support::fake_chain::FakeChain;
use support::{Foreground, Machine, PASSPHRASE};

/// An agent node, running, with the fake relay behind its connector.
struct Running {
    machine: Machine,
    _up: Foreground,
    _chain: FakeChain,
}

fn running() -> Running {
    let chain = FakeChain::start();
    let machine = Machine::new();
    let init = machine.init_on(&chain);
    assert_eq!(init.exit_code, 0, "{}", init.stdout);
    let up = machine.start(&["up", "--foreground", "--json"]);
    up.report();
    Running {
        machine,
        _up: up,
        _chain: chain,
    }
}

#[test]
fn a_packet_to_the_operators_own_route_is_fulfilled() {
    let node = running();

    let relay = node.machine.relay_prefix();
    let run = node
        .machine
        .toon(&["send", &relay, "--amount", "0", "--yes", "--json"]);

    // The packet carries no event, so the relay it is delivered to refuses the write.
    let report = run.json();
    assert_eq!(report["outcome"], "fulfilled", "{report}");
    assert_eq!(report["response"]["status"], 400);
    assert_eq!(report["response"]["body"], support::NOT_A_WRITE);
    assert_eq!(run.exit_code, 0);
    assert_eq!(run.stderr, "");
}

#[test]
fn a_packet_to_a_route_under_the_prefix_is_fulfilled() {
    let node = running();

    let write = format!("{}.write", node.machine.relay_prefix());
    let run = node
        .machine
        .toon(&["send", &write, "--amount", "0", "--yes"]);

    assert_eq!(
        run.stdout,
        format!("Fulfilled: 0 base units to {write}. The app answered 400.\n")
    );
    assert_eq!(run.exit_code, 0);
}

#[test]
fn a_rejected_packet_says_why_and_exits_non_zero() {
    let node = running();

    let run = node
        .machine
        .toon(&["send", "g.nobody.here", "--amount", "0", "--yes", "--json"]);

    let report = run.json();
    assert_eq!(report["outcome"], "rejected", "{report}");
    assert_eq!(report["reject"]["code"], "F02");
    // A cost of 0 is left out.
    assert!(report.get("cost").is_none() && report.get("complete").is_none());
    assert_eq!(
        report["reject"]["message"], "no route to destination 'g.nobody.here'",
        "{report}"
    );
    assert_eq!(run.exit_code, 1);
    assert_eq!(run.stderr, "");
}

#[test]
fn a_rejected_packet_is_readable_text_without_json() {
    let node = running();

    let run = node
        .machine
        .toon(&["send", "g.nobody.here", "--amount", "0", "--yes"]);

    assert!(
        run.stdout
            .starts_with("Rejected with F02: 0 base units to g.nobody.here."),
        "{}",
        run.stdout
    );
    assert!(!run.stdout.contains("accumulated cost"), "{}", run.stdout);
    assert_eq!(run.exit_code, 1);
}

#[test]
fn send_needs_an_amount() {
    let machine = Machine::new();

    let run = machine.toon(&["send", "g.toon.abc.relay", "--json"]);

    assert_eq!(run.json()["error"]["code"], "usage");
    assert_eq!(run.exit_code, 2);
}

#[test]
fn send_needs_the_agent_node_to_be_running() {
    let chain = FakeChain::start();
    let machine = Machine::new();
    assert_eq!(machine.init_on(&chain).exit_code, 0);

    let run = machine.toon(&["send", "g.toon.relay", "--amount", "0", "--yes", "--json"]);

    assert_eq!(run.json()["error"]["code"], "not_running");
    assert_eq!(run.exit_code, 1);
    assert_eq!(run.stderr, "");
}

#[test]
fn send_on_a_machine_with_no_agent_node_says_so() {
    let machine = Machine::new();

    let run = machine.toon(&["send", "g.toon.relay", "--amount", "0", "--yes", "--json"]);

    assert_eq!(run.json()["error"]["code"], "no_agent_node");
    assert_eq!(run.exit_code, 3);
}

#[test]
fn the_connector_lists_the_wallets_operator_write_key() {
    let chain = FakeChain::start();
    let machine = Machine::new();
    assert_eq!(machine.init_on(&chain).exit_code, 0);

    let key = fs::read(machine.agent_node_home().join("operator.key")).expect("the write key");
    let allowed = fs::read_to_string(
        machine
            .agent_node_home()
            .join("connectors/0/operator-write-keys"),
    )
    .expect("the connector's allowlist");
    let shown = machine.toon_with(&["wallet", "show", "--json"], |command| {
        command.env("TOON_PASSPHRASE", support::PASSPHRASE);
    });

    assert_eq!(key.len(), 32);
    assert_eq!(
        allowed.trim(),
        shown.json()["wallet"]["operator_write_key"],
        "the connector lists the key the wallet shows"
    );
}

#[test]
fn an_agent_node_from_before_the_operator_write_key_still_comes_up() {
    let chain = FakeChain::start();
    let machine = Machine::new();
    assert_eq!(machine.init_on(&chain).exit_code, 0);
    let home = machine.agent_node_home();
    fs::remove_file(home.join("operator.key")).expect("forget the write key");
    fs::remove_file(home.join("connectors/0/operator-write-keys")).expect("and its allowlist");
    fs::remove_file(home.join("connectors/0/operator-bearer-token")).expect("and the token");

    let up = machine.start(&["up", "--foreground", "--json"]);

    let report = up.report();
    assert!(report.get("error").is_none(), "{report}");
}

#[test]
fn route_list_shows_the_routing_table() {
    let node = running();

    let run = node.machine.toon(&["route", "list", "--json"]);

    let routes = run.json()["routes"].clone();
    let status = node.machine.toon(&["status", "--json"]).json();
    let relay = status["agent_node"]["toon_apps"][0]["apps"][0]["address"]
        .as_str()
        .expect("the relay's address")
        .to_owned();
    assert_eq!(routes.as_array().map(Vec::len), Some(2), "{routes}");
    assert_eq!(routes[0]["prefix"], node.machine.relay_prefix());
    assert_eq!(routes[0]["handler_url"], format!("http://{relay}/write"));
    assert_eq!(routes[1]["prefix"], node.machine.ephemeral_prefix());
    assert_eq!(
        routes[1]["handler_url"],
        format!("http://{relay}/write-ephemeral")
    );
    assert_eq!(run.exit_code, 0);
    assert_eq!(run.stderr, "");
}

#[test]
fn route_list_is_readable_text_without_json() {
    let node = running();

    let run = node.machine.toon(&["route", "list"]);

    assert!(
        run.stdout.starts_with(&format!(
            "{} -> http://127.0.0.1:",
            node.machine.relay_prefix()
        )),
        "{}",
        run.stdout
    );
    assert_eq!(run.exit_code, 0);
}

#[test]
fn route_list_needs_the_agent_node_to_be_running() {
    let chain = FakeChain::start();
    let machine = Machine::new();
    assert_eq!(machine.init_on(&chain).exit_code, 0);

    let run = machine.toon(&["route", "list", "--json"]);

    assert_eq!(run.json()["error"]["code"], "not_running");
    assert_eq!(run.exit_code, 1);
}

/// An app at a URL that records each request it receives, head and body, as the bytes that
/// arrived, and answers 201.
fn app() -> (String, std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/inbox", listener.local_addr().unwrap());
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = std::sync::Arc::clone(&seen);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut request = Vec::new();
            let mut buffer = [0u8; 65536];
            // The head is read once and its content length kept: re-scanning the whole
            // request after every chunk is quadratic in a large body.
            let mut head_len = None;
            let mut wanted = None;
            loop {
                let read = stream.read(&mut buffer).unwrap_or(0);
                request.extend_from_slice(&buffer[..read]);
                if head_len.is_none() {
                    if let Some(at) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&request[..at]).into_owned();
                        wanted = Some(
                            head.lines()
                                .find_map(|line| {
                                    line.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .and_then(|n| n.trim().parse::<usize>().ok())
                                })
                                .unwrap_or(0),
                        );
                        head_len = Some(at + 4);
                    }
                }
                let complete = match (head_len, wanted) {
                    (Some(head_len), Some(wanted)) => request.len() - head_len >= wanted,
                    _ => false,
                };
                if read == 0 || complete {
                    break;
                }
            }
            log.lock().unwrap().push(request);
            let _ = stream.write_all(
                b"HTTP/1.1 201 Created\r\nContent-Length: 5\r\nConnection: close\r\n\r\nmade!",
            );
        }
    });
    (url, seen)
}

fn add_app(node: &Running, url: &str) {
    let run = node.machine.toon(&[
        "add",
        "inbox",
        "--to",
        "relay",
        "--url",
        url,
        "--address",
        "g.toon.inbox",
        "--yes",
        "--json",
    ]);
    assert_eq!(run.exit_code, 0, "{}", run.stdout);
}

#[test]
fn a_request_with_a_method_a_path_and_a_body_reaches_the_app_and_its_answer_comes_back() {
    let (url, seen) = app();
    let node = running();
    add_app(&node, &url);
    let body = node.machine.home().join("body.json");
    fs::write(&body, br#"{"text":"hello"}"#).unwrap();

    let run = node.machine.toon(&[
        "send",
        "g.toon.inbox",
        "--amount",
        "0",
        "--method",
        "PUT",
        "--path",
        "/some/path?x=1",
        "--body",
        body.to_str().unwrap(),
        "--yes",
        "--json",
    ]);

    let report = run.json();
    assert_eq!(report["outcome"], "fulfilled", "{report}");
    assert_eq!(report["response"]["status"], 201);
    assert_eq!(report["response"]["body"], "made!");
    let seen = texts(&seen.lock().unwrap());
    assert_eq!(seen.len(), 1, "{seen:?}");
    let request = seen[0].to_ascii_lowercase();
    assert!(
        request.starts_with("put /inbox/some/path?x=1 "),
        "{request}"
    );
    assert!(
        request.contains("content-type: application/json"),
        "{request}"
    );
    assert!(request.ends_with(r#"{"text":"hello"}"#), "{request}");
}

#[test]
fn a_send_with_none_of_the_request_flags_is_an_empty_post_to_the_root() {
    let (url, seen) = app();
    let node = running();
    add_app(&node, &url);

    let run = node
        .machine
        .toon(&["send", "g.toon.inbox", "--amount", "0", "--yes"]);

    assert_eq!(run.exit_code, 0, "{}", run.stdout);
    let seen = texts(&seen.lock().unwrap());
    assert!(seen[0].starts_with("POST /inbox "), "{seen:?}");
    assert!(seen[0].ends_with("\r\n\r\n"), "{seen:?}");
}

#[test]
fn an_unreadable_body_file_fails_before_sending_and_counts_for_nothing() {
    let (url, seen) = app();
    let node = running();
    add_app(&node, &url);
    let missing = node.machine.home().join("missing.json");
    let before = remaining(&node);
    assert!(before.is_string(), "{before}");

    let run = node.machine.toon(&[
        "send",
        "g.toon.inbox",
        "--amount",
        "1",
        "--body",
        missing.to_str().unwrap(),
        "--yes",
        "--json",
    ]);

    let error = run.json()["error"].clone();
    assert_eq!(error["code"], "send_failed", "{}", run.stdout);
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("could not be read"),
        "{error}"
    );
    assert_eq!(run.exit_code, 1);
    assert!(seen.lock().unwrap().is_empty());
    assert_eq!(remaining(&node), before);
}

/// What is left of today's spending limit on `node`.
fn remaining(node: &Running) -> serde_json::Value {
    node.machine.toon(&["limit", "show", "--json"]).json()["limits"]["remaining_today"].clone()
}

/// The lower-cased head of each request an app saw.
fn heads(seen: &[Vec<u8>]) -> Vec<String> {
    seen.iter()
        .map(|request| {
            let text = String::from_utf8_lossy(request).to_ascii_lowercase();
            text.split("\r\n\r\n").next().unwrap().to_owned()
        })
        .collect()
}

#[test]
fn headers_given_reach_the_app_and_the_json_content_type_stays() {
    let (url, seen) = app();
    let node = running();
    add_app(&node, &url);

    let run = node.machine.toon(&[
        "send",
        "g.toon.inbox",
        "--amount",
        "0",
        "--header",
        "X-Test: a",
        "--header",
        "Authorization: Nostr abc",
        "--yes",
        "--json",
    ]);

    assert_eq!(run.exit_code, 0, "{}", run.stdout);
    let heads = heads(&seen.lock().unwrap());
    assert_eq!(heads.len(), 1, "{heads:?}");
    let test = heads[0].find("x-test: a\r\n");
    let authorization = heads[0].find("authorization: nostr abc\r\n");
    assert!(test.is_some() && authorization.is_some(), "{heads:?}");
    assert!(test < authorization, "in the order given: {heads:?}");
    assert_eq!(heads[0].matches("content-type:").count(), 1, "{heads:?}");
    assert!(
        heads[0].contains("content-type: application/json"),
        "{heads:?}"
    );
}

#[test]
fn a_content_type_header_replaces_the_default_and_a_binary_body_arrives_unchanged() {
    let (url, seen) = app();
    let node = running();
    add_app(&node, &url);
    let bytes: Vec<u8> = vec![0xff, 0xfe, 0x00, 0x80, b'\r', b'\n', 0xc3];
    let body = node.machine.home().join("object.bin");
    fs::write(&body, &bytes).unwrap();

    let run = node.machine.toon(&[
        "send",
        "g.toon.inbox",
        "--amount",
        "0",
        "--method",
        "PUT",
        "--header",
        "content-TYPE: application/octet-stream",
        "--body",
        body.to_str().unwrap(),
        "--yes",
        "--json",
    ]);

    assert_eq!(run.exit_code, 0, "{}", run.stdout);
    let seen = seen.lock().unwrap();
    let heads = heads(&seen);
    assert_eq!(heads[0].matches("content-type:").count(), 1, "{heads:?}");
    assert!(
        heads[0].contains("content-type: application/octet-stream"),
        "{heads:?}"
    );
    assert!(seen[0].ends_with(&bytes), "{:?}", seen[0]);
}

fn add_paid_app(node: &Running, url: &str, price: u64) {
    let run = node.machine.toon(&[
        "add",
        "inbox",
        "--to",
        "relay",
        "--url",
        url,
        "--address",
        "g.toon.inbox",
        "--price",
        &price.to_string(),
        "--yes",
        "--json",
    ]);
    assert_eq!(run.exit_code, 0, "{}", run.stdout);
}

fn set_limits(machine: &Machine, per_command: &str, per_day: &str) {
    let run = machine.toon_with(
        &[
            "limit",
            "set",
            "--max-per-command",
            per_command,
            "--max-per-day",
            per_day,
            "--json",
        ],
        |command| {
            command.env("TOON_PASSPHRASE", PASSPHRASE);
        },
    );
    assert_eq!(run.exit_code, 0, "{}", run.stdout);
}

/// `size` deterministic bytes with no runs to compress: every byte value appears.
fn large_body(size: usize) -> Vec<u8> {
    let mut body = Vec::with_capacity(size);
    let mut x: u64 = 0x9E3779B97F4A7C15;
    while body.len() < size {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        body.extend_from_slice(&x.to_le_bytes());
    }
    body.truncate(size);
    body
}

/// The body of a request the app saw, split from its head.
fn body_of(request: &[u8]) -> &[u8] {
    let at = request
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("head/body split");
    &request[at + 4..]
}

/// What a paid send spent of today's limit.
fn spent(node: &Running, before: &serde_json::Value) -> u64 {
    before.as_str().unwrap().parse::<u64>().unwrap()
        - remaining(node).as_str().unwrap().parse::<u64>().unwrap()
}

#[test]
fn a_body_just_under_the_limit_reaches_a_paid_app_byte_for_byte() {
    let (url, seen) = app();
    let node = running();
    add_paid_app(&node, &url, 1000);
    set_limits(&node.machine, "100000", "100000");
    let body = large_body(2040 * 1024);
    let path = node.machine.home().join("body.bin");
    fs::write(&path, &body).unwrap();
    let before = remaining(&node);

    let run = node.machine.toon(&[
        "send",
        "g.toon.inbox",
        "--amount",
        "1000",
        "--method",
        "PUT",
        "--header",
        "content-TYPE: application/octet-stream",
        "--body",
        path.to_str().unwrap(),
        "--yes",
        "--json",
    ]);

    let report = run.json();
    assert_eq!(report["outcome"], "fulfilled", "{report}");
    assert_eq!(report["response"]["status"], 201);
    assert_eq!(report["paid"], 1000, "{report}");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(body_of(&seen[0]), body.as_slice());
    assert_eq!(spent(&node, &before), 1000);
}

#[test]
fn a_body_over_the_limit_is_refused_and_counts_for_nothing() {
    let (url, seen) = app();
    let node = running();
    add_paid_app(&node, &url, 1000);
    set_limits(&node.machine, "100000", "100000");
    let body = large_body(3 * 1024 * 1024);
    let path = node.machine.home().join("body.bin");
    fs::write(&path, &body).unwrap();
    let before = remaining(&node);

    let run = node.machine.toon(&[
        "send",
        "g.toon.inbox",
        "--amount",
        "1000",
        "--method",
        "PUT",
        "--header",
        "content-TYPE: application/octet-stream",
        "--body",
        path.to_str().unwrap(),
        "--yes",
        "--json",
    ]);

    let error = run.json()["error"].clone();
    assert_eq!(error["code"], "send_failed", "{}", run.stdout);
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("413 Payload Too Large"),
        "{error}"
    );
    assert_eq!(run.exit_code, 1);
    assert!(seen.lock().unwrap().is_empty());
    // The write never reached the app, but the send was attempted and the connector's
    // refusal is not a failure certainly before paying, so the payer's rule keeps the
    // amount counted in full against the limit (see `payer`).
    assert_eq!(spent(&node, &before), 1000);
}

#[test]
fn probe_takes_headers_the_same_way() {
    let (url, seen) = app();
    let node = running();
    add_app(&node, &url);

    let run = node.machine.toon(&[
        "probe",
        "g.toon.inbox",
        "--header",
        "X-Probe: yes",
        "--json",
    ]);

    assert_eq!(run.exit_code, 0, "{}", run.stdout);
    let heads = heads(&seen.lock().unwrap());
    assert!(heads[0].contains("x-probe: yes"), "{heads:?}");
}

#[test]
fn a_malformed_header_is_a_usage_error_before_anything_is_sent_or_paid() {
    let (url, seen) = app();
    let node = running();
    add_app(&node, &url);
    let before = remaining(&node);

    for bad in ["no colon", ": value", "bad name: v", "X-Ok: line\nbreak"] {
        for command in ["send", "probe"] {
            let run = node.machine.toon(&[
                command,
                "g.toon.inbox",
                "--amount",
                "1",
                "--header",
                bad,
                "--yes",
                "--json",
            ]);
            let error = run.json()["error"].clone();
            assert_eq!(error["code"], "usage", "{bad}: {}", run.stdout);
            assert!(
                error["message"].as_str().unwrap().contains(bad),
                "{bad}: {error}"
            );
            assert_eq!(run.exit_code, 2, "{bad}");
        }
    }
    assert!(seen.lock().unwrap().is_empty());
    assert_eq!(remaining(&node), before);
}

#[test]
fn headers_reach_the_app_through_an_agent_key() {
    let (url, seen) = app();
    let node = running();
    add_app(&node, &url);
    let created = node.machine.toon_with(
        &["agent-key", "create", "--max-per-command", "5", "--json"],
        |command| {
            command.env("TOON_PASSPHRASE", PASSPHRASE);
        },
    );
    assert_eq!(created.exit_code, 0, "{}{}", created.stdout, created.stderr);
    let key = created.json()["key_file"].as_str().unwrap().to_owned();
    let nowhere = tempfile::tempdir().unwrap();
    let args = [
        "send",
        "g.toon.inbox",
        "--amount",
        "0",
        "--header",
        "X-Agent: a",
        "--header",
        "Content-Type: text/plain",
        "--yes",
        "--json",
    ];

    // The supervisor binds its order address a moment after the key is made.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let run = loop {
        let run = node.machine.toon_with(&args, |command| {
            command
                .env("HOME", nowhere.path())
                .env("TOON_AGENT_KEY", &key);
        });
        if run.exit_code != 1
            || !run.stdout.contains("did not answer")
            || std::time::Instant::now() > deadline
        {
            break run;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };

    assert_eq!(run.exit_code, 0, "{}{}", run.stdout, run.stderr);
    let heads = heads(&seen.lock().unwrap());
    assert_eq!(heads.len(), 1, "{heads:?}");
    assert!(heads[0].contains("x-agent: a\r\n"), "{heads:?}");
    assert_eq!(heads[0].matches("content-type:").count(), 1, "{heads:?}");
    assert!(heads[0].contains("content-type: text/plain"), "{heads:?}");
}

/// Each request an app saw, as text.
fn texts(seen: &[Vec<u8>]) -> Vec<String> {
    seen.iter()
        .map(|request| String::from_utf8_lossy(request).into_owned())
        .collect()
}

/// A host that accepts every connection and never answers on it. Returns its `/ilp` URL.
fn silent_connector() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("address");
    std::thread::spawn(move || {
        // Held, never read or written, so a request to it waits for an answer forever.
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            held.push(stream);
        }
    });
    format!("http://{address}/ilp")
}

/// How long a send to a silent `--seal-to` may take to fail: the 30 seconds an identity
/// is waited for, and room to start the command.
const IDENTITY_BOUND: std::time::Duration = std::time::Duration::from_secs(45);

/// Run `toon` with `args` in the background and return its one JSON document and exit code,
/// failing the test if it has not finished within `IDENTITY_BOUND`.
fn bounded(
    node: &Running,
    args: &[&str],
    configure: impl FnOnce(&mut std::process::Command),
) -> (serde_json::Value, i32) {
    let mut run = node.machine.start_with(args, configure);
    let line = run
        .try_line(IDENTITY_BOUND)
        .unwrap_or_else(|| panic!("toon was still waiting after {IDENTITY_BOUND:?}"));
    let report = serde_json::from_str(&line).expect("one JSON document");
    (report, run.exit_code())
}

#[test]
fn a_seal_to_host_that_never_answers_fails_in_time_and_counts_for_nothing() {
    let node = running();
    let silent = silent_connector();
    let relay = node.machine.relay_prefix();
    let before = remaining(&node);
    assert!(before.is_string(), "{before}");

    let (report, exit_code) = bounded(
        &node,
        &[
            "send",
            &relay,
            "--amount",
            "1",
            "--seal-to",
            &silent,
            "--yes",
            "--json",
        ],
        |_| {},
    );

    assert_eq!(report["error"]["code"], "send_failed", "{report}");
    assert_eq!(exit_code, 1);
    assert_eq!(remaining(&node), before);
    // The packets lock was given up: the next paying command goes through.
    let next = node
        .machine
        .toon(&["send", &relay, "--amount", "0", "--yes", "--json"]);
    assert_eq!(next.exit_code, 0, "{}{}", next.stdout, next.stderr);
}

#[test]
fn a_seal_to_host_that_never_answers_fails_in_time_through_an_agent_key() {
    let node = running();
    let silent = silent_connector();
    let relay = node.machine.relay_prefix();
    let created = node.machine.toon_with(
        &["agent-key", "create", "--max-per-command", "5", "--json"],
        |command| {
            command.env("TOON_PASSPHRASE", PASSPHRASE);
        },
    );
    assert_eq!(created.exit_code, 0, "{}{}", created.stdout, created.stderr);
    let key = created.json()["key_file"].as_str().unwrap().to_owned();
    let nowhere = tempfile::tempdir().unwrap();
    let as_agent = |command: &mut std::process::Command| {
        command
            .env("HOME", nowhere.path())
            .env("TOON_AGENT_KEY", &key);
    };
    // The supervisor binds its order address a moment after the key is made.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let run = node.machine.toon_with(
            &["send", &relay, "--amount", "0", "--yes", "--json"],
            as_agent,
        );
        if run.exit_code == 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{}{}",
            run.stdout,
            run.stderr
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let (report, exit_code) = bounded(
        &node,
        &[
            "send",
            &relay,
            "--amount",
            "1",
            "--seal-to",
            &silent,
            "--yes",
            "--json",
        ],
        as_agent,
    );

    assert_eq!(report["error"]["code"], "send_failed", "{report}");
    assert_eq!(exit_code, 1);
    let next = node.machine.toon_with(
        &["send", &relay, "--amount", "0", "--yes", "--json"],
        as_agent,
    );
    assert_eq!(next.exit_code, 0, "{}{}", next.stdout, next.stderr);
}
