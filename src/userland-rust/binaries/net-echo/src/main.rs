use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::thread;

fn spawn_udp_echo(port: u16) {
    let path = format!("/net/udp/listen/{}", port);
    let mut sock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .expect("failed to open UDP echo listener");
    println!("Listening for UDP echo on port {}", port);

    thread::spawn(move || {
        let mut buf = [0u8; 2048];
        loop {
            match sock.read(&mut buf) {
                Ok(n) if n > 0 => {
                    let _ = sock.write_all(&buf[..n]);
                }
                _ => {
                    thread::yield_now();
                }
            }
        }
    });
}

fn spawn_tcp_echo(port: u16) -> thread::JoinHandle<()> {
    let path = format!("/net/tcp/listen/{}", port);
    println!("Listening for TCP echo on port {}", port);

    thread::spawn(move || loop {
        match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(mut conn) => {
                thread::spawn(move || {
                    let mut buf = [0u8; 1460];
                    loop {
                        match conn.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                if conn.write_all(&buf[..n]).is_err() {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                });
            }
            Err(_) => {
                thread::yield_now();
            }
        }
    })
}

fn run_loopback_self_tests() {
    // 1. Loopback ICMP ping (127.0.0.1)
    let mut icmp = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/net/icmp/127.0.0.1")
        .expect("open /net/icmp/127.0.0.1 failed");
    icmp.write_all(b"lo-ping").expect("write lo icmp failed");
    let mut buf = [0u8; 64];
    let n = icmp.read(&mut buf).expect("read lo icmp failed");
    assert_eq!(&buf[..n], b"lo-ping");
    println!("PASS: loopback ICMP /net/icmp/127.0.0.1 -> 'lo-ping'");

    // 2. Loopback UDP echo (127.0.0.1:7)
    let mut udp = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/net/udp/127.0.0.1/7")
        .expect("open /net/udp/127.0.0.1/7 failed");
    udp.write_all(b"lo-udp-hello").expect("write lo udp failed");
    let n = udp.read(&mut buf).expect("read lo udp failed");
    assert_eq!(&buf[..n], b"lo-udp-hello");
    println!("PASS: loopback UDP /net/udp/127.0.0.1/7 -> 'lo-udp-hello'");

    // 3. Loopback TCP echo (127.0.0.1:7)
    let mut tcp = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/net/tcp/127.0.0.1/7")
        .expect("open /net/tcp/127.0.0.1/7 failed");
    tcp.write_all(b"lo-tcp-stream").expect("write lo tcp failed");
    let n = tcp.read(&mut buf).expect("read lo tcp failed");
    assert_eq!(&buf[..n], b"lo-tcp-stream");
    drop(tcp);
    println!("PASS: loopback TCP /net/tcp/127.0.0.1/7 -> 'lo-tcp-stream'");
}

fn main() {
    spawn_udp_echo(7);
    let tcp_handle = spawn_tcp_echo(7);

    // Give TCP listener thread a moment to park its first accept on port 7
    for _ in 0..16 {
        thread::yield_now();
    }

    run_loopback_self_tests();
    println!("ready");

    let _ = tcp_handle.join();
}
