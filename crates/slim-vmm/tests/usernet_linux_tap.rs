//! End-to-end verification of `UserNetGateway` against a real Linux kernel TCP/IP stack over a
//! TAP interface (`tap0`) inside an unprivileged user+network namespace (`unshare -Urn`).
//!
//! Run with:
//! `unshare -Urn cargo test -p slim-vmm --test usernet_linux_tap -- --ignored --nocapture`

#![cfg(target_os = "linux")]

use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::net::Ipv4Addr;
use std::os::unix::io::AsRawFd;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use slim_vmm::{UserNetConfig, UserNetGateway};
use tempfile::tempdir;
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket, UnixDatagram};

const TUNSETIFF: libc::Ioctl = 0x4004_54ca;

fn open_tap(name: &str) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/net/tun")?;

    // SAFETY: `ifreq` zero-initialized with interface name and IFF_TAP | IFF_NO_PI flags.
    let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
    let bytes = name.as_bytes();
    if bytes.len() >= libc::IFNAMSIZ {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "TAP interface name too long",
        ));
    }
    for (i, &b) in bytes.iter().enumerate() {
        ifr.ifr_name[i] = b as libc::c_char;
    }
    ifr.ifr_ifru.ifru_flags = (libc::IFF_TAP | libc::IFF_NO_PI) as libc::c_short;

    // SAFETY: `file.as_raw_fd()` is an open `/dev/net/tun` fd and `ifr` points to valid `ifreq`.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), TUNSETIFF, &ifr) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }

    // Set non-blocking mode for tokio `AsyncFd`.
    // SAFETY: Standard `fcntl` on valid `file.as_raw_fd()`.
    unsafe {
        let flags = libc::fcntl(file.as_raw_fd(), libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }

    Ok(file)
}

fn run_ip(args: &[&str]) {
    let out = Command::new("ip")
        .args(args)
        .output()
        .expect("failed to execute `ip` command");
    assert!(
        out.status.success(),
        "`ip {:?}` failed: stdout={} stderr={}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
#[ignore = "requires network namespace (`unshare -Urn`) with /dev/net/tun access"]
async fn usernet_real_linux_kernel_tap_end_to_end() {
    let tap = open_tap("tap0").expect("must run inside `unshare -Urn` with /dev/net/tun");
    // SAFETY: `tap` is exclusively owned by this `AsyncFd` wrapper for its entire lifetime.
    let tap_async = Arc::new(unsafe { AsyncFd::register(tap) }.unwrap());

    run_ip(&["link", "set", "dev", "lo", "up"]);
    run_ip(&["addr", "add", "10.0.2.16/24", "dev", "tap0"]);
    run_ip(&["link", "set", "dev", "tap0", "up"]);
    run_ip(&["route", "add", "default", "via", "10.0.2.2", "dev", "tap0"]);

    let dir = tempdir().unwrap();
    let host_sock = dir.path().join("nh.sock");
    let guest_sock = dir.path().join("ng.sock");

    let cfg = UserNetConfig {
        guest_ip: Ipv4Addr::new(10, 0, 2, 16),
        ..UserNetConfig::default()
    };
    let gw_handle = UserNetGateway::spawn_unix_dgram(host_sock.clone(), cfg).unwrap();

    let dgram = Arc::new(UnixDatagram::bind(&guest_sock).unwrap());
    dgram.connect(&host_sock).unwrap();
    dgram.send(b"SLIM").await.unwrap();

    // Pump 1: tap0 -> UnixDatagram -> UserNetGateway
    let tap_rx = Arc::clone(&tap_async);
    let dg_tx = Arc::clone(&dgram);
    let p_tap_to_dg = tokio::spawn(async move {
        let mut buf = vec![0u8; 65_536];
        loop {
            let Ok(mut guard) = tap_rx.readable().await else {
                break;
            };
            match guard.try_io(|inner| inner.get_ref().read(&mut buf)) {
                Ok(Ok(n)) if n > 0 => {
                    let _ = dg_tx.send(&buf[..n]).await;
                }
                Ok(Ok(_)) => break,
                Ok(Err(_)) => break,
                Err(_would_block) => continue,
            }
        }
    });

    // Pump 2: UserNetGateway -> UnixDatagram -> tap0
    let tap_tx = Arc::clone(&tap_async);
    let dg_rx = Arc::clone(&dgram);
    let p_dg_to_tap = tokio::spawn(async move {
        let mut buf = vec![0u8; 65_536];
        while let Ok(n) = dg_rx.recv(&mut buf).await {
            loop {
                let Ok(mut guard) = tap_tx.writable().await else {
                    return;
                };
                match guard.try_io(|inner| inner.get_ref().write(&buf[..n])) {
                    Ok(Ok(_)) => break,
                    Ok(Err(e)) if e.kind() == ErrorKind::WouldBlock => continue,
                    Ok(Err(_)) => return,
                    Err(_would_block) => continue,
                }
            }
        }
    });

    // 1. Multi-MB bidirectional TCP echo via 10.0.2.2 -> 127.0.0.1.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let srv_port = listener.local_addr().unwrap().port();
    let echo_srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut r, mut w) = stream.split();
                let _ = tokio::io::copy(&mut r, &mut w).await;
                let _ = w.shutdown().await;
            });
        }
    });

    let mut big_stream = tokio::time::timeout(
        Duration::from_secs(5),
        TcpStream::connect(("10.0.2.2", srv_port)),
    )
    .await
    .expect("TCP connect through tap0 timed out")
    .expect("TCP connect through tap0 failed");

    let tx_payload: Vec<u8> = (0..(1024 * 1024))
        .map(|i| ((i * 31) & 0xff) as u8)
        .collect();
    let expected = tx_payload.clone();
    let (mut cr, mut cw) = big_stream.split();
    let write_fut = async move {
        cw.write_all(&tx_payload).await.unwrap();
        cw.shutdown().await.unwrap();
    };
    let read_fut = async move {
        let mut recvd = Vec::with_capacity(expected.len());
        cr.read_to_end(&mut recvd).await.unwrap();
        assert_eq!(recvd.len(), expected.len());
        assert_eq!(recvd, expected);
    };
    tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(write_fut, read_fut);
    })
    .await
    .expect("1 MiB bidirectional TCP transfer timed out");

    // 2. 8 concurrent TCP connections streaming 128 KiB each.
    let mut conns = Vec::new();
    for id in 0..8u8 {
        conns.push(tokio::spawn(async move {
            let mut s = TcpStream::connect(("10.0.2.2", srv_port)).await.unwrap();
            let data = vec![id.wrapping_add(0x40); 128 * 1024];
            let (mut r, mut w) = s.split();
            let send_len = data.len();
            let d2 = data.clone();
            let wf = async move {
                w.write_all(&d2).await.unwrap();
                w.shutdown().await.unwrap();
            };
            let rf = async move {
                let mut got = Vec::with_capacity(send_len);
                r.read_to_end(&mut got).await.unwrap();
                assert_eq!(got, data);
            };
            tokio::join!(wf, rf);
        }));
    }
    for task in conns {
        tokio::time::timeout(Duration::from_secs(15), task)
            .await
            .expect("concurrent TCP task timed out")
            .unwrap();
    }

    // 3. Closed port returns ECONNREFUSED via RST|ACK.
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_port = closed.local_addr().unwrap().port();
    drop(closed);
    let refused_err = tokio::time::timeout(
        Duration::from_secs(3),
        TcpStream::connect(("10.0.2.2", closed_port)),
    )
    .await
    .expect("closed port connect timed out")
    .unwrap_err();
    assert_eq!(refused_err.kind(), ErrorKind::ConnectionRefused);

    // 4. UDP echo via 10.0.2.2 -> 127.0.0.1.
    let udp_srv = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let udp_port = udp_srv.local_addr().unwrap().port();
    let udp_task = tokio::spawn(async move {
        let mut buf = [0u8; 512];
        let (n, peer) = udp_srv.recv_from(&mut buf).await.unwrap();
        udp_srv.send_to(&buf[..n], peer).await.unwrap();
    });
    let udp_client = UdpSocket::bind("10.0.2.16:0").await.unwrap();
    udp_client
        .send_to(b"tap-udp-roundtrip", ("10.0.2.2", udp_port))
        .await
        .unwrap();
    let mut ubuf = [0u8; 256];
    let (un, _) = tokio::time::timeout(Duration::from_secs(3), udp_client.recv_from(&mut ubuf))
        .await
        .expect("UDP echo timed out")
        .unwrap();
    assert_eq!(&ubuf[..un], b"tap-udp-roundtrip");
    udp_task.await.unwrap();

    // 5. Real ICMP ping (best effort if `ping` binary is installed).
    if let Ok(out) = tokio::process::Command::new("ping")
        .args(["-c", "2", "-W", "1", "10.0.2.2"])
        .output()
        .await
    {
        assert!(
            out.status.success(),
            "`ping 10.0.2.2` failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    p_tap_to_dg.abort();
    p_dg_to_tap.abort();
    echo_srv.abort();
    gw_handle.shutdown().await;
}
