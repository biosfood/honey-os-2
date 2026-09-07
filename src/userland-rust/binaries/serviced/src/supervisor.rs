use std::collections::HashMap;
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::thread;

extern "C" {
    fn mkdir(path: *const u8, mode: u32) -> i32;
    fn mkfifo(path: *const u8, mode: u32) -> i32;
    fn pipe(pipefd: *mut i32) -> i32;
    fn fork() -> i32;
    fn execv(path: *const u8, argv: *const *const u8) -> i32;
    fn exit(status: i32) -> !;
    fn dup2(oldfd: i32, newfd: i32) -> i32;
    fn close(fd: i32) -> i32;
    fn open(path: *const u8, flags: i32, ...) -> i32;
    fn read(fd: i32, buf: *mut u8, count: usize) -> isize;
}

#[derive(Debug)]
pub struct ServiceState {
    pub name: String,
    pub argv: Vec<String>,
    pub pid: i32,
    pub max_restarts: u32,
    pub restarts_remaining: u32,
    pub stopped_intentionally: bool,
}

pub struct Supervisor {
    pub services: Arc<Mutex<HashMap<String, Arc<Mutex<ServiceState>>>>>,
    pub events_file: Arc<Mutex<File>>,
}

fn c_str(s: &str) -> Vec<u8> {
    let mut bytes = s.as_bytes().to_vec();
    bytes.push(0);
    bytes
}

impl Supervisor {
    pub fn new(events_file: File) -> Self {
        Supervisor {
            services: Arc::new(Mutex::new(HashMap::new())),
            events_file: Arc::new(Mutex::new(events_file)),
        }
    }

    pub fn broadcast_event(&self, event: &str) {
        if let Ok(mut f) = self.events_file.lock() {
            let _ = f.write_all(event.as_bytes());
            let _ = f.flush();
        }
    }

    pub fn update_status(&self, name: &str, status: &str) {
        let status_path = format!("/service/{}/status", name);
        if let Ok(mut f) = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&status_path)
        {
            let _ = f.write_all(format!("{}\n", status).as_bytes());
            let _ = f.flush();
        }
    }

    pub fn start(&self, name: String, restart: u32, argv: Vec<String>) {
        {
            let mut map = self.services.lock().unwrap();
            if let Some(existing) = map.get(&name) {
                let state = existing.lock().unwrap();
                if state.pid > 0 {
                    println!("[serviced]: Service '{}' is already running (PID {})", name, state.pid);
                    return;
                }
            }

            let state = Arc::new(Mutex::new(ServiceState {
                name: name.clone(),
                argv: argv.clone(),
                pid: -1,
                max_restarts: restart,
                restarts_remaining: restart,
                stopped_intentionally: false,
            }));
            map.insert(name.clone(), state);
        }

        // Create service directory structure in /service
        let svc_dir = format!("/service/{}", name);
        unsafe {
            mkdir(c_str(&svc_dir).as_ptr(), 0o755);
            mkfifo(c_str(&format!("{}/stdin", svc_dir)).as_ptr(), 0o666);
            mkfifo(c_str(&format!("{}/stdout", svc_dir)).as_ptr(), 0o666);
            mkfifo(c_str(&format!("{}/stderr", svc_dir)).as_ptr(), 0o666);
            mkfifo(c_str(&format!("{}/ready", svc_dir)).as_ptr(), 0o666);
            mkdir(c_str(&format!("{}/scratch", svc_dir)).as_ptr(), 0o755);
        }

        self.update_status(&name, "STARTING");
        self.broadcast_event(&format!("START {}\n", name));

        let service_arc = {
            let map = self.services.lock().unwrap();
            map.get(&name).unwrap().clone()
        };

        let events_file = self.events_file.clone();
        let name_clone = name.clone();

        thread::spawn(move || {
            let mut is_first = true;

            loop {
                let (_restarts_left, intentional_stop) = {
                    let mut st = service_arc.lock().unwrap();
                    if is_first {
                        is_first = false;
                        (st.restarts_remaining, st.stopped_intentionally)
                    } else {
                        if st.restarts_remaining > 0 {
                            st.restarts_remaining -= 1;
                        }
                        (st.restarts_remaining, st.stopped_intentionally)
                    }
                };

                if intentional_stop {
                    update_status_direct(&name_clone, "STOPPED");
                    broadcast_direct(&events_file, &format!("STOPPED {}\n", name_clone));
                    break;
                }

                let mut pipe_fds = [0i32; 2];
                if unsafe { pipe(pipe_fds.as_mut_ptr()) } < 0 {
                    eprintln!("[serviced]: pipe() failed for {}", name_clone);
                    break;
                }

                let pid = unsafe { fork() };
                if pid == 0 {
                    // In child process:
                    unsafe {
                        close(pipe_fds[0]);
                        dup2(pipe_fds[1], 1);
                        dup2(pipe_fds[1], 2);
                        close(pipe_fds[1]);

                        let in_path = CString::new(format!("/service/{}/stdin", name_clone)).unwrap();
                        let in_fd = open(in_path.as_ptr() as *const u8, 0);
                        if in_fd >= 0 {
                            dup2(in_fd, 0);
                            close(in_fd);
                        }

                        let c_args: Vec<CString> = argv
                            .iter()
                            .map(|a| CString::new(a.as_str()).unwrap_or_default())
                            .collect();
                        let mut c_argv: Vec<*const u8> =
                            c_args.iter().map(|a| a.as_ptr() as *const u8).collect();
                        c_argv.push(std::ptr::null());

                        let exec_path = CString::new(argv[0].as_str()).unwrap_or_default();
                        execv(exec_path.as_ptr() as *const u8, c_argv.as_ptr());
                        exit(127);
                    }
                } else if pid < 0 {
                    eprintln!("[serviced]: fork() failed for {}", name_clone);
                    unsafe {
                        close(pipe_fds[0]);
                        close(pipe_fds[1]);
                    }
                    break;
                }

                // In parent:
                unsafe {
                    close(pipe_fds[1]);
                }

                {
                    let mut st = service_arc.lock().unwrap();
                    st.pid = pid;
                }
                update_status_direct(&name_clone, &format!("RUNNING {}", pid));

                // Spawn output reader thread to forward stdout and detect "ready"
                let name_fwd = name_clone.clone();
                let ready_fifo_path = format!("/service/{}/ready", name_clone);
                let stdout_fifo_path = format!("/service/{}/stdout", name_clone);
                let events_tx = events_file.clone();
                let rfd = pipe_fds[0];

                let output_thread = thread::spawn(move || {
                    let mut buf = [0u8; 512];
                    let mut line = Vec::new();
                    let mut notified = false;
                    let mut out_fifo = OpenOptions::new().write(true).open(&stdout_fifo_path).ok();

                    loop {
                        let n = unsafe { read(rfd, buf.as_mut_ptr(), buf.len()) };
                        if n <= 0 {
                            break;
                        }
                        let n = n as usize;

                        // Forward to FIFO
                        if let Some(ref mut f) = out_fifo {
                            let _ = f.write_all(&buf[..n]);
                            let _ = f.flush();
                        } else {
                            if let Ok(mut f) = OpenOptions::new().write(true).open(&stdout_fifo_path) {
                                let _ = f.write_all(&buf[..n]);
                                let _ = f.flush();
                                out_fifo = Some(f);
                            }
                        }

                        // Inspect for ready\n
                        for &b in &buf[..n] {
                            if b == b'\n' {
                                let s = String::from_utf8_lossy(&line);
                                if !notified && (s.trim() == "ready" || s.trim() == "READY") {
                                    notified = true;
                                    if let Ok(mut rf) = OpenOptions::new().write(true).open(&ready_fifo_path) {
                                        let _ = rf.write_all(b"1\n");
                                        let _ = rf.flush();
                                    }
                                    broadcast_direct(&events_tx, &format!("READY {}\n", name_fwd));
                                }
                                line.clear();
                            } else if b != b'\r' {
                                line.push(b);
                            }
                        }
                    }
                    unsafe {
                        close(rfd);
                    }
                });

                // Wait for process exit by reading /proc/<pid>/status
                let proc_status_path = format!("/proc/{}/status", pid);
                let mut exit_code = -1;
                if let Ok(mut f) = File::open(&proc_status_path) {
                    let mut exit_buf = [0u8; 4];
                    if f.read_exact(&mut exit_buf).is_ok() {
                        exit_code = i32::from_le_bytes(exit_buf);
                    }
                }

                let _ = output_thread.join();

                let (intentional, remaining) = {
                    let mut st = service_arc.lock().unwrap();
                    st.pid = -1;
                    (st.stopped_intentionally, st.restarts_remaining)
                };

                if intentional {
                    update_status_direct(&name_clone, "STOPPED");
                    broadcast_direct(&events_file, &format!("STOPPED {}\n", name_clone));
                    break;
                }

                if remaining > 0 {
                    update_status_direct(&name_clone, &format!("RESTARTING attempt={}", remaining));
                    broadcast_direct(&events_file, &format!("RESTARTING {} {}\n", name_clone, remaining));
                    continue;
                } else {
                    update_status_direct(&name_clone, &format!("FAILED {}", exit_code));
                    broadcast_direct(&events_file, &format!("FAILED {} {}\n", name_clone, exit_code));
                    break;
                }
            }
        });
    }

    pub fn stop(&self, name: &str) {
        let svc_opt = {
            let map = self.services.lock().unwrap();
            map.get(name).cloned()
        };

        if let Some(svc) = svc_opt {
            let pid = {
                let mut st = svc.lock().unwrap();
                st.stopped_intentionally = true;
                st.pid
            };

            if pid > 0 {
                let status_file = format!("/proc/{}/status", pid);
                if let Ok(mut f) = OpenOptions::new().write(true).open(&status_file) {
                    let code: i32 = -1;
                    let _ = f.write_all(&code.to_le_bytes());
                    let _ = f.flush();
                }
            }
        }
    }
}

fn update_status_direct(name: &str, status: &str) {
    let status_path = format!("/service/{}/status", name);
    if let Ok(mut f) = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&status_path)
    {
        let _ = f.write_all(format!("{}\n", status).as_bytes());
        let _ = f.flush();
    }
}

fn broadcast_direct(events_file: &Arc<Mutex<File>>, event: &str) {
    if let Ok(mut f) = events_file.lock() {
        let _ = f.write_all(event.as_bytes());
        let _ = f.flush();
    }
}
