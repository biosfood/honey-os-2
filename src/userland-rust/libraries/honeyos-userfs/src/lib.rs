use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex};

pub const OP_OPEN: u32 = 1;
pub const OP_READ: u32 = 2;
pub const OP_WRITE: u32 = 3;
pub const OP_CLOSE: u32 = 4;

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    Directory = 0,
    Symlink = 1,
    File = 2,
    Fifo = 3,
    Socket = 4,
    Link = 5,
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
struct RawRequestHeader {
    req_id: u32,
    op: u32,
    handle: u64,
    offset: u32,
    size: u32,
    flags: u32,
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
struct RawResponseHeader {
    req_id: u32,
    status: i32,
    handle: u64,
    file_type: u32,
    file_size: u32,
    payload_len: u32,
}

#[derive(Debug, Clone)]
pub enum Request {
    Open {
        req_id: u32,
        path: String,
        flags: u32,
    },
    Read {
        req_id: u32,
        handle: u64,
        offset: u32,
        size: u32,
    },
    Write {
        req_id: u32,
        handle: u64,
        offset: u32,
        data: Vec<u8>,
    },
    Close {
        req_id: u32,
        handle: u64,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct OpenReply {
    pub handle: u64,
    pub file_type: FileType,
    pub file_size: u32,
}

pub trait UserFsHandler {
    fn open(&mut self, path: &str, flags: u32) -> Result<OpenReply, i32>;
    fn read(&mut self, handle: u64, offset: u32, size: u32) -> Result<Vec<u8>, i32>;
    fn write(&mut self, handle: u64, offset: u32, data: &[u8]) -> Result<u32, i32>;
    fn close(&mut self, handle: u64);
}

/// Thread-safe handle for sending responses to in-flight VFS requests from any thread.
#[derive(Clone)]
pub struct UserFsResponder {
    file: Arc<File>,
    write_lock: Arc<Mutex<()>>,
}

impl UserFsResponder {
    fn send_response(&self, hdr: RawResponseHeader, payload: &[u8]) -> io::Result<()> {
        let hdr_len = core::mem::size_of::<RawResponseHeader>();
        let mut buf = Vec::with_capacity(hdr_len + payload.len());
        let hdr_slice = unsafe {
            core::slice::from_raw_parts(&hdr as *const RawResponseHeader as *const u8, hdr_len)
        };
        buf.extend_from_slice(hdr_slice);
        buf.extend_from_slice(payload);
        let _guard = self.write_lock.lock().unwrap();
        let mut f = &*self.file;
        f.write_all(&buf)
    }

    pub fn reply_open(&self, req_id: u32, reply: OpenReply) -> io::Result<()> {
        self.send_response(
            RawResponseHeader {
                req_id,
                status: 0,
                handle: reply.handle,
                file_type: reply.file_type as u32,
                file_size: reply.file_size,
                payload_len: 0,
            },
            &[],
        )
    }

    pub fn reply_read(&self, req_id: u32, data: &[u8]) -> io::Result<()> {
        self.send_response(
            RawResponseHeader {
                req_id,
                status: data.len() as i32,
                handle: 0,
                file_type: 0,
                file_size: 0,
                payload_len: data.len() as u32,
            },
            data,
        )
    }

    pub fn reply_write(&self, req_id: u32, bytes_written: u32) -> io::Result<()> {
        self.send_response(
            RawResponseHeader {
                req_id,
                status: bytes_written as i32,
                handle: 0,
                file_type: 0,
                file_size: 0,
                payload_len: 0,
            },
            &[],
        )
    }

    pub fn reply_err(&self, req_id: u32, errno: i32) -> io::Result<()> {
        let status = if errno > 0 { -errno } else { errno };
        self.send_response(
            RawResponseHeader {
                req_id,
                status,
                handle: 0,
                file_type: 0,
                file_size: 0,
                payload_len: 0,
            },
            &[],
        )
    }
}

pub struct UserFsMount {
    file: Arc<File>,
    responder: UserFsResponder,
}

impl UserFsMount {
    /// Mount a userspace filesystem at `mount_point` (e.g. `"/net"` or `"/dev/net/eth0"`).
    /// Opens `/kernel/mount/<mount_point>` and returns the bidirectional control channel.
    /// Dropping the returned `UserFsMount` (and any cloned `UserFsResponder`s) closes the fd
    /// and unmounts the filesystem.
    pub fn mount(mount_point: &str) -> io::Result<Self> {
        let trimmed = mount_point.trim_matches('/');
        if trimmed.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "mount point cannot be empty or root",
            ));
        }
        let ctrl_path = format!("/kernel/mount/{}", trimmed);
        let file = Arc::new(OpenOptions::new().read(true).write(true).open(&ctrl_path)?);
        let responder = UserFsResponder {
            file: Arc::clone(&file),
            write_lock: Arc::new(Mutex::new(())),
        };
        Ok(Self { file, responder })
    }

    /// Obtain a thread-safe cloneable responder for replying to requests out-of-order
    /// from background threads (e.g., IRQ handlers or RX loops).
    pub fn responder(&self) -> UserFsResponder {
        self.responder.clone()
    }

    /// Block until the next VFS request arrives from the kernel.
    pub fn next_request(&mut self) -> io::Result<Request> {
        let mut f = &*self.file;
        let mut hdr_bytes = [0u8; core::mem::size_of::<RawRequestHeader>()];
        f.read_exact(&mut hdr_bytes)?;
        let hdr: RawRequestHeader =
            unsafe { core::ptr::read_unaligned(hdr_bytes.as_ptr() as *const _) };

        let req_id = hdr.req_id;
        let op = hdr.op;
        let handle = hdr.handle;
        let offset = hdr.offset;
        let size = hdr.size;
        let flags = hdr.flags;

        match op {
            OP_OPEN => {
                let mut path_bytes = vec![0u8; size as usize];
                if size > 0 {
                    f.read_exact(&mut path_bytes)?;
                }
                let path = String::from_utf8_lossy(&path_bytes).into_owned();
                Ok(Request::Open {
                    req_id,
                    path,
                    flags,
                })
            }
            OP_READ => Ok(Request::Read {
                req_id,
                handle,
                offset,
                size,
            }),
            OP_WRITE => {
                let mut data = vec![0u8; size as usize];
                if size > 0 {
                    f.read_exact(&mut data)?;
                }
                Ok(Request::Write {
                    req_id,
                    handle,
                    offset,
                    data,
                })
            }
            OP_CLOSE => Ok(Request::Close { req_id, handle }),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown userfs op: {}", op),
            )),
        }
    }

    pub fn reply_open(&mut self, req_id: u32, reply: OpenReply) -> io::Result<()> {
        self.responder.reply_open(req_id, reply)
    }

    pub fn reply_read(&mut self, req_id: u32, data: &[u8]) -> io::Result<()> {
        self.responder.reply_read(req_id, data)
    }

    pub fn reply_write(&mut self, req_id: u32, bytes_written: u32) -> io::Result<()> {
        self.responder.reply_write(req_id, bytes_written)
    }

    pub fn reply_err(&mut self, req_id: u32, errno: i32) -> io::Result<()> {
        self.responder.reply_err(req_id, errno)
    }

    /// Run a synchronous request-response loop against a `UserFsHandler`.
    pub fn serve<H: UserFsHandler>(&mut self, handler: &mut H) -> io::Result<()> {
        loop {
            match self.next_request()? {
                Request::Open {
                    req_id,
                    path,
                    flags,
                } => match handler.open(&path, flags) {
                    Ok(reply) => self.reply_open(req_id, reply)?,
                    Err(e) => self.reply_err(req_id, e)?,
                },
                Request::Read {
                    req_id,
                    handle,
                    offset,
                    size,
                } => match handler.read(handle, offset, size) {
                    Ok(data) => self.reply_read(req_id, &data)?,
                    Err(e) => self.reply_err(req_id, e)?,
                },
                Request::Write {
                    req_id,
                    handle,
                    offset,
                    data,
                } => match handler.write(handle, offset, &data) {
                    Ok(n) => self.reply_write(req_id, n)?,
                    Err(e) => self.reply_err(req_id, e)?,
                },
                Request::Close { handle, .. } => {
                    handler.close(handle);
                }
            }
        }
    }
}
