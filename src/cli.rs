// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! Atrium's API from a shell: `atrium vm …`, and `atrium api …` for all the rest of it.
//!
//! These ask a server that runs, as a browser does, so what they do is in its log under their key's
//! name and within that key's role. The key comes from the environment alone: what is on a command
//! line, others on the Mac can read.

use std::fmt::Write as _;
use std::io::{Read, Write as _};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use clap::{Args, Subcommand};
use serde_json::{Value, json};

use crate::servers::Line;

const KEY: &str = "ATRIUM_KEY";
/// Between two looks at something that takes a while.
const LOOK: Duration = Duration::from_millis(500);

/// Which Atrium is asked.
#[derive(Args)]
pub struct Where {
    /// The address of the Atrium to ask. Its key is taken from $ATRIUM_KEY.
    #[arg(
        long,
        global = true,
        env = "ATRIUM_URL",
        value_name = "ADDRESS",
        default_value = "http://localhost:7345"
    )]
    url: String,
    /// What `atrium fingerprint` says on that Mac. An https address needs it.
    #[arg(
        long,
        global = true,
        env = "ATRIUM_FINGERPRINT",
        value_name = "FINGERPRINT"
    )]
    fingerprint: Option<String>,
}

#[derive(Args)]
pub struct VmArgs {
    #[command(flatten)]
    at: Where,
    /// Ask about the VMs of a server that was added to that Atrium, by its name there.
    #[arg(long, global = true, value_name = "SERVER")]
    on: Option<String>,
    /// Print what the API answers.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    what: VmCommand,
}

/// A VM is named by its name or its id.
#[derive(Subcommand)]
enum VmCommand {
    /// Every VM and what it is doing.
    List,
    /// One VM.
    Show { vm: String },
    /// Start or resume it. This is back once it is up.
    Start { vm: String },
    /// Ask its guest to power off.
    Stop {
        vm: String,
        /// End it now, as pulling the plug would.
        #[arg(long)]
        force: bool,
        /// Be back once it has stopped, and fail if it has not after this many seconds.
        #[arg(long, value_name = "SECONDS", num_args = 0..=1, default_missing_value = "120")]
        wait: Option<u64>,
    },
    /// Write its session to the disk, for its next start to resume.
    Suspend {
        vm: String,
        /// Be back once that is done, and fail if it is not after this many seconds.
        #[arg(long, value_name = "SECONDS", num_args = 0..=1, default_missing_value = "120")]
        wait: Option<u64>,
    },
    /// Make another like it. This is back once it is made.
    Clone { vm: String, name: String },
    /// Its snapshots, newest first.
    Snapshots { vm: String },
    /// Take a snapshot.
    Snapshot { vm: String, name: String },
    /// Make one of its scheduled backups now. This is back once it is made.
    Backup {
        vm: String,
        /// Shut it down for that if it runs, and start it again after.
        #[arg(long)]
        shut_down: bool,
    },
}

#[derive(Args)]
pub struct ApiArgs {
    #[command(flatten)]
    at: Where,
    /// GET, POST or DELETE.
    method: String,
    /// As in the README: /api/vms, say.
    path: String,
    /// The JSON to send, or - to read it from the standard input.
    body: Option<String>,
}

fn key() -> Result<String> {
    let key = std::env::var(KEY).unwrap_or_default().trim().to_string();
    ensure!(
        !key.is_empty(),
        "${KEY} has no key. Make one with `atrium key create NAME --role operator`, and put it \
         there."
    );
    Ok(key)
}

/// What is no longer read, as with `| head`, is no failure.
fn print(said: &str) -> Result<()> {
    match std::io::stdout().write_all(said.as_bytes()) {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(e.into()),
        _ => Ok(()),
    }
}

struct Api {
    line: Line,
    /// Where the VMs are: here, or on another server.
    vms: String,
}

impl Api {
    async fn open(at: &Where, key: &str) -> Result<Self> {
        let line = Line::to(&at.url, at.fingerprint.as_deref(), key).await?;
        let vms = "/api/vms".into();
        Ok(Self { line, vms })
    }

    async fn ask(&mut self, method: Method, path: &str, body: Option<&Value>) -> Result<Value> {
        let body = body.map(|b| b.to_string().into_bytes());
        let (status, answer) = self.send(method, path, body).await?;
        if !status.is_success() {
            bail!("{}", refusal(status, &answer));
        }
        if answer.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&answer).context("the answer is not JSON: is that an Atrium?")
    }

    async fn send(
        &mut self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<(StatusCode, Bytes)> {
        let mut headers = HeaderMap::new();
        if body.is_some() {
            let json = HeaderValue::from_static("application/json");
            headers.insert(header::CONTENT_TYPE, json);
        }
        let body = Bytes::from(body.unwrap_or_default());
        self.line.ask(method, path, headers, body).await
    }

    async fn get(&mut self, path: &str) -> Result<Value> {
        self.ask(Method::GET, path, None).await
    }

    async fn post(&mut self, path: &str, body: &Value) -> Result<Value> {
        self.ask(Method::POST, path, Some(body)).await
    }

    async fn listing(&mut self) -> Result<Vec<Value>> {
        let path = self.vms.clone();
        match self.get(&path).await?["vms"].take() {
            Value::Array(all) => Ok(all),
            _ => bail!("the answer has no VMs: is that an Atrium?"),
        }
    }

    async fn find(&mut self, named: &str) -> Result<Value> {
        the_one(self.listing().await?, "VM", named)
    }

    /// Look until `state` is one of `those`.
    async fn until(&mut self, vm: &str, those: &[&str], seconds: u64) -> Result<Value> {
        let by = Instant::now() + Duration::from_secs(seconds);
        loop {
            let now = self.find(vm).await?;
            if those.iter().any(|s| now["state"] == *s) {
                return Ok(now);
            }
            ensure!(
                Instant::now() < by,
                "{} is still {} after {seconds} s",
                text(&now["name"]),
                text(&now["state"])
            );
            tokio::time::sleep(LOOK).await;
        }
    }

    /// Look at something that is being made until it has an id, or why it failed.
    async fn made(&mut self, path: &str) -> Result<Value> {
        loop {
            let going = self.get(path).await?;
            if let Some(why) = going["error"].as_str() {
                bail!("{why}");
            }
            if going["id"].is_string() {
                return Ok(going);
            }
            tokio::time::sleep(LOOK).await;
        }
    }
}

/// By its id, or by its name if there is one of that.
fn the_one(all: Vec<Value>, what: &str, named: &str) -> Result<Value> {
    if let Some(it) = all.iter().find(|v| v["id"] == named) {
        return Ok(it.clone());
    }
    let mut found = all.into_iter().filter(|v| v["name"] == named);
    let first = found.next();
    let first = first.with_context(|| format!("there is no {what} {named:?}"))?;
    ensure!(
        found.next().is_none(),
        "more than one {what} is called {named:?}: name it by its id"
    );
    Ok(first)
}

/// Why it was refused, and what the VM asks for if that is why.
fn refusal(status: StatusCode, answer: &[u8]) -> String {
    let said: Value = serde_json::from_slice(answer).unwrap_or_default();
    let mut why = match said["error"].as_str() {
        Some(why) => why.to_string(),
        None => format!("the server answered {status}"),
    };
    if status == StatusCode::UNAUTHORIZED {
        why = format!("the key in ${KEY} does not open this Atrium");
    }
    if said["agree"].is_string() {
        why.push_str("\nLook at it in the browser, and agree to it there.");
    }
    why
}

fn text(value: &Value) -> String {
    match value {
        Value::Null => "-".into(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Columns as wide as what is in them.
fn table(head: &[&str], rows: &[Vec<String>]) -> String {
    let mut wide: Vec<usize> = head.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (w, cell) in wide.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    let head: Vec<String> = head.iter().map(|h| h.to_string()).collect();
    for row in std::iter::once(&head).chain(rows) {
        let mut line = String::new();
        for (w, cell) in wide.iter().zip(row) {
            let _ = write!(line, "{cell:w$}  ");
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

fn listed(vms: &[Value]) -> String {
    let row = |vm: &Value| {
        let cells = ["name", "state", "system", "address", "ssh_port", "id"];
        cells.iter().map(|c| text(&vm[c])).collect()
    };
    let rows: Vec<Vec<String>> = vms.iter().map(row).collect();
    table(&["NAME", "STATE", "SYSTEM", "ADDRESS", "SSH", "ID"], &rows)
}

#[tokio::main(flavor = "current_thread")]
pub async fn vm(args: VmArgs) -> Result<()> {
    print(&run_vm(&args, &key()?).await?)
}

async fn run_vm(args: &VmArgs, key: &str) -> Result<String> {
    let mut api = Api::open(&args.at, key).await?;
    if let Some(server) = &args.on {
        let Value::Array(all) = api.get("/api/servers").await? else {
            bail!("the answer has no servers: is that an Atrium?");
        };
        let server = the_one(all, "server", server)?;
        api.vms = format!("/api/servers/{}/vms", text(&server["id"]));
    }
    let (answer, said) = do_it(&mut api, &args.what).await?;
    Ok(match args.json {
        true => format!("{answer:#}\n"),
        false => said,
    })
}

/// What was answered, and the same in words.
async fn do_it(api: &mut Api, what: &VmCommand) -> Result<(Value, String)> {
    let named = match what {
        VmCommand::List => {
            let all = api.listing().await?;
            let said = listed(&all);
            return Ok((Value::Array(all), said));
        }
        VmCommand::Show { vm }
        | VmCommand::Start { vm }
        | VmCommand::Stop { vm, .. }
        | VmCommand::Suspend { vm, .. }
        | VmCommand::Clone { vm, .. }
        | VmCommand::Snapshots { vm }
        | VmCommand::Snapshot { vm, .. }
        | VmCommand::Backup { vm, .. } => vm,
    };
    let vm = api.find(named).await?;
    let id = vm["id"].as_str();
    let id = id.with_context(|| format!("{named} cannot be used: {}", text(&vm["problem"])))?;
    let (name, at) = (text(&vm["name"]), format!("{}/{id}", api.vms));
    Ok(match what {
        VmCommand::List => unreachable!("answered above"),
        VmCommand::Show { .. } => {
            let said = listed(std::slice::from_ref(&vm));
            (vm, said)
        }
        VmCommand::Start { .. } => {
            let now = api.post(&format!("{at}/start"), &json!({})).await?;
            (now, format!("{name} is up\n"))
        }
        VmCommand::Stop { force, wait, .. } => {
            let asked = json!({ "force": force });
            let now = api.post(&format!("{at}/stop"), &asked).await?;
            match wait {
                Some(s) => {
                    let now = api.until(id, &["stopped"], *s).await?;
                    (now, format!("{name} has stopped\n"))
                }
                None => (now, format!("{name} is asked to stop\n")),
            }
        }
        VmCommand::Suspend { wait, .. } => {
            let now = api.post(&format!("{at}/suspend"), &json!({})).await?;
            match wait {
                Some(s) => {
                    let now = api.until(id, &["suspended", "parked"], *s).await?;
                    (now, format!("{name} is suspended\n"))
                }
                None => (now, format!("{name} is being suspended\n")),
            }
        }
        VmCommand::Clone { name: new, .. } => {
            let path = format!("{at}/clone");
            let asked = json!({ "name": new, "cdroms": false });
            let mut made = api.post(&path, &asked).await?;
            if !made["id"].is_string() {
                made = api.made(&path).await?;
            }
            (made, format!("{new} is made\n"))
        }
        VmCommand::Snapshots { .. } => {
            let all = api.get(&format!("{at}/snapshots")).await?;
            let rows = all.as_array().into_iter().flatten();
            let rows: Vec<_> = rows
                .map(|s| vec![text(&s["taken"]), text(&s["name"]), text(&s["id"])])
                .collect();
            (all, table(&["TAKEN", "NAME", "ID"], &rows))
        }
        VmCommand::Snapshot { name: label, .. } => {
            let path = format!("{at}/snapshots");
            let taken = api.post(&path, &json!({ "name": label })).await?;
            (taken, format!("{name} has the snapshot {label}\n"))
        }
        VmCommand::Backup { shut_down, .. } => {
            let down = ["stopped", "suspended"].iter().any(|s| vm["state"] == *s);
            ensure!(
                down || *shut_down,
                "{name} is running. It is shut down for a backup, and started again after: allow \
                 that with --shut-down"
            );
            let path = format!("{at}/backups/now");
            api.post(&path, &json!({ "shut_down": shut_down })).await?;
            (api.made(&path).await?, format!("{name} is backed up\n"))
        }
    })
}

#[tokio::main(flavor = "current_thread")]
pub async fn api(args: ApiArgs) -> Result<()> {
    let body = match args.body.as_deref() {
        Some("-") => {
            let mut read = String::new();
            std::io::stdin().read_to_string(&mut read)?;
            Some(read)
        }
        given => given.map(str::to_string),
    };
    print(&run_api(&args, body, &key()?).await?)
}

async fn run_api(args: &ApiArgs, body: Option<String>, key: &str) -> Result<String> {
    let method = match args.method.to_ascii_uppercase().as_str() {
        "GET" => Method::GET,
        "POST" => Method::POST,
        "DELETE" => Method::DELETE,
        other => bail!("{other} is not one of GET, POST and DELETE"),
    };
    ensure!(
        args.path.starts_with("/api/"),
        "{:?} is not a path of the API: those begin with /api/",
        args.path
    );
    // Said here: the server would answer that it is not JSON, and not what is wrong with it.
    if let Some(body) = &body {
        serde_json::from_str::<Value>(body).context("the body is not JSON")?;
    }
    let mut api = Api::open(&args.at, key).await?;
    let sent = body.map(String::into_bytes);
    let (status, answer) = api.send(method, &args.path, sent).await?;
    ensure!(status.is_success(), "{}", refusal(status, &answer));
    let mut said = String::from_utf8_lossy(&answer).into_owned();
    if !said.is_empty() && !said.ends_with('\n') {
        said.push('\n');
    }
    Ok(said)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::Role;
    use crate::servers::tests::{Atrium, atrium};
    use clap::Parser;

    #[derive(Parser)]
    struct Vm {
        #[command(flatten)]
        args: VmArgs,
    }

    #[derive(Parser)]
    struct Any {
        #[command(flatten)]
        args: ApiArgs,
    }

    async fn vm(of: &Atrium, words: &[&str]) -> Result<String> {
        vm_as(&format!("http://{}", of.address), &of.key, words).await
    }

    async fn vm_as(url: &str, key: &str, words: &[&str]) -> Result<String> {
        let words = [&["vm", "--url", url], words].concat();
        run_vm(&Vm::try_parse_from(words)?.args, key).await
    }

    async fn api(of: &Atrium, words: &[&str]) -> Result<String> {
        let url = format!("http://{}", of.address);
        let words = [&["api", "--url", &url], words].concat();
        let args = Any::try_parse_from(words)?.args;
        let body = args.body.clone();
        run_api(&args, body, &of.key).await
    }

    fn why(of: Result<String>) -> String {
        format!("{:#}", of.unwrap_err())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn vms_are_named_by_name_or_id_and_answered_in_words_or_json() {
        let here = atrium("here", false).await;
        let list = vm(&here, &["list"]).await.unwrap();
        let lines: Vec<&str> = list.lines().collect();
        assert!(lines[0].starts_with("NAME  STATE"), "{list}");
        assert!(
            lines[1].contains("stopped") && lines[1].ends_with("  u"),
            "{list}"
        );
        let name = lines[1].split_whitespace().next().unwrap();
        assert_eq!(
            vm(&here, &["show", name]).await.unwrap(),
            vm(&here, &["show", "u"]).await.unwrap()
        );
        let json = vm(&here, &["list", "--json"]).await.unwrap();
        let json: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(json[0]["id"], "u");
        assert!(why(vm(&here, &["show", "nobody"]).await).contains("no VM \"nobody\""));

        let taken = vm(&here, &["snapshot", "u", "before it"]).await.unwrap();
        assert!(taken.contains("before it"), "{taken}");
        let all = vm(&here, &["snapshots", "u"]).await.unwrap();
        assert!(all.lines().nth(1).unwrap().contains("before it"), "{all}");
        api(&here, &["get", "/api/vms/u/settings"]).await.unwrap();
        assert!(why(vm(&here, &["backup", "u"]).await).contains("Schedule"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_does_what_its_role_does_and_a_wrong_one_nothing() {
        let here = atrium("here", false).await;
        let url = format!("http://{}", here.address);
        assert!(why(vm_as(&url, "atrium_no", &["list"]).await).contains("ATRIUM_KEY"));
        let viewer = here.app.keys.create("tv", Role::Viewer).unwrap();
        vm_as(&url, &viewer, &["list"]).await.unwrap();
        let refused = vm_as(&url, &viewer, &["start", "u"]).await;
        assert!(!why(refused).contains("ATRIUM_KEY"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn another_mac_is_asked_only_if_it_shows_its_certificate() {
        let (here, there) = (atrium("here", false).await, atrium("there", true).await);
        let url = format!("https://{}", there.address);
        let ask = async |more: &[&str]| vm_as(&url, &there.key, &[more, &["list"]].concat()).await;
        assert!(why(ask(&[]).await).contains("--fingerprint"));
        assert!(why(ask(&["--fingerprint", "AA:BB"]).await).contains("another certificate"));
        let good = ask(&["--fingerprint", &there.fingerprint]).await.unwrap();
        assert!(good.contains("stopped"), "{good}");
        let plain = vm_as("http://192.168.1.2:7345", "k", &["list"]).await;
        assert!(why(plain).contains("https only"));

        // By way of an Atrium it was added to.
        here.add(&there, &there.key).await;
        let on = vm(&here, &["list", "--on", "there"]).await.unwrap();
        assert!(on.contains("stopped"), "{on}");
        assert!(why(vm(&here, &["list", "--on", "nowhere"]).await).contains("no server"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn all_of_the_api_is_there() {
        let here = atrium("here", false).await;
        let me = api(&here, &["GET", "/api/me"]).await.unwrap();
        assert!(me.contains("administrator"), "{me}");
        let labels = r#"{"folder":"Work","tags":["web"]}"#;
        api(&here, &["POST", "/api/vms/u/labels", labels])
            .await
            .unwrap();
        assert!(
            vm(&here, &["list", "--json"])
                .await
                .unwrap()
                .contains("Work")
        );
        assert!(why(api(&here, &["POST", "/api/vms/u/labels", "{no"]).await).contains("not JSON"));
        assert!(why(api(&here, &["GET", "/"]).await).contains("/api/"));
        assert!(why(api(&here, &["PUT", "/api/me"]).await).contains("not one of"));
    }

    #[test]
    fn two_of_a_name_are_not_guessed_between() {
        let all = || {
            vec![
                json!({"id": "1", "name": "web"}),
                json!({"id": "2", "name": "web"}),
            ]
        };
        assert!(the_one(all(), "VM", "web").is_err());
        assert_eq!(the_one(all(), "VM", "2").unwrap()["id"], "2");
    }

    #[test]
    fn what_a_vm_asks_for_is_not_agreed_to_here() {
        let asks = br#"{"error":"It asks to use: Disk","agree":"abc"}"#;
        let why = refusal(StatusCode::UNPROCESSABLE_ENTITY, asks);
        assert!(why.contains("Disk") && why.contains("browser"), "{why}");
    }
}
