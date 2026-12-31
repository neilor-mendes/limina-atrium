// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! Atrium: a browser UI for the limina VMs on this Mac.

mod console;
mod control;
mod keys;
mod limina;
mod server;
mod settings;

use std::net::Ipv4Addr;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use keys::Keys;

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
    /// Serve the UI and its API, to this Mac only.
    Serve {
        /// Make a key first, and print it. It is shown this once.
        #[arg(long, value_name = "NAME", num_args = 0..=1, default_missing_value = "default")]
        create_key: Option<String>,
        #[arg(long, default_value_t = 7345)]
        port: u16,
        /// The limina command to use, instead of the one in /Applications/Limina.app.
        #[arg(long, value_name = "PATH", env = "ATRIUM_LIMINA")]
        limina: Option<PathBuf>,
    },
    /// The keys that open the server. A change counts at once, also for one that is running.
    #[command(subcommand)]
    Key(KeyCommand),
}

#[derive(Subcommand)]
enum KeyCommand {
    /// Make a key and print it. It is shown this once.
    Create { name: String },
    /// Name the keys there are.
    List,
    /// Take a key back, and sign out the browsers that used it.
    Revoke { name: String },
}

fn main() -> Result<()> {
    let keys = Keys::at(Keys::default_path());
    match Cli::parse().command {
        Command::Key(KeyCommand::Create { name }) => println!("{}", keys.create(&name)?),
        Command::Key(KeyCommand::Revoke { name }) => {
            keys.revoke(&name)?;
            println!("{name} is revoked");
        }
        Command::Key(KeyCommand::List) => {
            for key in keys.list()? {
                println!("{}  {}", key.created, key.name);
            }
        }
        Command::Serve {
            create_key,
            port,
            limina,
        } => serve(keys, create_key, port, limina)?,
    }
    Ok(())
}

#[tokio::main]
async fn serve(
    keys: Keys,
    create_key: Option<String>,
    port: u16,
    limina: Option<PathBuf>,
) -> Result<()> {
    let limina = control::find_limina(limina)?;
    anyhow::ensure!(
        create_key.is_some() || !keys.list()?.is_empty(),
        "there is no key to sign in with: run `atrium serve --create-key`"
    );
    // The port first: a key made for a server that then does not start would be lost.
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .with_context(|| format!("listening on port {port}"))?;
    let port = listener.local_addr()?.port();
    if let Some(name) = create_key {
        println!(
            "Key {name:?}, shown this once:\n\n  {}\n",
            keys.create(&name)?
        );
    }
    println!("Atrium is at http://localhost:{port}");
    let control = control::Control::new(limina, None);
    let shared = server::Shared::new(control, keys, port, mac_name());
    axum::serve(listener, server::router(shared))
        .with_graceful_shutdown(asked_to_end())
        .await?;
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
