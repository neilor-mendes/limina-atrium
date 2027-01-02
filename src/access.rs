// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! Who may do what: the roles a key can have, what each request needs, and the keys' own page.
//!
//! It is decided in one place, [`needed`], from a request's method and path, and what is not named
//! there is an administrator's. A request passed on to another server is judged here first as if it
//! were for this one, and the server it goes to is told the role in [`ROLE`], to hold it to that too.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};

use crate::server::{Failure, Shared};

/// In a request: the most its sender wants it to be allowed, which can only lower what its key is.
/// In an answer: what it was allowed.
pub const ROLE: &str = "atrium-role";

/// Each may do what those before it may.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, clap::ValueEnum,
)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Sees everything and changes nothing.
    Viewer,
    /// Also starts, stops and suspends VMs, takes snapshots of them, and uses their consoles and screens.
    Operator,
    /// Also makes, changes and deletes VMs, and manages servers and keys.
    Administrator,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Role::Viewer => "viewer",
            Role::Operator => "operator",
            Role::Administrator => "administrator",
        }
    }

    pub fn header(self) -> HeaderValue {
        HeaderValue::from_static(self.name())
    }

    /// What a message's [`ROLE`] says. One that is not understood allows the least.
    pub fn said(headers: &HeaderMap) -> Option<Self> {
        let said = headers.get(ROLE)?;
        let all = [Role::Operator, Role::Administrator];
        let known = all.into_iter().find(|r| r.name().as_bytes() == said);
        Some(known.unwrap_or(Role::Viewer))
    }
}

/// The key a request came with, and what it may do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Who {
    pub name: String,
    pub role: Role,
}

/// The least role that may ask this.
pub fn needed(method: &Method, path: &str) -> Role {
    let parts: Vec<&str> = match path.strip_prefix("/api/") {
        Some(rest) => rest.split('/').collect(),
        None => return Role::Administrator,
    };
    let parts = match parts.as_slice() {
        ["servers", _, there @ ..] if there.first() == Some(&"vms") => there,
        here => here,
    };
    match (method.as_str(), parts) {
        (
            "GET" | "HEAD",
            ["me" | "vms" | "servers"]
            | ["tasks", _]
            | ["vms", "new" | "storage"]
            | ["vms", "new", _]
            | ["vms", "usage", _]
            | ["vms", _, "usage", _]
            | ["vms", _, "backups", "now"]
            | [
                "vms",
                _,
                "clone" | "console" | "screen" | "settings" | "snapshots" | "login" | "backups"
                | "hours",
            ],
        ) => Role::Viewer,
        ("POST", ["vms", _, "start" | "stop" | "suspend" | "snapshots"])
        | ("POST", ["vms", _, "backups", "now"]) => Role::Operator,
        _ => Role::Administrator,
    }
}

pub async fn me(Extension(who): Extension<Who>) -> Json<Who> {
    Json(who)
}

#[derive(Serialize)]
pub struct Listed {
    name: String,
    role: Role,
    created: String,
    /// The one this was asked with.
    yours: bool,
}

pub async fn list(
    State(app): State<Arc<Shared>>,
    Extension(who): Extension<Who>,
) -> Result<Json<Vec<Listed>>, Failure> {
    let keys = app.keys.list()?.into_iter().map(|key| Listed {
        yours: key.name == who.name,
        name: key.name,
        role: key.role,
        created: key.created,
    });
    Ok(Json(keys.collect()))
}

#[derive(Deserialize)]
pub struct Named {
    name: String,
}

#[derive(Deserialize)]
pub struct WithRole {
    name: String,
    role: Role,
}

#[derive(Serialize)]
pub struct Made {
    key: String,
}

fn unusable(e: anyhow::Error) -> Failure {
    Failure(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}"))
}

pub async fn create(
    State(app): State<Arc<Shared>>,
    Json(asked): Json<WithRole>,
) -> Result<Json<Made>, Failure> {
    let key = app.keys.create(&asked.name, asked.role).map_err(unusable)?;
    Ok(Json(Made { key }))
}

pub async fn change(
    State(app): State<Arc<Shared>>,
    Json(asked): Json<WithRole>,
) -> Result<StatusCode, Failure> {
    let change = app.keys.set_role(&asked.name, asked.role, true);
    change.map_err(unusable)?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn revoke(
    State(app): State<Arc<Shared>>,
    Json(asked): Json<Named>,
) -> Result<StatusCode, Failure> {
    app.keys.revoke(&asked.name, true).map_err(unusable)?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_not_named_is_an_administrators() {
        for (method, path, role) in [
            ("GET", "/api/vms", Role::Viewer),
            ("GET", "/api/vms/u/console", Role::Viewer),
            ("GET", "/api/servers/s/vms", Role::Viewer),
            ("GET", "/api/servers/s/vms/u/settings", Role::Viewer),
            ("POST", "/api/vms/u/stop", Role::Operator),
            ("POST", "/api/servers/s/vms/u/start", Role::Operator),
            ("POST", "/api/vms/u/agree", Role::Administrator),
            ("POST", "/api/vms/u/snapshots", Role::Operator),
            (
                "POST",
                "/api/vms/u/snapshots/s/restore",
                Role::Administrator,
            ),
            ("POST", "/api/servers/s/vms/u/agree", Role::Administrator),
            ("POST", "/api/vms/new", Role::Administrator),
            ("POST", "/api/vms/u/settings", Role::Administrator),
            ("DELETE", "/api/vms/u/start", Role::Administrator),
            ("GET", "/api/keys", Role::Administrator),
            ("GET", "/api/servers/s/keys", Role::Administrator),
            // However another server may read it.
            ("POST", "/api/servers/s/vms/u/%73tart", Role::Administrator),
            ("POST", "/api/servers/s/vms/u/start/", Role::Administrator),
            ("POST", "/api/servers/s/vms/../keys", Role::Administrator),
            (
                "GET",
                "/api/servers/s/vms/x/../../keys",
                Role::Administrator,
            ),
            ("GET", "/api/other", Role::Administrator),
        ] {
            let method = Method::from_bytes(method.as_bytes()).unwrap();
            assert_eq!(needed(&method, path), role, "{method} {path}");
        }
    }

    #[test]
    fn a_role_that_is_not_understood_allows_the_least() {
        let said = |role: &'static str| {
            let value = HeaderValue::from_static(role);
            Role::said(&HeaderMap::from_iter([(ROLE.parse().unwrap(), value)]))
        };
        assert_eq!(said("administrator"), Some(Role::Administrator));
        assert_eq!(said("Operator"), Some(Role::Viewer));
        assert_eq!(Role::said(&HeaderMap::new()), None);
        assert!(Role::Viewer < Role::Operator && Role::Operator < Role::Administrator);
    }
}
