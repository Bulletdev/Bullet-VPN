use crate::permissions;
use std::fs;
use std::net::UdpSocket;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

const DOH_LISTEN_PORT: u16 = 5353;

static DOH_RUNNING: AtomicBool = AtomicBool::new(false);
static DOH_STOP: AtomicBool = AtomicBool::new(false);

const DOH_PROVIDERS: &[&str] = &[
    "https://1.1.1.1/dns-query",
    "https://8.8.8.8/dns-query",
    "https://9.9.9.9:5053/dns-query",
];

// ── DoH proxy ──────────────────────────────────────────────────────

pub fn start_proxy() -> Result<(), String> {
    if DOH_RUNNING.load(Ordering::SeqCst) {
        return Ok(());
    }
    DOH_STOP.store(false, Ordering::SeqCst);

    let socket = UdpSocket::bind(format!("127.0.0.1:{}", DOH_LISTEN_PORT))
        .map_err(|e| format!("DoH proxy bind failed: {}", e))?;
    socket
        .set_read_timeout(Some(Duration::from_secs(1)))
        .map_err(|e| e.to_string())?;

    DOH_RUNNING.store(true, Ordering::SeqCst);

    thread::spawn(move || {
        eprintln!("[DoH] proxy started on 127.0.0.1:{}", DOH_LISTEN_PORT);
        proxy_loop(&socket);
        DOH_RUNNING.store(false, Ordering::SeqCst);
        eprintln!("[DoH] proxy stopped");
    });

    thread::sleep(Duration::from_millis(100));
    Ok(())
}

fn proxy_loop(socket: &UdpSocket) {
    let mut buf = [0u8; 4096];

    while !DOH_STOP.load(Ordering::SeqCst) {
        let (len, src) = match socket.recv_from(&mut buf) {
            Ok(r) => r,
            Err(ref e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue
            }
            Err(_) => continue,
        };

        let query = buf[..len].to_vec();
        let sock = match socket.try_clone() {
            Ok(s) => s,
            Err(_) => continue,
        };

        thread::spawn(move || {
            if let Some(response) = doh_query(&query) {
                let _ = sock.send_to(&response, src);
            }
        });
    }
}

pub fn stop_proxy() {
    if DOH_RUNNING.load(Ordering::SeqCst) {
        DOH_STOP.store(true, Ordering::SeqCst);
        for _ in 0..20 {
            if !DOH_RUNNING.load(Ordering::SeqCst) {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

pub fn is_proxy_running() -> bool {
    DOH_RUNNING.load(Ordering::SeqCst)
}

fn doh_query(query: &[u8]) -> Option<Vec<u8>> {
    use base64::Engine;
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(query);

    for provider in DOH_PROVIDERS {
        let url = format!("{}?dns={}", provider, encoded);
        let output = Command::new("curl")
            .args([
                "-sS",
                "--max-time",
                "5",
                "--connect-timeout",
                "3",
                "-H",
                "accept: application/dns-message",
                &url,
            ])
            .output();

        if let Ok(o) = output {
            if o.status.success() && o.stdout.len() >= 12 {
                return Some(o.stdout);
            }
        }
    }
    None
}

// ── Detection ──────────────────────────────────────────────────────

fn dns_resolves(domain: &str) -> bool {
    Command::new("timeout")
        .args(["2", "getent", "ahostsv4", domain])
        .output()
        .map(|o| o.status.success() && !o.stdout.is_empty())
        .unwrap_or(false)
}

pub fn test_dns_works() -> bool {
    dns_resolves("cloudflare.com")
}

/// Also tests a domain commonly blocked by Brazilian ISPs.
/// Only use when no content-blocker DNS is active (blocker DNS may
/// legitimately block these domains, causing false negatives).
pub fn test_dns_works_strict() -> bool {
    dns_resolves("cloudflare.com") && dns_resolves("mullvad.net")
}

pub fn flush_dns_cache() {
    let _ = Command::new("resolvectl").arg("flush-caches").output();
    let _ = Command::new("systemd-resolve")
        .arg("--flush-caches")
        .output();
    let _ = Command::new("nscd").args(["-i", "hosts"]).output();
}

#[derive(serde::Serialize)]
pub struct DnsBlockingStatus {
    pub standard_dns_works: bool,
    pub port53_reachable: bool,
    pub doh_works: bool,
}

pub fn detect_blocking() -> DnsBlockingStatus {
    let standard = test_dns_works();

    let port53 = {
        use std::net::TcpStream;
        TcpStream::connect_timeout(&"1.1.1.1:53".parse().unwrap(), Duration::from_secs(2)).is_ok()
    };

    let doh = {
        let query = build_dns_query("cloudflare.com");
        doh_query(&query).is_some()
    };

    DnsBlockingStatus {
        standard_dns_works: standard,
        port53_reachable: port53,
        doh_works: doh,
    }
}

fn build_dns_query(domain: &str) -> Vec<u8> {
    let mut buf = Vec::with_capacity(64);
    // Header: ID=0x1234, RD=1, QDCOUNT=1
    buf.extend_from_slice(&[
        0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ]);
    for label in domain.split('.') {
        buf.push(label.len() as u8);
        buf.extend_from_slice(label.as_bytes());
    }
    buf.push(0);
    // QTYPE=A, QCLASS=IN
    buf.extend_from_slice(&[0x00, 0x01, 0x00, 0x01]);
    buf
}

// ── Secure temp file helper ────────────────────────────────────────

fn secure_tmp(name: &str) -> PathBuf {
    dirs::config_dir()
        .unwrap_or_default()
        .join("bullet-vpn")
        .join(name)
}

fn write_secure(path: &PathBuf, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    opts.mode(0o600);
    opts.open(path)
        .and_then(|mut f| {
            use std::io::Write;
            f.write_all(content.as_bytes())
        })
        .map_err(|e| e.to_string())
}

// ── systemd-resolved DoT ───────────────────────────────────────────

const RESOLVED_CONF_DIR: &str = "/etc/systemd/resolved.conf.d";

fn resolved_conf_path() -> PathBuf {
    PathBuf::from(RESOLVED_CONF_DIR).join("bullet-vpn-dot.conf")
}

fn resolved_marker() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_default()
        .join("bullet-vpn")
        .join(".resolved-dot-active")
}

pub fn enable_resolved_dot() -> Result<(), String> {
    let p = permissions::priv_cmd();

    let conf = "\
[Resolve]\n\
DNS=1.1.1.1#cloudflare-dns.com 1.0.0.1#cloudflare-dns.com 8.8.8.8#dns.google 8.8.4.4#dns.google\n\
DNSOverTLS=yes\n\
Domains=~.\n";

    let tmp = secure_tmp(".tmp-resolved.conf");
    write_secure(&tmp, conf)?;

    let script = format!(
        "mkdir -p '{}' && cp '{}' '{}' && systemctl restart systemd-resolved 2>/dev/null || true",
        RESOLVED_CONF_DIR,
        tmp.display(),
        resolved_conf_path().display()
    );

    let output = Command::new(p)
        .args(["sh", "-c", &script])
        .output()
        .map_err(|e| format!("resolved config failed: {}", e))?;

    fs::remove_file(&tmp).ok();

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("resolved config failed: {}", stderr.trim()));
    }

    let marker = resolved_marker();
    let _ = fs::create_dir_all(marker.parent().unwrap());
    let _ = fs::write(&marker, "active");
    Ok(())
}

pub fn restore_resolved() -> Result<(), String> {
    let marker = resolved_marker();
    if !marker.exists() {
        return Ok(());
    }

    let p = permissions::priv_cmd();
    let script = format!(
        "rm -f '{}' && systemctl restart systemd-resolved 2>/dev/null || true",
        resolved_conf_path().display()
    );
    let _ = Command::new(p).args(["sh", "-c", &script]).output();

    fs::remove_file(&marker).ok();
    Ok(())
}

pub fn is_resolved_active() -> bool {
    resolved_marker().exists()
}

// ── resolv.conf fallback ───────────────────────────────────────────

fn resolv_backup() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_default()
        .join("bullet-vpn")
        .join(".resolv-conf-backup")
}

pub fn force_resolv_conf(nameserver: &str) -> Result<(), String> {
    let p = permissions::priv_cmd();
    let backup = resolv_backup();

    if !backup.exists() {
        let current = fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
        let _ = fs::create_dir_all(backup.parent().unwrap());
        let _ = fs::write(&backup, &current);
    }

    let content = format!(
        "# Bullet VPN - DNS protection\nnameserver {}\nnameserver 1.0.0.1\noptions edns0 timeout:2 attempts:3\n",
        nameserver
    );
    let tmp = secure_tmp(".tmp-resolv.conf");
    write_secure(&tmp, &content)?;

    let script = format!(
        "chattr -i /etc/resolv.conf 2>/dev/null; cp '{}' /etc/resolv.conf",
        tmp.display()
    );

    let output = Command::new(p)
        .args(["sh", "-c", &script])
        .output()
        .map_err(|e| format!("resolv.conf write failed: {}", e))?;

    fs::remove_file(&tmp).ok();

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("resolv.conf write failed: {}", stderr.trim()));
    }
    Ok(())
}

pub fn restore_resolv_conf() -> Result<(), String> {
    let backup = resolv_backup();
    if !backup.exists() {
        return Ok(());
    }

    let p = permissions::priv_cmd();
    let content = fs::read_to_string(&backup).map_err(|e| e.to_string())?;
    let tmp = secure_tmp(".tmp-resolv-restore.conf");
    write_secure(&tmp, &content)?;

    let script = format!(
        "chattr -i /etc/resolv.conf 2>/dev/null; cp '{}' /etc/resolv.conf",
        tmp.display()
    );
    let _ = Command::new(p).args(["sh", "-c", &script]).output();

    fs::remove_file(&tmp).ok();
    fs::remove_file(&backup).ok();
    Ok(())
}

pub fn has_resolv_backup() -> bool {
    resolv_backup().exists()
}
