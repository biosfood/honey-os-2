use std::collections::{HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::ptr::{null_mut, read_volatile, write_volatile};
use std::sync::atomic::{fence, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use honeyos_dma::DmaBuffer;
use honeyos_pci::PciDevice;
use honeyos_pic::IrqSubscription;
use honeyos_userfs::{FileType, OpenReply, Request, UserFsMount, UserFsResponder};

const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_SHARED: i32 = 1;

const ENOENT: i32 = 2;
const EBADF: i32 = 9;
const EINVAL: i32 = 22;

extern "C" {
    fn mmap(
        addr: *mut u8,
        length: usize,
        prot: i32,
        flags: i32,
        fd: i32,
        offset: i64,
    ) -> *mut u8;
    fn munmap(addr: *mut u8, length: usize) -> i32;
}

// Intel 82540EM (e1000) MMIO registers
const REG_CTRL: usize = 0x0000;
const REG_STATUS: usize = 0x0008;
const REG_EERD: usize = 0x0014;
const REG_ICR: usize = 0x00C0;
const REG_IMS: usize = 0x00D0;
const REG_IMC: usize = 0x00D8;
const REG_RCTL: usize = 0x0100;
const REG_TCTL: usize = 0x0400;
const REG_TIPG: usize = 0x0410;
const REG_RDBAL: usize = 0x2800;
const REG_RDBAH: usize = 0x2804;
const REG_RDLEN: usize = 0x2808;
const REG_RDH: usize = 0x2810;
const REG_RDT: usize = 0x2818;
const REG_TDBAL: usize = 0x3800;
const REG_TDBAH: usize = 0x3804;
const REG_TDLEN: usize = 0x3808;
const REG_TDH: usize = 0x3810;
const REG_TDT: usize = 0x3818;
const REG_MTA_BASE: usize = 0x5200;
const REG_RAL0: usize = 0x5400;
const REG_RAH0: usize = 0x5404;

// Control register bits
const CTRL_ASDE: u32 = 1 << 5;
const CTRL_SLU: u32 = 1 << 6;
const CTRL_RST: u32 = 1 << 26;

// Receive control bits
const RCTL_EN: u32 = 1 << 1;
const RCTL_BAM: u32 = 1 << 15;
const RCTL_BSIZE_2048: u32 = 0 << 16;
const RCTL_SECRC: u32 = 1 << 26;

// Transmit control bits
const TCTL_EN: u32 = 1 << 1;
const TCTL_PSP: u32 = 1 << 3;
const TCTL_CT_SHIFT: u32 = 4;
const TCTL_COLD_SHIFT: u32 = 12;

// Interrupt mask bits
const IMS_LSC: u32 = 1 << 2;
const IMS_RXDMT0: u32 = 1 << 4;
const IMS_RXO: u32 = 1 << 6;
const IMS_RXT0: u32 = 1 << 7;

// Descriptor flags
const RXD_STAT_DD: u8 = 1 << 0;
const TXD_CMD_EOP: u8 = 1 << 0;
const TXD_CMD_IFCS: u8 = 1 << 1;
const TXD_CMD_RS: u8 = 1 << 3;
const TXD_STAT_DD: u8 = 1 << 0;

const RX_DESC_COUNT: usize = 32;
const TX_DESC_COUNT: usize = 32;
const MAX_FRAME_SIZE: usize = 2048;

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct RxDesc {
    addr: u64,
    length: u16,
    checksum: u16,
    status: u8,
    errors: u8,
    special: u16,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct TxDesc {
    addr: u64,
    length: u16,
    cso: u8,
    cmd: u8,
    status: u8,
    css: u8,
    special: u16,
}

struct MmioRegion {
    base: *mut u8,
    size: usize,
}

unsafe impl Send for MmioRegion {}
unsafe impl Sync for MmioRegion {}

impl MmioRegion {
    fn map(phys_base: u32, size: u32) -> Result<Self, String> {
        let path = format!("/kernel/mem/0x{:x}+0x{:x}", phys_base, size);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| format!("Failed to open {}: {}", path, e))?;
        let virt = unsafe {
            mmap(
                null_mut(),
                size as usize,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if virt == (-1isize as *mut u8) || virt.is_null() {
            return Err(format!("mmap failed for {}", path));
        }
        Ok(Self {
            base: virt,
            size: size as usize,
        })
    }

    #[inline]
    fn read32(&self, offset: usize) -> u32 {
        unsafe { read_volatile(self.base.add(offset) as *const u32) }
    }

    #[inline]
    fn write32(&self, offset: usize, val: u32) {
        unsafe { write_volatile(self.base.add(offset) as *mut u32, val) }
    }
}

impl Drop for MmioRegion {
    fn drop(&mut self) {
        unsafe {
            munmap(self.base, self.size);
        }
    }
}

struct E1000Device {
    mmio: MmioRegion,
    mac: [u8; 6],
    rx_ring: DmaBuffer,
    rx_bufs: Vec<DmaBuffer>,
    rx_cur: usize,
    tx_ring: DmaBuffer,
    tx_bufs: Vec<DmaBuffer>,
    tx_cur: usize,
    rx_queue: VecDeque<Vec<u8>>,
    pending_reads: VecDeque<(u32, u32)>,
}

impl E1000Device {
    fn new(pci_dev: &PciDevice) -> Result<Self, String> {
        let bar = pci_dev
            .bars
            .iter()
            .find(|b| b.index == 0)
            .or_else(|| pci_dev.bars.first())
            .ok_or_else(|| "e1000 has no MMIO BAR".to_string())?;

        println!(
            "Mapping e1000 BAR{} at 0x{:x} (size 0x{:x})",
            bar.index, bar.phys_base, bar.size
        );
        let mmio = MmioRegion::map(bar.phys_base, bar.size)?;

        // Disable interrupts and reset NIC
        mmio.write32(REG_IMC, 0xFFFF_FFFF);
        let _ = mmio.read32(REG_ICR);

        mmio.write32(REG_CTRL, mmio.read32(REG_CTRL) | CTRL_RST);
        for _ in 0..1000 {
            if (mmio.read32(REG_CTRL) & CTRL_RST) == 0 {
                break;
            }
            thread::yield_now();
        }
        mmio.write32(REG_IMC, 0xFFFF_FFFF);
        let _ = mmio.read32(REG_ICR);

        // Set Link Up + Auto-Speed Detection
        mmio.write32(REG_CTRL, CTRL_SLU | CTRL_ASDE);

        // Read MAC address (RAL0/RAH0 first, EEPROM fallback)
        let mac = Self::read_mac(&mmio);
        let ral = (mac[0] as u32)
            | ((mac[1] as u32) << 8)
            | ((mac[2] as u32) << 16)
            | ((mac[3] as u32) << 24);
        let rah = (mac[4] as u32) | ((mac[5] as u32) << 8) | (1 << 31);
        mmio.write32(REG_RAL0, ral);
        mmio.write32(REG_RAH0, rah);

        // Clear multicast table
        for i in 0..128 {
            mmio.write32(REG_MTA_BASE + i * 4, 0);
        }

        // Allocate RX ring + buffers
        let rx_ring = DmaBuffer::allocate(1)?;
        let mut rx_bufs = Vec::with_capacity(RX_DESC_COUNT);
        let rx_descs = rx_ring.virt_ptr() as *mut RxDesc;
        for i in 0..RX_DESC_COUNT {
            let buf = DmaBuffer::allocate(1)?;
            let desc = RxDesc {
                addr: buf.phys_addr() as u64,
                length: 0,
                checksum: 0,
                status: 0,
                errors: 0,
                special: 0,
            };
            unsafe {
                write_volatile(rx_descs.add(i), desc);
            }
            rx_bufs.push(buf);
        }

        mmio.write32(REG_RDBAL, rx_ring.phys_addr());
        mmio.write32(REG_RDBAH, 0);
        mmio.write32(REG_RDLEN, (RX_DESC_COUNT * core::mem::size_of::<RxDesc>()) as u32);
        mmio.write32(REG_RDH, 0);
        mmio.write32(REG_RDT, (RX_DESC_COUNT - 1) as u32);

        // Allocate TX ring + buffers
        let tx_ring = DmaBuffer::allocate(1)?;
        let mut tx_bufs = Vec::with_capacity(TX_DESC_COUNT);
        let tx_descs = tx_ring.virt_ptr() as *mut TxDesc;
        for i in 0..TX_DESC_COUNT {
            let buf = DmaBuffer::allocate(1)?;
            let desc = TxDesc {
                addr: buf.phys_addr() as u64,
                length: 0,
                cso: 0,
                cmd: 0,
                status: TXD_STAT_DD,
                css: 0,
                special: 0,
            };
            unsafe {
                write_volatile(tx_descs.add(i), desc);
            }
            tx_bufs.push(buf);
        }

        mmio.write32(REG_TDBAL, tx_ring.phys_addr());
        mmio.write32(REG_TDBAH, 0);
        mmio.write32(REG_TDLEN, (TX_DESC_COUNT * core::mem::size_of::<TxDesc>()) as u32);
        mmio.write32(REG_TDH, 0);
        mmio.write32(REG_TDT, 0);

        // Enable RX and TX
        mmio.write32(REG_RCTL, RCTL_EN | RCTL_BAM | RCTL_BSIZE_2048 | RCTL_SECRC);
        mmio.write32(REG_TIPG, 10 | (8 << 10) | (6 << 20));
        mmio.write32(
            REG_TCTL,
            TCTL_EN | TCTL_PSP | (0x10 << TCTL_CT_SHIFT) | (0x40 << TCTL_COLD_SHIFT),
        );

        let status = mmio.read32(REG_STATUS);
        println!(
            "e1000 initialized: MAC={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}, STATUS=0x{:08x}",
            mac[0], mac[1], mac[2], mac[3], mac[4], mac[5], status
        );

        Ok(Self {
            mmio,
            mac,
            rx_ring,
            rx_bufs,
            rx_cur: 0,
            tx_ring,
            tx_bufs,
            tx_cur: 0,
            rx_queue: VecDeque::new(),
            pending_reads: VecDeque::new(),
        })
    }

    fn read_eeprom(mmio: &MmioRegion, addr: u8) -> u16 {
        mmio.write32(REG_EERD, ((addr as u32) << 8) | 1);
        for _ in 0..10_000 {
            let val = mmio.read32(REG_EERD);
            if (val & (1 << 4)) != 0 {
                return (val >> 16) as u16;
            }
        }
        0
    }

    fn read_mac(mmio: &MmioRegion) -> [u8; 6] {
        let ral = mmio.read32(REG_RAL0);
        let rah = mmio.read32(REG_RAH0);
        if ral != 0 || (rah & 0xFFFF) != 0 {
            return [
                (ral & 0xFF) as u8,
                ((ral >> 8) & 0xFF) as u8,
                ((ral >> 16) & 0xFF) as u8,
                ((ral >> 24) & 0xFF) as u8,
                (rah & 0xFF) as u8,
                ((rah >> 8) & 0xFF) as u8,
            ];
        }
        let w0 = Self::read_eeprom(mmio, 0);
        let w1 = Self::read_eeprom(mmio, 1);
        let w2 = Self::read_eeprom(mmio, 2);
        [
            (w0 & 0xFF) as u8,
            (w0 >> 8) as u8,
            (w1 & 0xFF) as u8,
            (w1 >> 8) as u8,
            (w2 & 0xFF) as u8,
            (w2 >> 8) as u8,
        ]
    }

    fn enable_interrupts(&self) {
        let _ = self.mmio.read32(REG_ICR);
        self.mmio
            .write32(REG_IMS, IMS_LSC | IMS_RXDMT0 | IMS_RXO | IMS_RXT0);
    }

    fn poll_rx(&mut self) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        let rx_descs = self.rx_ring.virt_ptr() as *mut RxDesc;

        loop {
            fence(Ordering::SeqCst);
            let desc = unsafe { read_volatile(rx_descs.add(self.rx_cur)) };
            if (desc.status & RXD_STAT_DD) == 0 {
                break;
            }

            let len = (desc.length as usize).min(MAX_FRAME_SIZE);
            if len > 0 && desc.errors == 0 {
                let slice = &self.rx_bufs[self.rx_cur].as_slice()[..len];
                frames.push(slice.to_vec());
            }

            let recycled = RxDesc {
                addr: self.rx_bufs[self.rx_cur].phys_addr() as u64,
                length: 0,
                checksum: 0,
                status: 0,
                errors: 0,
                special: 0,
            };
            unsafe {
                write_volatile(rx_descs.add(self.rx_cur), recycled);
            }
            fence(Ordering::SeqCst);

            let old_cur = self.rx_cur;
            self.rx_cur = (self.rx_cur + 1) % RX_DESC_COUNT;
            self.mmio.write32(REG_RDT, old_cur as u32);
        }

        frames
    }

    fn transmit(&mut self, frame: &[u8]) -> Result<u32, i32> {
        if frame.is_empty() || frame.len() > MAX_FRAME_SIZE {
            return Err(EINVAL);
        }
        let tx_descs = self.tx_ring.virt_ptr() as *mut TxDesc;
        let idx = self.tx_cur;

        // Wait briefly if ring slot is still in flight
        for _ in 0..10_000 {
            fence(Ordering::SeqCst);
            let desc = unsafe { read_volatile(tx_descs.add(idx)) };
            if (desc.status & TXD_STAT_DD) != 0 {
                break;
            }
            thread::yield_now();
        }

        self.tx_bufs[idx].as_mut_slice()[..frame.len()].copy_from_slice(frame);
        let desc = TxDesc {
            addr: self.tx_bufs[idx].phys_addr() as u64,
            length: frame.len() as u16,
            cso: 0,
            cmd: TXD_CMD_EOP | TXD_CMD_IFCS | TXD_CMD_RS,
            status: 0,
            css: 0,
            special: 0,
        };
        unsafe {
            write_volatile(tx_descs.add(idx), desc);
        }
        fence(Ordering::SeqCst);

        self.tx_cur = (self.tx_cur + 1) % TX_DESC_COUNT;
        self.mmio.write32(REG_TDT, self.tx_cur as u32);
        Ok(frame.len() as u32)
    }

    fn mac_string(&self) -> String {
        format!(
            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}\n",
            self.mac[0], self.mac[1], self.mac[2], self.mac[3], self.mac[4], self.mac[5]
        )
    }
}

enum HandleKind {
    Root,
    Frames,
    Mac,
    Mtu,
}

fn emit_net_uevent(pci_dev: &PciDevice, iface: &str, devname: &str) {
    let devpath = format!(
        "/devices/pci/{:02x}:{:02x}.{}/net/{}",
        pci_dev.bus, pci_dev.device, pci_dev.function, iface
    );
    let mut datagram = Vec::new();
    for entry in [
        format!("ACTION=add"),
        format!("DEVPATH={}", devpath),
        format!("SUBSYSTEM=net"),
        format!("DEVNAME={}", devname),
        format!("INTERFACE={}", iface),
    ] {
        datagram.extend_from_slice(entry.as_bytes());
        datagram.push(0);
    }
    datagram.push(0); // double-NUL terminates a devd uevent datagram
    if let Ok(mut f) = OpenOptions::new().write(true).open("/dev/uevent") {
        let _ = f.write_all(&datagram);
        let _ = f.flush();
    }
}

fn deliver_rx_frames(dev: &mut E1000Device, responder: &UserFsResponder) {
    let new_frames = dev.poll_rx();
    for frame in new_frames {
        if let Some((req_id, max_size)) = dev.pending_reads.pop_front() {
            let len = frame.len().min(max_size as usize);
            let _ = responder.reply_read(req_id, &frame[..len]);
        } else if dev.rx_queue.len() < 128 {
            dev.rx_queue.push_back(frame);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        println!("Usage: e1000 <pci_dev_path>");
        return;
    }

    let pci_dev = match PciDevice::from_path(&args[1]) {
        Ok(d) => d,
        Err(e) => {
            println!("Failed to load PCI device {}: {}", args[1], e);
            return;
        }
    };

    println!(
        "Starting e1000 driver for PCI {}:{}.{} (Vendor: 0x{:04x}, Device: 0x{:04x}, IRQ: {})",
        pci_dev.bus, pci_dev.device, pci_dev.function, pci_dev.vendor_id, pci_dev.device_id, pci_dev.irq
    );

    if let Err(e) = pci_dev.enable_bus_mastering() {
        println!("Warning: enable_bus_mastering failed: {}", e);
    }

    let dev = match E1000Device::new(&pci_dev) {
        Ok(d) => Arc::new(Mutex::new(d)),
        Err(e) => {
            println!("Failed to initialize e1000: {}", e);
            return;
        }
    };

    let mut irq_sub = match IrqSubscription::subscribe(pci_dev.irq) {
        Ok(sub) => sub,
        Err(e) => {
            println!("Failed to subscribe to IRQ {}: {}", pci_dev.irq, e);
            return;
        }
    };

    {
        let d = dev.lock().unwrap();
        d.enable_interrupts();
    }

    let mut mount = match UserFsMount::mount("/dev/net/eth0") {
        Ok(m) => m,
        Err(e) => {
            println!("Failed to mount /dev/net/eth0: {}", e);
            return;
        }
    };
    let responder = mount.responder();

    // Background IRQ thread drains RX descriptors and wakes blocked /frames readers
    let irq_dev = Arc::clone(&dev);
    let irq_resp = responder.clone();
    thread::spawn(move || loop {
        if irq_sub.wait().is_err() {
            thread::sleep(Duration::from_millis(5));
            continue;
        }
        let mut d = irq_dev.lock().unwrap();
        let _icr = d.mmio.read32(REG_ICR);
        deliver_rx_frames(&mut d, &irq_resp);
    });

    emit_net_uevent(&pci_dev, "eth0", "/dev/net/eth0");
    println!("Mounted /dev/net/eth0");
    println!("ready");

    let mut next_handle: u64 = 1;
    let mut handles: HashMap<u64, HandleKind> = HashMap::new();

    loop {
        let req = match mount.next_request() {
            Ok(r) => r,
            Err(e) => {
                println!("e1000 userfs read error: {}", e);
                break;
            }
        };

        match req {
            Request::Open { req_id, path, .. } => {
                let (kind, file_type, file_size) = match path.as_str() {
                    "/" => (HandleKind::Root, FileType::Directory, 0),
                    "/frames" => (HandleKind::Frames, FileType::File, 0),
                    "/mac" => {
                        let len = dev.lock().unwrap().mac_string().len() as u32;
                        (HandleKind::Mac, FileType::File, len)
                    }
                    "/mtu" => (HandleKind::Mtu, FileType::File, 5),
                    _ => {
                        let _ = responder.reply_err(req_id, ENOENT);
                        continue;
                    }
                };
                let h = next_handle;
                next_handle += 1;
                handles.insert(h, kind);
                let _ = responder.reply_open(
                    req_id,
                    OpenReply {
                        handle: h,
                        file_type,
                        file_size,
                    },
                );
            }
            Request::Read {
                req_id,
                handle,
                offset,
                size,
            } => match handles.get(&handle) {
                Some(HandleKind::Frames) => {
                    let mut d = dev.lock().unwrap();
                    // Poll hardware once in case a frame arrived before IRQ ran
                    deliver_rx_frames(&mut d, &responder);
                    if let Some(frame) = d.rx_queue.pop_front() {
                        let len = frame.len().min(size as usize);
                        let _ = responder.reply_read(req_id, &frame[..len]);
                    } else {
                        d.pending_reads.push_back((req_id, size));
                    }
                }
                Some(HandleKind::Mac) => {
                    let s = dev.lock().unwrap().mac_string();
                    let bytes = s.as_bytes();
                    let start = (offset as usize).min(bytes.len());
                    let end = (start + size as usize).min(bytes.len());
                    let _ = responder.reply_read(req_id, &bytes[start..end]);
                }
                Some(HandleKind::Mtu) => {
                    let bytes = b"1500\n";
                    let start = (offset as usize).min(bytes.len());
                    let end = (start + size as usize).min(bytes.len());
                    let _ = responder.reply_read(req_id, &bytes[start..end]);
                }
                _ => {
                    let _ = responder.reply_err(req_id, EBADF);
                }
            },
            Request::Write {
                req_id,
                handle,
                data,
                ..
            } => match handles.get(&handle) {
                Some(HandleKind::Frames) => {
                    let res = dev.lock().unwrap().transmit(&data);
                    match res {
                        Ok(n) => {
                            let _ = responder.reply_write(req_id, n);
                        }
                        Err(e) => {
                            let _ = responder.reply_err(req_id, e);
                        }
                    }
                }
                _ => {
                    let _ = responder.reply_err(req_id, EBADF);
                }
            },
            Request::Close { handle, .. } => {
                handles.remove(&handle);
            }
        }
    }
}
