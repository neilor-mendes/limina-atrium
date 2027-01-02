// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! What VMs are sorted by, which is Atrium's own and nothing limina knows: the folder each is shown
//! in, its tags, and whether it is a template, which others are made from and which is not started.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result, ensure};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};

use crate::control::Refusal;
use crate::keys::save_private;
use crate::limina::{State as Doing, Vm};
use crate::server::{Failure, Shared, blocking};

const TAGS: usize = 10;
const LENGTH: usize = 40;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Label {
    /// Empty for none.
    folder: String,
    tags: Vec<String>,
    template: bool,
}

/// A VM as it is listed.
#[derive(Serialize)]
pub struct Labelled {
    #[serde(flatten)]
    vm: Vm,
    #[serde(flatten)]
    label: Label,
}

/// By the VMs' ids, in `labels.toml` beside the keys.
pub struct Labels {
    path: PathBuf,
    alone: Mutex<()>,
}

type All = BTreeMap<String, Label>;

impl Labels {
    pub fn at(path: PathBuf) -> Self {
        Self {
            path,
            alone: Mutex::default(),
        }
    }

    fn read(&self) -> Result<All> {
        let reading = || format!("reading {}", self.path.display());
        match std::fs::read_to_string(&self.path) {
            Ok(text) => toml::from_str(&text).with_context(reading),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(All::new()),
            Err(e) => Err(e).with_context(reading),
        }
    }

    fn change(&self, vm: &str, with: impl FnOnce(&mut Label)) -> Result<()> {
        let _alone = self.alone.lock().unwrap_or_else(PoisonError::into_inner);
        let mut all = self.read()?;
        with(all.entry(vm.to_string()).or_default());
        all.retain(|_, label| *label != Label::default());
        save_private(&self.path, toml::to_string(&all)?.as_bytes())
    }

    pub fn of_all(&self, vms: Vec<Vm>) -> Result<Vec<Labelled>> {
        let mut all = self.read()?;
        let of = |vm: Vm| {
            let label = vm.id.as_ref().and_then(|id| all.remove(id));
            let label = label.unwrap_or_default();
            Labelled { vm, label }
        };
        Ok(vms.into_iter().map(of).collect())
    }

    /// Refuse what is not for a template.
    pub fn ensure_no_template(&self, vm: &str) -> Result<(), Refusal> {
        if self.read()?.get(vm).is_some_and(|label| label.template) {
            let why = "This is a template, which is not started. Make a VM from it, or make it a \
                       VM again.";
            return Err(Refusal::Conflict(why.into()));
        }
        Ok(())
    }
}

fn checked(text: &str) -> Result<String> {
    let text = text.trim();
    ensure!(
        text.chars().count() <= LENGTH && !text.contains(|c: char| c.is_control() || c == ','),
        "The name of a folder or a tag has up to {LENGTH} characters, and no comma."
    );
    Ok(text.to_string())
}

#[derive(Deserialize)]
pub struct Sorted {
    folder: String,
    tags: Vec<String>,
}

pub async fn set(
    State(app): State<Arc<Shared>>,
    Path(id): Path<String>,
    Json(to): Json<Sorted>,
) -> Result<StatusCode, Failure> {
    let there = app.clone();
    blocking(app, move |control| {
        control.find(&id)?;
        let folder = checked(&to.folder)?;
        let mut tags: Vec<String> = Vec::new();
        for tag in &to.tags {
            let tag = checked(tag)?;
            let known = tags.iter().any(|t| t.to_lowercase() == tag.to_lowercase());
            if !tag.is_empty() && !known {
                tags.push(tag);
            }
        }
        if tags.len() > TAGS {
            let why = format!("A VM has up to {TAGS} tags.");
            return Err(Refusal::Conflict(why));
        }
        there.labels.change(&id, |label| {
            label.folder = folder;
            label.tags = tags;
        })?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[derive(Deserialize)]
pub struct Template {
    on: bool,
}

pub async fn set_template(
    State(app): State<Arc<Shared>>,
    Path(id): Path<String>,
    Json(Template { on }): Json<Template>,
) -> Result<StatusCode, Failure> {
    let there = app.clone();
    blocking(app, move |control| {
        let vm = control.find(&id)?;
        if on && vm.state != Doing::Stopped {
            let why = format!("Shut {} down before making it a template.", vm.name);
            return Err(Refusal::Conflict(why));
        }
        there.labels.change(&id, |label| label.template = on)?;
        if on {
            there.chosen.set(&id, false)?;
        }
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}
