use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::thread;

fn attach_service_logger(
    name: &str,
    console: Arc<Mutex<File>>,
    tracked: Arc<Mutex<HashSet<String>>>,
) {
    {
        let mut set = tracked.lock().unwrap();
        if !set.insert(name.to_string()) {
            return; // Already attached
        }
    }

    let name = name.to_string();
    thread::spawn(move || {
        let stdout_path = format!("/service/{}/stdout", name);
        let mut attempts = 0;
        let mut file = loop {
            if let Ok(f) = File::open(&stdout_path) {
                break f;
            }
            attempts += 1;
            if attempts > 50 {
                // Give up if directory/FIFO doesn't exist
                let mut set = tracked.lock().unwrap();
                set.remove(&name);
                return;
            }
            thread::yield_now();
        };

        let mut buf = [0u8; 512];
        let mut line = Vec::new();

        loop {
            let n = file.read(&mut buf).unwrap_or(0);
            if n == 0 {
                thread::yield_now();
                continue;
            }

            for &b in &buf[..n] {
                if b == b'\n' {
                    let s = String::from_utf8_lossy(&line);
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        let msg = format!("[{:<8}]: {}\r\n", name, trimmed);
                        if let Ok(mut out) = console.lock() {
                            let _ = out.write_all(msg.as_bytes());
                            let _ = out.flush();
                        }
                    }
                    line.clear();
                } else if b != b'\r' {
                    line.push(b);
                }
            }
        }
    });
}

fn main() {
    // 1. Wait for console output to become accessible
    let console = loop {
        if let Ok(f) = OpenOptions::new().write(true).open("/dev/tty1/out") {
            break Arc::new(Mutex::new(f));
        }
        thread::yield_now();
    };

    let tracked = Arc::new(Mutex::new(HashSet::new()));

    // 2. Scan existing services in /service (if any started before logd)
    if let Ok(entries) = fs::read_dir("/service") {
        for entry in entries.flatten() {
            if let Ok(file_type) = entry.file_type() {
                if file_type.is_dir() {
                    if let Ok(fname) = entry.file_name().into_string() {
                        if fname != "." && fname != ".." {
                            attach_service_logger(&fname, console.clone(), tracked.clone());
                        }
                    }
                }
            }
        }
    }

    // 3. Open /service/events
    let mut events_file = loop {
        if let Ok(f) = File::open("/service/events") {
            break f;
        }
        thread::yield_now();
    };

    println!("[logd    ]: Central logger attached to /service/events");

    // 4. Continuously listen for service lifecycle events
    let mut buf = [0u8; 256];
    let mut line = Vec::new();

    loop {
        let n = events_file.read(&mut buf).unwrap_or(0);
        if n > 0 {
            for &b in &buf[..n] {
                if b == b'\n' {
                    let s = String::from_utf8_lossy(&line);
                    let trimmed = s.trim();
                    if let Some(svc_name) = trimmed.strip_prefix("START ") {
                        let svc = svc_name.trim();
                        if !svc.is_empty() {
                            attach_service_logger(svc, console.clone(), tracked.clone());
                        }
                    }
                    line.clear();
                } else if b != b'\r' {
                    line.push(b);
                }
            }
        } else {
            thread::yield_now();
        }
    }
}
