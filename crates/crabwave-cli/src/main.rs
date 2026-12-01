//! crabwave terminal client.
//!
//! Wiring only: this binary connects the pure state machines in `crabwave-core`
//! to real adapters (network, mpv, yt-dlp, TUI). It is a stub until milestone 1.

fn main() {
    let version = env!("CARGO_PKG_VERSION");
    match std::env::args().nth(1).as_deref() {
        Some("--version" | "-V") => println!("crabwave {version}"),
        _ => {
            eprintln!(
                "crabwave {version}: listen to a shared music queue with friends, peer to peer."
            );
            eprintln!();
            eprintln!("Nothing runnable yet. See docs/ARCHITECTURE.md for the milestone plan.");
        }
    }
}
