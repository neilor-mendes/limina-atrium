// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! The other Atriums this one shows.
//!
//! A browser talks to one Atrium, which passes on what is meant for another: `/api/servers/<id>/`
//! before `vms…` is the same API there. Each is known by the fingerprint of its certificate, which
//! the user compared when adding it. One that shows another certificate is not talked to, and is
//! not sent its key.
//!
//! The keys are in the login keychain. They never go to a browser.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use axum::Extension;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderName, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use http_body_util::{BodyExt, Full, Limited};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::access::{ROLE, Role, Who};
use crate::identity::fingerprint;
use crate::keys::{random_token, save_private};
use crate::server::{Failure, Shared};
use crate::transfer;

const PORT: u16 = 7345;
const CONNECT: Duration = Duration::from_secs(5);
/// A start answers once the VM is up.
const ANSWER: Duration = Duration::from_secs(40);
/// Far more than the list of any Mac's VMs.
const LARGEST: usize = 4 << 20;
const SERVICE: &str = "Limina Atrium";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Server {
    pub id: String,
    /// What it calls itself.
    pub name: String,
    pub address: String,
    pub fingerprint: String,
}

#[derive(Default, Serialize, Deserialize)]
struct Contents {
    #[serde(default, rename = "server")]
    servers: Vec<Server>,
}

/// Where the keys are kept.
pub enum Secrets {
    Keychain,
    #[cfg(test)]
    Memory,
}

pub struct Servers {
    path: PathBuf,
    secrets: Secrets,
    /// The keys read so far: the keychain may ask the user each time.
    keys: Mutex<HashMap<String, String>>,
    /// Held while the list is changed.
    editing: Mutex<()>,
}

fn held<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Servers {
    pub fn at(path: PathBuf, secrets: Secrets) -> Self {
        Self {
            path,
            secrets,
            keys: Mutex::default(),
            editing: Mutex::default(),
        }
    }

    pub fn list(&self) -> Result<Vec<Server>> {
        let reading = || format!("reading {}", self.path.display());
        match std::fs::read_to_string(&self.path) {
            Ok(text) => {
                let contents: Contents = toml::from_str(&text).with_context(reading)?;
                Ok(contents.servers)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e).with_context(reading),
        }
    }

    pub fn get(&self, id: &str) -> Result<Option<Server>> {
        Ok(self.list()?.into_iter().find(|s| s.id == id))
    }

    fn save(&self, servers: Vec<Server>) -> Result<()> {
        save_private(
            &self.path,
            toml::to_string(&Contents { servers })?.as_bytes(),
        )
    }

    fn add(&self, server: Server, key: &str) -> Result<()> {
        let _alone = held(&self.editing);
        let mut servers = self.list()?;
        ensure!(
            servers.iter().all(|s| s.address != server.address),
            "{} is already here. Remove it first to add it anew.",
            server.address
        );
        match self.secrets {
            Secrets::Keychain => {
                security_framework::passwords::set_generic_password(
                    SERVICE,
                    &server.id,
                    key.as_bytes(),
                )
                .context("keeping the key in the keychain")?;
            }
            #[cfg(test)]
            Secrets::Memory => {}
        }
        held(&self.keys).insert(server.id.clone(), key.to_string());
        let id = server.id.clone();
        servers.push(server);
        self.save(servers).inspect_err(|_| self.forget(&id))
    }

    fn remove(&self, id: &str) -> Result<bool> {
        let _alone = held(&self.editing);
        let mut servers = self.list()?;
        let before = servers.len();
        servers.retain(|s| s.id != id);
        if servers.len() == before {
            return Ok(false);
        }
        self.save(servers)?;
        self.forget(id);
        Ok(true)
    }

    fn forget(&self, id: &str) {
        held(&self.keys).remove(id);
        if matches!(self.secrets, Secrets::Keychain) {
            let _ = security_framework::passwords::delete_generic_password(SERVICE, id);
        }
    }

    fn key(&self, id: &str) -> Result<String> {
        if let Some(key) = held(&self.keys).get(id) {
            return Ok(key.clone());
        }
        let key = match self.secrets {
            Secrets::Keychain => security_framework::passwords::get_generic_password(SERVICE, id)
                .context("its key could not be read from the keychain")?,
            #[cfg(test)]
            Secrets::Memory => anyhow::bail!("no key"),
        };
        let key = String::from_utf8(key).context("its key in the keychain is damaged")?;
        held(&self.keys).insert(id.to_string(), key.clone());
        Ok(key)
    }
}

/// `host`, `host:port` or the address a browser shows, as `host:port`.
fn address(text: &str) -> Result<String> {
    let text = text.trim();
    ensure!(
        !text.starts_with("http://"),
        "Atrium serves other machines with https only."
    );
    let bare = text.strip_prefix("https://").unwrap_or(text);
    let bare = bare.strip_suffix('/').unwrap_or(bare);
    // An IPv6 address on its own has colons that are no port's.
    let bare = match bare.parse::<std::net::Ipv6Addr>() {
        Ok(v6) => format!("[{v6}]"),
        Err(_) => bare.to_string(),
    };
    let wrong = || format!("{text:?} is not an address. Use one like 192.168.1.20:{PORT}.");
    let at: axum::http::uri::Authority = bare.parse().ok().with_context(wrong)?;
    ensure!(!at.host().is_empty() && !bare.contains('@'), wrong());
    let port = match bare.strip_prefix(at.host()) {
        Some("") => PORT,
        _ => at.port_u16().filter(|p| *p > 0).with_context(wrong)?,
    };
    Ok(format!("{}:{port}", at.host().to_ascii_lowercase()))
}

/// Takes the one certificate it is for, or any when it is only to be looked at.
#[derive(Debug)]
struct Pinned {
    expected: Option<String>,
    seen: Mutex<Option<String>>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        certificate: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let given = fingerprint(certificate);
        let good = self.expected.as_ref().is_none_or(|e| *e == given);
        *held(&self.seen) = Some(given);
        if good {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::CertificateError::ApplicationVerificationFailure.into())
        }
    }

    // That the other side holds the certificate's key, and did not just copy the certificate.
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let known = &self.provider.signature_verification_algorithms;
        verify_tls12_signature(message, certificate, signed, known)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let known = &self.provider.signature_verification_algorithms;
        verify_tls13_signature(message, certificate, signed, known)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

struct Connection {
    send: http1::SendRequest<Full<Bytes>>,
    peer: SocketAddr,
    fingerprint: String,
}

/// Connect to this Mac's own Atrium, which is not encrypted.
async fn plain(at: &str) -> Result<Connection> {
    let (host, port) = at.rsplit_once(':').unwrap_or((at, "80"));
    ensure!(
        ["localhost", "127.0.0.1"].contains(&host),
        "Atrium serves other machines with https only."
    );
    let port: u16 = port.parse().with_context(|| format!("{at} has no port"))?;
    let tcp = TcpStream::connect(("127.0.0.1", port))
        .await
        .with_context(|| format!("no Atrium answers at {at}: is it started?"))?;
    let peer = tcp.peer_addr()?;
    let (send, connection) = http1::handshake(TokioIo::new(tcp)).await?;
    tokio::spawn(connection);
    Ok(Connection {
        send,
        peer,
        fingerprint: String::new(),
    })
}

/// Connect to `address`, and go no further unless it has the certificate `expected` names.
async fn connect(address: &str, expected: Option<&str>) -> Result<Connection> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let pinned = Arc::new(Pinned {
        expected: expected.map(str::to_string),
        seen: Mutex::default(),
        provider: provider.clone(),
    });
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(pinned.clone())
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let host = address.rsplit_once(':').map_or(address, |(host, _)| host);
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let name = ServerName::try_from(host.to_string()).context("that is not a host name")?;
    let opening = async {
        let tcp = TcpStream::connect(address)
            .await
            .with_context(|| format!("{address} does not answer"))?;
        let peer = tcp.peer_addr()?;
        let tls = tokio_rustls::TlsConnector::from(Arc::new(config));
        let tls = match tls.connect(name, tcp).await {
            Ok(tls) => tls,
            Err(_)
                if expected.is_some()
                    && held(&pinned.seen).as_deref() != expected
                    && held(&pinned.seen).is_some() =>
            {
                anyhow::bail!(
                    "{address} shows another certificate than the one you accepted, so it was not \
                     talked to. If Atrium was set up anew there, remove it here and add it again. \
                     If not, something may be posing as it."
                )
            }
            Err(e) => return Err(e).with_context(|| format!("{address} is not an Atrium")),
        };
        let (send, connection) = http1::handshake(TokioIo::new(tls)).await?;
        tokio::spawn(connection.with_upgrades());
        let fingerprint = held(&pinned.seen).clone().context("no certificate")?;
        Ok(Connection {
            send,
            peer,
            fingerprint,
        })
    };
    timeout(CONNECT, opening)
        .await
        .with_context(|| format!("{address} does not answer"))?
}

impl Connection {
    async fn ask(
        &mut self,
        method: Method,
        path: &str,
        key: &str,
        headers: HeaderMap,
        body: Bytes,
    ) -> Result<hyper::Response<hyper::body::Incoming>> {
        let mut request = hyper::Request::builder()
            .method(method)
            .uri(path)
            // By number: it knows its own address, and not every name it can be reached by.
            .header(header::HOST, self.peer.to_string())
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Full::new(body))?;
        request.headers_mut().extend(headers);
        let answer = timeout(ANSWER, self.send.send_request(request)).await;
        answer
            .context("it took too long to answer")?
            .context("it did not answer")
    }
}

fn bad_gateway(name: &str, why: impl std::fmt::Display) -> Failure {
    Failure(StatusCode::BAD_GATEWAY, format!("{name}: {why}"))
}

/// Said instead of passing a 401 on, which would tell the browser that it is signed out here.
pub const KEY_REFUSED: &str =
    "its key is not accepted there any more. Remove it here and add it again with a new key.";

/// An Atrium from before roles would let a viewer type.
const NOT_ONLY_WATCHED: &str =
    "its Atrium is too old to let you only watch. Update it there, or use an operator's key.";

#[derive(Deserialize)]
pub struct Look {
    address: String,
}

#[derive(Serialize)]
pub struct Looked {
    address: String,
    fingerprint: String,
}

/// What certificate an address shows, for the user to compare. No key is sent.
pub async fn look(axum::Json(asked): axum::Json<Look>) -> Result<axum::Json<Looked>, Failure> {
    let address = address(&asked.address).map_err(unusable)?;
    let found = connect(&address, None).await.map_err(unusable)?;
    Ok(axum::Json(Looked {
        address,
        fingerprint: found.fingerprint,
    }))
}

fn unusable(e: anyhow::Error) -> Failure {
    Failure(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}"))
}

#[derive(Deserialize)]
pub struct Add {
    address: String,
    /// The one the user compared.
    fingerprint: String,
    key: String,
}

pub async fn add(
    State(app): State<Arc<Shared>>,
    axum::Json(asked): axum::Json<Add>,
) -> Result<axum::Json<Server>, Failure> {
    let server = try_add(&app, asked).await.map_err(unusable)?;
    Ok(axum::Json(server))
}

async fn try_add(app: &Arc<Shared>, asked: Add) -> Result<Server> {
    let address = address(&asked.address)?;
    let key = asked.key.trim().to_string();
    ensure!(
        !key.is_empty() && key.chars().all(|c| c.is_ascii_graphic()),
        "That is not a key."
    );
    let mut there = connect(&address, Some(&asked.fingerprint)).await?;
    let answer = there
        .ask(
            Method::GET,
            "/api/vms",
            &key,
            HeaderMap::new(),
            Bytes::new(),
        )
        .await?;
    match answer.status() {
        StatusCode::OK => {}
        StatusCode::UNAUTHORIZED => anyhow::bail!("{address} does not take that key."),
        StatusCode::TOO_MANY_REQUESTS => {
            anyhow::bail!("{address} had too many wrong keys. Try again in a minute.")
        }
        other => anyhow::bail!("{address} is not an Atrium this one knows: it answered {other}"),
    }
    #[derive(Deserialize)]
    struct Listing {
        server: String,
    }
    let body = collect(answer.into_body()).await?;
    let listing: Listing = serde_json::from_slice(&body)
        .with_context(|| format!("{address} is not an Atrium this one knows"))?;
    let server = Server {
        id: random_token()?[..12].to_string(),
        name: listing.server.chars().take(100).collect(),
        address,
        fingerprint: there.fingerprint,
    };
    let (app, adding) = (app.clone(), server.clone());
    tokio::task::spawn_blocking(move || app.servers.add(adding, &key)).await??;
    Ok(server)
}

async fn collect(body: hyper::body::Incoming) -> Result<Bytes> {
    let whole = timeout(ANSWER, Limited::new(body, LARGEST).collect()).await;
    let whole = whole.context("the answer took too long")?;
    Ok(whole
        .map_err(|e| anyhow::anyhow!("the answer ended early: {e}"))?
        .to_bytes())
}

pub async fn list(State(app): State<Arc<Shared>>) -> Result<axum::Json<Vec<Server>>, Failure> {
    Ok(axum::Json(app.servers.list()?))
}

pub async fn remove(
    State(app): State<Arc<Shared>>,
    Path(id): Path<String>,
) -> Result<StatusCode, Failure> {
    let removed = tokio::task::spawn_blocking(move || app.servers.remove(&id)).await;
    match removed.map_err(|e| unusable(e.into()))?? {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(no_such()),
    }
}

fn no_such() -> Failure {
    Failure(StatusCode::NOT_FOUND, "there is no such server".into())
}

/// The headers a WebSocket is opened with, and answered with.
const SOCKET: [HeaderName; 7] = [
    header::CONNECTION,
    header::UPGRADE,
    header::SEC_WEBSOCKET_KEY,
    header::SEC_WEBSOCKET_VERSION,
    header::SEC_WEBSOCKET_ACCEPT,
    header::SEC_WEBSOCKET_PROTOCOL,
    header::SEC_WEBSOCKET_EXTENSIONS,
];

fn only(headers: &HeaderMap, names: &[HeaderName]) -> HeaderMap {
    let kept = names
        .iter()
        .filter_map(|n| Some((n.clone(), headers.get(n)?.clone())));
    kept.collect()
}

/// Pass a request on to the server it names, with that server's key in place of what the browser
/// signed in with.
pub async fn pass(
    State(app): State<Arc<Shared>>,
    Extension(who): Extension<Who>,
    request: Request,
) -> Result<Response, Failure> {
    pass_up_to(4 << 10, app, who, request).await
}

/// The same for a piece of something that is uploaded there.
pub async fn pass_piece(
    State(app): State<Arc<Shared>>,
    Extension(who): Extension<Who>,
    request: Request,
) -> Result<Response, Failure> {
    pass_up_to(transfer::LARGEST, app, who, request).await
}

async fn pass_up_to(
    most: usize,
    app: Arc<Shared>,
    who: Who,
    request: Request,
) -> Result<Response, Failure> {
    let path = request.uri().path();
    let (id, rest) = path
        .strip_prefix("/api/servers/")
        .and_then(|p| p.split_once('/'))
        .ok_or_else(no_such)?;
    let path = format!("/api/{rest}");
    let server = app.servers.get(id)?.ok_or_else(no_such)?;
    let name = server.name.as_str();

    let (reading, id) = (app.clone(), server.id.clone());
    let key = tokio::task::spawn_blocking(move || reading.servers.key(&id)).await;
    let key = key
        .map_err(anyhow::Error::from)
        .flatten()
        .map_err(|e| bad_gateway(name, format!("{e:#}")))?;
    let mut there = connect(&server.address, Some(&server.fingerprint))
        .await
        .map_err(|e| bad_gateway(name, format!("{e:#}")))?;

    let (mut parts, body) = request.into_parts();
    let opens_socket = parts.headers.contains_key(header::UPGRADE);
    let mut headers = only(&parts.headers, &[header::CONTENT_TYPE]);
    if opens_socket {
        headers.extend(only(&parts.headers, &SOCKET));
    }
    // Its key may be allowed more than who asks is here.
    headers.insert(ROLE, who.role.header());
    let browser = parts.extensions.remove::<hyper::upgrade::OnUpgrade>();
    let body = to_bytes(body, most)
        .await
        .map_err(|e| Failure(StatusCode::PAYLOAD_TOO_LARGE, e.to_string()))?;
    let mut answer = there
        .ask(parts.method, &path, &key, headers, body)
        .await
        .map_err(|e| bad_gateway(name, format!("{e:#}")))?;

    match answer.status() {
        // What is sent through the socket is not looked at here.
        StatusCode::SWITCHING_PROTOCOLS
            if opens_socket
                && who.role < Role::Operator
                && Role::said(answer.headers()).is_none_or(|r| r >= Role::Operator) =>
        {
            Err(bad_gateway(name, NOT_ONLY_WATCHED))
        }
        StatusCode::SWITCHING_PROTOCOLS if opens_socket => {
            let browser = browser.ok_or_else(|| bad_gateway(name, "no socket to pass on"))?;
            let far = hyper::upgrade::on(&mut answer);
            tokio::spawn(join(app, parts.headers, who, server, browser, far));
            let headers = only(answer.headers(), &SOCKET);
            Ok((StatusCode::SWITCHING_PROTOCOLS, headers, Body::empty()).into_response())
        }
        StatusCode::UNAUTHORIZED => Err(bad_gateway(name, KEY_REFUSED)),
        status => {
            let body = collect(answer.into_body())
                .await
                .map_err(|e| bad_gateway(name, format!("{e:#}")))?;
            // Whatever it says it is, a browser is to take it as nothing else.
            let kind = [(header::CONTENT_TYPE, "application/json")];
            Ok((status, kind, body).into_response())
        }
    }
}

/// A connection to another server, to ask it more than once.
pub struct Line {
    connection: Connection,
    key: String,
}

pub async fn line(app: &Arc<Shared>, id: &str) -> Result<Line> {
    let server = app.servers.get(id)?.context("there is no such server")?;
    let (reading, of) = (app.clone(), server.id.clone());
    let key = tokio::task::spawn_blocking(move || reading.servers.key(&of)).await??;
    let connection = connect(&server.address, Some(&server.fingerprint)).await?;
    Ok(Line { connection, key })
}

impl Line {
    /// To the Atrium at an address as a browser shows it. Only this Mac's own is asked over http,
    /// and another has to show the certificate that is expected of it.
    pub async fn to(url: &str, expected: Option<&str>, key: &str) -> Result<Self> {
        let connection = match url.trim().strip_prefix("http://") {
            Some(rest) => plain(rest.trim_end_matches('/')).await?,
            None => {
                let expected = expected.with_context(|| {
                    format!("{url} is asked only with --fingerprint, which `atrium fingerprint` says there")
                })?;
                connect(&address(url)?, Some(expected.trim())).await?
            }
        };
        let key = key.to_string();
        Ok(Line { connection, key })
    }

    /// After an error it is of no more use.
    pub async fn ask(
        &mut self,
        method: Method,
        path: &str,
        headers: HeaderMap,
        body: Bytes,
    ) -> Result<(StatusCode, Bytes)> {
        let asking = self.connection.ask(method, path, &self.key, headers, body);
        let answer = asking.await?;
        Ok((answer.status(), collect(answer.into_body()).await?))
    }
}

/// The VMs of another server, as it tells them.
pub async fn vms(app: &Arc<Shared>, id: &str) -> Result<Vec<serde_json::Value>> {
    let mut listing = get(app, id, "/api/vms").await?;
    Ok(serde_json::from_value(listing["vms"].take())?)
}

/// What another server answers for `path`.
pub async fn get(app: &Arc<Shared>, id: &str, path: &str) -> Result<serde_json::Value> {
    let mut there = line(app, id).await?;
    let asking = there.ask(Method::GET, path, HeaderMap::new(), Bytes::new());
    let (status, body) = asking.await?;
    ensure!(status.is_success(), "{status}");
    Ok(serde_json::from_slice(&body)?)
}

/// Carry a console between the two, for as long as the browser is signed in here and the server
/// is one of ours.
async fn join(
    app: Arc<Shared>,
    headers: HeaderMap,
    who: Who,
    server: Server,
    browser: hyper::upgrade::OnUpgrade,
    far: hyper::upgrade::OnUpgrade,
) {
    let Ok((browser, far)) = tokio::try_join!(browser, far) else {
        return;
    };
    let (mut browser, mut far) = (TokioIo::new(browser), TokioIo::new(far));
    let allowed = async {
        let mut look = tokio::time::interval(Duration::from_secs(1));
        loop {
            look.tick().await;
            let known = app.servers.get(&server.id);
            let same = app
                .who(&headers)
                .is_ok_and(|now| now.as_ref() == Some(&who));
            if !matches!(known, Ok(Some(_))) || !same {
                return;
            }
        }
    };
    tokio::select! {
        _ = tokio::io::copy_bidirectional(&mut browser, &mut far) => {}
        () = allowed => {}
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::console::tests::{Supervisor, soon, until};
    use crate::control::tests::fake;
    use crate::identity::Identity;
    use crate::keys::Keys;
    use crate::limina::tests::bundle;
    use crate::server::{Door, router};
    use futures_util::{SinkExt, StreamExt};
    use std::sync::atomic::Ordering;
    use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};

    pub(crate) struct Atrium {
        pub(crate) dir: tempfile::TempDir,
        pub(crate) app: Arc<Shared>,
        pub(crate) key: String,
        pub(crate) address: String,
        pub(crate) fingerprint: String,
    }

    /// An Atrium with one VM, `u`, served as to a network but on the loopback. One named `old` knows
    /// nothing of roles, and the connections to one named `shaky` break after a while.
    pub(crate) async fn atrium(name: &str, https: bool) -> Atrium {
        let dir = tempfile::tempdir().unwrap();
        bundle(dir.path(), "vm", "u");
        let keys = Keys::at(dir.path().join("keys.toml"));
        let key = keys.create("test", Role::Administrator).unwrap();
        let servers = Servers::at(dir.path().join("servers.toml"), Secrets::Memory);
        let tasks = crate::tasks::Tasks::open(&dir.path().join("atrium.db")).unwrap();
        let app = Shared::new(fake(dir.path()), keys, servers, tasks, name.into());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut at = listener.local_addr().unwrap();
        if name == "shaky" {
            at = shaky(at).await;
        }
        let identity = Identity::at(&dir.path().join("identity.pem"), name).unwrap();
        if https {
            let config = identity.server_config().unwrap();
            let config = axum_server::tls_rustls::RustlsConfig::from_config(config);
            let mut router = router(app.clone(), Door::network(at, name));
            if name == "old" {
                router = router.layer(axum::middleware::from_fn(
                    async |mut request: Request, next: axum::middleware::Next| {
                        request.headers_mut().remove(ROLE);
                        let mut answer = next.run(request).await;
                        answer.headers_mut().remove(ROLE);
                        answer
                    },
                ));
            }
            let router = router.into_make_service();
            let server = axum_server::from_tcp_rustls(listener, config).unwrap();
            tokio::spawn(server.serve(router));
        } else {
            let router = router(app.clone(), Door::loopback(at.port()));
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            tokio::spawn(async move { axum::serve(listener, router).await });
        }
        Atrium {
            dir,
            app,
            key,
            address: at.to_string(),
            fingerprint: identity.fingerprint(),
        }
    }

    /// Pass on what comes, 300 KB of it a connection.
    async fn shaky(to: SocketAddr) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (near, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let far = TcpStream::connect(to).await.unwrap();
                    let (from_near, mut to_near) = near.into_split();
                    let (mut from_far, mut to_far) = far.into_split();
                    let mut some = tokio::io::AsyncReadExt::take(from_near, 300 << 10);
                    tokio::select! {
                        _ = tokio::io::copy(&mut some, &mut to_far) => {}
                        _ = tokio::io::copy(&mut from_far, &mut to_near) => {}
                    }
                });
            }
        });
        at
    }

    impl Atrium {
        pub(crate) async fn ask(&self, method: &str, path: &str, body: &str) -> (u16, String) {
            let stream = TcpStream::connect(&self.address).await.unwrap();
            let (mut send, connection) = http1::handshake(TokioIo::new(stream)).await.unwrap();
            tokio::spawn(connection);
            let request = hyper::Request::builder()
                .method(method)
                .uri(path)
                .header("host", &self.address)
                .header("authorization", format!("Bearer {}", self.key))
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(body.to_string())))
                .unwrap();
            let answer = send.send_request(request).await.unwrap();
            let status = answer.status().as_u16();
            let body = answer.into_body().collect().await.unwrap().to_bytes();
            (status, String::from_utf8(body.to_vec()).unwrap())
        }

        pub(crate) async fn add(&self, other: &Atrium, key: &str) -> (u16, String) {
            let (address, fingerprint) = (&other.address, &other.fingerprint);
            let body = serde_json::json!({
                "address": address, "fingerprint": fingerprint, "key": key
            });
            self.ask("POST", "/api/servers", &body.to_string()).await
        }
    }

    #[test]
    fn an_address_is_taken_as_people_write_it() {
        for (given, want) in [
            (" 192.168.1.20 ", "192.168.1.20:7345"),
            ("https://192.168.1.20:7345/", "192.168.1.20:7345"),
            ("My-Mac.local:80", "my-mac.local:80"),
            ("fd7a::1", "[fd7a::1]:7345"),
            ("[fd7a::1]:99", "[fd7a::1]:99"),
        ] {
            assert_eq!(address(given).unwrap(), want);
        }
        for bad in [
            "",
            "http://a",
            "a b",
            "me@host",
            "host:0",
            "host:x",
            "host/path",
        ] {
            assert!(address(bad).is_err(), "{bad:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn another_server_is_looked_at_added_used_and_removed() {
        let (here, there) = (atrium("here", false).await, atrium("there", true).await);
        let look = format!(r#"{{"address":"{}"}}"#, there.address);
        let (status, seen) = here.ask("POST", "/api/servers/look", &look).await;
        assert!(status == 200 && seen.contains(&there.fingerprint), "{seen}");

        let (status, why) = here.add(&there, "atrium_wrong").await;
        assert!(
            status == 422 && why.contains("does not take that key"),
            "{why}"
        );
        let (status, added) = here.add(&there, &there.key).await;
        assert_eq!(status, 200, "{added}");
        assert_eq!(here.add(&there, &there.key).await.0, 422, "twice");
        let added: Server = serde_json::from_str(&added).unwrap();
        assert_eq!(added.name, "there");
        let (_, list) = here.ask("GET", "/api/servers", "").await;
        let file = std::fs::read_to_string(here.dir.path().join("servers.toml")).unwrap();
        assert!(!list.contains(&there.key) && !file.contains(&there.key));

        let vms = format!("/api/servers/{}/vms", added.id);
        let (status, body) = here.ask("GET", &vms, "").await;
        assert!(
            status == 200 && body.contains(r#""server":"there""#),
            "{body}"
        );
        let (status, body) = here.ask("POST", &format!("{vms}/u/start"), "").await;
        assert!(status == 200 && body.contains("running"), "{body}");
        let (status, _) = here
            .ask("POST", &format!("{vms}/u/stop"), r#"{"force":true}"#)
            .await;
        assert_eq!(status, 200);
        let path = format!("{vms}/u/clone");
        let (status, body) = here.ask("POST", &path, r#"{"name":"two"}"#).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(here.ask("GET", &path, "").await, (200, body));
        assert!(
            !here.dir.path().join("calls").exists(),
            "ours was left alone"
        );
        assert_eq!(
            here.ask("GET", &format!("{vms}/no/settings"), "").await.0,
            404
        );
        let other = format!("/api/servers/{}/servers", added.id);
        assert_eq!(here.ask("GET", &other, "").await.0, 404, "only its VMs");

        // Not a 401, which is about the key to this one.
        there.app.keys.revoke("test", false).unwrap();
        let (status, why) = here.ask("GET", &vms, "").await;
        assert!(status == 502 && why.contains("not accepted"), "{why}");
        let gone = format!("/api/servers/{}", added.id);
        assert_eq!(here.ask("DELETE", &gone, "").await.0, 204);
        assert_eq!(here.ask("GET", &vms, "").await.0, 404);

        // What was asked of it is told here, with its names, though it is gone.
        let (_, body) = here.ask("GET", "/api/tasks/0", "").await;
        let listing: serde_json::Value = serde_json::from_str(&body).unwrap();
        let said = listing["tasks"].as_array().unwrap().iter().rev();
        let said = said.map(|t| format!("{} {} {}", t["what"], t["server_name"], t["name"]));
        let address = format!("{:?}", there.address);
        assert_eq!(
            said.collect::<Vec<_>>()[2..],
            [
                format!(r#""Add server" null {address}"#),
                r#""Start" "there" "vm""#.into(),
                r#""Force stop" "there" "vm""#.into(),
                r#""Clone" "there" "vm → two""#.into(),
                r#""Remove server" "there" """#.into(),
            ]
        );
        let db = std::fs::read(here.dir.path().join("atrium.db")).unwrap();
        assert!(!String::from_utf8_lossy(&db).contains(&there.key));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn one_with_another_certificate_is_not_talked_to() {
        let (here, mut there) = (atrium("here", false).await, atrium("there", true).await);
        let (_, added) = here.add(&there, &there.key).await;
        let added: Server = serde_json::from_str(&added).unwrap();
        let mut list = here.app.servers.list().unwrap();
        list[0].fingerprint = fingerprint(b"another");
        here.app.servers.save(list).unwrap();
        // Were its key sent, a wrong one would be counted against us and a right one answered.
        let vms = format!("/api/servers/{}/vms", added.id);
        let (status, why) = here.ask("GET", &vms, "").await;
        assert!(
            status == 502 && why.contains("another certificate"),
            "{why}"
        );
        there.fingerprint = fingerprint(b"another");
        there.address = there.address.replace("127.0.0.1", "localhost");
        let (status, why) = here.add(&there, &there.key).await;
        assert!(
            status == 422 && why.contains("another certificate"),
            "{why}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_viewer_here_is_one_there_or_does_not_watch() {
        let here = atrium("here", false).await;
        let viewer = here.app.keys.create("tv", Role::Viewer).unwrap();
        for name in ["new", "old"] {
            let there = atrium(name, true).await;
            let (_, added) = here.add(&there, &there.key).await;
            let added: Server = serde_json::from_str(&added).unwrap();
            let _vm = Supervisor::start(&there.dir.path().join("vm.liminavm"));
            let url = format!(
                "ws://{}/api/servers/{}/vms/u/console",
                here.address, added.id
            );
            let mut request = url.into_client_request().unwrap();
            let bearer = format!("Bearer {viewer}").parse().unwrap();
            request.headers_mut().insert("authorization", bearer);
            let opened = tokio_tungstenite::connect_async(request).await;
            if name == "old" {
                match opened {
                    Err(tungstenite::Error::Http(r)) => assert_eq!(r.status().as_u16(), 502),
                    other => panic!("a viewer could type there: {:?}", other.map(|_| ())),
                }
                continue;
            }
            let mut ws = opened.unwrap().0;
            until(&mut ws, "watching", |_, s| s["watch_only"] == true).await;
            ws.send(tungstenite::Message::text("type")).await.unwrap();
            until(&mut ws, "refused", |_, s| {
                assert_ne!(s["typing"], true);
                s["note"].is_string()
            })
            .await;
            // One who is no longer a viewer opens it anew, and is then told what it may.
            here.app.keys.set_role("tv", Role::Operator, true).unwrap();
            let end = async { while let Some(Ok(_)) = ws.next().await {} };
            timeout(Duration::from_secs(5), end)
                .await
                .expect("it goes on");
            here.app.keys.set_role("tv", Role::Viewer, true).unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_console_is_passed_on_until_its_server_is_removed() {
        let (here, there) = (atrium("here", false).await, atrium("there", true).await);
        let (_, added) = here.add(&there, &there.key).await;
        let added: Server = serde_json::from_str(&added).unwrap();
        let vm = Supervisor::start(&there.dir.path().join("vm.liminavm"));
        let url = format!(
            "ws://{}/api/servers/{}/vms/u/console",
            here.address, added.id
        );
        let mut request = url.into_client_request().unwrap();
        let key = format!("Bearer {}", here.key).parse().unwrap();
        request.headers_mut().insert("authorization", key);
        let mut ws = tokio_tungstenite::connect_async(request).await.unwrap().0;
        until(&mut ws, "backlog", |b, s| {
            b == "backlog" && s["live"] == true
        })
        .await;
        ws.send(tungstenite::Message::text("type")).await.unwrap();
        until(&mut ws, "typing", |_, s| s["typing"] == true).await;
        ws.send(tungstenite::Message::binary("ls")).await.unwrap();
        until(&mut ws, "echo", |b, _| b == "ls").await;
        here.app.servers.remove(&added.id).unwrap();
        let end = async { while let Some(Ok(_)) = ws.next().await {} };
        timeout(Duration::from_secs(5), end)
            .await
            .expect("it goes on");
        soon("the lever there is off", || {
            !vm.lever.load(Ordering::SeqCst)
        })
        .await;
    }
}
