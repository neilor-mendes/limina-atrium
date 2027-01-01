// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! Atrium: a browser UI for the limina VMs on this Mac.

mod access;
mod clone;
mod console;
mod control;
mod identity;
mod keys;
mod limina;
mod mac;
mod screen;
mod server;
mod servers;
mod settings;
mod snapshots;
mod tasks;
mod tries;
mod usage;

use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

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
    },
    /// The keys that open the server. A change counts at once, also for one that is running.
    #[command(subcommand)]
    Key(KeyCommand),
    /// Print the fingerprint of this Mac's certificate, to compare with what a browser shows.
    Fingerprint,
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
            port,
            listen,
            limina,
            images,
        } => serve(keys, create_key, port, listen, limina, images)?,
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

#[tokio::main]
async fn serve(
    keys: Keys,
    create_key: Option<String>,
    port: u16,
    listen: Vec<IpAddr>,
    limina: Option<PathBuf>,
    images: Option<PathBuf>,
) -> Result<()> {
    let limina = control::find_limina(limina)?;
    let images = images
        .map(|dir| {
            let at = dir.canonicalize().ok().filter(|d| d.is_dir());
            at.with_context(|| format!("--images: {} is not a folder", dir.display()))
        })
        .transpose()?;
    anyhow::ensure!(
        create_key.is_some() || !keys.list()?.is_empty(),
        "there is no key to sign in with: run `atrium serve --create-key`"
    );
    // The port first: a key made for a server that then does not start would be lost.
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .with_context(|| format!("listening on port {port}"))?;
    let port = listener.local_addr()?.port();
    let mut doors = Vec::new();
    for ip in listen {
        doors.push((SocketAddr::new(ip, port), listen_on(ip, port)?));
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
    let end = axum_server::Handle::new();
    if let Some(identity) = identity {
        let config = axum_server::tls_rustls::RustlsConfig::from_config(identity.server_config()?);
        for (at, listener) in doors {
            println!("For other machines: https://{at}");
            if is_public(at.ip()) {
                println!("  Warning: this may be open to the whole internet. A VPN is safer.");
            }
            listener.set_nonblocking(true)?;
            let router = server::router(shared.clone(), Door::network(at, &name));
            let server = axum_server::from_tcp_rustls(listener, config.clone())?
                .first_request_timeout(Duration::from_secs(10))
                .handle(end.clone())
                .serve(router.into_make_service_with_connect_info::<SocketAddr>());
            tokio::spawn(async move {
                if let Err(e) = server.await {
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
