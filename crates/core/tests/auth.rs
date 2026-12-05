//! Sign-in, the token store and .env loading, against a fake token endpoint and a temp %APPDATA%.

use base64::Engine;
use classroom_core::auth::{self, Client, TokenStore};
use classroom_core::{google, paths};
use sha2::Digest;
use std::sync::Mutex;

static LOCK: Mutex<()> = Mutex::new(()); // %APPDATA% is process-wide

fn temp_appdata() -> std::path::PathBuf {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).unwrap();
    let d = std::env::temp_dir().join(format!("cs-auth-test-{}", u64::from_le_bytes(b)));
    // SAFETY: tests hold LOCK
    unsafe {
        std::env::set_var("APPDATA", &d);
        std::env::set_var("XDG_CONFIG_HOME", &d);
    }
    paths::config_dir()
}

fn param(url: &str, k: &str) -> String {
    let q = url.split_once('?').unwrap().1;
    let v = q.split('&').find_map(|p| p.strip_prefix(&format!("{k}="))).unwrap();
    classroom_core::naming::unquote(v)
}

#[test]
fn python_token_is_imported_once_and_sign_out_forgets_every_copy() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = temp_appdata();
    let py = r#"{"token": "old-access", "refresh_token": "r1", "client_id": "id", "client_secret": "s",
                 "token_uri": "https://oauth2.googleapis.com/token", "scopes": ["x"], "expiry": "2026-01-01T00:00:00Z"}"#;
    std::fs::write(dir.join("token-v2.json"), py).unwrap();
    let store = TokenStore::file_only();
    assert_eq!(store.load().unwrap().refresh_token, "r1");
    assert!(dir.join("token-rs.json").exists() && dir.join("token-v2.json").exists()); // Python's copy untouched
    assert_eq!(std::fs::read_to_string(dir.join("token-v2.json")).unwrap(), py);
    auth::sign_out(&store);
    assert!(store.load().is_none());
    assert!(!dir.join("token-rs.json").exists() && !dir.join("token-v2.json").exists());
}

#[test]
fn loopback_sign_in_with_pkce_tolerates_the_legacy_scope_alias() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    temp_appdata();
    let token = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let token_uri = format!("http://127.0.0.1:{}/token", token.server_addr().to_ip().unwrap().port());
    let form = std::thread::spawn(move || {
        let mut req = token.recv().unwrap();
        let mut body = String::new();
        req.as_reader().read_to_string(&mut body).unwrap();
        // Google answers with an alias of one scope; google-auth used to reject that
        let answer = r#"{"access_token": "a1", "refresh_token": "r2", "expires_in": 3599, "token_type": "Bearer",
            "scope": "https://www.googleapis.com/auth/classroom.courses.readonly https://www.googleapis.com/auth/userinfo.email openid"}"#;
        req.respond(tiny_http::Response::from_string(answer)).unwrap();
        body
    });
    let client = Client::from_json(&format!(
        r#"{{"installed": {{"client_id": "cid.apps.googleusercontent.com", "client_secret": "sec",
             "auth_uri": "https://accounts.google.com/o/oauth2/auth", "token_uri": "{token_uri}"}}}}"#
    ))
    .unwrap();
    let challenge = Mutex::new(String::new());
    let (stored, (access, _)) = auth::sign_in(&client, &google::agent(), |url| {
        assert!(url.starts_with("https://accounts.google.com/o/oauth2/auth?"));
        assert_eq!(param(url, "scope"), auth::SCOPES.join(" "));
        assert_eq!((param(url, "access_type"), param(url, "code_challenge_method")), ("offline".into(), "S256".into()));
        *challenge.lock().unwrap() = param(url, "code_challenge");
        let back = format!("{}?state={}&code=4%2Fabc&scope=x", param(url, "redirect_uri"), param(url, "state"));
        assert!(back.starts_with("http://127.0.0.1:"));
        std::thread::spawn(move || {
            let _ = google::agent().get(&back.replace("state=", "state=wrong")).call(); // ignored
            let mut r = google::agent().get(&back).call().unwrap();
            assert!(r.body_mut().read_to_string().unwrap().starts_with("Signed in!"));
        });
    })
    .unwrap();
    assert_eq!((stored.refresh_token.as_str(), access.as_str(), stored.token_uri.as_str()), ("r2", "a1", token_uri.as_str()));
    let body = form.join().unwrap();
    let field = |k: &str| param(&format!("?{body}"), k);
    assert_eq!((field("grant_type"), field("code")), ("authorization_code".into(), "4/abc".into()));
    let digest = sha2::Sha256::digest(field("code_verifier").as_bytes());
    assert_eq!(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest), *challenge.lock().unwrap());
}

#[test]
fn not_a_desktop_client() {
    let e = Client::from_json(r#"{"web": {"client_id": "x"}}"#).unwrap_err();
    assert!(e.is_setup() && e.to_string().contains("Desktop app"), "{e}");
}

#[test]
fn dotenv_never_overrides_the_real_environment() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = temp_appdata();
    std::fs::write(dir.join(".env"), "CLASSROOM_SYNC_T1=from-file\nCLASSROOM_SYNC_T2=from-file\n").unwrap();
    // SAFETY: tests hold LOCK
    unsafe { std::env::set_var("CLASSROOM_SYNC_T2", "real") };
    paths::load_dotenv();
    assert_eq!(std::env::var("CLASSROOM_SYNC_T1").unwrap(), "from-file");
    assert_eq!(std::env::var("CLASSROOM_SYNC_T2").unwrap(), "real");
    assert_eq!(paths::env_number("CLASSROOM_SYNC_T1", 7.0), 7.0);
}
