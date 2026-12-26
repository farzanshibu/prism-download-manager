//! One password for the whole server. Who has it can do what Prism can: write files, download.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Redirect, Response};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::{Failure, Server, Shared};

const COOKIE: &str = "prism_session";
/// Over HTTPS. A name of its own: a page opened over HTTP can't replace a secure cookie, so with
/// one name nobody could sign in there any more.
const SECURE_COOKIE: &str = "prism_session_https";
const SESSION: Duration = Duration::from_secs(30 * 24 * 3600);
/// What a wrong password costs, for everyone who is trying: guessing is one after another.
const PENALTY: Duration = Duration::from_secs(1);

pub struct Auth {
    password: [u8; 32],
    sessions: Mutex<HashMap<String, Instant>>,
    guesses: tokio::sync::Semaphore,
    turn: tokio::sync::Mutex<()>,
}

fn random() -> anyhow::Result<String> {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    Ok(hex::encode(bytes))
}

fn digest(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

/// `PRISM_PASSWORD`, the file `PRISM_PASSWORD_FILE` names (a Docker secret), or one made up at
/// the first start.
fn password(data_dir: &Path) -> anyhow::Result<String> {
    if let Ok(p) = std::env::var("PRISM_PASSWORD")
        && !p.is_empty()
    {
        return Ok(p);
    }
    let given = std::env::var_os("PRISM_PASSWORD_FILE").map(std::path::PathBuf::from);
    let own = data_dir.join("server-password");
    let file = given.clone().unwrap_or_else(|| own.clone());
    if given.is_some() || own.exists() {
        let text = std::fs::read_to_string(&file)
            .with_context(|| format!("cannot read the password from {}", file.display()))?;
        let text = text.trim().to_string();
        anyhow::ensure!(!text.is_empty(), "{} is empty", file.display());
        return Ok(text);
    }
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let made = random()?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&own)?
        .write_all(made.as_bytes())?;
    tracing::warn!(
        "no PRISM_PASSWORD set, so this one was made up (kept in {}): {made}",
        own.display()
    );
    Ok(made)
}

impl Auth {
    pub fn from_env(data_dir: &Path) -> anyhow::Result<Self> {
        Ok(Self::new(&password(data_dir)?))
    }

    fn new(password: &str) -> Self {
        Self {
            password: digest(password),
            sessions: Mutex::default(),
            guesses: tokio::sync::Semaphore::new(20),
            turn: tokio::sync::Mutex::default(),
        }
    }

    async fn check(&self, password: &str) -> Result<(), Failure> {
        let Ok(_place) = self.guesses.try_acquire() else {
            return Err(Failure(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many attempts. Try again in a moment.".into(),
            ));
        };
        let _turn = self.turn.lock().await;
        if digest(password).ct_eq(&self.password).into() {
            return Ok(());
        }
        tokio::time::sleep(PENALTY).await;
        Err(Failure(StatusCode::UNAUTHORIZED, "Wrong password".into()))
    }

    fn open_session(&self) -> anyhow::Result<String> {
        let token = random()?;
        let mut sessions = self.sessions.lock().expect("sessions");
        sessions.retain(|_, since| since.elapsed() < SESSION);
        sessions.insert(token.clone(), Instant::now());
        Ok(token)
    }

    fn has_session(&self, headers: &HeaderMap) -> bool {
        cookie(headers).is_some_and(|token| {
            let sessions = self.sessions.lock().expect("sessions");
            sessions.get(token).is_some_and(|s| s.elapsed() < SESSION)
        })
    }
}

fn is_https(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"https"))
}

fn cookie(headers: &HeaderMap) -> Option<&str> {
    let name = if is_https(headers) {
        SECURE_COOKIE
    } else {
        COOKIE
    };
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(name)?.strip_prefix('='))
}

fn set_cookie(headers: &HeaderMap, token: &str, age: u64) -> String {
    let (name, secure) = if is_https(headers) {
        (SECURE_COOKIE, "; Secure")
    } else {
        (COOKIE, "")
    };
    format!("{name}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={age}{secure}")
}

#[derive(serde::Deserialize)]
pub struct Login {
    password: String,
}

pub async fn login(
    State(s): Shared,
    headers: HeaderMap,
    axum::Json(login): axum::Json<Login>,
) -> Result<Response, Failure> {
    s.auth.check(&login.password).await?;
    let token = s.auth.open_session().map_err(Failure::bad)?;
    let cookie = set_cookie(&headers, &token, SESSION.as_secs());
    Ok(([(header::SET_COOKIE, cookie)], StatusCode::NO_CONTENT).into_response())
}

pub async fn logout(State(s): Shared, headers: HeaderMap) -> Response {
    if let Some(token) = cookie(&headers) {
        s.auth.sessions.lock().expect("sessions").remove(token);
    }
    (
        [(header::SET_COOKIE, set_cookie(&headers, "", 0))],
        Redirect::to("/"),
    )
        .into_response()
}

/// Lets in who is signed in, and scripts that send the password (`Authorization: Bearer …`).
pub async fn guard(State(s): State<Arc<Server>>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    if let Some(password) = bearer {
        return match s.auth.check(password).await {
            Ok(()) => next.run(req).await,
            Err(e) => e.into_response(),
        };
    }
    if s.auth.has_session(headers) {
        // Another site can make the browser send a request, but not with a header of its own.
        let changes = !matches!(*req.method(), Method::GET | Method::HEAD);
        if changes && !headers.contains_key("x-prism") {
            return Failure(StatusCode::FORBIDDEN, "X-Prism header missing".into()).into_response();
        }
        return next.run(req).await;
    }
    if req.uri().path() == "/" {
        return Html(include_str!("../web/login.html")).into_response();
    }
    Failure(StatusCode::UNAUTHORIZED, "Not signed in".into()).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn only_the_password_opens_a_session() {
        let auth = Auth::new("right");
        assert!(auth.check("wrong").await.is_err());
        assert!(auth.check("").await.is_err());
        assert!(auth.check("right").await.is_ok());

        let mut headers = HeaderMap::new();
        assert!(!auth.has_session(&headers));
        let token = auth.open_session().unwrap();
        headers.insert(
            header::COOKIE,
            format!("a=b; {COOKIE}={token}").parse().unwrap(),
        );
        assert!(auth.has_session(&headers));
        headers.insert(header::COOKIE, format!("{COOKIE}=").parse().unwrap());
        assert!(!auth.has_session(&headers));
    }

    #[test]
    fn the_cookie_is_secure_behind_https() {
        let mut headers = HeaderMap::new();
        assert!(!set_cookie(&headers, "t", 1).contains("Secure"));
        headers.insert("x-forwarded-proto", "https".parse().unwrap());
        assert!(set_cookie(&headers, "t", 1).ends_with("; Secure"));
    }

    #[test]
    fn http_and_https_have_sessions_of_their_own() {
        let mut headers = HeaderMap::new();
        let both = "prism_session=plain; prism_session_https=secure";
        headers.insert(header::COOKIE, both.parse().unwrap());
        assert_eq!(cookie(&headers), Some("plain"));
        headers.insert("x-forwarded-proto", "https".parse().unwrap());
        assert_eq!(cookie(&headers), Some("secure"));
        assert!(set_cookie(&headers, "t", 1).starts_with("prism_session_https=t;"));
    }

    #[test]
    fn a_made_up_password_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let first = password(dir.path()).unwrap();
        assert_eq!(first.len(), 48);
        assert_eq!(password(dir.path()).unwrap(), first);
    }
}
