use crate::doh;
use crate::permissions;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

// ── Protection level tracking ──────────────────────────────────────

#[derive(Debug, serde::Serialize, Clone, Copy, PartialEq)]
pub enum DnsProtectionLevel {
    None,
    Iptables,
    DohProxy,
    SystemResolved,
}

fn level_marker_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_default()
        .join("bullet-vpn")
        .join(".dns-level")
}

pub fn protection_level() -> DnsProtectionLevel {
    match fs::read_to_string(level_marker_path())
        .unwrap_or_default()
        .trim()
    {
        "iptables" => DnsProtectionLevel::Iptables,
        "doh_proxy" => DnsProtectionLevel::DohProxy,
        "system_resolved" => DnsProtectionLevel::SystemResolved,
        _ => DnsProtectionLevel::None,
    }
}

fn save_level(level: DnsProtectionLevel) {
    let s = match level {
        DnsProtectionLevel::None => "",
        DnsProtectionLevel::Iptables => "iptables",
        DnsProtectionLevel::DohProxy => "doh_proxy",
        DnsProtectionLevel::SystemResolved => "system_resolved",
    };
    let path = level_marker_path();
    let _ = fs::create_dir_all(path.parent().unwrap());
    if s.is_empty() {
        let _ = fs::remove_file(&path);
    } else {
        let _ = fs::write(&path, s);
    }
}

fn marker_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_default()
        .join("bullet-vpn")
        .join(".dns-protected")
}

pub fn is_active() -> bool {
    marker_path().exists()
}

pub fn protect(dns_server: &str) -> Result<(), String> {
    flush_dns_nat_rules();

    let p = permissions::priv_cmd();
    let dst = format!("{}:53", dns_server);

    run(
        p,
        &[
            "iptables",
            "-t",
            "nat",
            "-A",
            "OUTPUT",
            "-p",
            "udp",
            "--dport",
            "53",
            "!",
            "-d",
            dns_server,
            "-j",
            "DNAT",
            "--to-destination",
            &dst,
        ],
    )?;

    run(
        p,
        &[
            "iptables",
            "-t",
            "nat",
            "-A",
            "OUTPUT",
            "-p",
            "tcp",
            "--dport",
            "53",
            "!",
            "-d",
            dns_server,
            "-j",
            "DNAT",
            "--to-destination",
            &dst,
        ],
    )?;

    fs::write(marker_path(), dns_server).map_err(|e| e.to_string())?;
    Ok(())
}

/// Remove ALL port-53 DNAT/REDIRECT rules from nat OUTPUT, regardless
/// of which DNS server they point to. Prevents stale rules from prior sessions.
fn flush_dns_nat_rules() {
    let p = permissions::priv_cmd();
    let output = Command::new(p)
        .args([
            "iptables",
            "-t",
            "nat",
            "-L",
            "OUTPUT",
            "--line-numbers",
            "-n",
        ])
        .output();
    let stdout = match output {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).to_string(),
        _ => return,
    };
    let mut lines_to_delete: Vec<u32> = Vec::new();
    for line in stdout.lines() {
        let is_dns_rule =
            line.contains("dpt:53") && (line.contains("DNAT") || line.contains("REDIRECT"));
        if is_dns_rule {
            if let Some(num_str) = line.split_whitespace().next() {
                if let Ok(num) = num_str.parse::<u32>() {
                    lines_to_delete.push(num);
                }
            }
        }
    }
    lines_to_delete.sort_unstable_by(|a, b| b.cmp(a));
    for num in &lines_to_delete {
        let _ = Command::new(p)
            .args(["iptables", "-t", "nat", "-D", "OUTPUT", &num.to_string()])
            .output();
    }
}

pub fn restore() -> Result<(), String> {
    flush_dns_nat_rules();
    fs::remove_file(marker_path()).ok();
    Ok(())
}

/// Returns the appropriate DNS server address based on active content blockers.
/// Returns None if no blockers are enabled (use profile DNS instead).
///
/// DNS providers used:
///   - Ads/Trackers: AdGuard Default (94.140.14.14) - blocks ads + trackers
///   - Malware: Quad9 (9.9.9.9) - blocks malware/phishing domains
///   - Gambling: AdGuard Family (94.140.14.15) - blocks ads + adult + gambling
///   - Adult: CleanBrowsing Family (185.228.168.168) - blocks adult + mixed content
///   - Social: AdGuard Default (94.140.14.14) - blocks ads/trackers (social tracking)
///
/// Priority (highest wins when multiple are on):
///   adult > gambling > ads/trackers/social > malware
pub fn blocker_dns(
    block_ads: bool,
    block_trackers: bool,
    block_malware: bool,
    block_gambling: bool,
    block_social: bool,
    block_adult: bool,
) -> Option<String> {
    if !block_ads
        && !block_trackers
        && !block_malware
        && !block_gambling
        && !block_social
        && !block_adult
    {
        return None;
    }

    if block_adult {
        return Some("185.228.168.168".to_string());
    }

    if block_gambling {
        return Some("94.140.14.15".to_string());
    }

    if block_ads || block_trackers || block_social {
        return Some("94.140.14.14".to_string());
    }

    if block_malware {
        return Some("9.9.9.9".to_string());
    }

    None
}

pub fn check_leak() -> Result<Vec<String>, String> {
    let content = fs::read_to_string("/etc/resolv.conf").map_err(|e| e.to_string())?;

    let servers: Vec<String> = content
        .lines()
        .filter_map(|l| l.strip_prefix("nameserver "))
        .map(|s| s.trim().to_string())
        .collect();

    Ok(servers)
}

// ── Cascading DNS protection ───────────────────────────────────────

fn protect_doh_redirect() -> Result<(), String> {
    let p = permissions::priv_cmd();
    run(
        p,
        &[
            "iptables",
            "-t",
            "nat",
            "-A",
            "OUTPUT",
            "-p",
            "udp",
            "--dport",
            "53",
            "!",
            "-d",
            "127.0.0.0/8",
            "-j",
            "REDIRECT",
            "--to-ports",
            "5353",
        ],
    )?;
    run(
        p,
        &[
            "iptables",
            "-t",
            "nat",
            "-A",
            "OUTPUT",
            "-p",
            "tcp",
            "--dport",
            "53",
            "!",
            "-d",
            "127.0.0.0/8",
            "-j",
            "REDIRECT",
            "--to-ports",
            "5353",
        ],
    )?;
    Ok(())
}

fn restore_doh_redirect() {
    let p = permissions::priv_cmd();
    let _ = run(
        p,
        &[
            "iptables",
            "-t",
            "nat",
            "-D",
            "OUTPUT",
            "-p",
            "udp",
            "--dport",
            "53",
            "!",
            "-d",
            "127.0.0.0/8",
            "-j",
            "REDIRECT",
            "--to-ports",
            "5353",
        ],
    );
    let _ = run(
        p,
        &[
            "iptables",
            "-t",
            "nat",
            "-D",
            "OUTPUT",
            "-p",
            "tcp",
            "--dport",
            "53",
            "!",
            "-d",
            "127.0.0.0/8",
            "-j",
            "REDIRECT",
            "--to-ports",
            "5353",
        ],
    );
}

/// Cascading DNS protection: iptables -> DoH proxy -> systemd-resolved DoT.
/// When `has_content_blocker` is true, uses a basic DNS test so the blocker
/// DNS's own block list doesn't trigger false cascade escalation.
pub fn protect_cascading(
    dns_server: &str,
    has_content_blocker: bool,
) -> Result<DnsProtectionLevel, String> {
    let dns_ok = if has_content_blocker {
        doh::test_dns_works
    } else {
        doh::test_dns_works_strict
    };

    // Level 1: standard iptables DNAT
    eprintln!("[DNS] Level 1: iptables DNAT to {}", dns_server);
    if protect(dns_server).is_ok() {
        doh::flush_dns_cache();
        std::thread::sleep(std::time::Duration::from_millis(300));
        if dns_ok() {
            eprintln!("[DNS] Level 1 OK");
            save_level(DnsProtectionLevel::Iptables);
            return Ok(DnsProtectionLevel::Iptables);
        }
        eprintln!("[DNS] Level 1 failed - DNS still blocked");
        let _ = restore();
    }

    // Level 2: local DoH proxy + iptables REDIRECT
    eprintln!("[DNS] Level 2: DoH proxy on 127.0.0.1:5353");
    if doh::start_proxy().is_ok() {
        if protect_doh_redirect().is_ok() {
            doh::flush_dns_cache();
            std::thread::sleep(std::time::Duration::from_millis(500));
            if dns_ok() {
                eprintln!("[DNS] Level 2 OK");
                save_level(DnsProtectionLevel::DohProxy);
                return Ok(DnsProtectionLevel::DohProxy);
            }
            eprintln!("[DNS] Level 2 failed");
            restore_doh_redirect();
        }
        doh::stop_proxy();
    }

    // Level 3: systemd-resolved DoT + resolv.conf
    eprintln!("[DNS] Level 3: systemd-resolved DoT");
    if let Err(e) = doh::enable_resolved_dot() {
        eprintln!(
            "[DNS] resolved DoT failed: {}, trying direct resolv.conf",
            e
        );
    }
    if let Err(e) = doh::force_resolv_conf("127.0.0.53") {
        eprintln!(
            "[DNS] resolv.conf 127.0.0.53 failed: {}, trying {}",
            e, dns_server
        );
        let _ = doh::force_resolv_conf(dns_server);
    }

    doh::flush_dns_cache();
    std::thread::sleep(std::time::Duration::from_millis(500));
    eprintln!("[DNS] Level 3 dns_works={}", dns_ok());

    save_level(DnsProtectionLevel::SystemResolved);
    Ok(DnsProtectionLevel::SystemResolved)
}

/// Undo all DNS protection levels
pub fn restore_cascading() -> Result<(), String> {
    let level = protection_level();

    match level {
        DnsProtectionLevel::None => {}
        DnsProtectionLevel::Iptables => {
            let _ = restore();
        }
        DnsProtectionLevel::DohProxy => {
            restore_doh_redirect();
            doh::stop_proxy();
        }
        DnsProtectionLevel::SystemResolved => {
            let _ = doh::restore_resolved();
            let _ = doh::restore_resolv_conf();
        }
    }

    // Clean up stale state from any level
    if is_active() {
        let _ = restore();
    }
    if doh::is_proxy_running() {
        restore_doh_redirect();
        doh::stop_proxy();
    }
    if doh::is_resolved_active() {
        let _ = doh::restore_resolved();
    }
    if doh::has_resolv_backup() {
        let _ = doh::restore_resolv_conf();
    }

    save_level(DnsProtectionLevel::None);
    doh::flush_dns_cache();
    Ok(())
}

fn run(priv_cmd: &str, args: &[&str]) -> Result<(), String> {
    let output = Command::new(priv_cmd)
        .args(args)
        .output()
        .map_err(|e| format!("{} falhou: {}", priv_cmd, e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("{}: {}", args[0], stderr.trim()));
    }
    Ok(())
}
