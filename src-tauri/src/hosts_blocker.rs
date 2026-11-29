use crate::permissions;
use flate2::read::GzDecoder;
use serde::Serialize;
use std::collections::HashSet;
use std::fs;
use std::io::Read as _;
use std::path::PathBuf;
use std::process::Command;
use std::time::SystemTime;

const MARKER_START: &str = "# --- BULLET-VPN-GAMBLING-START ---";
const MARKER_END: &str = "# --- BULLET-VPN-GAMBLING-END ---";
const HAGEZI_URL: &str =
    "https://raw.githubusercontent.com/hagezi/dns-blocklists/main/wildcard/gambling.txt";
const TMP_HOSTS: &str = "/tmp/bullet-vpn-hosts-tmp";

const EMBEDDED_HAGEZI_GZ: &[u8] = include_bytes!("../blocklists/gambling-hagezi.gz");

#[derive(Debug, Serialize)]
pub struct BlocklistStatus {
    pub active: bool,
    pub domain_count: usize,
    pub cache_age_hours: Option<u64>,
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Activate gambling domain blocking via /etc/hosts.
/// Uses embedded HaGeZi (gzip) + local BR list. Returns blocked domain count.
pub fn enable(local_domains: &str) -> Result<usize, String> {
    let mut domains = load_embedded_hagezi();
    domains.extend(parse_bare_domains(local_domains));

    if let Some(extra) = load_update_domains() {
        domains.extend(extra);
    }

    let count = domains.len();
    apply_to_hosts(&domains)?;
    Ok(count)
}

/// Remove all gambling blocks from /etc/hosts.
pub fn disable() -> Result<(), String> {
    let hosts = read_hosts()?;
    let cleaned = strip_markers(&hosts);
    write_hosts_atomic(cleaned.trim_end())
}

/// Check current blocking status without modifying anything.
pub fn status() -> BlocklistStatus {
    let (active, domain_count) = hosts_block_info();
    BlocklistStatus {
        active,
        domain_count,
        cache_age_hours: cache_age(),
    }
}

/// Download fresh HaGeZi list from URL, merge with embedded + local,
/// re-apply to /etc/hosts. Returns new domain count.
pub fn update(local_domains: &str) -> Result<usize, String> {
    let fresh = download_hagezi().map_err(|e| format!("Download failed: {}", e))?;
    save_cache(&fresh);

    let mut domains = load_embedded_hagezi();
    domains.extend(parse_bare_domains(local_domains));
    domains.extend(parse_wildcard_domains(&fresh));

    let count = domains.len();
    apply_to_hosts(&domains)?;
    Ok(count)
}

// ---------------------------------------------------------------------------
// Embedded list decompression
// ---------------------------------------------------------------------------

fn load_embedded_hagezi() -> HashSet<String> {
    let mut decoder = GzDecoder::new(EMBEDDED_HAGEZI_GZ);
    let mut content = String::new();
    if decoder.read_to_string(&mut content).is_err() {
        eprintln!("[HOSTS] Failed to decompress embedded HaGeZi list");
        return HashSet::new();
    }
    parse_bare_domains(&content)
}

// ---------------------------------------------------------------------------
// Cache (stores URL updates beyond the embedded baseline)
// ---------------------------------------------------------------------------

fn cache_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("bullet-vpn")
        .join("gambling-cache.txt")
}

fn save_cache(content: &str) {
    let path = cache_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Err(e) = fs::write(&path, content) {
        eprintln!("[HOSTS] Failed to write cache: {}", e);
    }
}

fn load_update_domains() -> Option<HashSet<String>> {
    let content = fs::read_to_string(cache_path()).ok()?;
    Some(parse_wildcard_domains(&content))
}

fn cache_age() -> Option<u64> {
    let modified = fs::metadata(cache_path()).ok()?.modified().ok()?;
    let elapsed = SystemTime::now().duration_since(modified).ok()?;
    Some(elapsed.as_secs() / 3600)
}

// ---------------------------------------------------------------------------
// URL download (fallback for updates only)
// ---------------------------------------------------------------------------

fn download_hagezi() -> Result<String, String> {
    let output = Command::new("curl")
        .args(["-sS", "--max-time", "30", HAGEZI_URL])
        .output()
        .map_err(|e| format!("curl failed: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("curl error: {}", stderr.trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

// ---------------------------------------------------------------------------
// Domain parsing
// ---------------------------------------------------------------------------

/// Parse bare domain lines (one domain per line, skip comments).
fn parse_bare_domains(content: &str) -> HashSet<String> {
    content
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                return None;
            }
            let d = trimmed.to_lowercase();
            if d.is_empty() {
                None
            } else {
                Some(d)
            }
        })
        .collect()
}

/// Parse HaGeZi wildcard format (`*.domain` lines).
fn parse_wildcard_domains(content: &str) -> HashSet<String> {
    content
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                return None;
            }
            let domain = trimmed
                .strip_prefix("*.")
                .or_else(|| trimmed.strip_prefix("0.0.0.0 "))
                .unwrap_or(trimmed)
                .trim()
                .to_lowercase();
            if domain.is_empty() {
                None
            } else {
                Some(domain)
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// /etc/hosts manipulation
// ---------------------------------------------------------------------------

fn read_hosts() -> Result<String, String> {
    fs::read_to_string("/etc/hosts").map_err(|e| format!("Failed to read /etc/hosts: {}", e))
}

fn apply_to_hosts(domains: &HashSet<String>) -> Result<(), String> {
    let hosts = read_hosts()?;
    let cleaned = strip_markers(&hosts);
    let block = build_block(domains);
    let new_hosts = format!("{}\n{}", cleaned.trim_end(), block);
    write_hosts_atomic(&new_hosts)
}

fn strip_markers(hosts: &str) -> String {
    let mut result = String::with_capacity(hosts.len());
    let mut inside_block = false;

    for line in hosts.lines() {
        if line.trim() == MARKER_START {
            inside_block = true;
            continue;
        }
        if line.trim() == MARKER_END {
            inside_block = false;
            continue;
        }
        if !inside_block {
            result.push_str(line);
            result.push('\n');
        }
    }
    result
}

fn build_block(domains: &HashSet<String>) -> String {
    let mut sorted: Vec<&String> = domains.iter().collect();
    sorted.sort();

    let mut block = String::with_capacity(sorted.len() * 25);
    block.push_str(MARKER_START);
    block.push('\n');
    for domain in &sorted {
        block.push_str("0.0.0.0 ");
        block.push_str(domain);
        block.push('\n');
    }
    block.push_str(MARKER_END);
    block.push('\n');
    block
}

fn write_hosts_atomic(content: &str) -> Result<(), String> {
    fs::write(TMP_HOSTS, content).map_err(|e| format!("Failed to write temp file: {}", e))?;

    let p = permissions::priv_cmd();
    let output = Command::new(p)
        .args(["cp", TMP_HOSTS, "/etc/hosts"])
        .output()
        .map_err(|e| format!("{} cp failed: {}", p, e))?;

    let _ = fs::remove_file(TMP_HOSTS);

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("Failed to copy hosts: {}", stderr.trim()));
    }
    Ok(())
}

fn hosts_block_info() -> (bool, usize) {
    let hosts = match fs::read_to_string("/etc/hosts") {
        Ok(h) => h,
        Err(_) => return (false, 0),
    };

    let mut inside = false;
    let mut count: usize = 0;

    for line in hosts.lines() {
        if line.trim() == MARKER_START {
            inside = true;
            continue;
        }
        if line.trim() == MARKER_END {
            break;
        }
        if inside && !line.trim().is_empty() && !line.trim().starts_with('#') {
            count += 1;
        }
    }
    (inside || count > 0, count)
}
