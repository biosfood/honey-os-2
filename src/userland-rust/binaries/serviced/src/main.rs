mod protocol;
mod supervisor;

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::process::exit;
use std::sync::Arc;
use std::thread;

use supervisor::Supervisor;

fn main() {
    let events_file = match OpenOptions::new().write(true).open("/service/events") {
        Ok(f) => f,
        Err(e) => {
            eprintln!("[serviced]: Failed to open /service/events: {}", e);
            return;
        }
    };

    let supervisor = Arc::new(Supervisor::new(events_file));

    let mut control_file = match File::open("/service/control") {
        Ok(f) => f,
        Err(e) => {
            eprintln!("[serviced]: Failed to open /service/control: {}", e);
            return;
        }
    };

    println!("[serviced]: Service manager active on /service/control");

    let mut stream_buf = Vec::new();
    let mut read_buf = [0u8; 1024];

    loop {
        let n = control_file.read(&mut read_buf).unwrap_or(0);
        if n > 0 {
            stream_buf.extend_from_slice(&read_buf[..n]);
            while let Some(cmd) = protocol::extract_next_command(&mut stream_buf) {
                match cmd {
                    protocol::Command::Start {
                        name,
                        restart,
                        argv,
                    } => {
                        println!("[serviced]: Received START for '{}'", name);
                        supervisor.start(name, restart, argv);
                    }
                    protocol::Command::Stop { name } => {
                        println!("[serviced]: Received STOP for '{}'", name);
                        supervisor.stop(&name);
                    }
                }
            }
        } else {
            thread::yield_now();
        }
    }
}
