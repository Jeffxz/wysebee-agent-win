//! Pairing by signing in (2026-12-09): the person signs in in their browser, and this PC is
//! paired at once — no code. A name that is an agent's already can be used (the person signed
//! out here and kept the agent in Wysebee) or taken over from the device that has it. Against
//! the fake cloud, its fake Auth0 and a fake browser.

mod common;

use std::collections::HashMap;
use std::time::Duration;

use agent_core::link::secret_hash;
use agent_core::signin::Account;
use agent_core::{Agent, Step};
use common::{fake, until, Bench, Does, Mode, ACCESS_TOKEN, AUTH_CODE, LINK_ID};
use serde_json::json;

fn query(url: &str) -> HashMap<String, String> {
    reqwest::Url::parse(url).unwrap().query_pairs().into_owned().collect()
}

#[tokio::test]
async fn signing_in_pairs_this_mac_at_once_as_a_new_agent() {
    let (fake, bench) = (fake().await, Bench::new());
    let agent = bench.agent(&fake);

    agent.sign_in("  PC helper ", false).await.unwrap();

    // The browser was sent to the provider's page, asking for the cloud's API, with PKCE and
    // the loopback redirect; the code came back there and was exchanged with its verifier.
    let opened = bench.opened();
    assert_eq!(opened.len(), 1);
    let q = query(&opened[0]);
    assert!(opened[0].starts_with(&format!("{}/auth/authorize?", fake.url)));
    assert_eq!((q["client_id"].as_str(), q["audience"].as_str(), q["scope"].as_str()), ("the-desktop-client", "https://app.example/api", "openid profile email"));
    assert!(q["redirect_uri"].starts_with("http://127.0.0.1:") && q["redirect_uri"].ends_with("/callback"));
    assert_eq!(q["code_challenge_method"], "S256");
    assert!(!q.contains_key("screen_hint") && !q.contains_key("prompt"));
    let form = fake.get(|c| c.token_forms[0].clone());
    assert_eq!((form["grant_type"].as_str(), form["code"].as_str(), form["client_id"].as_str()), ("authorization_code", AUTH_CODE, "the-desktop-client"));
    assert_eq!(form["redirect_uri"], q["redirect_uri"]);
    assert!(!form.contains_key("client_secret"), "a native app holds no secret");

    // The offer was asked for as the person, and the start carried it: paired, no code.
    assert_eq!(fake.get(|c| c.offer_bearers.clone()), vec![ACCESS_TOKEN.to_string()]);
    let secret = bench.secrets.peek().expect("the link's secret is kept");
    let start = fake.get(|c| c.starts[0].clone());
    assert_eq!((start["offer"].as_str(), start["name"].as_str(), start["kind"].as_str()), (Some("offer-1"), Some("PC helper"), Some("wysebee-windows")));
    assert_eq!(start["secret_hash"], json!(secret_hash(&secret)));

    let s = agent.status();
    assert_eq!((s.state, s.code.clone(), s.expires_in), ("paired", None, None));
    assert_eq!(s.agent.as_ref().map(|a| a.name.as_str()), Some("pc-helper"));
    assert_eq!(s.account, Some(Account { email: "alex@example.com".into(), name: "Alex".into() }));
    assert!(!s.signing_in && s.taken.is_none() && !s.code_only);
    assert_eq!(agent.step().await, Step::Paired { calls: 0 });

    // Who signed in is kept with the pairing; their tokens never are.
    let text = bench.state_text();
    assert!(text.contains("alex@example.com") && !text.contains(ACCESS_TOKEN) && !text.contains("offer-1"));
    assert_eq!(Agent::open(bench.options(Some(&fake.url), Bench::timing())).status().account, s.account);
    assert_eq!(agent.sign_in("Another", false).await.unwrap_err(), "This PC is already paired, or waiting for its code.");

    // Signing out forgets who it was, and the next sign-in asks for the person again.
    agent.unpair().await;
    assert!(agent.status().account.is_none() && agent.state().signed_out);
    fake.set(|c| c.mode = Mode::Pending);
    agent.sign_in("PC helper 2", true).await.unwrap();
    let q = query(&bench.opened()[1]);
    assert_eq!((q["prompt"].as_str(), q["screen_hint"].as_str()), ("login", "signup"));
    assert!(!agent.state().signed_out, "signed in again");
}

#[tokio::test]
async fn a_name_kept_in_wysebee_after_signing_out_is_used_again() {
    let (fake, bench) = (fake().await, Bench::new());
    let agent = bench.agent(&fake);
    let kept = json!({"name": "pc-helper", "label": "PC helper"});
    fake.set(|c| c.taken = Some((kept.clone(), true, false)));

    // The name is the agent's this PC had: said, with what may be done; nothing paired.
    agent.sign_in("PC helper", false).await.unwrap();
    let s = agent.status();
    assert_eq!(s.state, "unpaired");
    let taken = s.taken.clone().expect("the taken name is said");
    assert_eq!((taken.typed.as_str(), taken.taken.agent.label.as_str(), taken.taken.reconnect, taken.taken.replace), ("PC helper", "PC helper", true, false));
    assert_eq!(serde_json::to_value(&taken).unwrap(), json!({"typed": "PC helper", "agent": kept, "reconnect": true, "replace": false}));
    assert!(bench.secrets.peek().is_none() && agent.state().link.is_none());

    // The person uses it: a code started and claimed as them, with no second sign-in.
    agent.reconnect(false).await.unwrap();
    assert_eq!(bench.opened().len(), 1, "the sign-in's token is kept for the claim");
    let starts = fake.get(|c| c.starts.clone());
    assert!(starts[1].get("offer").is_none(), "a reconnect is confirmed with a code, as the person");
    let (bearer, body) = fake.get(|c| c.claims_made[0].clone());
    assert_eq!(bearer, ACCESS_TOKEN);
    assert_eq!(body, json!({"code": "ABCDEFGH", "name": "PC helper", "reconnect": true}));
    let s = agent.status();
    assert_eq!((s.state, s.taken.clone()), ("paired", None));
    assert_eq!(s.agent.map(|a| a.name), Some("pc-helper".into()));
    assert_eq!(s.account.map(|a| a.email), Some("alex@example.com".into()));
    assert_eq!(agent.step().await, Step::Paired { calls: 0 });
    assert!(bench.state_text().contains(LINK_ID));

    // Nothing to use once paired, or with no name taken.
    assert_eq!(agent.reconnect(false).await.unwrap_err(), "There is no agent to use: type a name and sign in.");
}

#[tokio::test]
async fn an_agent_another_device_has_is_taken_over_only_when_the_person_says_so() {
    let (fake, bench) = (fake().await, Bench::new());
    let agent = bench.agent(&fake);
    let other = json!({"name": "pc-helper", "label": "PC helper"});
    fake.set(|c| c.taken = Some((other.clone(), false, true)));

    agent.sign_in("PC helper", false).await.unwrap();
    let taken = agent.status().taken.unwrap().taken;
    assert_eq!((taken.reconnect, taken.replace), (false, true));

    // Without `replace` the cloud says it again; with it, that device is unpaired for this one.
    agent.reconnect(false).await.unwrap();
    assert_eq!(agent.status().state, "unpaired");
    assert!(agent.status().taken.is_some(), "still the person's choice");
    agent.reconnect(true).await.unwrap();
    let (_, body) = fake.get(|c| c.claims_made.last().cloned().unwrap());
    assert_eq!(body, json!({"code": "ABCDEFGH", "name": "PC helper", "reconnect": true, "replace": true}));
    assert_eq!(agent.status().state, "paired");
}

#[tokio::test]
async fn a_claim_the_cloud_refuses_says_why() {
    let (fake, bench) = (fake().await, Bench::new());
    let agent = bench.agent(&fake);
    fake.set(|c| c.taken = Some((json!({"name": "pc-helper"}), true, false)));
    agent.sign_in("PC helper", false).await.unwrap();
    assert_eq!(agent.status().taken.unwrap().taken.agent.label, "pc-helper", "no label: the name");

    // The token has run out: said, and the next try signs in again.
    fake.set(|c| c.claim_answer = Some((401, json!({"detail": "Sign in."}))));
    assert_eq!(agent.reconnect(false).await.unwrap_err(), "Your sign-in has run out. Sign in again.");
    fake.set(|c| c.claim_answer = Some((403, json!({}))));
    assert!(agent.reconnect(false).await.unwrap_err().contains("Sign in again"));
    assert_eq!(bench.opened().len(), 2, "signed in again for the second try");

    // Another refusal, in the cloud's words; an answer that names no agent.
    fake.set(|c| c.claim_answer = Some((429, json!({"detail": "Too many tries.", "code": "too_many_tries"}))));
    assert_eq!(agent.reconnect(false).await.unwrap_err(), "Too many tries.");
    fake.set(|c| c.claim_answer = Some((200, json!({"link": {}}))));
    assert_eq!(agent.reconnect(false).await.unwrap_err(), "Wysebee Cloud's answer could not be read.");

    // The code's start refused, or with no code in it.
    fake.set(|c| c.start_answer = Some((503, json!({"detail": "Busy.", "code": "busy"}))));
    assert_eq!(agent.reconnect(false).await.unwrap_err(), "Busy.");
    fake.set(|c| c.start_answer = Some((200, json!({"id": LINK_ID, "agent": {"name": "x"}}))));
    assert_eq!(agent.reconnect(false).await.unwrap_err(), "Wysebee Cloud's answer could not be read.");
    assert!(agent.state().link.is_none());

    // Typing another name instead: the choice goes.
    agent.cancel_pairing().await;
    assert!(agent.status().taken.is_none());
}

#[tokio::test]
async fn a_kept_offer_that_ran_out_is_asked_for_again() {
    let (fake, bench) = (fake().await, Bench::new());
    let agent = bench.agent(&fake);
    fake.set(|c| c.taken = Some((json!({"name": "pc-helper", "label": "PC helper"}), true, false)));
    agent.sign_in("PC helper", false).await.unwrap();

    // The kept offer is used by another start meanwhile: the cloud says it is gone, and the
    // app signs in for a new one, once.
    fake.set(|c| {
        c.taken = None;
        c.used_offers.push("offer-1".into());
    });
    agent.sign_in("Another helper", false).await.unwrap();
    assert_eq!(bench.opened().len(), 2);
    assert_eq!(agent.status().state, "paired");
}

#[tokio::test]
async fn an_offer_about_to_run_out_is_not_used() {
    let (fake, bench) = (fake().await, Bench::new());
    let agent = bench.agent(&fake);
    fake.set(|c| {
        c.offer_expires_in = 3;
        c.taken = Some((json!({"name": "pc-helper", "label": "PC helper"}), true, false));
    });
    agent.sign_in("PC helper", false).await.unwrap();
    agent.reconnect(false).await.unwrap();
    assert_eq!(bench.opened().len(), 2, "an offer with seconds left is not kept");
    assert_eq!(agent.status().state, "paired");
}

#[tokio::test]
async fn a_new_offer_the_cloud_does_not_know_is_said() {
    let (fake, bench) = (fake().await, Bench::new());
    let agent = bench.agent(&fake);
    fake.set(|c| c.offer_answer = Some((200, json!({"token": "offer-9", "expires_in": 0}))));
    assert_eq!(agent.sign_in("PC helper", false).await.unwrap_err(), "That sign-in has run out.");
    assert!(agent.state().link.is_none());
}

#[tokio::test]
async fn a_sign_in_that_does_not_finish_pairs_nothing() {
    let (fake, bench) = (fake().await, Bench::new());
    let agent = bench.agent(&fake);
    let fails = |a: &Agent| {
        let a = a.clone();
        async move { a.sign_in("PC helper", false).await.unwrap_err() }
    };

    bench.browser_does(Does::Deny);
    assert_eq!(fails(&agent).await, "Signing in was cancelled.");
    bench.browser_does(Does::WrongState);
    assert_eq!(fails(&agent).await, "Signing in did not work. Try again.");
    bench.browser_does(Does::Fails);
    assert_eq!(fails(&agent).await, "Your browser could not be opened: no browser");

    // The person closes the browser and cancels here.
    bench.browser_does(Does::Nothing);
    let waiting = tokio::spawn(fails(&agent));
    until("the browser is open", || agent.status().signing_in).await;
    agent.cancel_sign_in();
    assert_eq!(waiting.await.unwrap(), "Signing in was cancelled.");
    assert!(!agent.status().signing_in);

    // Or never comes back.
    let mut timing = Bench::timing();
    timing.sign_in = Duration::from_millis(50);
    let slow = Agent::open(bench.options(Some(&fake.url), timing));
    assert_eq!(fails(&slow).await, "Signing in took too long. Try again.");

    // The provider refuses the code.
    bench.browser_does(Does::SignIn);
    fake.set(|c| c.token_status = 400);
    assert_eq!(fails(&agent).await, "Signing in did not work. Try again.");
    fake.set(|c| c.token_status = 200);

    // The cloud refuses the offer, or answers one with no token.
    fake.set(|c| c.offer_answer = Some((401, json!({"detail": "Sign in."}))));
    assert_eq!(fails(&agent).await, "Your sign-in has run out. Sign in again.");
    fake.set(|c| c.offer_answer = Some((200, json!({"id": "o"}))));
    assert_eq!(fails(&agent).await, "Wysebee Cloud's answer could not be read.");
    fake.set(|c| c.offer_answer = None);

    // The start refused for a reason other than the name.
    fake.set(|c| c.start_answer = Some((429, json!({"detail": "Too many pairing attempts from here.", "code": "too_many_starts"}))));
    assert_eq!(fails(&agent).await, "Too many pairing attempts from here.");
    // Or an answer that is no pairing: an id with neither code nor agent; a code that is not one.
    fake.set(|c| c.start_answer = Some((200, json!({"id": LINK_ID}))));
    assert_eq!(fails(&agent).await, "Wysebee Cloud's answer could not be read.");
    fake.set(|c| c.start_answer = Some((200, json!({"id": LINK_ID, "code": "no spaces!"}))));
    assert_eq!(fails(&agent).await, "Wysebee Cloud's answer could not be read.");
    fake.set(|c| c.start_answer = Some((200, json!({"id": "a/b", "agent": {"name": "x"}}))));
    assert_eq!(fails(&agent).await, "Wysebee Cloud's answer could not be read.");

    assert!(agent.state().link.is_none() && bench.secrets.peek().is_none());
    assert!(agent.sign_in("", false).await.unwrap_err().starts_with("Type a name for the agent"));
}

#[tokio::test]
async fn the_provider_must_be_reachable_and_secure() {
    let (fake, bench) = (fake().await, Bench::new());
    let agent = bench.agent(&fake);
    let cant = "Wysebee's sign-in could not be reached. Check your connection, then try again.";

    fake.set(|c| c.discovery = Some(json!({"authorization_endpoint": "http://id.example/authorize", "token_endpoint": "http://id.example/token"})));
    assert_eq!(agent.sign_in("PC helper", false).await.unwrap_err(), cant);
    let url = fake.url.clone();
    fake.set(|c| c.web_config = Some(json!({"auth": {"issuer": format!("{url}/nowhere"), "desktop_client_id": "c"}})));
    assert_eq!(agent.sign_in("PC helper", false).await.unwrap_err(), cant);
    assert!(bench.opened().is_empty());

    // An authorize address that is no URL.
    fake.set(|c| {
        c.web_config = None;
        c.discovery = Some(json!({"authorization_endpoint": "https://id example/authorize", "token_endpoint": "https://id.example/token"}));
    });
    assert_eq!(agent.sign_in("PC helper", false).await.unwrap_err(), "The sign-in page's address could not be read.");

    // The cloud's web config cannot be had.
    let down = Agent::open(bench.options(Some("http://127.0.0.1:9"), Bench::timing()));
    assert_eq!(down.sign_in("PC helper", false).await.unwrap_err(), "Wysebee Cloud could not be reached.");
}

#[tokio::test]
async fn the_callback_port_must_be_free() {
    let (fake, bench) = (fake().await, Bench::new());
    let held = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = held.local_addr().unwrap().port();
    let mut options = bench.options(Some(&fake.url), Bench::timing());
    options.callback_ports = vec![port];
    let agent = Agent::open(options);
    let why = agent.sign_in("PC helper", false).await.unwrap_err();
    assert!(why.contains(&format!("ports {port}")) && why.contains("other programs"));
}

#[tokio::test]
async fn a_server_without_a_sign_in_the_app_can_do_pairs_with_a_code() {
    let (fake, bench) = (fake().await, Bench::new());
    let agent = bench.agent(&fake);
    fake.set(|c| c.web_config = Some(json!({"edition": "selfhost", "auth": {"mode": "token"}})));
    assert_eq!(agent.sign_in("PC helper", false).await.unwrap_err(), "This server's sign-in cannot be done from the app. Pair with a code instead.");
    // A cloud with the site's sign-in but no application for the desktop apps: a code too.
    let url = fake.url.clone();
    fake.set(|c| c.web_config = Some(json!({"edition": "cloud", "auth": {"mode": "oidc", "issuer": format!("{url}/auth"), "client_id": "the-site"}})));
    assert!(agent.sign_in("PC helper", false).await.unwrap_err().contains("Pair with a code"));
    assert!(agent.status().code_only && bench.opened().is_empty());
    agent.start_pairing("PC helper").await.unwrap();
    assert_eq!(agent.status().code.as_deref(), Some("ABCD-EFGH"));
}

#[tokio::test]
async fn an_open_self_hosted_server_offers_without_a_sign_in() {
    let (fake, bench) = (fake().await, Bench::new());
    let agent = bench.agent(&fake);
    fake.set(|c| c.web_config = Some(json!({"edition": "selfhost", "auth": {"mode": "none"}})));
    agent.sign_in("PC helper", false).await.unwrap();
    assert!(bench.opened().is_empty(), "no browser");
    assert_eq!(fake.get(|c| c.offer_bearers.clone()), vec![String::new()], "no token");
    let s = agent.status();
    assert_eq!((s.state, s.account), ("paired", Some(Account::default())));

    // A reconnect there claims without a token too.
    agent.unpair().await;
    fake.set(|c| {
        c.mode = Mode::Pending;
        c.taken = Some((json!({"name": "pc-helper", "label": "PC helper"}), true, false));
    });
    agent.sign_in("PC helper", false).await.unwrap();
    agent.reconnect(false).await.unwrap();
    assert_eq!(fake.get(|c| c.claims_made[0].0.clone()), "");
    assert_eq!(agent.status().state, "paired");
}
