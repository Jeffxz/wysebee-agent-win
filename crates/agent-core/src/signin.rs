//! Signing in to Wysebee from the app, so pairing needs no code (2026-12-09, the browser
//! extension's sign-in, brought to the PC).
//!
//! The flow, which [`crate::agent::Agent::sign_in`] drives:
//!
//! ```text
//! GET  <cloud>/api/v1/web/config                  which sign-in the cloud has (mode_of)
//! GET  <issuer>.well-known/openid-configuration   where to sign in (endpoints_of)
//! the person's browser: authorize_url             they sign in, or sign up
//! http://127.0.0.1:4782x/callback                 the code comes back (wait_for_code)
//! POST <token endpoint> (code + PKCE)             the person's tokens
//! POST <cloud>/api/v1/agent-links/offers (Bearer) a pairing offered to this PC
//! POST <cloud>/api/v1/agent-links/start (offer)   paired at once, as a new agent
//! ```
//!
//! The app signs in as the desktop apps' own Auth0 Native application, which the cloud names
//! in its web config (`auth.desktop_client_id`; none: pair with a code): authorization code +
//! PKCE (RFC 8252, a native app's loopback redirect), **no client secret** (one in an
//! installed app is no secret), asking for the cloud's API as `audience`. Nothing of the
//! application is in this code. The redirect is [`REDIRECT_PATH`] on 127.0.0.1 at the first
//! free one of [`CALLBACK_PORTS`], which the application allows; the app listens there only
//! while the person signs in, and takes one answer whose `state` is the one it sent. **The access
//! token is kept in memory only**, until the pairing is made or the offer runs out, and never
//! written anywhere; the pairing's own secret is what the app talks to the cloud with.
//!
//! A self-hosted server with no sign-in (`none`) offers without a token. A server whose
//! sign-in the app cannot do pairs with a code typed in Wysebee, as before.

use std::time::Duration;

use base64::Engine;
use rand::RngCore;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::cloud;

/// The ports the provider may send the person back to, on 127.0.0.1, tried in this order: the
/// Auth0 application allows these three addresses (`http://127.0.0.1:<port>/callback`).
pub const CALLBACK_PORTS: [u16; 3] = [47820, 47821, 47822];
pub const REDIRECT_PATH: &str = "/callback";
/// What the app asks for: who the person is, and the cloud's API. Nothing offline.
pub const SCOPE: &str = "openid profile email";
pub const WEB_CONFIG: &str = "/api/v1/web/config";

/// How a cloud is signed in to, from its web config.
#[derive(Debug, Clone, PartialEq)]
pub enum Mode {
    /// An OpenID provider (Auth0), as the desktop apps' own application (`client_id`).
    Oidc { issuer: String, client_id: String, audience: String, connection: String },
    /// A self-hosted server with no sign-in: anyone here is its owner.
    Open,
    /// None the app can do: pair with a code typed in Wysebee.
    Code,
}

/// The mode a web config (`GET /api/v1/web/config`) says. Signing in needs the desktop apps'
/// application (`desktop_client_id`): the site's own (`client_id`) does not allow their
/// redirect.
pub fn mode_of(config: &Value) -> Mode {
    let auth = &config["auth"];
    let text = |key: &str| auth[key].as_str().unwrap_or("").trim().to_string();
    let (issuer, client_id) = (text("issuer"), text("desktop_client_id"));
    if !issuer.is_empty() && !client_id.is_empty() {
        let issuer = if issuer.ends_with('/') { issuer } else { format!("{issuer}/") };
        return Mode::Oidc { issuer, client_id, audience: text("audience"), connection: text("connection") };
    }
    if config["edition"] == "selfhost" && auth["mode"] == "none" {
        return Mode::Open;
    }
    Mode::Code
}

/// The provider's authorize and token endpoints, from its discovery document; none when it
/// has none, or one that is neither https nor on this computer.
pub fn endpoints_of(discovery: &Value) -> Option<(String, String)> {
    let authorize = discovery["authorization_endpoint"].as_str()?;
    let token = discovery["token_endpoint"].as_str()?;
    (cloud::secure(authorize) && cloud::secure(token)).then(|| (authorize.to_string(), token.to_string()))
}

fn base64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// A random URL-safe string of `bytes` random bytes.
pub fn random_string(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    base64url(&buf)
}

/// A PKCE pair: the verifier kept here, and its S256 challenge sent to the provider.
#[derive(Debug, Clone)]
pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

impl Pkce {
    pub fn new() -> Pkce {
        Pkce::of(random_string(32))
    }

    pub fn of(verifier: String) -> Pkce {
        let challenge = base64url(&Sha256::digest(verifier.as_bytes()));
        Pkce { verifier, challenge }
    }
}

impl Default for Pkce {
    fn default() -> Self {
        Pkce::new()
    }
}

/// What the authorize URL asks for.
pub struct Authorize<'a> {
    pub client_id: &'a str,
    pub redirect_uri: &'a str,
    pub audience: &'a str,
    pub connection: &'a str,
    pub challenge: &'a str,
    pub state: &'a str,
    /// Auth0's sign-up form (`screen_hint=signup`) rather than its sign-in.
    pub sign_up: bool,
    /// Ask for the person again (`prompt=login`), after signing out, so another account can
    /// be chosen.
    pub fresh: bool,
}

/// The provider's sign-in page, for the person's browser.
pub fn authorize_url(endpoint: &str, a: &Authorize) -> Result<String, String> {
    let mut url = Url::parse(endpoint).map_err(|_| "The sign-in page's address could not be read.".to_string())?;
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("response_type", "code")
            .append_pair("client_id", a.client_id)
            .append_pair("redirect_uri", a.redirect_uri)
            .append_pair("scope", SCOPE)
            .append_pair("state", a.state)
            .append_pair("code_challenge", a.challenge)
            .append_pair("code_challenge_method", "S256");
        if !a.audience.is_empty() {
            q.append_pair("audience", a.audience);
        }
        if !a.connection.is_empty() {
            q.append_pair("connection", a.connection);
        }
        if a.sign_up {
            q.append_pair("screen_hint", "signup");
        }
        if a.fresh {
            q.append_pair("prompt", "login");
        }
    }
    Ok(url.into())
}

/// Why no code came back.
#[derive(Debug, Clone, PartialEq)]
pub enum NoCode {
    /// The person said no on the provider's page.
    Cancelled,
    /// Not our answer (another `state`), or one that could not be read.
    Failed,
}

/// The code the provider sent back in `target` (`/callback?code=…&state=…`), or why there is
/// none.
pub fn code_of(target: &str, state: &str) -> Result<String, NoCode> {
    let url = Url::parse(&format!("http://127.0.0.1{target}")).map_err(|_| NoCode::Failed)?;
    let get = |key: &str| url.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v.into_owned());
    if let Some(error) = get("error") {
        return Err(if error == "access_denied" { NoCode::Cancelled } else { NoCode::Failed });
    }
    match (get("state"), get("code")) {
        (Some(s), Some(code)) if s == state && !code.is_empty() => Ok(code),
        _ => Err(NoCode::Failed),
    }
}

/// Who signed in, for the window to show.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Account {
    pub email: String,
    pub name: String,
}

/// Who signed in, from the ID token's claims. Read, not verified: it is only shown here, and
/// the cloud checks the access token itself.
pub fn account_of(id_token: &str) -> Account {
    let claims = id_token
        .split('.')
        .nth(1)
        .and_then(|part| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(part.trim_end_matches('=')).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .unwrap_or(Value::Null);
    let email = claims["email"].as_str().unwrap_or("").to_string();
    let name = claims["name"].as_str().filter(|n| *n != email).unwrap_or("").to_string();
    Account { email, name }
}

/// The redirect URI for a listener on `port`.
pub fn redirect_uri(port: u16) -> String {
    format!("http://127.0.0.1:{port}{REDIRECT_PATH}")
}

/// Listen for the provider's answer: 127.0.0.1 only, at the first of `ports` that is free
/// (0: any, for the tests). A sentence naming them when other programs have them all.
pub async fn listen(ports: &[u16]) -> Result<(TcpListener, u16), String> {
    for &port in ports {
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)).await {
            let port = listener.local_addr().map_err(|e| e.to_string())?.port();
            return Ok((listener, port));
        }
    }
    let named: Vec<String> = ports.iter().map(u16::to_string).collect();
    Err(format!("Signing in needs one of the ports {} on this PC, and other programs are using them. Quit one of them, then try again.", named.join(", ")))
}

const DONE_PAGE: &str = "<!doctype html><meta charset=utf-8><title>Wysebee Agent</title><body style=\"font-family:system-ui;padding:48px;text-align:center\"><h1>You're signed in</h1><p>You can close this tab and go back to Wysebee Agent.</p>";
const FAILED_PAGE: &str = "<!doctype html><meta charset=utf-8><title>Wysebee Agent</title><body style=\"font-family:system-ui;padding:48px;text-align:center\"><h1>Not signed in</h1><p>Go back to Wysebee Agent and try again.</p>";

/// The request line's target of an HTTP request read from `stream`; none when it is not one.
async fn target_of(stream: &mut tokio::net::TcpStream) -> Option<String> {
    let mut buf = vec![0u8; 8192];
    let mut read = 0;
    while read < buf.len() {
        let n = stream.read(&mut buf[read..]).await.ok()?;
        if n == 0 {
            break;
        }
        read += n;
        if buf[..read].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf[..read]);
    let mut words = head.lines().next()?.split(' ');
    match (words.next(), words.next()) {
        (Some("GET"), Some(target)) => Some(target.to_string()),
        _ => None,
    }
}

async fn answer(stream: &mut tokio::net::TcpStream, status: &str, page: &str) {
    let reply = format!("HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{page}", page.len());
    let _ = stream.write_all(reply.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Wait at most `limit` for the provider to send the person back to [`REDIRECT_PATH`] with
/// `state`: its code. Anything else asked of the listener (a browser's `/favicon.ico`) is a
/// 404 and the wait goes on; an answer with another `state` is not ours, and is refused.
pub async fn wait_for_code(listener: TcpListener, state: &str, limit: Duration) -> Result<String, Waited> {
    let wait = async {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else { continue };
            let Some(target) = target_of(&mut stream).await else { continue };
            if target.split('?').next() != Some(REDIRECT_PATH) {
                answer(&mut stream, "404 Not Found", "").await;
                continue;
            }
            match code_of(&target, state) {
                Ok(code) => {
                    answer(&mut stream, "200 OK", DONE_PAGE).await;
                    return Ok(code);
                }
                Err(why) => {
                    answer(&mut stream, "200 OK", FAILED_PAGE).await;
                    return Err(Waited::No(why));
                }
            }
        }
    };
    tokio::time::timeout(limit, wait).await.unwrap_or(Err(Waited::TimedOut))
}

/// How a wait for the code ended without one.
#[derive(Debug, Clone, PartialEq)]
pub enum Waited {
    No(NoCode),
    TimedOut,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_web_config_says_how_to_sign_in() {
        let auth0 = json!({"edition": "cloud", "auth": {"mode": "oidc", "issuer": "https://auth.wysebee.com", "client_id": "web", "audience": "https://app.wysebee.com/api", "connection": null, "desktop_client_id": "abc"}});
        assert_eq!(
            mode_of(&auth0),
            Mode::Oidc { issuer: "https://auth.wysebee.com/".into(), client_id: "abc".into(), audience: "https://app.wysebee.com/api".into(), connection: "".into() }
        );
        // The site's own application is not the desktop apps': without theirs, a code.
        assert_eq!(mode_of(&json!({"auth": {"issuer": "https://id.example/", "client_id": "web", "desktop_client_id": null}})), Mode::Code);
        assert_eq!(mode_of(&json!({"auth": {"issuer": "https://id.example/", "desktop_client_id": "  "}})), Mode::Code);
        let slash = json!({"auth": {"issuer": "https://id.example/", "desktop_client_id": "c", "connection": "email"}});
        assert_eq!(mode_of(&slash), Mode::Oidc { issuer: "https://id.example/".into(), client_id: "c".into(), audience: "".into(), connection: "email".into() });
        assert_eq!(mode_of(&json!({"edition": "selfhost", "auth": {"mode": "none", "issuer": null}})), Mode::Open);
        assert_eq!(mode_of(&json!({"edition": "selfhost", "auth": {"mode": "token"}})), Mode::Code);
        assert_eq!(mode_of(&json!({"edition": "cloud", "auth": {"mode": "none"}})), Mode::Code, "only a self-hosted server is open");
        assert_eq!(mode_of(&json!("nonsense")), Mode::Code);
    }

    #[test]
    fn endpoints_are_https_or_on_this_computer() {
        let ok = json!({"authorization_endpoint": "https://id.example/authorize", "token_endpoint": "https://id.example/oauth/token"});
        assert_eq!(endpoints_of(&ok), Some(("https://id.example/authorize".into(), "https://id.example/oauth/token".into())));
        assert_eq!(endpoints_of(&json!({"authorization_endpoint": "http://127.0.0.1:9/a", "token_endpoint": "http://127.0.0.1:9/t"})).map(|e| e.0), Some("http://127.0.0.1:9/a".into()));
        assert_eq!(endpoints_of(&json!({"authorization_endpoint": "http://id.example/a", "token_endpoint": "https://id.example/t"})), None);
        assert_eq!(endpoints_of(&json!({"authorization_endpoint": "https://id.example/a"})), None);
        assert_eq!(endpoints_of(&json!({})), None);
    }

    #[test]
    fn pkce_is_the_s256_of_its_verifier() {
        // RFC 7636, appendix B.
        let p = Pkce::of("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".into());
        assert_eq!(p.challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        let (a, b) = (Pkce::default(), Pkce::new());
        assert_ne!(a.verifier, b.verifier);
        assert_eq!(a.verifier.len(), 43);
        assert_eq!(random_string(16).len(), 22);
    }

    #[test]
    fn the_authorize_url_asks_for_what_the_cloud_needs() {
        let a = Authorize { client_id: "abc", redirect_uri: "http://127.0.0.1:47823/callback", audience: "https://app.wysebee.com/api", connection: "", challenge: "ch", state: "st", sign_up: false, fresh: false };
        let url = Url::parse(&authorize_url("https://auth.wysebee.com/authorize", &a).unwrap()).unwrap();
        let q: Vec<(String, String)> = url.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
        let get = |k: &str| q.iter().find(|(key, _)| key == k).map(|(_, v)| v.as_str());
        assert_eq!((url.host_str(), url.path()), (Some("auth.wysebee.com"), "/authorize"));
        assert_eq!(get("response_type"), Some("code"));
        assert_eq!(get("redirect_uri"), Some("http://127.0.0.1:47823/callback"));
        assert_eq!(get("scope"), Some(SCOPE));
        assert_eq!((get("state"), get("code_challenge"), get("code_challenge_method")), (Some("st"), Some("ch"), Some("S256")));
        assert_eq!(get("audience"), Some("https://app.wysebee.com/api"));
        assert_eq!((get("connection"), get("screen_hint"), get("prompt")), (None, None, None));

        let b = Authorize { audience: "", connection: "email", sign_up: true, fresh: true, ..a };
        let url = authorize_url("https://auth.wysebee.com/authorize", &b).unwrap();
        assert!(url.contains("connection=email") && url.contains("screen_hint=signup") && url.contains("prompt=login") && !url.contains("audience"));
        assert!(authorize_url("not a url", &b).is_err());
    }

    #[test]
    fn only_our_answer_carries_a_code() {
        assert_eq!(code_of("/callback?code=xyz&state=st", "st"), Ok("xyz".into()));
        assert_eq!(code_of("/callback?code=xyz&state=other", "st"), Err(NoCode::Failed));
        assert_eq!(code_of("/callback?state=st", "st"), Err(NoCode::Failed));
        assert_eq!(code_of("/callback?code=&state=st", "st"), Err(NoCode::Failed));
        assert_eq!(code_of("/callback?error=access_denied&state=st", "st"), Err(NoCode::Cancelled));
        assert_eq!(code_of("/callback?error=server_error", "st"), Err(NoCode::Failed));
        assert_eq!(code_of("//[bad", "st"), Err(NoCode::Failed));
    }

    #[test]
    fn the_account_is_read_from_the_id_token() {
        let token = |claims: Value| format!("h.{}.s", base64url(claims.to_string().as_bytes()));
        assert_eq!(account_of(&token(json!({"email": "a@example.com", "name": "Alex"}))), Account { email: "a@example.com".into(), name: "Alex".into() });
        assert_eq!(account_of(&token(json!({"email": "a@example.com", "name": "a@example.com"}))).name, "", "a name that is the email says nothing more");
        assert_eq!(account_of("nonsense"), Account::default());
        assert_eq!(account_of("h.!!!.s"), Account::default());
        assert_eq!(redirect_uri(47823), "http://127.0.0.1:47823/callback");
    }

    async fn get(port: u16, raw: &str) -> String {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(raw.as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    }

    #[tokio::test]
    async fn the_listener_takes_one_answer_and_ignores_the_rest() {
        let (listener, port) = listen(&[0]).await.unwrap();
        let waiting = tokio::spawn(async move { wait_for_code(listener, "st", Duration::from_secs(5)).await });
        // A connection that says nothing, one that is not HTTP, and the browser's icon.
        drop(tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap());
        assert_eq!(get(port, "POST /callback HTTP/1.1\r\n\r\n").await, "");
        assert!(get(port, "GET /favicon.ico HTTP/1.1\r\nHost: x\r\n\r\n").await.starts_with("HTTP/1.1 404"));
        let page = get(port, "GET /callback?code=xyz&state=st HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").await;
        assert!(page.starts_with("HTTP/1.1 200") && page.contains("signed in"));
        assert_eq!(waiting.await.unwrap(), Ok("xyz".into()));
    }

    #[tokio::test]
    async fn an_answer_that_is_not_ours_or_none_ends_the_wait() {
        let (listener, port) = listen(&[0]).await.unwrap();
        let waiting = tokio::spawn(async move { wait_for_code(listener, "st", Duration::from_secs(5)).await });
        let page = get(port, "GET /callback?error=access_denied&state=st HTTP/1.1\r\n\r\n").await;
        assert!(page.contains("Not signed in"));
        assert_eq!(waiting.await.unwrap(), Err(Waited::No(NoCode::Cancelled)));

        let (listener, _) = listen(&[0]).await.unwrap();
        assert_eq!(wait_for_code(listener, "st", Duration::from_millis(20)).await, Err(Waited::TimedOut));

        // Ports other programs hold: the next one is taken; none free is said.
        let (held, port) = listen(&[0]).await.unwrap();
        let (other, second) = listen(&[0]).await.unwrap();
        let (next, at) = listen(&[port, 0]).await.unwrap();
        assert!(at != port && at != second);
        let why = listen(&[port, second]).await.unwrap_err();
        assert!(why.contains(&format!("ports {port}, {second}")), "{why}");
        drop((held, other, next));
    }

    #[tokio::test]
    async fn a_request_too_long_to_be_one_is_not_one() {
        let (listener, port) = listen(&[0]).await.unwrap();
        let waiting = tokio::spawn(async move { wait_for_code(listener, "st", Duration::from_secs(5)).await });
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(&vec![b'a'; 9000]).await.unwrap();
        drop(s);
        let page = get(port, "GET /callback?code=c&state=st HTTP/1.1\r\n\r\n").await;
        assert!(page.contains("signed in"));
        assert_eq!(waiting.await.unwrap(), Ok("c".into()));
    }
}
