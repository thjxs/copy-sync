use std::{io, net::SocketAddr};

mod clipboard;
mod config;
mod discovery;
#[cfg(target_os = "linux")]
mod file_menu;
mod file_transfer;
mod identity;
mod notify;
mod pairing;
mod protocol;
mod sync;
mod transport;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(author, version, about)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Show nearby devices waiting to be paired
    Discover,
    /// Confirm a new pairing from both terminals
    Pair {
        /// Device name or fingerprint prefix from discover
        #[arg(conflicts_with_all = ["listen", "addr"])]
        device: Option<String>,
        /// Advertise this device and accept a pairing request
        #[arg(long, required_unless_present_any = ["device", "addr"], conflicts_with = "addr")]
        listen: bool,
        /// Dial an IP address and port instead of using discovery
        #[arg(long)]
        addr: Option<SocketAddr>,
        /// Pairing port (chosen automatically when omitted)
        #[arg(long, requires = "listen")]
        port: Option<u16>,
    },
    /// Synchronize the clipboard directly with the paired device
    Start {
        /// Listening port on the device that accepted pairing (default: 5120)
        #[arg(short, long, conflicts_with = "addr")]
        port: Option<u16>,
        /// Peer IP and port on the device that initiated pairing
        #[arg(short, long)]
        addr: Option<SocketAddr>,
    },
    /// Send a file to the connected device
    #[cfg(target_os = "linux")]
    SendFile {
        file: std::path::PathBuf,
        /// Show the result as a desktop notification
        #[arg(long)]
        notify: bool,
    },
    /// Add the Send file via copy-sync action to KDE Dolphin
    #[cfg(target_os = "linux")]
    InstallDolphinMenu,
}

#[tokio::main]
async fn main() -> Result<(), io::Error> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Discover => pairing::discover().await,
        Commands::Pair {
            listen: true, port, ..
        } => pairing::listen(port.unwrap_or(0)).await,
        Commands::Pair { device, addr, .. } => pairing::dial(device, addr).await,
        Commands::Start { port, addr } => sync::start(port, addr).await,
        #[cfg(target_os = "linux")]
        Commands::SendFile { file, notify } => file_menu::send_file(file, notify).await,
        #[cfg(target_os = "linux")]
        Commands::InstallDolphinMenu => file_menu::install(),
    }
}
