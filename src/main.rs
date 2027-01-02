// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! Atrium: a browser UI for the limina VMs on this Mac.

mod access;
mod alerts;
mod backups;
mod catalogue;
mod cli;
mod clone;
mod console;
mod control;
mod hours;
mod identity;
mod keys;
mod labels;
mod limina;
mod login;
mod mac;
mod screen;
mod server;
mod servers;
mod settings;
mod snapshots;
mod space;
mod tasks;
mod transfer;
mod tries;
mod uploads;
mod usage;

use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};

use access::Role;
use identity::Identity;
use keys::Keys;
use server::Door;
use servers::{Secrets, Servers};
use tasks::Tasks;

#[derive(Parser)]
#[command(
    name = "atrium",
    version,
    about = "A browser UI for the limina VMs on this Mac"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the UI and its API: to this Mac, and with --listen to others.
    Serve {
        /// Make an administrator's key first, and print it. It is shown this once.
        #[arg(long, value_name = "NAME", num_args = 0..=1, default_missing_value = "default")]
        create_key: Option<String>,
        /// Started by macOS: start the VMs chosen for it, and wait for addresses there are not yet.
        #[arg(long, hide = true)]
        at_login: bool,
        #[command(flatten)]
        how: How,
    },
    /// Have macOS start Atrium when you log in, and again if it fails.
    #[command(subcommand)]
    Login(LoginCommand),
    /// The keys that open the server. A change counts at once, also for one that is running.
    #[command(subcommand)]
    Key(KeyCommand),
    /// List, start and stop VMs, and more, by asking an Atrium that runs.
    Vm(cli::VmArgs),
    /// Ask anything of the API of an Atrium that runs.
    Api(cli::ApiArgs),
    /// Print the fingerprint of this Mac's certificate, to compare with what a browser shows.
    Fingerprint,
}

/// What is served, and where.
#[derive(Args)]
struct How {
    #[arg(long, default_value_t = 7345)]
    port: u16,
    /// Also serve other machines, encrypted, on this address of this Mac. Can be repeated, as
    /// for a local network's address and a VPN's.
    #[arg(long, value_name = "ADDRESS")]
    listen: Vec<IpAddr>,
    /// The limina command to use, instead of the one in /Applications/Limina.app.
    #[arg(long, value_name = "PATH", env = "ATRIUM_LIMINA")]
    limina: Option<PathBuf>,
    /// A folder of ISOs to offer for new VMs. limina does not ask on the Mac before a VM made
    /// with one of them starts, as it does for any other file.
    #[arg(long, value_name = "FOLDER")]
    images: Option<PathBuf>,
}

impl How {
    /// The same again, for a command that is run from elsewhere.
    fn args(&self) -> Result<Vec<String>> {
        let mut args = vec!["--port".to_string(), self.port.to_string()];
        for ip in &self.listen {
            args.extend(["--listen".into(), ip.to_string()]);
        }
        if let Some(limina) = &self.limina {
            let at = control::find_limina(Some(limina.clone()))?;
            args.extend(["--limina".into(), text(&at)?]);
        }
        if let Some(images) = folder(self.images.as_deref())? {
            args.extend(["--images".into(), text(&images)?]);
        }
        Ok(args)
    }
}

fn text(path: &Path) -> Result<String> {
    let text = path.to_str();
    Ok(text
        .with_context(|| format!("{} is not text", path.display()))?
        .into())
}

fn folder(images: Option<&Path>) -> Result<Option<PathBuf>> {
    let Some(dir) = images else { return Ok(None) };
    let at = dir.canonicalize().ok().filter(|d| d.is_dir());
    let at = at.with_context(|| format!("--images: {} is not a folder", dir.display()))?;
    Ok(Some(at))
}

#[derive(Subcommand)]
enum LoginCommand {
    /// Start Atrium now, and at each login, with these options of `atrium serve`.
    On(How),
    /// End it, and no longer start it at login. VMs go on running.
    Off {
        #[arg(long, default_value_t = 7345)]
        port: u16,
    },
    /// Say whether it is started at login.
    Status {
        #[arg(long, default_value_t = 7345)]
        port: u16,
    },
}

#[derive(Subcommand)]
enum KeyCommand {
    /// Make a key and print it. It is shown this once.
    Create {
        name: String,
        /// What it may do.
        #[arg(long, value_enum, default_value = "administrator")]
        role: Role,
    },
    /// Name the keys there are, and their roles.
    List,
    /// Give a key another role, and sign out the browsers that use it.
    Role {
        name: String,
        #[arg(value_enum)]
        role: Role,
    },
    /// Take a key back, and sign out the browsers that used it.
    Revoke { name: String },
}

fn main() -> Result<()> {
    let keys = Keys::at(Keys::default_path());
    match Cli::parse().command {
        Command::Key(KeyCommand::Create { name, role }) => {
            println!("{}", keys.create(&name, role)?);
        }
        Command::Key(KeyCommand::Role { name, role }) => {
            keys.set_role(&name, role, false)?;
            println!("{name} is now {}", role.name());
        }
        Command::Key(KeyCommand::Revoke { name }) => {
            keys.revoke(&name, false)?;
            println!("{name} is revoked");
        }
        Command::Key(KeyCommand::List) => {
            for key in keys.list()? {
                println!("{}  {:13}  {}", key.created, key.role.name(), key.name);
            }
        }
        Command::Serve {
            create_key,
            at_login,
            how,
        } => serve(keys, create_key, at_login, how)?,
        Command::Login(LoginCommand::On(how)) => {
            need_a_key(&keys)?;
            control::find_limina(how.limina.clone())?;
            let log = login::on(how.port, how.args()?)?;
            println!(
                "Atrium is at http://localhost:{}, now and after each login.\nWhat it says is in {}",
                how.port,
                log.display()
            );
        }
        Command::Login(LoginCommand::Off { port }) => println!(
            "{}",
            match login::off(port)? {
                true => "Atrium was ended, and is no longer started at login",
                false => "Atrium was not started at login",
            }
        ),
        Command::Login(LoginCommand::Status { port }) => println!(
            "{}",
            match login::is_on(port) {
                true => "Atrium is started at login",
                false => "Atrium is not started at login",
            }
        ),
        Command::Vm(args) => cli::vm(args)?,
        Command::Api(args) => cli::api(args)?,
        Command::Fingerprint => println!("{}", identity(&keys)?.fingerprint()),
    }
    Ok(())
}

fn identity(keys: &Keys) -> Result<Identity> {
    Identity::at(&identity::path(keys.path()), &mac_name())
}

/// Listen on `ip`, which has to be one particular address: each is known to browsers by name.
fn listen_on(ip: IpAddr, port: u16) -> Result<TcpListener> {
    let own: Vec<String> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .iter()
        .filter(|i| !i.is_loopback() && !i.is_link_local())
        .map(|i| format!("{} ({})", i.ip(), i.name))
        .collect();
    let own = own.join(", ");
    anyhow::ensure!(
        !ip.is_loopback(),
        "{ip} is this Mac itself, which is always served: --listen is for one of {own}"
    );
    anyhow::ensure!(
        !ip.is_unspecified(),
        "{ip} is every address at once: name the ones to serve, of {own}"
    );
    TcpListener::bind((ip, port))
        .with_context(|| format!("listening on {ip} port {port}; this Mac's addresses are {own}"))
}

/// An address the whole internet may reach, as far as the number says.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            // 100.64/10 is a carrier's or a VPN's own.
            !(v4.is_private() || v4.is_link_local() || (a == 100 && b & 0xc0 == 64))
        }
        // A home network's machines have such addresses too, behind its firewall.
        IpAddr::V6(_) => false,
    }
}

fn need_a_key(keys: &Keys) -> Result<()> {
    anyhow::ensure!(
        !keys.list()?.is_empty(),
        "there is no key to sign in with: run `atrium key create NAME`"
    );
    Ok(())
}

/// A network's address may come after login, as a VPN's does.
async fn listen_when_there(ip: IpAddr, port: u16) -> TcpListener {
    let mut said = false;
    loop {
        match listen_on(ip, port) {
            Ok(listener) => return listener,
            Err(e) if !said => {
                eprintln!("{e:#}. Trying again until it is there.");
                said = true;
            }
            Err(_) => {}
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

#[tokio::main]
async fn serve(keys: Keys, create_key: Option<String>, at_login: bool, how: How) -> Result<()> {
    let How {
        port,
        listen,
        limina,
        images,
    } = how;
    let limina = control::find_limina(limina)?;
    let images = folder(images.as_deref())?;
    if create_key.is_none() {
        need_a_key(&keys)?;
    }
    // The port first: a key made for a server that then does not start would be lost.
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .with_context(|| format!("listening on port {port}"))?;
    let port = listener.local_addr()?.port();
    let mut doors = Vec::new();
    for ip in listen {
        let listener = match at_login {
            true => None,
            false => Some(listen_on(ip, port)?),
        };
        doors.push((SocketAddr::new(ip, port), listener));
    }
    let identity = if doors.is_empty() {
        None
    } else {
        Some(identity(&keys)?)
    };
    if let Some(name) = create_key {
        println!(
            "Key {name:?}, shown this once:\n\n  {}\n",
            keys.create(&name, Role::Administrator)?
        );
    }
    println!("Atrium is at http://localhost:{port}");
    let control = control::Control::new(limina, None, images);
    let name = mac_name();
    let servers = Servers::at(
        keys.path().with_file_name("servers.toml"),
        Secrets::Keychain,
    );
    let tasks = Tasks::open(&keys.path().with_file_name("atrium.db"))?;
    let shared = server::Shared::new(control, keys, servers, tasks, name.clone());
    shared.at_login.store(login::is_on(port), Ordering::Relaxed);
    backups::keep_making(shared.clone());
    alerts::keep_watching(shared.clone());
    transfer::clear_left(shared.clone());
    uploads::clear_left(shared.control.uploads());
    if at_login {
        tokio::spawn(tasks::start_chosen(shared.clone()));
    }
    let end = axum_server::Handle::new();
    if let Some(identity) = identity {
        let config = axum_server::tls_rustls::RustlsConfig::from_config(identity.server_config()?);
        for (at, listener) in doors {
            println!("For other machines: https://{at}");
            if is_public(at.ip()) {
                println!("  Warning: this may be open to the whole internet. A VPN is safer.");
            }
            let router = server::router(shared.clone(), Door::network(at, &name));
            let (config, end) = (config.clone(), end.clone());
            let serving = async move {
                let listener = match listener {
                    Some(listener) => listener,
                    None => listen_when_there(at.ip(), at.port()).await,
                };
                listener.set_nonblocking(true)?;
                axum_server::from_tcp_rustls(listener, config)?
                    .first_request_timeout(Duration::from_secs(10))
                    .handle(end)
                    .serve(router.into_make_service_with_connect_info::<SocketAddr>())
                    .await
            };
            tokio::spawn(async move {
                if let Err(e) = serving.await {
                    eprintln!("no longer serving {at}: {e}");
                }
            });
        }
        println!(
            "Its certificate is its own, so a browser warns about it once. Compare the SHA-256\n\
             fingerprint there with this one:\n\n  {}\n",
            identity.fingerprint()
        );
    }
    let router = server::router(shared, Door::loopback(port));
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(asked_to_end())
    .await?;
    end.shutdown();
    Ok(())
}

async fn asked_to_end() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("installing the SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

/// The Mac's host name, without the `.local`.
fn mac_name() -> String {
    let mut name = [0u8; 256];
    // SAFETY: the buffer is as long as is said, and its last byte is kept for the terminator.
    let failed = unsafe { ::libc::gethostname(name.as_mut_ptr().cast(), name.len() - 1) } != 0;
    let name = std::ffi::CStr::from_bytes_until_nul(&name).unwrap_or_default();
    let name = name.to_string_lossy();
    match name.trim_end_matches(".local") {
        "" => "this Mac".into(),
        _ if failed => "this Mac".into(),
        name => name.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_particular_address_is_listened_on() {
        for ip in ["127.0.0.1", "::1", "0.0.0.0", "::", "192.0.2.1"] {
            assert!(listen_on(ip.parse().unwrap(), 0).is_err(), "{ip}");
        }
    }

    #[test]
    fn a_vpns_address_is_not_public() {
        for (ip, public) in [
            ("192.168.1.20", false),
            ("100.101.102.103", false),
            ("100.1.2.3", true),
            ("8.8.8.8", true),
        ] {
            assert_eq!(is_public(ip.parse().unwrap()), public, "{ip}");
        }
    }
}
