use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::thread;

use honeyos_userfs::{FileType, OpenReply, Request, UserFsMount};

const ENOENT: i32 = 2;
const EBADF: i32 = 9;

enum HandleState {
    Static(Vec<u8>),
    Buffer(Vec<u8>),
}

struct TestServer {
    next_handle: u64,
    handles: HashMap<u64, HandleState>,
    closed_count: usize,
}

impl TestServer {
    fn new() -> Self {
        Self {
            next_handle: 1,
            handles: HashMap::new(),
            closed_count: 0,
        }
    }

    fn alloc_handle(&mut self, state: HandleState) -> u64 {
        let h = self.next_handle;
        self.next_handle += 1;
        self.handles.insert(h, state);
        h
    }

    fn run(mut self, mut mount: UserFsMount) -> usize {
        loop {
            let req = match mount.next_request() {
                Ok(r) => r,
                Err(_) => break,
            };

            match req {
                Request::Open { req_id, path, .. } => {
                    if path == "/" {
                        let h = self.alloc_handle(HandleState::Static(Vec::new()));
                        let _ = mount.reply_open(
                            req_id,
                            OpenReply {
                                handle: h,
                                file_type: FileType::Directory,
                                file_size: 0,
                            },
                        );
                    } else if path == "/shutdown" {
                        let h = self.alloc_handle(HandleState::Static(Vec::new()));
                        let _ = mount.reply_open(
                            req_id,
                            OpenReply {
                                handle: h,
                                file_type: FileType::File,
                                file_size: 0,
                            },
                        );
                        break;
                    } else if let Some(rest) = path.strip_prefix("/echo/") {
                        let bytes = rest.as_bytes().to_vec();
                        let len = bytes.len() as u32;
                        let h = self.alloc_handle(HandleState::Static(bytes));
                        let _ = mount.reply_open(
                            req_id,
                            OpenReply {
                                handle: h,
                                file_type: FileType::File,
                                file_size: len,
                            },
                        );
                    } else if path.starts_with("/rw/") {
                        let h = self.alloc_handle(HandleState::Buffer(Vec::new()));
                        let _ = mount.reply_open(
                            req_id,
                            OpenReply {
                                handle: h,
                                file_type: FileType::File,
                                file_size: 0,
                            },
                        );
                    } else {
                        let _ = mount.reply_err(req_id, ENOENT);
                    }
                }
                Request::Read {
                    req_id,
                    handle,
                    offset,
                    size,
                } => match self.handles.get(&handle) {
                    Some(HandleState::Static(data)) | Some(HandleState::Buffer(data)) => {
                        let start = (offset as usize).min(data.len());
                        let end = (start + size as usize).min(data.len());
                        let _ = mount.reply_read(req_id, &data[start..end]);
                    }
                    None => {
                        let _ = mount.reply_err(req_id, EBADF);
                    }
                },
                Request::Write {
                    req_id,
                    handle,
                    offset,
                    data,
                } => match self.handles.get_mut(&handle) {
                    Some(HandleState::Buffer(buf)) => {
                        let start = offset as usize;
                        let end = start + data.len();
                        if end > buf.len() {
                            buf.resize(end, 0);
                        }
                        buf[start..end].copy_from_slice(&data);
                        let _ = mount.reply_write(req_id, data.len() as u32);
                    }
                    _ => {
                        let _ = mount.reply_err(req_id, EBADF);
                    }
                },
                Request::Close { handle, .. } => {
                    if self.handles.remove(&handle).is_some() {
                        self.closed_count += 1;
                    }
                }
            }
        }
        // Dropping `mount` closes the control fd and unmounts `/test/userfs`
        drop(mount);
        self.closed_count
    }
}

fn main() {
    println!("starting userfs self-test");

    let mount = UserFsMount::mount("/test/userfs").expect("failed to mount /test/userfs");

    let server_thread = thread::spawn(move || TestServer::new().run(mount));

    // 1. Dynamic nested path (like /net/tcp/8.8.8.8/80)
    let mut f = fs::File::open("/test/userfs/echo/8.8.8.8/80").expect("open dynamic echo failed");
    let mut buf = [0u8; 64];
    let n = f.read(&mut buf).expect("read dynamic echo failed");
    let got = std::str::from_utf8(&buf[..n]).unwrap();
    assert_eq!(got, "8.8.8.8/80", "unexpected echo payload: {}", got);
    drop(f);
    println!("PASS: dynamic path /test/userfs/echo/8.8.8.8/80 -> '{}'", got);

    // 2. Per-open independent handles (two opens of the same path stay isolated)
    let mut a = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/test/userfs/rw/conn")
        .expect("open rw #1 failed");
    let mut b = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/test/userfs/rw/conn")
        .expect("open rw #2 failed");

    a.write_all(b"alpha").expect("write #1 failed");
    b.write_all(b"beta").expect("write #2 failed");
    a.seek(SeekFrom::Start(0)).expect("seek #1 failed");
    b.seek(SeekFrom::Start(0)).expect("seek #2 failed");

    let mut ba = [0u8; 16];
    let mut bb = [0u8; 16];
    let na = a.read(&mut ba).expect("read #1 failed");
    let nb = b.read(&mut bb).expect("read #2 failed");
    assert_eq!(&ba[..na], b"alpha");
    assert_eq!(&bb[..nb], b"beta");
    drop(a);
    drop(b);
    println!("PASS: per-open isolated read/write handles");

    // 3. Error propagation for unknown path
    assert!(
        fs::File::open("/test/userfs/does_not_exist").is_err(),
        "expected missing path to fail"
    );
    println!("PASS: missing path returns error");

    // 4. Duplicate mount rejection
    assert!(
        UserFsMount::mount("/test/userfs").is_err(),
        "expected duplicate mount to fail"
    );
    println!("PASS: duplicate mount rejected");

    // 5. Clean unmount on control fd close + re-mount
    let shutdown_fd = fs::File::open("/test/userfs/shutdown").expect("open shutdown failed");
    drop(shutdown_fd);
    let closed_count = server_thread.join().expect("server thread panicked");
    println!("PASS: server exited cleanly (closed {} handles)", closed_count);

    match fs::File::open("/test/userfs/echo/after") {
        Ok(_) => println!("FAIL: open after unmount unexpectedly succeeded"),
        Err(e) => println!("PASS: open after unmount failed as expected ({})", e),
    }
    match UserFsMount::mount("/test/userfs") {
        Ok(remount) => {
            drop(remount);
            println!("PASS: remounted and unmounted cleanly");
        }
        Err(e) => println!("FAIL: remount after unmount failed ({})", e),
    }

    println!("ready");
    let _ = std::io::stdout().flush();
}
