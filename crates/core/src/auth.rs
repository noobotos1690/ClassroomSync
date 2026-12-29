//! Google sign-in: installed-app loopback flow with PKCE, token refresh, token storage.
//!
//! The refresh token lives in the OS keyring (Windows Credential Manager), with a file fallback.
//! On first run it is imported from the Python app's `token-v2.json`, which stays untouched,
//! so neither app needs a new sign-in.

use crate::google::{net, off_thread, retry};
use crate::paths::config_dir;
use crate::{Error, Result, Stop, trace};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Digest;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const SCOPES: [&str; 7] = [
    "https://www.googleapis.com/auth/classroom.courses.readonly",
    "https://www.googleapis.com/auth/classroom.coursework.me.readonly",
    "https://www.googleapis.com/auth/classroom.courseworkmaterials.readonly",
    "https://www.googleapis.com/auth/classroom.announcements.readonly",
    "https://www.googleapis.com/auth/drive.readonly",
    // e-mail is needed to tell the browser which Google account to use (authuser=)
    "openid",
    "https://www.googleapis.com/auth/userinfo.email",
];
const PYTHON_TOKEN: &str = "token-v2.json";
const FALLBACK_TOKEN: &str = "token-rs.json";
const KEYRING_SERVICE: &str = "ClassroomSync";
const KEYRING_USER: &str = "google-oauth";
/// How long a sign-in waits for the user.
pub const SIGN_IN_WAIT: Duration = Duration::from_secs(180);
pub const BLOCKED: &str = "Google blocked this account for this app (school admin setting).\n\n\
                           Ask your school's IT to allow the app, or sign in with another account.";

/// Google's words for "the Workspace admin doesn't allow this app or account".
pub fn is_blocked(text: &str) -> bool {
    let low = text.to_lowercase();
    ["admin_policy_enforced", "org_internal", "access_not_configured_for_domain", "classroomdisabled"].iter().any(|k| low.contains(k))
}

/// The OAuth client from credentials.json (`"installed"` = a Desktop-app client).
#[derive(Deserialize, Clone, Debug)]
pub struct Client {
    pub client_id: String,
    pub client_secret: String,
    #[serde(default = "default_auth_uri")]
    pub auth_uri: String,
    #[serde(default = "default_token_uri")]
    pub token_uri: String,
}

fn default_auth_uri() -> String {
    "https://accounts.google.com/o/oauth2/auth".into()
}
fn default_token_uri() -> String {
    "https://oauth2.googleapis.com/token".into()
}

impl Client {
    pub fn from_json(text: &str) -> Result<Client> {
        let v: Value = serde_json::from_str(text).map_err(|e| Error::Setup(format!("credentials.json: {e}")))?;
        let inst = v.get("installed").ok_or_else(|| {
            Error::Setup(
                "This isn't a “Desktop app” OAuth client. Create one with Application type = Desktop app.".into(),
            )
        })?;
        serde_json::from_value(inst.clone()).map_err(|e| Error::Setup(format!("credentials.json: {e}")))
    }
}

/// What is kept between runs (the same fields as google-auth's authorized-user JSON).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Stored {
    pub refresh_token: String,
    pub client_id: String,
    pub client_secret: String,
    #[serde(default = "default_token_uri")]
    pub token_uri: String,
}

/// Where the refresh token is kept. Tests use `file_only`, so they never touch the real keyring.
#[derive(Clone, Debug)]
pub struct TokenStore {
    pub keyring: bool,
}

impl Default for TokenStore {
    fn default() -> Self {
        TokenStore { keyring: cfg!(any(windows, target_os = "macos")) }
    }
}

impl TokenStore {
    pub fn file_only() -> Self {
        TokenStore { keyring: false }
    }

    fn file() -> PathBuf {
        config_dir().join(FALLBACK_TOKEN)
    }

    /// Keyring, then the fallback file, then a one-time import of the Python token.
    pub fn load(&self) -> Option<Stored> {
        if self.keyring
            && let Some(s) = keyring_get().and_then(|t| serde_json::from_str(&t).ok()) {
                return Some(s);
            }
        if let Some(s) = std::fs::read(Self::file()).ok().and_then(|b| serde_json::from_slice(&b).ok()) {
            return Some(s);
        }
        let s: Stored = std::fs::read(config_dir().join(PYTHON_TOKEN)).ok().and_then(|b| serde_json::from_slice(&b).ok())?;
        let _ = self.save(&s); // imported; token-v2.json stays for the Python app
        Some(s)
    }

    pub fn save(&self, s: &Stored) -> Result<()> {
        let text = serde_json::to_string(s).expect("serializable");
        if self.keyring && keyring_set(&text) {
            trace("Sign-in saved in Windows Credential Manager (google-oauth.ClassroomSync)");
            let _ = std::fs::remove_file(Self::file());
            return Ok(());
        }
        let tmp = Self::file().with_extension("tmp");
        std::fs::write(&tmp, text)?;
        restrict(&tmp);
        std::fs::rename(&tmp, Self::file())?;
        trace(&format!("Sign-in saved in {}", Self::file().display()));
        Ok(())
    }

    /// Sign out: forget every copy, the Python one included (else it would be imported again).
    pub fn clear(&self) {
        if self.keyring {
            keyring_delete();
        }
        let _ = std::fs::remove_file(Self::file());
        let _ = std::fs::remove_file(config_dir().join(PYTHON_TOKEN));
    }
}

#[cfg(unix)]
fn restrict(p: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600));
}
#[cfg(not(unix))]
fn restrict(_: &std::path::Path) {}

#[cfg(any(windows, target_os = "macos"))]
fn keyring_entry() -> Option<keyring::Entry> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER).ok()
}
#[cfg(any(windows, target_os = "macos"))]
fn keyring_get() -> Option<String> {
    keyring_entry()?.get_password().ok()
}
#[cfg(any(windows, target_os = "macos"))]
fn keyring_set(text: &str) -> bool {
    keyring_entry().is_some_and(|e| e.set_password(text).is_ok())
}
#[cfg(any(windows, target_os = "macos"))]
fn keyring_delete() {
    if let Some(e) = keyring_entry() {
        let _ = e.delete_credential();
    }
}
// shortcut: no Secret Service on Linux yet (needs libdbus to build), the file fallback is used; add
// keyring's sync-secret-service feature when the app ships on Linux.
#[cfg(not(any(windows, target_os = "macos")))]
fn keyring_get() -> Option<String> {
    let _ = (KEYRING_SERVICE, KEYRING_USER);
    None
}
#[cfg(not(any(windows, target_os = "macos")))]
fn keyring_set(_: &str) -> bool {
    false
}
#[cfg(not(any(windows, target_os = "macos")))]
fn keyring_delete() {}

/// A signed-in session: hands out access tokens, refreshing them when they expire.
pub struct Session {
    stored: Option<Stored>,
    access: Mutex<Option<(String, Instant)>>,
    agent: ureq::Agent,
    /// Ends any request made with this session.
    pub(crate) stop: Stop,
}

#[derive(Deserialize)]
struct TokenAnswer {
    access_token: String,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    refresh_token: Option<String>,
    // `scope` is ignored on purpose: Google answers classroom.coursework.me.readonly under its
    // legacy alias classroom.student-submissions.me.readonly; a mismatch must never fail sign-in.
}

impl Session {
    /// A fixed access token that never expires (tests, fake servers).
    pub fn with_access_token(token: &str, agent: ureq::Agent) -> Self {
        Session { stored: None, access: Mutex::new(Some((token.into(), Instant::now() + Duration::from_secs(1 << 30)))), agent, stop: Stop::new() }
    }

    /// Requests made with this session end when `stop` is set.
    pub fn stop(mut self, stop: &Stop) -> Self {
        self.stop = stop.clone();
        self
    }

    pub fn agent(&self) -> &ureq::Agent {
        &self.agent
    }

    /// A valid access token; `force` refreshes even if the current one looks valid (after a 401).
    pub fn bearer(&self, force: bool) -> Result<String> {
        let mut a = self.access.lock().expect("token lock");
        if let Some((t, exp)) = a.as_ref()
            && !force && Instant::now() + Duration::from_secs(60) < *exp {
                return Ok(t.clone());
            }
        let Some(stored) = &self.stored else {
            return a.as_ref().map(|(t, _)| t.clone()).ok_or_else(|| Error::Setup("Not signed in.".into()));
        };
        let (token, exp) = refresh(stored, &self.agent, &self.stop)?;
        *a = Some((token.clone(), exp));
        Ok(token)
    }
}

/// POST to the token endpoint → (status, body). The body holds tokens: never log it.
fn post_form(agent: &ureq::Agent, stop: &Stop, uri: &str, fields: &[(&'static str, &str)]) -> Result<(u16, String)> {
    let fields: Vec<(&str, String)> = fields.iter().map(|(k, v)| (*k, v.to_string())).collect();
    let (agent, uri, grant) = (agent.clone(), uri.to_string(), fields[0].1.clone());
    let r = off_thread(stop, move || {
        let mut resp = agent.post(&uri).send_form(fields.iter().map(|(k, v)| (*k, v.as_str()))).map_err(net)?;
        Ok((resp.status().as_u16(), resp.body_mut().read_to_string().map_err(net)?))
    });
    match &r {
        Ok((status, _)) => trace(&format!("Token request ({grant}) -> HTTP {status}")),
        Err(e) => trace(&format!("Token request ({grant}) -> {}: {e}", e.kind())),
    }
    r
}

fn token_answer(body: &str) -> Result<TokenAnswer> {
    // no details: serde's message can quote the body
    serde_json::from_str(body).map_err(|_| Error::Net("Google's sign-in server sent an unreadable answer".into()))
}

/// Refresh-token grant. Err(Setup) when Google refuses the refresh token (expired, revoked).
fn refresh(s: &Stored, agent: &ureq::Agent, stop: &Stop) -> Result<(String, Instant)> {
    let (status, body) = post_form(agent, stop, &s.token_uri, &[
        ("grant_type", "refresh_token"),
        ("refresh_token", &s.refresh_token),
        ("client_id", &s.client_id),
        ("client_secret", &s.client_secret),
    ])?;
    if status >= 500 {
        return Err(Error::Net(format!("Google's sign-in server has a problem (HTTP {status})")));
    }
    if status >= 400 {
        let why = if is_blocked(&body) { BLOCKED } else { "Google refused the saved sign-in." };
        return Err(Error::Setup(format!("{why}\n\nDetails: HTTP {status} {}", body.trim())));
    }
    let t = token_answer(&body)?;
    Ok((t.access_token, Instant::now() + Duration::from_secs(t.expires_in.unwrap_or(3600))))
}

/// Load the saved sign-in (refreshing it); if there is none or Google refuses it, sign in
/// interactively (`interactive`) or fail with "Not signed in.".
pub fn get_credentials(interactive: bool, store: &TokenStore, agent: ureq::Agent, stop: &Stop) -> Result<Session> {
    let session = |stored, access, agent| Session { stored: Some(stored), access: Mutex::new(Some(access)), agent, stop: stop.clone() };
    if let Some(stored) = store.load() {
        match retry(stop, || refresh(&stored, &agent, stop)) {
            Ok(access) => return Ok(session(stored, access, agent)),
            // refused: sign in again, unless the admin blocks the app (Google would only say so again)
            Err(Error::Setup(m)) if !m.starts_with(BLOCKED) => {}
            Err(e) => return Err(e), // no network: keep the sign-in
        }
    }
    if !interactive {
        return Err(Error::Setup("Not signed in.".into()));
    }
    let path = crate::paths::client_secrets_path()
        .ok_or_else(|| Error::Setup("No Google OAuth client (credentials.json) configured.".into()))?;
    let client = Client::from_json(&std::fs::read_to_string(&path)?)?;
    let (stored, access) = sign_in(&client, &agent, stop, SIGN_IN_WAIT, open_browser)?;
    store.save(&stored)?;
    Ok(session(stored, access, agent))
}

pub fn sign_out(store: &TokenStore) {
    store.clear();
}

fn random_urlsafe(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    getrandom::fill(&mut b).expect("OS random numbers");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

/// Opens `url` in the system browser.
pub fn open_browser(url: &str) {
    #[cfg(windows)]
    let cmd = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).spawn();
    #[cfg(target_os = "macos")]
    let cmd = std::process::Command::new("open").arg(url).spawn();
    #[cfg(not(any(windows, target_os = "macos")))]
    let cmd = std::process::Command::new("xdg-open").arg(url).spawn();
    let _ = cmd;
}

/// Installed-app flow: loopback server on 127.0.0.1:<random>, PKCE (S256), consent screen in the
/// system browser (`open`), then the code exchange. Waits up to `wait` for the user, or until Stop.
pub fn sign_in(client: &Client, agent: &ureq::Agent, stop: &Stop, wait: Duration, open: impl Fn(&str))
               -> Result<(Stored, (String, Instant))> {
    let server = tiny_http::Server::http("127.0.0.1:0").map_err(|e| Error::Net(format!("can't listen on 127.0.0.1: {e}")))?;
    let port = server.server_addr().to_ip().map(|a| a.port()).unwrap_or(0);
    let redirect = format!("http://127.0.0.1:{port}/");
    let verifier = random_urlsafe(48);
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(verifier.as_bytes()));
    let state = random_urlsafe(18);
    let q = crate::naming::quote_all;
    let url = format!(
        "{}?response_type=code&client_id={}&redirect_uri={}&scope={}&state={}&code_challenge={}\
         &code_challenge_method=S256&access_type=offline&prompt=consent",
        client.auth_uri,
        q(&client.client_id),
        q(&redirect),
        q(&SCOPES.join(" ")),
        state,
        challenge
    );
    trace(&format!("Sign-in: listening on 127.0.0.1:{port}, opening the system browser"));
    open(&url);

    let deadline = Instant::now() + wait;
    let code = loop {
        stop.check()?; // returning closes the server
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            trace("Sign-in: timed out");
            // Google's "Access blocked" page never comes back here, so it ends as a timeout too
            return Err(Error::Setup(format!(
                "Sign-in timed out.\n\nPress Refresh to try again, and finish in the browser within {} minutes.\n\n\
                 If Google showed \"Access blocked\" or \"admin_policy_enforced\": Google blocked this account for this app \
                 (school admin setting).",
                SIGN_IN_WAIT.as_secs() / 60
            )));
        }
        let req = server.recv_timeout(left.min(Duration::from_millis(200))).map_err(|e| Error::Net(e.to_string()))?;
        let Some(req) = req else { continue };
        let params = query_params(req.url());
        let get = |k: &str| params.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        if get("state").as_deref() != Some(state.as_str()) {
            let _ = req.respond(tiny_http::Response::empty(404)); // favicon, stray requests
            continue;
        }
        if let Some(err) = get("error") {
            let _ = req.respond(tiny_http::Response::from_string(format!("Sign-in failed: {err}")));
            trace(&format!("Sign-in: Google answered {err}"));
            return Err(Error::Setup(if err == "access_denied" {
                "Google didn't give access (access_denied).\n\nEither Cancel was pressed on Google's page, or Google blocked this \
                 account for this app (school admin setting)."
                    .into()
            } else if is_blocked(&err) {
                format!("{BLOCKED}\n\nDetails: {err}")
            } else {
                format!("Google sign-in did not complete.\n\nDetails: {err}")
            }));
        }
        if let Some(code) = get("code") {
            let page = "Signed in! You can close this tab and go back to Classroom Sync.";
            let _ = req.respond(tiny_http::Response::from_string(page));
            break code;
        }
    };
    drop(server);
    trace("Sign-in: Google sent the code");
    exchange(client, agent, stop, &code, &redirect, &verifier)
}

/// Authorization-code grant (with the PKCE verifier).
fn exchange(client: &Client, agent: &ureq::Agent, stop: &Stop, code: &str, redirect: &str, verifier: &str)
            -> Result<(Stored, (String, Instant))> {
    let (status, body) = retry(stop, || {
        post_form(agent, stop, &client.token_uri, &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("client_id", &client.client_id),
            ("client_secret", &client.client_secret),
            ("redirect_uri", redirect),
            ("code_verifier", verifier),
        ])
    })?;
    if status >= 400 {
        let why = if is_blocked(&body) { BLOCKED } else { "Google sign-in did not complete." };
        return Err(Error::Setup(format!("{why}\n\nDetails: HTTP {status} {}", body.trim())));
    }
    let t = token_answer(&body)?;
    let refresh_token = t.refresh_token.ok_or_else(|| Error::Setup("Google sent no refresh token. Try signing in again.".into()))?;
    let stored = Stored {
        refresh_token,
        client_id: client.client_id.clone(),
        client_secret: client.client_secret.clone(),
        token_uri: client.token_uri.clone(),
    };
    Ok((stored, (t.access_token, Instant::now() + Duration::from_secs(t.expires_in.unwrap_or(3600)))))
}

fn query_params(url: &str) -> Vec<(String, String)> {
    let q = url.split_once('?').map_or("", |(_, q)| q);
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            let dec = |s: &str| crate::naming::unquote(&s.replace('+', " "));
            (dec(k), dec(v))
        })
        .collect()
}
