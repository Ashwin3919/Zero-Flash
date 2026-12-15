//! Signing in to MCP servers that use OAuth, as the MCP authorization spec describes: `flash mcp login NAME`
//! finds where the server signs people in (its protected-resource metadata, then its authorization server's
//! metadata), registers flash there when it can (dynamic client registration), opens the browser with PKCE, and
//! takes the answer on a local port. The tokens are kept in ~/.flash/mcp-auth.json (readable only by you), one
//! entry per server URL, and renewed with the refresh token when they run out.
//!
//! A server that hands out client ids itself takes them in its entry in config.json:
//!   "linear": {"url": "https://mcp.linear.app/mcp", "oauth": {"client_id": "...", "client_secret": "...",
//!              "scope": "read write", "callback_port": 8765}}

use crate::config::{flash_home, read_object};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;

const WAIT: Duration = Duration::from_secs(300);

fn store_path() -> PathBuf {
    flash_home().join("mcp-auth.json")
}

fn load() -> Map<String, Value> {
    read_object(&store_path()).unwrap_or_default()
}

fn save(all: &Map<String, Value>) -> Result<()> {
    let path = store_path();
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension("json.tmp");
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut f = o.open(&tmp)?;
    f.write_all(serde_json::to_string_pretty(&Value::Object(all.clone()))?.as_bytes())?;
    drop(f);
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// One process at a time renews or saves sign-ins (a server may give out a new refresh token each time, and two
/// `flash mcp call`s running together would otherwise race for it).
fn locked<R>(f: impl FnOnce() -> Result<R>) -> Result<R> {
    let path = flash_home().join("mcp-auth.lock");
    let _ = std::fs::create_dir_all(flash_home());
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
    #[cfg(unix)]
    unsafe {
        use std::os::unix::io::AsRawFd;
        libc::flock(file.as_raw_fd(), libc::LOCK_EX);
    }
    let r = f();
    drop(file); // closing the file releases the lock
    r
}

fn json_of(r: ureq::Response) -> Result<Value> {
    Ok(serde_json::from_str(&r.into_string()?)?)
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new().timeout(Duration::from_secs(30)).try_proxy_from_env(true).build()
}

/// The saved sign-in for a server URL, if any.
pub fn saved(url: &str) -> Option<Value> {
    load().get(url).cloned()
}

/// How a server's sign-in stands, for `flash mcp list`.
pub fn status(url: &str) -> Option<&'static str> {
    let e = saved(url)?;
    let expired = e["expires_at"].as_u64().is_some_and(|t| t <= now());
    Some(if expired && e["refresh_token"].as_str().is_none() { "sign-in ran out" } else { "signed in" })
}

/// The access token to send to a server URL, renewed first when it has run out. None: not signed in.
pub fn bearer(url: &str) -> Result<Option<String>> {
    let Some(e) = saved(url) else { return Ok(None) };
    let fresh = e["expires_at"].as_u64().map(|t| t > now() + 60).unwrap_or(true);
    if fresh || e["refresh_token"].as_str().is_none() {
        return Ok(e["access_token"].as_str().map(String::from));
    }
    refresh(url).map(Some)
}

/// Renew a server's access token with its refresh token (the server refused the old one, or it ran out).
pub fn refresh(url: &str) -> Result<String> {
    let before = saved(url).and_then(|e| e["access_token"].as_str().map(String::from));
    locked(|| {
        let mut all = load();
        let e = all.get(url).cloned().ok_or_else(|| anyhow!("{}", needs_sign_in(url)))?;
        // another flash renewed it while this one waited for the lock
        if e["access_token"].as_str() != before.as_deref() && e["expires_at"].as_u64().map(|t| t > now() + 60).unwrap_or(true) {
            return Ok(e["access_token"].as_str().unwrap_or("").to_string());
        }
        let refresh_token = e["refresh_token"].as_str().ok_or_else(|| anyhow!("{}", ran_out(url)))?;
        let mut form = vec![("grant_type", "refresh_token"), ("refresh_token", refresh_token)];
        if let Some(r) = e["resource"].as_str() {
            form.push(("resource", r));
        }
        let got = token_request(&e, &mut form).map_err(|err| anyhow!("{} ({err})", ran_out(url)))?;
        let mut new = e.clone();
        keep_tokens(&mut new, &got);
        let token = new["access_token"].as_str().unwrap_or("").to_string();
        all.insert(url.to_string(), new);
        save(&all)?;
        Ok(token)
    })
}

/// Forget a server's sign-in. False: there was none.
pub fn forget(url: &str) -> Result<bool> {
    locked(|| {
        let mut all = load();
        let had = all.remove(url).is_some();
        if had {
            save(&all)?;
        }
        Ok(had)
    })
}

/// The server's name in config.json, for messages.
fn name_of(url: &str) -> String {
    super::servers().iter().find(|(_, s)| s["url"].as_str() == Some(url)).map(|(n, _)| n.clone()).unwrap_or_else(|| "NAME".into())
}

pub fn needs_sign_in(url: &str) -> String {
    let n = name_of(url);
    format!("the MCP server {n} needs you to sign in: run `flash mcp login {n}` (it opens the browser)")
}

fn ran_out(url: &str) -> String {
    let n = name_of(url);
    format!("the sign-in to the MCP server {n} ran out: run `flash mcp login {n}` again")
}

/// What to say when a server answers 401. `sent`: what flash had sent ("oauth", "token" or nothing).
pub fn refused(url: &str, sent: Option<&str>) -> String {
    match sent {
        Some("oauth") => ran_out(url),
        Some(_) => format!("the MCP server at {url} refused the token it was given (HTTP 401); check the server's token in config.json"),
        None => needs_sign_in(url),
    }
}

/// A token-endpoint request with the client's credentials added; the answer as JSON.
fn token_request<'a>(client: &'a Value, form: &mut Vec<(&'a str, &'a str)>) -> Result<Value> {
    let endpoint = client["token_endpoint"].as_str().ok_or_else(|| anyhow!("no token endpoint saved"))?;
    let id = client["client_id"].as_str().unwrap_or("");
    let secret = client["client_secret"].as_str();
    let basic = secret.is_some() && client["auth_method"].as_str() == Some("client_secret_basic");
    let mut req = agent().post(endpoint).set("Accept", "application/json");
    if basic {
        let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
        let pair = format!("{}:{}", enc(id), enc(secret.unwrap_or("")));
        req = req.set("Authorization", &format!("Basic {}", b64(pair.as_bytes(), false)));
    } else {
        form.push(("client_id", id));
        if let Some(s) = secret {
            form.push(("client_secret", s));
        }
    }
    match req.send_form(form) {
        Ok(r) => {
            let v = json_of(r)?;
            if v["access_token"].as_str().is_none() {
                bail!("the answer held no access token");
            }
            Ok(v)
        }
        Err(ureq::Error::Status(code, r)) => {
            let body = json_of(r).unwrap_or_default();
            let why = body["error_description"].as_str().or(body["error"].as_str()).unwrap_or("");
            bail!("HTTP {code}{}", if why.is_empty() { String::new() } else { format!(": {why}") })
        }
        Err(e) => bail!("could not reach {endpoint} ({e})"),
    }
}

fn keep_tokens(entry: &mut Value, got: &Value) {
    entry["access_token"] = got["access_token"].clone();
    if got["refresh_token"].is_string() {
        entry["refresh_token"] = got["refresh_token"].clone();
    }
    entry["expires_at"] = match got["expires_in"].as_u64() {
        Some(s) => json!(now() + s),
        None => Value::Null,
    };
    if got["scope"].is_string() {
        entry["scope"] = got["scope"].clone();
    }
}

// ---- finding the authorization server ----

/// `resource_metadata` and `scope` from a `WWW-Authenticate: Bearer ...` header.
pub(super) fn challenge(header: &str) -> (Option<String>, Option<String>) {
    let re = regex::Regex::new(r#"(\w+)\s*=\s*(?:"([^"]*)"|([^\s,]+))"#).unwrap();
    let (mut meta, mut scope) = (None, None);
    for c in re.captures_iter(header) {
        let v = c.get(2).or(c.get(3)).map(|m| m.as_str().to_string());
        match &c[1] {
            "resource_metadata" => meta = v,
            "scope" => scope = v,
            _ => {}
        }
    }
    (meta, scope)
}

/// Well-known addresses for `base` (an issuer or a server URL): the path goes after the well-known part, then
/// (for OpenID) after the path too, then at the root.
pub(super) fn well_known(base: &Url, names: &[&str]) -> Vec<String> {
    let origin = base.origin().ascii_serialization();
    let path = base.path().trim_end_matches('/');
    let mut out = vec![];
    for n in names {
        if !path.is_empty() {
            out.push(format!("{origin}/.well-known/{n}{path}"));
            if *n == "openid-configuration" {
                out.push(format!("{origin}{path}/.well-known/{n}"));
            }
        }
        out.push(format!("{origin}/.well-known/{n}"));
    }
    out.dedup();
    out
}

fn first_json(urls: &[String], need: &str) -> Option<Value> {
    urls.iter().find_map(|u| {
        let v = json_of(agent().get(u).set("Accept", "application/json").call().ok()?).ok()?;
        (!v[need].is_null()).then_some(v)
    })
}

struct Found {
    resource: String,
    server: Value,
    scope: Option<String>,
}

fn discover(url: &str) -> Result<Found> {
    let base = Url::parse(url).map_err(|e| anyhow!("{url} is not a URL ({e})"))?;
    // ask without a token: the refusal says where the metadata is
    let probe = agent().post(url).set("Content-Type", "application/json").set("Accept", "application/json, text/event-stream")
        .send_string(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": super::PROTOCOL,
            "capabilities": {}, "clientInfo": {"name": "flash", "version": env!("CARGO_PKG_VERSION")}}}).to_string());
    let (meta_url, scope) = match &probe {
        Err(ureq::Error::Status(401, r)) => challenge(r.header("WWW-Authenticate").unwrap_or("")),
        _ => (None, None),
    };
    let mut tries: Vec<String> = meta_url.into_iter().collect();
    tries.extend(well_known(&base, &["oauth-protected-resource"]));
    let resource_meta = first_json(&tries, "authorization_servers");
    let issuer = resource_meta.as_ref().and_then(|m| m["authorization_servers"][0].as_str().map(String::from))
        .unwrap_or_else(|| base.origin().ascii_serialization());
    let issuer_url = Url::parse(&issuer).map_err(|e| anyhow!("the authorization server {issuer} is not a URL ({e})"))?;
    let server = first_json(&well_known(&issuer_url, &["oauth-authorization-server", "openid-configuration"]), "authorization_endpoint")
        .unwrap_or_else(|| {
            // servers from before metadata was required: the default paths at the origin
            let o = issuer_url.origin().ascii_serialization();
            json!({"authorization_endpoint": format!("{o}/authorize"), "token_endpoint": format!("{o}/token"), "registration_endpoint": format!("{o}/register")})
        });
    if let Some(m) = server["code_challenge_methods_supported"].as_array() {
        if !m.iter().any(|x| x == "S256") {
            bail!("the server's sign-in does not support PKCE (S256), which flash needs");
        }
    }
    let scope = scope.or_else(|| {
        let s: Vec<&str> = resource_meta.as_ref()?["scopes_supported"].as_array()?.iter().filter_map(|x| x.as_str()).collect();
        (!s.is_empty()).then(|| s.join(" "))
    });
    let resource = resource_meta.as_ref().and_then(|m| m["resource"].as_str().map(String::from)).unwrap_or_else(|| url.to_string());
    Ok(Found { resource, server, scope })
}

/// The client id (and secret) to sign in with: the one in config.json, else one the server registers now.
fn client(spec: &Value, server: &Value, redirect: &str) -> Result<(String, Option<String>, Option<String>)> {
    if let Some(id) = spec["oauth"]["client_id"].as_str() {
        let secret = spec["oauth"]["client_secret"].as_str().map(String::from);
        let methods = server["token_endpoint_auth_methods_supported"].as_array();
        let basic = secret.is_some() && methods.is_some_and(|m| !m.iter().any(|x| x == "client_secret_post"));
        return Ok((id.to_string(), secret, basic.then(|| "client_secret_basic".to_string())));
    }
    let Some(reg) = server["registration_endpoint"].as_str() else {
        bail!("the server does not let flash register itself; put a client id from its owner in config.json \
(mcp_servers.NAME.oauth.client_id) and sign in again");
    };
    let body = json!({"client_name": "flash", "redirect_uris": [redirect], "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"], "token_endpoint_auth_method": "none"});
    let got: Value = match agent().post(reg).set("Content-Type", "application/json").send_string(&body.to_string()) {
        Ok(r) => json_of(r)?,
        Err(ureq::Error::Status(code, r)) => bail!("the server refused to register flash (HTTP {code}: {})",
            r.into_string().unwrap_or_default().chars().take(300).collect::<String>()),
        Err(e) => bail!("could not reach {reg} ({e})"),
    };
    let id = got["client_id"].as_str().ok_or_else(|| anyhow!("the server registered flash but gave no client id"))?;
    Ok((id.to_string(), got["client_secret"].as_str().map(String::from), got["token_endpoint_auth_method"].as_str().map(String::from)))
}

// ---- signing in ----

/// `flash mcp login NAME`: sign in with the browser and save the tokens.
pub fn login(name: &str, spec: &Value) -> Result<()> {
    let url = spec["url"].as_str().ok_or_else(|| anyhow!("{name} is started with a command, not reached by URL: it needs no sign-in"))?;
    let port = spec["oauth"]["callback_port"].as_u64().unwrap_or(0);
    let listen = tiny_http::Server::http(format!("127.0.0.1:{port}")).map_err(|e| anyhow!("could not listen on port {port} for the sign-in ({e})"))?;
    let port = listen.server_addr().to_ip().map(|a| a.port()).ok_or_else(|| anyhow!("no local port for the sign-in"))?;
    let redirect = format!("http://127.0.0.1:{port}/callback");

    let found = discover(url)?;
    let (client_id, secret, method) = client(spec, &found.server, &redirect)?;
    let verifier = b64(&random(32), true);
    let state = b64(&random(16), true);
    let mut auth = Url::parse(found.server["authorization_endpoint"].as_str().unwrap_or(""))
        .map_err(|e| anyhow!("the server's sign-in address is not a URL ({e})"))?;
    {
        let mut q = auth.query_pairs_mut();
        q.append_pair("response_type", "code").append_pair("client_id", &client_id).append_pair("redirect_uri", &redirect)
            .append_pair("code_challenge", &challenge_of(&verifier)).append_pair("code_challenge_method", "S256")
            .append_pair("state", &state).append_pair("resource", &found.resource);
        if let Some(s) = spec["oauth"]["scope"].as_str().map(String::from).or(found.scope.clone()) {
            q.append_pair("scope", &s);
        }
    }
    println!("Opening the browser to sign in to {name}. If it does not open, go to:\n  {auth}");
    open_browser(auth.as_str());

    let code = wait_for_code(&listen, &state)?;
    let entry = json!({"token_endpoint": found.server["token_endpoint"], "client_id": client_id, "client_secret": secret,
        "auth_method": method, "resource": found.resource});
    let mut form = vec![("grant_type", "authorization_code"), ("code", code.as_str()), ("redirect_uri", redirect.as_str()),
        ("code_verifier", verifier.as_str()), ("resource", found.resource.as_str())];
    let got = token_request(&entry, &mut form).map_err(|e| anyhow!("the server did not give a token for the sign-in ({e})"))?;
    let mut entry = entry;
    keep_tokens(&mut entry, &got);
    locked(|| {
        let mut all = load();
        all.insert(url.to_string(), entry);
        save(&all)
    })?;
    println!("Signed in to {name}.");
    Ok(())
}

/// The code the browser brings back to the local port, after checking it answers this sign-in.
fn wait_for_code(listen: &tiny_http::Server, state: &str) -> Result<String> {
    let page = |text: &str| {
        let html = format!("<!DOCTYPE html><meta charset=utf-8><title>flash</title><body style=\"font:16px system-ui;margin:3em\"><p>{text}</p>");
        tiny_http::Response::from_string(html).with_header("Content-Type: text/html; charset=utf-8".parse::<tiny_http::Header>().unwrap())
    };
    let until = std::time::Instant::now() + WAIT;
    loop {
        let left = until.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            bail!("no answer from the browser in {} minutes; run the sign-in again", WAIT.as_secs() / 60);
        }
        let Some(req) = listen.recv_timeout(left)? else { continue };
        let u = Url::parse(&format!("http://127.0.0.1{}", req.url()))?;
        if u.path() != "/callback" {
            let _ = req.respond(tiny_http::Response::empty(404));
            continue;
        }
        let q: std::collections::HashMap<String, String> = u.query_pairs().into_owned().collect();
        if q.get("state").map(|s| s.as_str()) != Some(state) {
            let _ = req.respond(page("This answer is not for the sign-in flash is waiting for."));
            continue;
        }
        if let Some(err) = q.get("error") {
            let why = q.get("error_description").cloned().unwrap_or_else(|| err.clone());
            let _ = req.respond(page("The sign-in did not go through. You can close this tab."));
            bail!("the sign-in did not go through: {why}");
        }
        let Some(code) = q.get("code") else {
            let _ = req.respond(page("The answer held no code."));
            bail!("the browser's answer held no code");
        };
        let _ = req.respond(page("Signed in. You can close this tab and go back to flash."));
        return Ok(code.clone());
    }
}

/// $BROWSER when set, else the system's opener.
fn open_browser(url: &str) {
    let (cmd, mut args): (String, Vec<String>) = match std::env::var("BROWSER").ok().filter(|b| !b.trim().is_empty()) {
        Some(b) => {
            let mut w = b.split_whitespace().map(String::from);
            (w.next().unwrap_or_default(), w.collect())
        }
        None if cfg!(target_os = "macos") => ("open".into(), vec![]),
        None if cfg!(windows) => ("cmd".into(), vec!["/C".into(), "start".into(), String::new()]),
        None => ("xdg-open".into(), vec![]),
    };
    args.push(url.to_string());
    let _ = std::process::Command::new(cmd).args(args).stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
}

// ---- small helpers ----

pub(super) fn challenge_of(verifier: &str) -> String {
    use sha2::Digest;
    b64(&sha2::Sha256::digest(verifier.as_bytes()), true)
}

fn random(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    if std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut buf)).is_ok() {
        return buf;
    }
    // no /dev/urandom: hash the clock, the process and a counter
    use sha2::Digest;
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut out = vec![];
    while out.len() < n {
        let seed = format!("{:?}{}{}", SystemTime::now(), std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        out.extend(sha2::Sha256::digest(seed.as_bytes()));
    }
    out.truncate(n);
    out
}

/// Base64: the URL-safe alphabet without padding, or the standard one with it.
pub(super) fn b64(bytes: &[u8], url_safe: bool) -> String {
    let abc: &[u8; 64] = if url_safe {
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"
    } else {
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
    };
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(abc[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
        if !url_safe {
            out.push_str(&"=".repeat(3 - chunk.len()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_and_base64() {
        // RFC 7636, appendix B
        assert_eq!(challenge_of("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        assert_eq!(b64(b"any carnal pleas", false), "YW55IGNhcm5hbCBwbGVhcw==");
        assert_eq!(b64(b"any carnal pleasu", false), "YW55IGNhcm5hbCBwbGVhc3U=");
        assert_eq!(b64(&[0xfb, 0xff], true), "-_8");
        assert_eq!(random(32).len(), 32);
        assert_ne!(random(16), random(16));
    }

    #[test]
    fn reads_the_servers_refusal() {
        let h = r#"Bearer realm="OAuth", resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource/mcp", scope="read write""#;
        assert_eq!(challenge(h), (Some("https://mcp.example.com/.well-known/oauth-protected-resource/mcp".into()), Some("read write".into())));
        assert_eq!(challenge("Bearer error=invalid_token"), (None, None));
    }

    #[test]
    fn well_known_addresses() {
        let u = Url::parse("https://mcp.example.com/v1/mcp").unwrap();
        assert_eq!(well_known(&u, &["oauth-protected-resource"]), vec![
            "https://mcp.example.com/.well-known/oauth-protected-resource/v1/mcp",
            "https://mcp.example.com/.well-known/oauth-protected-resource",
        ]);
        let issuer = Url::parse("https://auth.example.com/tenant1").unwrap();
        assert_eq!(well_known(&issuer, &["oauth-authorization-server", "openid-configuration"]), vec![
            "https://auth.example.com/.well-known/oauth-authorization-server/tenant1",
            "https://auth.example.com/.well-known/oauth-authorization-server",
            "https://auth.example.com/.well-known/openid-configuration/tenant1",
            "https://auth.example.com/tenant1/.well-known/openid-configuration",
            "https://auth.example.com/.well-known/openid-configuration",
        ]);
        let root = Url::parse("https://auth.example.com").unwrap();
        assert_eq!(well_known(&root, &["oauth-authorization-server"]), vec!["https://auth.example.com/.well-known/oauth-authorization-server"]);
    }
}
