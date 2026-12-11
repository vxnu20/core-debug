//! core-debug-adapter: a Debug Adapter Protocol server for microcontrollers.
//!
//! It speaks DAP on stdin/stdout, starts a GDB server (OpenOCD) and drives
//! `gdb --interpreter=mi3`, in the spirit of VS Code's cortex-debug.

mod dap;
mod mi;
mod session;
mod svd;

use std::io::{self, BufReader};
use std::sync::mpsc;
use std::thread;

/// Everything the session reacts to arrives through one channel.
pub enum Input {
    Client(serde_json::Value),
    ClientClosed,
    Gdb(String),
    GdbStderr(String),
    GdbExited,
    Server(String),
    ServerExited,
}

fn main() {
    if std::env::args().any(|a| a == "--version") {
        println!("core-debug-adapter {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    let (tx, rx) = mpsc::channel();

    let client_tx = tx.clone();
    thread::spawn(move || {
        let mut stdin = BufReader::new(io::stdin().lock());
        loop {
            match dap::read_message(&mut stdin) {
                Ok(Some(msg)) => {
                    if client_tx.send(Input::Client(msg)).is_err() {
                        break;
                    }
                }
                Ok(None) | Err(_) => {
                    let _ = client_tx.send(Input::ClientClosed);
                    break;
                }
            }
        }
    });

    let mut session = session::Session::new(tx, rx, io::stdout());
    session.run();
}
