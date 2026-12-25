mod rules;

use std::collections::{BTreeMap, HashMap};
use std::ffi::{c_char, c_void, CString};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;

use rules::{split_command, substitute_vars, Rule};

extern "C" {
    fn mkdir(path: *const u8, mode: u32) -> i32;
    fn mkfifo(path: *const u8, mode: u32) -> i32;
    fn open(path: *const c_char, flags: i32, ...) -> i32;
    fn read(fd: i32, buf: *mut c_void, count: usize) -> isize;
    fn close(fd: i32) -> i32;
    fn symlink(target: *const u8, linkpath: *const u8) -> i32;
}

fn ensure_dir_all(path: &str) {
    let mut current = String::new();
    for part in path.split('/').filter(|s| !s.is_empty()) {
        current.push('/');
        current.push_str(part);
        if let Ok(cpath) = CString::new(current.as_str()) {
            unsafe {
                mkdir(cpath.as_ptr() as *const u8, 0);
            }
        }
    }
}

/// Probe a path without following symlinks (HoneyOS O_SYMLINK = 0x1000).
/// Returns Some(target) if the path already exists, or None if it does not exist.
fn probe_symlink_target(path: &str) -> Option<String> {
    const O_RDONLY: i32 = 0;
    const O_SYMLINK: i32 = 0x1000;
    let cpath = CString::new(path).ok()?;
    let fd = unsafe { open(cpath.as_ptr(), O_RDONLY | O_SYMLINK) };
    if fd < 0 {
        return None;
    }
    let mut buf = [0u8; 256];
    let n = unsafe { read(fd, buf.as_mut_ptr() as *mut c_void, buf.len() - 1) };
    unsafe { close(fd) };
    if n > 0 {
        Some(String::from_utf8_lossy(&buf[..n as usize]).trim().to_string())
    } else {
        Some(String::new())
    }
}

/// Statelessly allocate and create a symlink in the VFS.
/// If `template` contains `%n`, picks the first unused index (or reuses an existing
/// symlink already pointing at `target`).
fn allocate_symlink(template: &str, target: &str) -> Option<String> {
    let chosen = if template.contains("%n") {
        let mut selected = None;
        for idx in 0..256 {
            let candidate = template.replace("%n", &idx.to_string());
            match probe_symlink_target(&candidate) {
                Some(existing) if existing == target => {
                    return Some(candidate);
                }
                Some(_) => continue,
                None => {
                    selected = Some(candidate);
                    break;
                }
            }
        }
        selected?
    } else {
        if let Some(existing) = probe_symlink_target(template) {
            if existing == target {
                return Some(template.to_string());
            }
            return None;
        }
        template.to_string()
    };

    if let Some(parent) = Path::new(&chosen).parent().and_then(|p| p.to_str()) {
        ensure_dir_all(parent);
    }
    let ctarget = CString::new(target).ok()?;
    let clink = CString::new(chosen.as_str()).ok()?;
    let rc = unsafe { symlink(ctarget.as_ptr() as *const u8, clink.as_ptr() as *const u8) };
    if rc == 0 {
        println!("Created symlink {} -> {}", chosen, target);
        Some(chosen)
    } else {
        None
    }
}

#[derive(Debug, Clone)]
pub struct DeviceRecord {
    pub devpath: String,
    pub pid: i32,
    pub subsystem: String,
    pub env: HashMap<String, String>,
}

fn matches_devpath_prefix(devpath: &str, prefix: &str) -> bool {
    let clean_prefix = prefix.trim_end_matches('/');
    if devpath == clean_prefix {
        return true;
    }
    let slash_prefix = format!("{}/", clean_prefix);
    devpath.starts_with(&slash_prefix)
}

fn devpath_to_service_name(devpath: &str) -> String {
    let clean = devpath.trim_matches('/');
    format!("dev-{}", clean.replace('/', "-"))
}

fn dump_state(registry: &BTreeMap<String, DeviceRecord>) {
    let mut content = String::new();
    for (devpath, record) in registry {
        content.push_str(&format!(
            "DEVPATH={} SUBSYSTEM={} PID={}",
            devpath, record.subsystem, record.pid
        ));
        let mut keys: Vec<&String> = record.env.keys().collect();
        keys.sort();
        for k in keys {
            if k != "DEVPATH" && k != "SUBSYSTEM" && k != "ACTION" && k != "PID" {
                if let Some(v) = record.env.get(k) {
                    content.push(' ');
                    content.push_str(k);
                    content.push('=');
                    content.push_str(v);
                }
            }
        }
        content.push('\n');
    }

    if let Ok(mut f) = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open("/run/devd/state")
    {
        let _ = f.write_all(content.as_bytes());
        let _ = f.flush();
    }
}

pub fn extract_next_event(buf: &mut Vec<u8>) -> Option<HashMap<String, String>> {
    let non_zero_pos = buf.iter().position(|&b| b != 0);
    match non_zero_pos {
        Some(0) => {}
        Some(pos) => {
            buf.drain(..pos);
        }
        None => {
            buf.clear();
            return None;
        }
    }

    let mut end_idx = None;
    for i in 0..buf.len().saturating_sub(1) {
        if buf[i] == 0 && buf[i + 1] == 0 {
            end_idx = Some(i);
            break;
        }
    }

    let end_idx = end_idx?;
    let payload = buf[..end_idx].to_vec();
    buf.drain(..end_idx + 2);

    let mut event = HashMap::new();
    for part in payload.split(|&b| b == 0) {
        if part.is_empty() {
            continue;
        }
        if let Ok(s) = std::str::from_utf8(part) {
            if let Some(eq_idx) = s.find('=') {
                let key = s[..eq_idx].trim().to_string();
                let val = s[eq_idx + 1..].trim().to_string();
                event.insert(key, val);
            }
        }
    }

    Some(event)
}

fn handle_event(
    event: &HashMap<String, String>,
    rules: &[Rule],
    registry: &Arc<Mutex<BTreeMap<String, DeviceRecord>>>,
) {
    let action = match event.get("ACTION") {
        Some(a) => a.as_str(),
        None => return,
    };
    let devpath = match event.get("DEVPATH") {
        Some(d) => d.as_str(),
        None => return,
    };

    println!("Event: ACTION={} DEVPATH={}", action, devpath);
    println!("{:?}", event);

    if action == "add" {
        for rule in rules {
            if rule.matches(event) {
                let mut enriched = event.clone();
                if let (Some(sym_template), Some(devname)) = (&rule.symlink, event.get("DEVNAME")) {
                    let expanded = substitute_vars(sym_template, &enriched);
                    if let Some(created) = allocate_symlink(&expanded, devname) {
                        let sym_name = created
                            .rsplit('/')
                            .next()
                            .unwrap_or(&created)
                            .to_string();
                        enriched.insert("SYMLINK".to_string(), created);
                        enriched.insert("SYMLINK_NAME".to_string(), sym_name);
                    }
                }

                if let Some(cmd_template) = &rule.run {
                    let cmd = substitute_vars(cmd_template, &enriched);
                    let cmd = cmd.trim();
                    if cmd.is_empty() {
                        // Explicitly configured to run nothing
                        break;
                    }

                    let args = split_command(cmd);
                    if args.is_empty() {
                        break;
                    }

                    let svc_name = devpath_to_service_name(devpath);
                    println!("Rule matched: starting service '{}' ({})", svc_name, cmd);

                    let mut payload = Vec::new();
                    payload.extend_from_slice(b"START\0");
                    payload.extend_from_slice(svc_name.as_bytes());
                    payload.push(0);
                    payload.extend_from_slice(b"RESTART=3\0");
                    payload.extend_from_slice(b"COMMAND\0");
                    for arg in &args {
                        payload.extend_from_slice(arg.as_bytes());
                        payload.push(0);
                    }
                    payload.push(0);

                    if let Ok(mut f) = OpenOptions::new().write(true).open("/service/control") {
                        let _ = f.write_all(&payload);
                        let _ = f.flush();
                    } else {
                        eprintln!("Failed to open /service/control for {}", svc_name);
                    }

                    let subsystem = enriched.get("SUBSYSTEM").cloned().unwrap_or_default();
                    let record = DeviceRecord {
                        devpath: devpath.to_string(),
                        pid: 0,
                        subsystem,
                        env: enriched,
                    };

                    {
                        let mut map = registry.lock().unwrap();
                        map.insert(devpath.to_string(), record);
                        dump_state(&map);
                    }

                    break;
                }
            }
        }
    } else if action == "remove" {
        println!("Cascading teardown for prefix {}", devpath);
        let mut to_remove = Vec::new();
        {
            let map = registry.lock().unwrap();
            for (path, record) in map.iter() {
                if matches_devpath_prefix(path, devpath) {
                    to_remove.push((path.clone(), record.pid));
                }
            }
        }

        let mut map = registry.lock().unwrap();
        let mut changed = false;
        for (path, _pid) in to_remove {
            let svc_name = devpath_to_service_name(&path);
            println!("Tearing down service {} for device {}", svc_name, path);
            let mut payload = Vec::new();
            payload.extend_from_slice(b"STOP\0");
            payload.extend_from_slice(svc_name.as_bytes());
            payload.push(0);
            payload.push(0);

            if let Ok(mut f) = OpenOptions::new().write(true).open("/service/control") {
                let _ = f.write_all(&payload);
                let _ = f.flush();
            }

            map.remove(&path);
            changed = true;
        }

        if changed {
            dump_state(&map);
        }
    }

    let _ = std::io::stdout().flush();
}

fn main() {
    // 1. Ensure required directories and FIFO exist
    unsafe {
        mkdir(b"/dev\0".as_ptr(), 0);
        mkfifo(b"/dev/uevent\0".as_ptr(), 0);
        mkdir(b"/run\0".as_ptr(), 0);
        mkdir(b"/run/devd\0".as_ptr(), 0);
    }

    // 2. Ingest rules and initialize device registry
    let rules = rules::load_rules();
    let registry: Arc<Mutex<BTreeMap<String, DeviceRecord>>> =
        Arc::new(Mutex::new(BTreeMap::new()));

    // 3. Atomically dump initial empty state
    {
        let map = registry.lock().unwrap();
        dump_state(&map);
    }

    // 4. Open /dev/uevent FIFO before signaling ready
    let mut uevent_file = match File::open("/dev/uevent") {
        Ok(f) => f,
        Err(e) => {
            eprintln!("Failed to open /dev/uevent: {}", e);
            return;
        }
    };

    // 5. Handshake: Print "ready" and flush
    println!("ready");
    std::io::stdout().flush().unwrap();

    // 6. Event loop
    let mut stream_buf = Vec::new();
    let mut read_buf = [0u8; 4096];

    loop {
        let n = uevent_file.read(&mut read_buf).unwrap_or(0);
        if n > 0 {
            stream_buf.extend_from_slice(&read_buf[..n]);
            while let Some(event) = extract_next_event(&mut stream_buf) {
                if !event.is_empty() {
                    handle_event(&event, &rules, &registry);
                }
            }
        } else {
            thread::yield_now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_next_event() {
        let mut buf = b"ACTION=add\0DEVPATH=/devices/pci/0:14.0\0SUBSYSTEM=pci\0\0".to_vec();
        let ev = extract_next_event(&mut buf).unwrap();
        assert_eq!(ev.get("ACTION").unwrap(), "add");
        assert_eq!(ev.get("DEVPATH").unwrap(), "/devices/pci/0:14.0");
        assert_eq!(ev.get("SUBSYSTEM").unwrap(), "pci");
        assert!(buf.is_empty());
    }

    #[test]
    fn test_extract_multiple_events() {
        let mut buf = b"ACTION=add\0DEVPATH=foo\0\0ACTION=remove\0DEVPATH=foo\0\0".to_vec();
        let ev1 = extract_next_event(&mut buf).unwrap();
        assert_eq!(ev1.get("ACTION").unwrap(), "add");
        let ev2 = extract_next_event(&mut buf).unwrap();
        assert_eq!(ev2.get("ACTION").unwrap(), "remove");
        assert!(buf.is_empty());
    }

    #[test]
    fn test_matches_devpath_prefix() {
        assert!(matches_devpath_prefix("/devices/pci/0:14.0", "/devices/pci/0:14.0"));
        assert!(matches_devpath_prefix("/devices/pci/0:14.0/usb1", "/devices/pci/0:14.0"));
        assert!(matches_devpath_prefix("/devices/pci/0:14.0/usb1/1-1", "/devices/pci/0:14.0"));
        assert!(!matches_devpath_prefix("/devices/pci/0:14.0_suffix", "/devices/pci/0:14.0"));
        assert!(!matches_devpath_prefix("/devices/pci/0:15.0", "/devices/pci/0:14.0"));
    }
}
