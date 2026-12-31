// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! The HTTP side: the page, and the API it uses.
//!
//! Every request must be addressed to this server by a loopback name, which is what stops a web
//! site whose name was pointed at 127.0.0.1. Everything under `/api` but signing in needs a key:
//! as `Authorization: Bearer <key>` from a program, or as the cookie the page gets for one. The
//! cookie is not the key, is out of the page's reach, and is good while its key is.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::console::{self, Levers};
use crate::control::{Control, Refusal};
use crate::keys::{self, Key, Keys};
use crate::limina::Vm;
use crate::settings::{Change, Settings};

const COOKIE: &str = "atrium_session";
/// How long a browser stays signed in.
const SESSION: Duration = Duration::from_secs(12 * 60 * 60);

struct Session {
    key: Key,
    until: Instant,
}

pub struct Shared {
    pub control: Control,
    pub keys: Keys,
    pub port: u16,
    /// What this Mac is called, for the page to say which one it shows.
    pub name: String,
    pub levers: Levers,
    /// The browsers signed in, by the hash of their cookie. Lost when Atrium ends.
    sessions: Mutex<HashMap<String, Session>>,
}

type App = Arc<Shared>;

impl Shared {
    pub fn new(control: Control, keys: Keys, port: u16, name: String) -> App {
        Arc::new(Self {
            control,
            keys,
            port,
            name,
            levers: Levers::default(),
            sessions: Mutex::default(),
        })
    }

    fn sessions(&self) -> MutexGuard<'_, HashMap<String, Session>> {
        self.sessions.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn signed_in(&self, headers: &HeaderMap) -> anyhow::Result<bool> {
        if let Some(given) = headers.get(header::AUTHORIZATION) {
            let secret = given.to_str().ok().and_then(|v| v.strip_prefix("Bearer "));
            return Ok(match secret {
                Some(secret) => self.keys.find(secret)?.is_some(),
                None => false,
            });
        }
        let Some(cookie) = cookie(headers) else {
            return Ok(false);
        };
        let id = keys::hash(cookie);
        let mut sessions = self.sessions();
        let good = match sessions.get(&id) {
            Some(s) => s.until > Instant::now() && self.keys.holds(&s.key)?,
            None => return Ok(false),
        };
        if !good {
            sessions.remove(&id);
        }
        Ok(good)
    }
}

fn cookie(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .find_map(|(name, value)| (name == COOKIE).then_some(value))
}

struct Failure(StatusCode, String);

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<anyhow::Error> for Failure {
    fn from(e: anyhow::Error) -> Self {
        Failure(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

impl From<Refusal> for Failure {
    fn from(r: Refusal) -> Self {
        let status = match r {
            Refusal::Unknown => StatusCode::NOT_FOUND,
            Refusal::Conflict(_) => StatusCode::CONFLICT,
            Refusal::Failed(_) => StatusCode::UNPROCESSABLE_ENTITY,
        };
        Failure(status, r.to_string())
    }
}

pub fn router(app: App) -> Router {
    let guarded = Router::new()
        .route("/api/vms", get(vms))
        .route("/api/vms/{id}/start", post(start))
        .route("/api/vms/{id}/stop", post(stop))
        .route("/api/vms/{id}/console", get(open_console))
        .route("/api/vms/{id}/settings", get(settings).post(change))
        .route_layer(middleware::from_fn_with_state(app.clone(), need_key));
    Router::new()
        .route(
            "/",
            get(|| asset("text/html", include_str!("../web/index.html"))),
        )
        .route(
            "/app.js",
            get(|| asset("text/javascript", include_str!("../web/app.js"))),
        )
        .route(
            "/style.css",
            get(|| asset("text/css", include_str!("../web/style.css"))),
        )
        .route("/console", get(console_page))
        .route(
            "/console.js",
            get(|| asset("text/javascript", include_str!("../web/console.js"))),
        )
        .route(
            "/xterm.js",
            get(|| asset("text/javascript", include_str!("../web/vendor/xterm.js"))),
        )
        .route(
            "/xterm.css",
            get(|| asset("text/css", include_str!("../web/vendor/xterm.css"))),
        )
        .route("/api/session", post(sign_in).delete(sign_out))
        .merge(guarded)
        .layer(DefaultBodyLimit::max(4 << 10))
        .layer(middleware::from_fn_with_state(app.clone(), addressed_here))
        .with_state(app)
}

async fn asset(kind: &'static str, body: &'static str) -> impl IntoResponse {
    let kind = format!("{kind}; charset=utf-8");
    ([(header::CONTENT_TYPE, kind)], body)
}

const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
                      form-action 'none'; base-uri 'none'; frame-ancestors 'none'";
/// The terminal writes style sheets of its own.
const CONSOLE_POLICY: &str = "default-src 'none'; script-src 'self'; \
                              style-src 'self' 'unsafe-inline'; connect-src 'self'; \
                              form-action 'none'; base-uri 'none'; frame-ancestors 'none'";

async fn console_page() -> impl IntoResponse {
    let policy = [(header::CONTENT_SECURITY_POLICY, CONSOLE_POLICY)];
    let page = asset("text/html", include_str!("../web/console.html")).await;
    (policy, page)
}

/// Refuse a request meant for another name, or sent by another site's page, and say on every
/// answer what a browser may do with it.
async fn addressed_here(State(app): State<App>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let mut response = if let Err(why) = is_ours(headers, request.method(), app.port) {
        Failure(StatusCode::FORBIDDEN, why.into()).into_response()
    } else {
        next.run(request).await
    };
    let headers = response.headers_mut();
    headers
        .entry(header::CONTENT_SECURITY_POLICY)
        .or_insert(HeaderValue::from_static(POLICY));
    for (name, value) in [
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::CACHE_CONTROL, "no-store"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

fn is_ours(headers: &HeaderMap, method: &Method, port: u16) -> Result<(), &'static str> {
    let text = |name| {
        headers
            .get(name)
            .map(|v: &HeaderValue| v.to_str().unwrap_or("?"))
    };
    let host = text(header::HOST).ok_or("the request names no host")?;
    let here = ["127.0.0.1", "localhost"].map(|name| format!("{name}:{port}"));
    if !here.iter().any(|h| h == host) {
        return Err("the request is addressed to another host");
    }
    // A cookie goes with a request from any page on this Mac's loopback, whatever its port, so
    // SameSite does not tell those from ours. The origin does.
    match text(header::ORIGIN) {
        Some(origin) if origin != format!("http://{host}") => {
            Err("the request comes from another site")
        }
        // Opening a WebSocket is a GET, and does more than read.
        None if (method != Method::GET || headers.contains_key(header::UPGRADE))
            && headers.contains_key(header::COOKIE) =>
        {
            Err("the request does not say where it comes from")
        }
        _ => Ok(()),
    }
}

async fn need_key(
    State(app): State<App>,
    request: Request,
    next: Next,
) -> Result<Response, Failure> {
    if app.signed_in(request.headers())? {
        return Ok(next.run(request).await);
    }
    Err(Failure(StatusCode::UNAUTHORIZED, "a key is needed".into()))
}

#[derive(Deserialize)]
struct SignIn {
    key: String,
}

async fn sign_in(State(app): State<App>, Json(body): Json<SignIn>) -> Result<Response, Failure> {
    let Some(key) = app.keys.find(body.key.trim())? else {
        return Err(Failure(
            StatusCode::UNAUTHORIZED,
            "That is not a key of this server.".into(),
        ));
    };
    let token = keys::random_token()?;
    let now = Instant::now();
    let mut sessions = app.sessions();
    sessions.retain(|_, s| s.until > now);
    let until = now + SESSION;
    sessions.insert(keys::hash(&token), Session { key, until });
    // Not `Secure`: the server is http on the loopback, where Safari would drop the cookie.
    let cookie = format!(
        "{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}",
        SESSION.as_secs()
    );
    Ok((StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response())
}

async fn sign_out(State(app): State<App>, headers: HeaderMap) -> impl IntoResponse {
    if let Some(token) = cookie(&headers) {
        app.sessions().remove(&keys::hash(token));
    }
    let gone = format!("{COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0");
    (StatusCode::NO_CONTENT, [(header::SET_COOKIE, gone)])
}

#[derive(Serialize)]
struct Listing {
    server: String,
    vms: Vec<Vm>,
}

/// Run `f`, which waits on files, sockets and commands, off the threads that serve requests.
async fn blocking<T: Send + 'static, E: Into<Failure> + Send + 'static>(
    app: App,
    f: impl FnOnce(&Control) -> Result<T, E> + Send + 'static,
) -> Result<T, Failure> {
    tokio::task::spawn_blocking(move || f(&app.control))
        .await
        .map_err(|e| Failure(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(Into::into)
}

async fn vms(State(app): State<App>) -> Result<Json<Listing>, Failure> {
    let server = app.name.clone();
    let vms = blocking(app, Control::list).await?;
    Ok(Json(Listing { server, vms }))
}

async fn start(State(app): State<App>, Path(id): Path<String>) -> Result<Json<Vm>, Failure> {
    blocking(app, move |c| c.start(&id)).await.map(Json)
}

#[derive(Deserialize)]
struct Stop {
    #[serde(default)]
    force: bool,
}

async fn stop(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(body): Json<Stop>,
) -> Result<Json<Vm>, Failure> {
    blocking(app, move |c| c.stop(&id, body.force))
        .await
        .map(Json)
}

async fn open_console(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    ws.max_message_size(64 << 10)
        .on_upgrade(move |ws| console::serve(ws, app, id, headers))
}

async fn settings(
    State(app): State<App>,
    Path(id): Path<String>,
) -> Result<Json<Settings>, Failure> {
    blocking(app, move |c| c.settings(&id)).await.map(Json)
}

#[derive(Deserialize)]
struct ChangeTo {
    revision: String,
    #[serde(flatten)]
    change: Change,
}

async fn change(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(body): Json<ChangeTo>,
) -> Result<Json<Settings>, Failure> {
    blocking(app, move |c| c.change(&id, &body.revision, body.change))
        .await
        .map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::tests::fake;
    use crate::limina::tests::bundle;
    use axum::body::Body;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    struct Site {
        dir: tempfile::TempDir,
        app: App,
        key: String,
    }

    fn site() -> Site {
        let dir = tempfile::tempdir().unwrap();
        bundle(dir.path(), "vm", "u");
        let keys = Keys::at(dir.path().join("keys.toml"));
        let key = keys.create("test").unwrap();
        let app = Shared::new(fake(dir.path()), keys, 7345, "mac".into());
        Site { dir, app, key }
    }

    /// Send a request with `headers` over a well-formed one's, and return the answer.
    async fn send(
        site: &Site,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> (StatusCode, HeaderMap, String) {
        let mut request = Request::builder().method(method).uri(path);
        if !headers.iter().any(|(n, _)| *n == "host") {
            request = request.header("host", "localhost:7345");
        }
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = router(site.app.clone()).oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        let body = body.collect().await.unwrap().to_bytes();
        let body = String::from_utf8(body.to_vec()).unwrap();
        (parts.status, parts.headers, body)
    }

    const HERE: (&str, &str) = ("origin", "http://localhost:7345");

    #[tokio::test]
    async fn the_api_needs_a_key_and_the_page_does_not() {
        let site = site();
        let bearer = format!("Bearer {}", site.key);
        for (method, path) in [
            ("GET", "/api/vms"),
            ("POST", "/api/vms/u/start"),
            ("POST", "/api/vms/u/stop"),
            ("GET", "/api/vms/u/settings"),
            ("POST", "/api/vms/u/settings"),
        ] {
            for headers in [
                &[][..],
                &[("authorization", "Bearer atrium_no")],
                &[("authorization", site.key.as_str())],
                &[("cookie", "atrium_session=no"), HERE],
            ] {
                let (status, _, _) = send(&site, method, path, headers, "{}").await;
                assert_eq!(status, 401, "{method} {path} {headers:?}");
            }
        }
        assert!(!site.dir.path().join("calls").exists());
        let auth = [("authorization", bearer.as_str())];
        let (status, headers, body) = send(&site, "GET", "/api/vms", &auth, "").await;
        assert_eq!(status, 200);
        assert_eq!(headers["cache-control"], "no-store");
        assert!(body.contains(r#""server":"mac""#) && body.contains(r#""state":"stopped""#));
        assert_eq!(send(&site, "GET", "/", &[], "").await.0, 200);
        // Revoked in a terminal, with the server running.
        site.app.keys.revoke("test").unwrap();
        assert_eq!(send(&site, "GET", "/api/vms", &auth, "").await.0, 401);
    }

    #[tokio::test]
    async fn a_browser_signs_in_with_a_key_and_its_cookie_ends_with_the_key() {
        let site = site();
        let wrong = send(&site, "POST", "/api/session", &[HERE], r#"{"key":"x"}"#).await;
        assert_eq!(wrong.0, 401);
        let body = format!(r#"{{"key":" {} "}}"#, site.key);
        let (status, headers, _) = send(&site, "POST", "/api/session", &[HERE], &body).await;
        assert_eq!(status, 204);
        let set = headers["set-cookie"].to_str().unwrap();
        assert!(set.contains("HttpOnly") && set.contains("SameSite=Strict"));
        assert!(!set.contains(&site.key), "the cookie is not the key");
        let cookie = ("cookie", set.split(';').next().unwrap());
        assert_eq!(send(&site, "GET", "/api/vms", &[cookie], "").await.0, 200);

        // Another page on this Mac, which the browser sends the cookie for.
        let other = ("origin", "http://localhost:3000");
        let (status, _, _) = send(&site, "POST", "/api/vms/u/start", &[cookie, other], "").await;
        assert_eq!(status, 403);
        let (status, _, _) = send(&site, "POST", "/api/vms/u/start", &[cookie], "").await;
        assert_eq!(status, 403, "no origin");

        site.app.keys.revoke("test").unwrap();
        assert_eq!(send(&site, "GET", "/api/vms", &[cookie], "").await.0, 401);
    }

    #[tokio::test]
    async fn signing_out_ends_the_session() {
        let site = site();
        let body = format!(r#"{{"key":"{}"}}"#, site.key);
        let (_, headers, _) = send(&site, "POST", "/api/session", &[HERE], &body).await;
        let set = headers["set-cookie"].to_str().unwrap();
        let cookie = ("cookie", set.split(';').next().unwrap());
        let out = send(&site, "DELETE", "/api/session", &[cookie, HERE], "").await;
        assert_eq!(out.0, 204);
        assert_eq!(send(&site, "GET", "/api/vms", &[cookie], "").await.0, 401);
    }

    #[tokio::test]
    async fn a_name_pointed_at_this_mac_is_refused() {
        let site = site();
        let bearer = format!("Bearer {}", site.key);
        for host in [
            "evil.example:7345",
            "localhost",
            "localhost:80",
            "127.0.0.1.evil:7345",
        ] {
            let headers = [("host", host), ("authorization", bearer.as_str())];
            let (status, _, _) = send(&site, "GET", "/api/vms", &headers, "").await;
            assert_eq!(status, 403, "{host}");
        }
    }

    #[tokio::test]
    async fn a_vm_is_started_and_stopped_over_http() {
        let site = site();
        let bearer = format!("Bearer {}", site.key);
        let auth = [("authorization", bearer.as_str())];
        let (status, _, body) = send(&site, "POST", "/api/vms/u/start", &auth, "").await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains(r#""state":"running""#), "{body}");
        assert_eq!(
            send(&site, "POST", "/api/vms/u/start", &auth, "").await.0,
            409
        );
        assert_eq!(
            send(&site, "POST", "/api/vms/no/start", &auth, "").await.0,
            404
        );
        let force = r#"{"force":true}"#;
        let (status, _, body) = send(&site, "POST", "/api/vms/u/stop", &auth, force).await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains(r#""state":"stopped""#), "{body}");
    }

    #[tokio::test]
    async fn settings_are_changed_over_http_by_the_revision_shown() {
        let site = site();
        let bearer = format!("Bearer {}", site.key);
        let auth = [("authorization", bearer.as_str())];
        let path = "/api/vms/u/settings";
        let (_, _, body) = send(&site, "GET", path, &auth, "").await;
        let shown: serde_json::Value = serde_json::from_str(&body).unwrap();
        let asked = json!({ "revision": shown["revision"], "do": "set", "cpus": 2 }).to_string();
        let (status, _, body) = send(&site, "POST", path, &auth, &asked).await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains(r#""cpus":2"#), "{body}");
        assert_eq!(send(&site, "POST", path, &auth, &asked).await.0, 409);
    }
}
