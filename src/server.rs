// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! The HTTP side: the page, and the API it uses.
//!
//! It is served through one or more [`Door`]s: http on the loopback, and https on the addresses
//! asked for. Every request must be addressed to its door by name, which is what stops a web site
//! whose own name was pointed at 127.0.0.1. Everything under `/api` but signing in needs a key:
//! as `Authorization: Bearer <key>` from a program, or as the cookie the page gets for one. The
//! cookie is not the key, is out of the page's reach, and is good while its key is.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Extension, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::access::{self, ROLE, Role, Who};
use crate::alerts::{self, Alerts};
use crate::backups::{self, Backups};
use crate::console::{self, Levers};
use crate::control::{Clone as ToClone, Cloning, Control, Making, Means, New, Refusal};
use crate::hours::{self, AllHours};
use crate::keys::{self, Key, Keys};
use crate::labels::{self, Labelled, Labels};
use crate::limina::Vm;
use crate::login::Chosen;
use crate::screen;
use crate::servers::{self, Servers};
use crate::settings::{self, Change, Settings};
use crate::snapshots::Snapshot;
use crate::space;
use crate::tasks::{self, Tasks};
use crate::transfer::{self, Transfers};
use crate::tries::Tries;
use crate::uploads::{self, Uploads};
use crate::usage::{Series, Span};

const COOKIE: &str = "atrium_session";
/// Over https: a browser takes a cookie of this name only from this very host, over https.
const SECURE_COOKIE: &str = "__Host-atrium_session";
/// How long a browser stays signed in.
const SESSION: Duration = Duration::from_secs(12 * 60 * 60);

/// One way in: an address, and what a browser may call it.
#[derive(Debug, Clone)]
pub struct Door {
    https: bool,
    hosts: Vec<String>,
}

impl Door {
    /// Plain http, for this Mac only.
    pub fn loopback(port: u16) -> Self {
        Self {
            https: false,
            hosts: ["127.0.0.1", "localhost"]
                .map(|name| format!("{name}:{port}"))
                .into(),
        }
    }

    /// https on an address other machines reach; `name` is this Mac's.
    pub fn network(at: SocketAddr, name: &str) -> Self {
        let port = at.port();
        Self {
            https: true,
            hosts: vec![
                at.to_string(),
                format!("{name}.local:{port}").to_lowercase(),
            ],
        }
    }

    fn cookie(&self, value: &str, age: Duration) -> String {
        // Without `Secure` on the loopback: it is http there, and Safari would drop the cookie.
        let (name, secure) = match self.https {
            true => (SECURE_COOKIE, " Secure;"),
            false => (COOKIE, ""),
        };
        let age = age.as_secs();
        format!("{name}={value}; Path=/; HttpOnly;{secure} SameSite=Strict; Max-Age={age}")
    }
}

struct Session {
    key: Key,
    until: Instant,
}

pub struct Shared {
    pub control: Control,
    pub keys: Keys,
    pub servers: Servers,
    /// What this Mac is called, for the page to say which one it shows.
    pub name: String,
    pub levers: Levers,
    pub tasks: Tasks,
    /// The VMs to start at login.
    pub chosen: Chosen,
    pub labels: Labels,
    pub backups: Backups,
    pub hours: AllHours,
    pub alerts: Alerts,
    pub transfers: Transfers,
    pub uploads: Uploads,
    /// Whether macOS starts this Atrium then.
    pub at_login: AtomicBool,
    /// The browsers signed in, by the hash of their cookie. Lost when Atrium ends.
    sessions: Mutex<HashMap<String, Session>>,
    tries: Tries,
}

type App = Arc<Shared>;

impl Shared {
    pub fn new(
        mut control: Control,
        keys: Keys,
        servers: Servers,
        tasks: Tasks,
        name: String,
    ) -> App {
        let beside = |name: &str| keys.path().with_file_name(name);
        control.set_uploads(beside("images"));
        Arc::new(Self {
            chosen: Chosen::at(beside("login.toml")),
            labels: Labels::at(beside("labels.toml")),
            backups: Backups::at(beside("backups.toml")),
            hours: AllHours::at(beside("hours.toml")),
            alerts: Alerts::at(beside("alerts.toml")),
            transfers: Transfers::default(),
            uploads: Uploads::default(),
            control,
            keys,
            servers,
            name,
            levers: Levers::default(),
            tasks,
            at_login: AtomicBool::new(false),
            sessions: Mutex::default(),
            tries: Tries::default(),
        })
    }

    fn sessions(&self) -> MutexGuard<'_, HashMap<String, Session>> {
        self.sessions.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn signed_in(&self, headers: &HeaderMap) -> anyhow::Result<bool> {
        Ok(self.who(headers)?.is_some())
    }

    /// The key the request is signed in with, and what it may do.
    pub fn who(&self, headers: &HeaderMap) -> anyhow::Result<Option<Who>> {
        let key = self.key(headers)?;
        Ok(key.map(|key| Who {
            name: key.name,
            role: Role::said(headers).map_or(key.role, |most| most.min(key.role)),
        }))
    }

    fn key(&self, headers: &HeaderMap) -> anyhow::Result<Option<Key>> {
        if let Some(given) = headers.get(header::AUTHORIZATION) {
            let secret = given.to_str().ok().and_then(|v| v.strip_prefix("Bearer "));
            return Ok(match secret {
                Some(secret) => self.keys.find(secret)?,
                None => None,
            });
        }
        let Some(cookie) = cookie(headers) else {
            return Ok(None);
        };
        let id = keys::hash(cookie);
        let mut sessions = self.sessions();
        let Some(session) = sessions.get(&id) else {
            return Ok(None);
        };
        if session.until > Instant::now() && self.keys.holds(&session.key)? {
            return Ok(Some(session.key.clone()));
        }
        sessions.remove(&id);
        Ok(None)
    }
}

fn cookie(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .find_map(|(name, value)| (name == COOKIE || name == SECURE_COOKIE).then_some(value))
}

/// Who sent a request. Only a test sends one from nowhere.
pub fn sender(request: &axum::http::Extensions) -> IpAddr {
    let from = request.get::<ConnectInfo<SocketAddr>>();
    from.map_or(Ipv4Addr::LOCALHOST.into(), |c| c.0.ip())
}

#[derive(Debug)]
pub struct Failure(pub StatusCode, pub String);

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl Failure {
    fn wait(left: Duration) -> Self {
        let seconds = left.as_secs() + 1;
        let why = format!("Too many wrong keys. Try again in {seconds} s.");
        Failure(StatusCode::TOO_MANY_REQUESTS, why)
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
            Refusal::Agreement { .. } | Refusal::Failed(_) => StatusCode::UNPROCESSABLE_ENTITY,
        };
        Failure(status, r.to_string())
    }
}

pub fn router(app: App, door: Door) -> Router {
    let door = Arc::new(door);
    let guarded = Router::new()
        .route("/api/vms", get(vms))
        .route("/api/vms/new", get(means).post(create))
        .route("/api/vms/new/{making}", get(making))
        .route("/api/vms/{id}/clone", get(cloning).post(clone))
        .route("/api/vms/{id}/delete", post(remove))
        .route("/api/vms/{id}/start", post(start))
        .route("/api/vms/{id}/agree", post(agree))
        .route("/api/vms/{id}/stop", post(stop))
        .route("/api/vms/{id}/suspend", post(suspend))
        .route("/api/vms/{id}/login", get(login).post(set_login))
        .route("/api/vms/{id}/labels", post(labels::set))
        .route("/api/vms/{id}/template", post(labels::set_template))
        .route("/api/vms/{id}/backups", get(backups::show))
        .route("/api/vms/{id}/backups/schedule", post(backups::set))
        .route("/api/vms/{id}/backups/end", post(backups::end))
        .route(
            "/api/vms/{id}/backups/now",
            get(backups::how_it_goes).post(backups::make_now),
        )
        .route(
            "/api/vms/{id}/backups/{backup}/restore",
            post(backups::go_back),
        )
        .route(
            "/api/vms/{id}/backups/{backup}/vm",
            get(backups::making_vm).post(backups::make_vm),
        )
        .route(
            "/api/vms/{id}/backups/{backup}/delete",
            post(backups::remove),
        )
        .route("/api/vms/{id}/snapshots", get(snapshots).post(snapshot))
        .route("/api/vms/{id}/snapshots/{snapshot}/restore", post(go_back))
        .route(
            "/api/vms/{id}/snapshots/{snapshot}/delete",
            post(drop_snapshot),
        )
        .route("/api/vms/{id}/hours", get(hours::show).post(hours::set))
        .route("/api/vms/alerts", get(alerts::show).post(alerts::set))
        .route("/api/vms/alerts/test", post(alerts::test))
        .route("/api/vms/storage", get(space::show))
        .route("/api/vms/storage/forget-images", post(space::forget_images))
        .route("/api/vms/images", post(uploads::begin))
        .route("/api/vms/images/delete", post(uploads::remove))
        .route("/api/vms/images/{token}", get(uploads::look))
        .route("/api/vms/images/{token}/end", post(uploads::end))
        .route("/api/vms/usage/{span}", get(usage_of_all))
        .route("/api/vms/{id}/usage/{span}", get(usage))
        .route("/api/tasks/{seen}", get(tasks::list))
        .route("/api/log", get(tasks::log))
        .route("/api/log.csv", get(tasks::log_file))
        .route("/api/vms/{id}/console", get(open_console))
        .route("/api/vms/{id}/screen", get(open_screen))
        .route("/api/vms/{id}/settings", get(settings).post(change))
        .route("/api/vms/{id}/forwards", post(set_forwards))
        .route("/api/vms/{id}/agent", get(agent_command).post(update_agent))
        .route("/api/vms/{id}/guest-disk", post(grow_in_guest))
        .route("/api/me", get(access::me))
        .route("/api/keys", get(access::list).post(access::create))
        .route("/api/keys/role", post(access::change))
        .route("/api/keys/revoke", post(access::revoke))
        .route("/api/servers", get(servers::list).post(servers::add))
        .route("/api/servers/look", post(servers::look))
        .route("/api/servers/{id}", delete(servers::remove))
        .route("/api/servers/{id}/vms", get(servers::pass))
        .route(
            "/api/servers/{id}/vms/{*rest}",
            get(servers::pass).post(servers::pass),
        )
        .route_layer(middleware::from_fn_with_state(app.clone(), tasks::record))
        // The last is the first a request meets.
        .route_layer(middleware::from_fn_with_state(app.clone(), need_key));
    // These log what they do themselves, and take the pieces of disks and images.
    let transfers = Router::new()
        .route("/api/vms/images/{token}/pieces/{piece}", put(uploads::take))
        .route(
            "/api/servers/{id}/vms/images/{token}/pieces/{piece}",
            put(servers::pass_piece),
        )
        .route("/api/transfers", post(transfer::begin))
        .route("/api/transfers/{task}/cancel", post(transfer::cancel))
        .route("/api/vms/transfer/send", post(transfer::send))
        .route(
            "/api/vms/transfer/send/{token}/{file}/{piece}",
            get(transfer::give),
        )
        .route("/api/vms/transfer/send/{token}/end", post(transfer::sent))
        .route("/api/vms/transfer/receive", post(transfer::receive))
        .route(
            "/api/vms/transfer/receive/{token}/{file}/{piece}",
            put(transfer::put),
        )
        .route(
            "/api/vms/transfer/receive/{token}/end",
            post(transfer::received),
        )
        .layer(DefaultBodyLimit::max(transfer::LARGEST))
        .route_layer(middleware::from_fn_with_state(app.clone(), need_key));
    Router::new()
        .route(
            "/",
            get(|| asset("text/html", include_str!("../web/index.html"))),
        )
        .route(
            "/logo.svg",
            get(|| asset("image/svg+xml", include_str!("../web/logo.svg"))),
        )
        .route(
            "/icon.svg",
            get(|| asset("image/svg+xml", include_str!("../web/icon.svg"))),
        )
        .route(
            "/favicon.svg",
            get(|| asset("image/svg+xml", include_str!("../web/favicon.svg"))),
        )
        .route(
            "/favicon.png",
            get(|| picture(include_bytes!("../web/favicon.png"))),
        )
        .route(
            "/touch-icon.png",
            get(|| picture(include_bytes!("../web/touch-icon.png"))),
        )
        .route(
            "/common.js",
            get(|| asset("text/javascript", include_str!("../web/common.js"))),
        )
        .route(
            "/settings",
            get(|| tab(TAB_POLICY, include_str!("../web/settings.html"))),
        )
        .route(
            "/settings.js",
            get(|| asset("text/javascript", include_str!("../web/settings.js"))),
        )
        .route(
            "/distros.js",
            get(|| asset("text/javascript", include_str!("../web/distros.js"))),
        )
        .route(
            "/view.js",
            get(|| asset("text/javascript", include_str!("../web/view.js"))),
        )
        .route(
            "/app.js",
            get(|| asset("text/javascript", include_str!("../web/app.js"))),
        )
        .route(
            "/app.css",
            get(|| asset("text/css", include_str!("../web/app.css"))),
        )
        .route(
            "/screen",
            get(|| tab(TAB_POLICY, include_str!("../web/screen.html"))),
        )
        .route(
            "/screen.js",
            get(|| asset("text/javascript", include_str!("../web/screen.js"))),
        )
        .route(
            "/console",
            get(|| tab(CONSOLE_POLICY, include_str!("../web/console.html"))),
        )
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
        .merge(transfers)
        .layer(DefaultBodyLimit::max(4 << 10))
        .layer(middleware::from_fn_with_state(door.clone(), addressed_here))
        .layer(Extension(door))
        .with_state(app)
}

async fn asset(kind: &'static str, body: &'static str) -> impl IntoResponse {
    let kind = format!("{kind}; charset=utf-8");
    ([(header::CONTENT_TYPE, kind)], body)
}

async fn picture(png: &'static [u8]) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "image/png")], png)
}

/// What a page may do. Only the main one has others in it, which are Atrium's own; `$framed` is who
/// may have this one in theirs, and `$style` where its style sheets are from.
macro_rules! policy {
    ($framed:literal, $style:literal) => {
        concat!(
            "default-src 'none'; script-src 'self'; connect-src 'self'; frame-src 'self'; ",
            "img-src 'self'; ",
            "form-action 'none'; base-uri 'none'; frame-ancestors ",
            $framed,
            "; style-src ",
            $style
        )
    };
}
const POLICY: &str = policy!("'none'", "'self'");
/// For the pages that are tabs of the main one.
const TAB_POLICY: &str = policy!("'self'", "'self'");
/// The terminal writes style sheets of its own.
const CONSOLE_POLICY: &str = policy!("'self'", "'self' 'unsafe-inline'");

async fn tab(policy: &'static str, body: &'static str) -> impl IntoResponse {
    let policy = [(header::CONTENT_SECURITY_POLICY, policy)];
    (policy, asset("text/html", body).await)
}

/// Refuse a request meant for another name, or sent by another site's page, and say on every
/// answer what a browser may do with it.
async fn addressed_here(State(door): State<Arc<Door>>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let mut response = if let Err(why) = is_ours(headers, request.method(), &door) {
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

fn is_ours(headers: &HeaderMap, method: &Method, door: &Door) -> Result<(), &'static str> {
    let text = |name| {
        headers
            .get(name)
            .map(|v: &HeaderValue| v.to_str().unwrap_or("?"))
    };
    let host = text(header::HOST).ok_or("the request names no host")?;
    if !door.hosts.iter().any(|h| h.eq_ignore_ascii_case(host)) {
        return Err("the request is addressed to another host");
    }
    let scheme = if door.https { "https" } else { "http" };
    // A cookie goes with a request from any page on this Mac's loopback, whatever its port, so
    // SameSite does not tell those from ours. The origin does.
    match text(header::ORIGIN) {
        Some(origin) if !origin.eq_ignore_ascii_case(&format!("{scheme}://{host}")) => {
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
    mut request: Request,
    next: Next,
) -> Result<Response, Failure> {
    let from = sender(request.extensions());
    let with_key = request.headers().contains_key(header::AUTHORIZATION);
    if with_key && let Some(left) = app.tries.wait(from, Instant::now()) {
        return Err(Failure::wait(left));
    }
    if let Some(who) = app.who(request.headers())? {
        if with_key {
            app.tries.right(from);
        }
        let role = who.role;
        let needed = access::needed(request.method(), request.uri().path());
        if role < needed {
            let why = format!(
                "This needs the role {}, and this key's is {}.",
                needed.name(),
                role.name()
            );
            let (method, path) = (request.method(), request.uri().path());
            app.tasks.refused(&who.name, from, method, path, &why);
            return Err(Failure(StatusCode::FORBIDDEN, why));
        }
        request.extensions_mut().insert(who);
        let mut response = next.run(request).await;
        response.headers_mut().insert(ROLE, role.header());
        return Ok(response);
    }
    if with_key {
        app.tries.wrong(from, Instant::now());
        app.tasks.signed("", from, "Sign in", Some(NO_KEY));
    }
    Err(Failure(StatusCode::UNAUTHORIZED, "a key is needed".into()))
}

#[derive(Deserialize)]
struct SignIn {
    key: String,
}

const NO_KEY: &str = "That is not a key of this server.";

async fn sign_in(
    State(app): State<App>,
    Extension(door): Extension<Arc<Door>>,
    from: axum::http::Extensions,
    Json(body): Json<SignIn>,
) -> Result<Response, Failure> {
    let from = sender(&from);
    if let Some(left) = app.tries.wait(from, Instant::now()) {
        return Err(Failure::wait(left));
    }
    let Some(key) = app.keys.find(body.key.trim())? else {
        app.tries.wrong(from, Instant::now());
        app.tasks.signed("", from, "Sign in", Some(NO_KEY));
        return Err(Failure(StatusCode::UNAUTHORIZED, NO_KEY.into()));
    };
    app.tries.right(from);
    app.tasks.signed(&key.name, from, "Sign in", None);
    let token = keys::random_token()?;
    let now = Instant::now();
    let mut sessions = app.sessions();
    sessions.retain(|_, s| s.until > now);
    let until = now + SESSION;
    sessions.insert(keys::hash(&token), Session { key, until });
    let cookie = door.cookie(&token, SESSION);
    Ok((StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response())
}

async fn sign_out(
    State(app): State<App>,
    Extension(door): Extension<Arc<Door>>,
    from: axum::http::Extensions,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Ok(Some(who)) = app.who(&headers) {
        app.tasks.signed(&who.name, sender(&from), "Sign out", None);
    }
    if let Some(token) = cookie(&headers) {
        app.sessions().remove(&keys::hash(token));
    }
    let gone = door.cookie("", Duration::ZERO);
    (StatusCode::NO_CONTENT, [(header::SET_COOKIE, gone)])
}

#[derive(Serialize)]
struct Listing {
    server: String,
    /// What who asks may do here. Another server is asked with a key of its own.
    role: Role,
    vms: Vec<Labelled>,
}

/// Run `f`, which waits on files, sockets and commands, off the threads that serve requests.
pub async fn blocking<T: Send + 'static, E: Into<Failure> + Send + 'static>(
    app: App,
    f: impl FnOnce(&Control) -> Result<T, E> + Send + 'static,
) -> Result<T, Failure> {
    tokio::task::spawn_blocking(move || f(&app.control))
        .await
        .map_err(|e| Failure(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(Into::into)
}

async fn vms(
    State(app): State<App>,
    Extension(Who { role, .. }): Extension<Who>,
) -> Result<Json<Listing>, Failure> {
    let server = app.name.clone();
    let there = app.clone();
    let vms = blocking(app, move |c| there.labels.of_all(c.list()?)).await?;
    Ok(Json(Listing { server, role, vms }))
}

async fn means(State(app): State<App>) -> Result<Json<Means>, Failure> {
    blocking(app, Control::means).await.map(Json)
}

async fn create(State(app): State<App>, Json(new): Json<New>) -> Result<Response, Failure> {
    if !new.is_long() {
        let vm = blocking(app, move |c| c.create(new)).await?;
        return Ok(Json(vm).into_response());
    }
    let (token, new) = {
        let begin = move |c: &Control| c.begin_making(&new).map(|token| (token, new));
        blocking(app.clone(), begin).await?
    };
    let begun = Json(serde_json::json!({ "making": token }));
    // Not one of the runtime's threads: Atrium would not end before a download does.
    std::thread::spawn(move || app.control.make(&token, new));
    Ok((StatusCode::ACCEPTED, begun).into_response())
}

async fn making(
    State(app): State<App>,
    Path(token): Path<String>,
) -> Result<Json<Making>, Failure> {
    blocking(app, move |c| c.making(&token)).await.map(Json)
}

async fn clone(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(asked): Json<ToClone>,
) -> Result<Json<Cloning>, Failure> {
    blocking(app, move |c| c.clone_vm(&id, asked))
        .await
        .map(Json)
}

async fn cloning(State(app): State<App>, Path(id): Path<String>) -> Result<Json<Cloning>, Failure> {
    blocking(app, move |c| c.cloning(&id)).await.map(Json)
}

async fn remove(State(app): State<App>, Path(id): Path<String>) -> Result<StatusCode, Failure> {
    blocking(app, move |c| c.delete(&id)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn start(State(app): State<App>, Path(id): Path<String>) -> Result<Response, Failure> {
    let there = app.clone();
    let start = move |c: &Control| {
        there.labels.ensure_no_template(&id)?;
        Ok::<_, Refusal>(c.start(&id))
    };
    started(blocking(app, start).await?)
}

#[derive(Deserialize)]
struct Agree {
    /// The `agree` of the refusal that said what is agreed to.
    agree: String,
}

async fn agree(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(to): Json<Agree>,
) -> Result<Response, Failure> {
    let there = app.clone();
    let start = move |c: &Control| {
        there.labels.ensure_no_template(&id)?;
        Ok::<_, Refusal>(c.agree(&id, &to.agree))
    };
    started(blocking(app, start).await?)
}

/// A VM that needs agreement is refused with what it asks, and with what says that it was shown.
fn started(vm: Result<Vm, Refusal>) -> Result<Response, Failure> {
    match vm {
        Ok(vm) => Ok(Json(vm).into_response()),
        Err(refusal) => {
            let why = refusal.to_string();
            let Refusal::Agreement { asks, token } = refusal else {
                return Err(refusal.into());
            };
            let said = json!({ "error": why, "asks": asks, "agree": token });
            Ok((StatusCode::UNPROCESSABLE_ENTITY, Json(said)).into_response())
        }
    }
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

async fn update_agent(State(app): State<App>, Path(id): Path<String>) -> Result<Json<Vm>, Failure> {
    blocking(app, move |c| c.update_agent(&id)).await.map(Json)
}

#[derive(Deserialize)]
struct Mount {
    mount: String,
}

async fn grow_in_guest(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(body): Json<Mount>,
) -> Result<Json<Vm>, Failure> {
    blocking(app, move |c| c.grow_in_guest(&id, &body.mount))
        .await
        .map(Json)
}

async fn agent_command(
    State(app): State<App>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, Failure> {
    let command = blocking(app, move |c| c.agent_command(&id)).await?;
    Ok(Json(serde_json::json!({ "command": command })))
}

async fn suspend(State(app): State<App>, Path(id): Path<String>) -> Result<Json<Vm>, Failure> {
    blocking(app, move |c| c.suspend(&id)).await.map(Json)
}

#[derive(Serialize)]
struct AtLogin {
    /// This VM is started when Atrium is, at login.
    on: bool,
    /// And Atrium is.
    atrium: bool,
}

async fn login(State(app): State<App>, Path(id): Path<String>) -> Result<Json<AtLogin>, Failure> {
    let (at, known) = (app.clone(), id.clone());
    blocking(at, move |c| c.find(&known)).await?;
    Ok(Json(AtLogin {
        on: app.chosen.has(&id)?,
        atrium: app.at_login.load(Ordering::Relaxed),
    }))
}

#[derive(Deserialize)]
struct SetLogin {
    on: bool,
}

async fn set_login(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(SetLogin { on }): Json<SetLogin>,
) -> Result<Json<AtLogin>, Failure> {
    let (at, known) = (app.clone(), id.clone());
    blocking(at, move |c| c.find(&known)).await?;
    if on {
        app.labels.ensure_no_template(&id)?;
    }
    app.chosen.set(&id, on)?;
    login(State(app), Path(id)).await
}

async fn snapshots(
    State(app): State<App>,
    Path(id): Path<String>,
) -> Result<Json<Vec<Snapshot>>, Failure> {
    blocking(app, move |c| c.snapshots(&id)).await.map(Json)
}

#[derive(Deserialize)]
struct Snap {
    name: String,
}

async fn snapshot(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(Snap { name }): Json<Snap>,
) -> Result<Json<Snapshot>, Failure> {
    blocking(app, move |c| c.take_snapshot(&id, &name))
        .await
        .map(Json)
}

async fn go_back(
    State(app): State<App>,
    Path((id, snapshot)): Path<(String, String)>,
) -> Result<Json<Snapshot>, Failure> {
    blocking(app, move |c| c.go_back(&id, &snapshot))
        .await
        .map(Json)
}

async fn drop_snapshot(
    State(app): State<App>,
    Path((id, snapshot)): Path<(String, String)>,
) -> Result<StatusCode, Failure> {
    blocking(app, move |c| c.remove_snapshot(&id, &snapshot)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn usage(
    State(app): State<App>,
    Path((id, span)): Path<(String, Span)>,
) -> Result<Json<Series>, Failure> {
    blocking(app, move |c| c.usage(Some(&id), span))
        .await
        .map(Json)
}

async fn usage_of_all(
    State(app): State<App>,
    Path(span): Path<Span>,
) -> Result<Json<Series>, Failure> {
    blocking(app, move |c| c.usage(None, span)).await.map(Json)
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

async fn open_screen(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    // Text that is pasted is the longest.
    ws.max_message_size(2 << 20)
        .on_upgrade(move |ws| screen::serve(ws, app, id, headers))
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

#[derive(Deserialize)]
struct Forwards {
    forwards: Vec<settings::Forward>,
}

async fn set_forwards(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(body): Json<Forwards>,
) -> Result<Json<Settings>, Failure> {
    blocking(app, move |c| c.set_forwards(&id, &body.forwards))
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
        let key = keys.create("test", Role::Administrator).unwrap();
        let servers = Servers::at(dir.path().join("servers.toml"), servers::Secrets::Memory);
        let tasks = Tasks::open(&dir.path().join("atrium.db")).unwrap();
        let app = Shared::new(fake(dir.path()), keys, servers, tasks, "mac".into());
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
        let response = router(site.app.clone(), Door::loopback(7345))
            .oneshot(request)
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        let body = body.collect().await.unwrap().to_bytes();
        let body = String::from_utf8(body.to_vec()).unwrap();
        (parts.status, parts.headers, body)
    }

    /// Every route, and the least role that may use it.
    #[tokio::test]
    async fn each_role_may_do_what_it_is_for() {
        let site = site();
        let key = |role: Role| site.app.keys.create(role.name(), role).unwrap();
        let roles = [Role::Viewer, Role::Operator, Role::Administrator].map(|r| (r, key(r)));
        for (method, path, least) in [
            ("GET", "/api/me", Role::Viewer),
            ("GET", "/api/vms", Role::Viewer),
            ("GET", "/api/vms/new", Role::Viewer),
            ("GET", "/api/vms/new/x", Role::Viewer),
            ("GET", "/api/vms/usage/hour", Role::Viewer),
            ("GET", "/api/vms/storage", Role::Viewer),
            (
                "POST",
                "/api/vms/storage/forget-images",
                Role::Administrator,
            ),
            ("GET", "/api/vms/u/usage/hour", Role::Viewer),
            ("GET", "/api/vms/u/clone", Role::Viewer),
            ("GET", "/api/vms/u/settings", Role::Viewer),
            ("GET", "/api/vms/u/console", Role::Viewer),
            ("GET", "/api/vms/u/screen", Role::Viewer),
            ("GET", "/api/tasks/0", Role::Viewer),
            ("GET", "/api/servers", Role::Viewer),
            ("GET", "/api/servers/x/vms", Role::Viewer),
            ("GET", "/api/servers/x/vms/u/settings", Role::Viewer),
            ("POST", "/api/vms/no/start", Role::Operator),
            ("POST", "/api/vms/no/stop", Role::Operator),
            ("POST", "/api/vms/no/suspend", Role::Operator),
            ("POST", "/api/servers/x/vms/u/start", Role::Operator),
            ("POST", "/api/servers/x/vms/u/agree", Role::Administrator),
            ("POST", "/api/servers/x/vms/new", Role::Administrator),
            ("POST", "/api/servers/x/vms/u/%73tart", Role::Administrator),
            ("POST", "/api/vms/new", Role::Administrator),
            ("POST", "/api/transfers", Role::Administrator),
            ("POST", "/api/vms/no/forwards", Role::Administrator),
            ("GET", "/api/vms/no/agent", Role::Administrator),
            ("POST", "/api/vms/no/agent", Role::Administrator),
            ("POST", "/api/vms/no/guest-disk", Role::Administrator),
            ("POST", "/api/transfers/1/cancel", Role::Administrator),
            ("POST", "/api/vms/transfer/send", Role::Administrator),
            ("GET", "/api/vms/transfer/send/x/0/0", Role::Administrator),
            ("POST", "/api/vms/transfer/send/x/end", Role::Administrator),
            ("POST", "/api/vms/transfer/receive", Role::Administrator),
            (
                "PUT",
                "/api/vms/transfer/receive/x/0/0",
                Role::Administrator,
            ),
            (
                "POST",
                "/api/vms/transfer/receive/x/end",
                Role::Administrator,
            ),
            ("POST", "/api/vms/no/agree", Role::Administrator),
            ("GET", "/api/vms/u/snapshots", Role::Viewer),
            ("GET", "/api/vms/u/login", Role::Viewer),
            ("GET", "/api/vms/u/hours", Role::Viewer),
            ("POST", "/api/vms/no/hours", Role::Administrator),
            ("GET", "/api/vms/alerts", Role::Administrator),
            ("POST", "/api/vms/alerts", Role::Administrator),
            ("GET", "/api/vms/u/backups", Role::Viewer),
            ("GET", "/api/vms/no/backups/now", Role::Viewer),
            ("POST", "/api/vms/no/backups/now", Role::Operator),
            ("POST", "/api/vms/no/backups/schedule", Role::Administrator),
            ("POST", "/api/vms/no/backups/end", Role::Administrator),
            ("POST", "/api/vms/no/labels", Role::Administrator),
            ("POST", "/api/vms/no/template", Role::Administrator),
            ("POST", "/api/vms/no/backups/b/restore", Role::Administrator),
            ("POST", "/api/vms/no/backups/b/delete", Role::Administrator),
            ("POST", "/api/vms/no/login", Role::Administrator),
            ("POST", "/api/vms/no/snapshots", Role::Operator),
            (
                "POST",
                "/api/vms/no/snapshots/s/restore",
                Role::Administrator,
            ),
            (
                "POST",
                "/api/vms/no/snapshots/s/delete",
                Role::Administrator,
            ),
            ("POST", "/api/vms/no/clone", Role::Administrator),
            ("POST", "/api/vms/no/delete", Role::Administrator),
            ("POST", "/api/vms/no/settings", Role::Administrator),
            ("GET", "/api/keys", Role::Administrator),
            ("GET", "/api/log", Role::Administrator),
            ("GET", "/api/log.csv", Role::Administrator),
            ("POST", "/api/keys", Role::Administrator),
            ("POST", "/api/keys/role", Role::Administrator),
            ("POST", "/api/keys/revoke", Role::Administrator),
            ("POST", "/api/servers", Role::Administrator),
            ("POST", "/api/servers/look", Role::Administrator),
            ("DELETE", "/api/servers/x", Role::Administrator),
        ] {
            for (role, key) in &roles {
                let bearer = format!("Bearer {key}");
                let auth = ("authorization", bearer.as_str());
                let (status, _, why) = send(&site, method, path, &[auth], "{}").await;
                assert_ne!(status, 401, "{method} {path}");
                assert_eq!(
                    status == 403,
                    *role < least,
                    "{role:?} {method} {path}: {why}"
                );
                // Whoever passes a request on can lower it, and not raise it.
                let lowered = [auth, (ROLE, "viewer")];
                let (status, _, _) = send(&site, method, path, &lowered, "{}").await;
                assert_eq!(
                    status == 403,
                    Role::Viewer < least,
                    "{role:?} {method} {path}"
                );
                let raised = [auth, (ROLE, "administrator")];
                let (status, _, _) = send(&site, method, path, &raised, "{}").await;
                assert_eq!(status == 403, *role < least, "{role:?} {method} {path}");
            }
        }
        assert!(!site.dir.path().join("calls").exists());
    }

    #[tokio::test]
    async fn making_a_vm_with_a_system_is_a_task_until_it_is_over() {
        let site = site();
        let bearer = format!("Bearer {}", site.key);
        let auth = [("authorization", bearer.as_str())];
        for (name, image, error) in [
            ("Box", "debian-13", json!(null)),
            ("No", "fedora-45", json!("downloading: no network")),
        ] {
            let asked = json!({"name": name, "cpus": 1, "memory": "1G", "disk": "8G",
                "window": false,
                "installer": {"cloud": {"image": image, "user": "me", "password": "x"}}});
            let (status, _, body) =
                send(&site, "POST", "/api/vms/new", &auth, &asked.to_string()).await;
            assert_eq!(status, 202, "{body}");
            let mut last = json!(null);
            for _ in 0..200 {
                last = tasks(&site).await.remove(0);
                if !last["ended"].is_null() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            assert_eq!((&last["name"], &last["error"]), (&json!(name), &error));
            assert!(!last["ended"].is_null() && last["doing"].is_null());
        }
    }

    #[tokio::test]
    async fn a_template_is_not_started_and_labels_are_listed() {
        let site = site();
        let bearer = format!("Bearer {}", site.key);
        let auth = [("authorization", bearer.as_str())];
        let ask = async |verb: &str, body: &str| {
            send(&site, "POST", &format!("/api/vms/u/{verb}"), &auth, body).await
        };
        let sorted = r#"{"folder":" Work ","tags":["web","Web","",  "db"]}"#;
        assert_eq!(ask("labels", sorted).await.0, 204);
        for wrong in [
            r#"{"folder":"","tags":["a,b"]}"#,
            r#"{"folder":"","tags":["1","2","3","4","5","6","7","8","9","10","11"]}"#,
        ] {
            assert!(ask("labels", wrong).await.0.is_client_error());
        }
        ask("login", r#"{"on":true}"#).await;
        assert_eq!(ask("template", r#"{"on":true}"#).await.0, 204);
        let (_, _, body) = send(&site, "GET", "/api/vms", &auth, "").await;
        let all: serde_json::Value = serde_json::from_str(&body).unwrap();
        let vm = &all["vms"][0];
        assert_eq!(vm["folder"], "Work");
        assert_eq!(vm["tags"], json!(["web", "db"]));
        assert!(vm["template"] == true && vm["state"] == "stopped");

        // Neither by hand, nor by agreeing to something, nor at login.
        for (verb, body) in [("start", ""), ("agree", r#"{"agree":"x"}"#)] {
            let (status, _, why) = ask(verb, body).await;
            assert!(status == 409 && why.contains("template"), "{why}");
        }
        assert_eq!(ask("login", r#"{"on":true}"#).await.0, 409);
        assert!(!site.app.chosen.has("u").unwrap());

        ask("template", r#"{"on":false}"#).await;
        assert_eq!(ask("start", "").await.0, 200);
        let (status, _, why) = ask("template", r#"{"on":true}"#).await;
        assert!(status == 409 && why.contains("Shut vm down"), "{why}");
        ask("stop", r#"{"force":true}"#).await;
    }

    #[tokio::test]
    async fn the_vms_chosen_are_started_once_and_it_is_told() {
        let site = site();
        bundle(site.dir.path(), "other", "v");
        let bearer = format!("Bearer {}", site.key);
        let auth = [("authorization", bearer.as_str())];
        let path = "/api/vms/u/login";
        let (_, _, body) = send(&site, "GET", path, &auth, "").await;
        assert_eq!(body, r#"{"on":false,"atrium":false}"#);
        let (status, _, body) = send(&site, "POST", path, &auth, r#"{"on":true}"#).await;
        assert!(status == 200 && body.contains(r#""on":true"#), "{body}");
        let gone = send(&site, "POST", "/api/vms/no/login", &auth, r#"{"on":true}"#).await;
        assert_eq!(gone.0, 404);
        // One deleted since is passed over.
        site.app.chosen.set("gone", true).unwrap();

        tasks::start_chosen(site.app.clone()).await;
        let list = tasks(&site).await;
        let said: Vec<_> = list
            .iter()
            .map(|t| (&t["who"], &t["what"], &t["name"]))
            .collect();
        assert_eq!(said.len(), 3, "{said:?}");
        assert_eq!(
            (said[0].0, said[0].1, said[0].2),
            (&json!("Login"), &json!("Start"), &json!("vm"))
        );
        send(&site, "POST", "/api/vms/u/stop", &auth, r#"{"force":true}"#).await;
        tasks::start_chosen(site.app.clone()).await;
        let (_, _, body) = send(&site, "GET", "/api/vms", &auth, "").await;
        assert!(!body.contains("running"), "{body}");
    }

    #[tokio::test]
    async fn the_log_has_who_came_in_and_what_was_refused() {
        let site = site();
        let bearer = format!("Bearer {}", site.key);
        let auth = [("authorization", bearer.as_str())];
        let key = format!(r#"{{"key":"{}"}}"#, site.key);
        send(&site, "POST", "/api/session", &[], &key).await;
        send(&site, "POST", "/api/session", &[], r#"{"key":"atrium_no"}"#).await;
        let made = r#"{"name":"=tv","role":"viewer"}"#;
        let (_, _, made) = send(&site, "POST", "/api/keys", &auth, made).await;
        let made: serde_json::Value = serde_json::from_str(&made).unwrap();
        let tv = format!("Bearer {}", made["key"].as_str().unwrap());
        let tv = [("authorization", tv.as_str())];
        assert_eq!(
            send(&site, "POST", "/api/vms/u/start", &tv, "").await.0,
            403
        );
        let secret = r#"{"name":"x","installer":{"cloud":{"password":"hunter2"}}}"#;
        send(&site, "POST", "/api/vms/new", &auth, secret).await;

        let (_, _, log) = send(&site, "GET", "/api/log", &auth, "").await;
        let log: serde_json::Value = serde_json::from_str(&log).unwrap();
        let said: Vec<String> = log["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                let failed = if t["error"].is_null() { "" } else { " failed" };
                format!(
                    "{} {}{failed}",
                    t["who"].as_str().unwrap(),
                    t["what"].as_str().unwrap()
                )
            })
            .collect();
        let first = &said[said.len() - 4..];
        assert!(
            first[3].ends_with("Sign in") && first[2] == " Sign in failed",
            "{said:?}"
        );
        assert!(
            first[1].ends_with("Create key") && first[0] == "=tv Start failed",
            "{said:?}"
        );
        assert!(log["more"] == false && !log.to_string().contains("hunter2"));
        // What is no task is not among the recent ones.
        let recent = tasks(&site).await;
        assert!(
            recent
                .iter()
                .all(|t| t["what"] != "Sign in" && t["who"] != "=tv")
        );

        let (_, _, found) = send(&site, "GET", "/api/log?find=VIEWER", &auth, "").await;
        assert!(
            found.contains("Create key") && !found.contains("Create VM"),
            "{found}"
        );
        let (_, _, csv) = send(&site, "GET", "/api/log.csv", &auth, "").await;
        assert!(
            csv.lines().count() == said.len() + 1 && csv.contains(r#""'=tv""#),
            "{csv}"
        );
    }

    #[tokio::test]
    async fn an_administrator_manages_the_keys() {
        let site = site();
        let bearer = format!("Bearer {}", site.key);
        let auth = [("authorization", bearer.as_str())];
        let ask = async |path: &str, body: &str| send(&site, "POST", path, &auth, body).await;

        let (status, _, made) = ask("/api/keys", r#"{"name":"tv","role":"viewer"}"#).await;
        assert_eq!(status, 200, "{made}");
        let made: serde_json::Value = serde_json::from_str(&made).unwrap();
        let tv = made["key"].as_str().unwrap().to_string();
        assert_eq!(
            ask("/api/keys", r#"{"name":"tv","role":"viewer"}"#).await.0,
            422
        );
        assert_eq!(
            ask("/api/keys", r#"{"name":"x","role":"root"}"#).await.0,
            422
        );

        let (_, _, listed) = send(&site, "GET", "/api/keys", &auth, "").await;
        assert!(
            !listed.contains("hash") && !listed.contains(&tv),
            "{listed}"
        );
        assert!(
            listed.contains(r#""name":"tv","role":"viewer""#),
            "{listed}"
        );

        let body = format!(r#"{{"key":"{tv}"}}"#);
        let (_, headers, _) = send(&site, "POST", "/api/session", &[HERE], &body).await;
        let set = headers["set-cookie"].to_str().unwrap();
        let cookie = ("cookie", set.split(';').next().unwrap());
        let (_, _, me) = send(&site, "GET", "/api/me", &[cookie], "").await;
        assert_eq!(me, r#"{"name":"tv","role":"viewer"}"#);
        let (_, _, vms) = send(&site, "GET", "/api/vms", &[cookie], "").await;
        assert!(vms.contains(r#""role":"viewer""#), "{vms}");

        // A browser signed in as what the key was, is not as what it is now.
        let role = r#"{"name":"tv","role":"operator"}"#;
        assert_eq!(ask("/api/keys/role", role).await.0, 204);
        assert_eq!(send(&site, "GET", "/api/me", &[cookie], "").await.0, 401);

        let (status, _, why) = ask("/api/keys/revoke", r#"{"name":"test"}"#).await;
        assert!(status == 422 && why.contains("only administrator"), "{why}");
        assert_eq!(ask("/api/keys/revoke", r#"{"name":"tv"}"#).await.0, 204);
        assert!(site.app.keys.find(&tv).unwrap().is_none());
    }

    #[tokio::test]
    async fn what_a_vm_asks_is_told_and_agreed_to_over_http() {
        let site = site();
        let bearer = format!("Bearer {}", site.key);
        let auth = [("authorization", bearer.as_str())];
        std::fs::write(site.dir.path().join("vm.liminavm/asks"), "/a.iso").unwrap();
        let (status, _, said) = send(&site, "POST", "/api/vms/u/start", &auth, "").await;
        assert_eq!(status, 422);
        let said: serde_json::Value = serde_json::from_str(&said).unwrap();
        assert!(said["asks"].as_str().unwrap().contains("/a.iso"), "{said}");
        let path = "/api/vms/u/agree";
        let (status, _, _) = send(&site, "POST", path, &auth, r#"{"agree":"x"}"#).await;
        assert_eq!(status, 422);
        let agree = json!({ "agree": said["agree"] }).to_string();
        let (status, _, body) = send(&site, "POST", path, &auth, &agree).await;
        assert_eq!(status, 200, "{body}");
        let force = r#"{"force":true}"#;
        send(&site, "POST", "/api/vms/u/stop", &auth, force).await;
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
            ("POST", "/api/vms/u/suspend"),
            ("GET", "/api/vms/u/usage/day"),
            ("GET", "/api/vms/usage/hour"),
            ("GET", "/api/tasks/0"),
            ("GET", "/api/me"),
            ("GET", "/api/keys"),
            ("POST", "/api/keys"),
            ("POST", "/api/keys/role"),
            ("POST", "/api/keys/revoke"),
            ("POST", "/api/vms/u/agree"),
            ("GET", "/api/vms/u/settings"),
            ("GET", "/api/servers"),
            ("POST", "/api/servers"),
            ("POST", "/api/servers/look"),
            ("DELETE", "/api/servers/x"),
            ("GET", "/api/servers/x/vms"),
            ("POST", "/api/servers/x/vms/u/start"),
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
                site.app.tries.right(Ipv4Addr::LOCALHOST.into());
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
        site.app.keys.revoke("test", false).unwrap();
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

        site.app.keys.revoke("test", false).unwrap();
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
        let asked = json!({ "revision": shown["revision"], "change": { "cpus": 2 } }).to_string();
        let (status, _, body) = send(&site, "POST", path, &auth, &asked).await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains(r#""cpus":2"#), "{body}");
        assert_eq!(send(&site, "POST", path, &auth, &asked).await.0, 409);
    }

    #[tokio::test]
    async fn wrong_keys_are_slowed_down_and_a_session_is_not() {
        let site = site();
        let body = format!(r#"{{"key":"{}"}}"#, site.key);
        let (_, headers, _) = send(&site, "POST", "/api/session", &[HERE], &body).await;
        let set = headers["set-cookie"].to_str().unwrap();
        let cookie = ("cookie", set.split(';').next().unwrap());
        for n in 0..6 {
            let wrong = [("authorization", "Bearer atrium_no")];
            let (status, _, _) = send(&site, "GET", "/api/vms", &wrong, "").await;
            assert_eq!(status, if n < 5 { 401 } else { 429 }, "try {n}");
        }
        let (status, _, why) = send(&site, "POST", "/api/session", &[HERE], &body).await;
        assert_eq!(status, 429, "{why}");
        assert_eq!(send(&site, "GET", "/api/vms", &[cookie], "").await.0, 200);
    }

    #[tokio::test]
    async fn the_network_door_is_https_and_has_its_own_names() {
        let site = site();
        let door = Door::network("192.168.1.20:7345".parse().unwrap(), "My-Mac");
        let ask = async |host: &str, origin: &str| {
            let request = Request::builder()
                .method("POST")
                .uri("/api/session")
                .header("host", host)
                .header("origin", origin)
                .header("content-type", "application/json")
                .body(Body::from(format!(r#"{{"key":"{}"}}"#, site.key)))
                .unwrap();
            let router = router(site.app.clone(), door.clone());
            let answer = router.oneshot(request).await.unwrap();
            let set = answer.headers().get("set-cookie").cloned();
            let set = set.map(|v| v.to_str().unwrap().to_string());
            (answer.status().as_u16(), set.unwrap_or_default())
        };
        for host in ["192.168.1.20:7345", "my-mac.local:7345"] {
            let (status, set) = ask(host, &format!("https://{host}")).await;
            assert_eq!(status, 204, "{host}");
            assert!(
                set.starts_with("__Host-") && set.contains(" Secure;"),
                "{set}"
            );
            assert_eq!(ask(host, &format!("http://{host}")).await.0, 403);
        }
        let other = ask("localhost:7345", "https://localhost:7345").await;
        assert_eq!(other.0, 403);
    }

    /// The tasks there are, once none is under way.
    async fn tasks(site: &Site) -> Vec<serde_json::Value> {
        let bearer = format!("Bearer {}", site.key);
        let auth = [("authorization", bearer.as_str())];
        for _ in 0..200 {
            let (_, _, body) = send(site, "GET", "/api/tasks/0", &auth, "").await;
            let listing: serde_json::Value = serde_json::from_str(&body).unwrap();
            let tasks = listing["tasks"].as_array().unwrap().clone();
            if tasks.iter().all(|t| !t["ended"].is_null()) {
                let seen = format!("/api/tasks/{}", listing["revision"]);
                let (_, _, body) = send(site, "GET", &seen, &auth, "").await;
                assert!(body.contains(r#""tasks":null"#), "{body}");
                return tasks;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("a task never ended");
    }

    #[tokio::test]
    async fn what_was_asked_is_kept_with_what_came_of_it() {
        let site = site();
        let bearer = format!("Bearer {}", site.key);
        let auth = [("authorization", bearer.as_str())];
        let refuse = site.dir.path().join("vm.liminavm/refuse");
        let ask = async |path: &str, body: &str| send(&site, "POST", path, &auth, body).await.0;

        std::fs::write(&refuse, "").unwrap();
        assert_eq!(ask("/api/vms/u/start", "").await, 422);
        std::fs::remove_file(&refuse).unwrap();
        assert_eq!(ask("/api/vms/u/start", "").await, 200);
        assert_eq!(ask("/api/vms/u/suspend", "").await, 200);
        assert_eq!(tasks(&site).await.len(), 3);
        assert_eq!(ask("/api/vms/u/start", "").await, 200);
        // This guest ignores it.
        assert_eq!(ask("/api/vms/u/stop", "{}").await, 200);
        tasks(&site).await;
        assert_eq!(ask("/api/vms/u/stop", r#"{"force":true}"#).await, 200);
        assert_eq!(ask("/api/vms/nobody/delete", "").await, 404);

        let tasks = tasks(&site).await;
        let said: Vec<String> = tasks
            .iter()
            .rev()
            .map(|t| {
                let text = |k: &str| {
                    t[k].as_str()
                        .unwrap_or("-")
                        .split('\n')
                        .next()
                        .unwrap()
                        .to_owned()
                };
                assert_eq!(text("who"), "test");
                format!("{}|{}|{}", text("what"), text("name"), text("error"))
            })
            .collect();
        assert!(said[0].starts_with("Start|vm|") && said[0].contains("cannot start"));
        assert_eq!(
            said[1..],
            [
                "Start|vm|-",
                "Suspend|vm|-",
                "Start|vm|-",
                "Shut down|vm|It goes on running.",
                "Force stop|vm|-",
                "Move to Trash||there is no such VM"
            ]
        );
    }
}
