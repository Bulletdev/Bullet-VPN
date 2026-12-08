mod connection_guard;
mod daita;
mod db;
mod diagnostics;
mod dns;
mod doh;
pub mod hosts_blocker;
mod killswitch;
mod lockdown;
mod obfuscation;
mod openvpn;
mod permissions;
mod profiles;
mod provisioning;
mod split_tunnel;
mod ssh;
mod wireguard;

use profiles::{Profile, ProfileStore, VpnType};
use ssh::{SshTunnel, TunnelStore};
use std::sync::{Arc, Mutex};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{Emitter, Manager, State};

struct AppState {
    store: Mutex<ProfileStore>,
    tunnel_store: Mutex<TunnelStore>,
    db: Arc<db::Database>,
    active_interface: Mutex<Option<String>>,
    active_ovpn: Mutex<Option<String>>,
    active_profile_id: Mutex<Option<String>>,
}

// ── Profile commands ────────────────────────────────────────────────

#[tauri::command]
fn list_profiles(state: State<AppState>) -> Result<Vec<Profile>, String> {
    let store = state.store.lock().map_err(|e| e.to_string())?;
    Ok(store.list())
}

#[tauri::command]
fn add_profile(state: State<AppState>, profile: Profile) -> Result<(), String> {
    let mut store = state.store.lock().map_err(|e| e.to_string())?;
    store.add(profile);
    store.save().map_err(|e| e.to_string())
}

#[tauri::command]
fn remove_profile(state: State<AppState>, profile_id: String) -> Result<(), String> {
    let mut store = state.store.lock().map_err(|e| e.to_string())?;
    store.remove(&profile_id);
    store.save().map_err(|e| e.to_string())
}

#[tauri::command]
fn import_ovpn(state: State<AppState>, profile_id: String, content: String) -> Result<(), String> {
    openvpn::import_config(&profile_id, &content)?;

    let mut store = state.store.lock().map_err(|e| e.to_string())?;
    if let Some(mut profile) = store.get(&profile_id) {
        let dir = dirs::config_dir()
            .unwrap_or_default()
            .join("bullet-vpn")
            .join("openvpn")
            .join(format!("{}.ovpn", profile_id));
        profile.ovpn_config_path = dir.to_string_lossy().to_string();
        store.add(profile);
        store.save().map_err(|e| e.to_string())?;
    }
    Ok(())
}

// ── Settings commands ───────────────────────────────────────────────

#[tauri::command]
fn get_setting(state: State<AppState>, key: String) -> Result<Option<String>, String> {
    Ok(state.db.get_setting(&key))
}

#[tauri::command]
fn get_all_settings(
    state: State<AppState>,
    keys: Vec<String>,
) -> Result<std::collections::HashMap<String, String>, String> {
    let mut map = std::collections::HashMap::new();
    for key in &keys {
        if let Some(val) = state.db.get_setting(key) {
            map.insert(key.clone(), val);
        }
    }
    Ok(map)
}

#[tauri::command]
fn set_setting(state: State<AppState>, key: String, value: String) -> Result<(), String> {
    state.db.set_setting(&key, &value)
}

// ── Key generation commands ─────────────────────────────────────────

#[derive(serde::Serialize)]
struct Keypair {
    private_key: String,
    public_key: String,
}

#[tauri::command]
fn generate_keypair() -> Keypair {
    use base64::Engine;
    use x25519_dalek::{PublicKey, StaticSecret};

    let secret = StaticSecret::random_from_rng(&mut rand::rng());
    let public = PublicKey::from(&secret);

    let encoder = base64::engine::general_purpose::STANDARD;
    Keypair {
        private_key: encoder.encode(secret.to_bytes()),
        public_key: encoder.encode(public.as_bytes()),
    }
}

#[tauri::command]
fn derive_public_key(private_key: String) -> Result<String, String> {
    use base64::Engine;
    use x25519_dalek::{PublicKey, StaticSecret};

    let encoder = base64::engine::general_purpose::STANDARD;
    let bytes: [u8; 32] = encoder
        .decode(&private_key)
        .map_err(|e| format!("Base64 invalido: {}", e))?
        .try_into()
        .map_err(|_| "Chave deve ter 32 bytes".to_string())?;

    let secret = StaticSecret::from(bytes);
    let public = PublicKey::from(&secret);
    Ok(encoder.encode(public.as_bytes()))
}

// ── Provisioning commands ───────────────────────────────────────────

#[tauri::command]
fn list_ssh_keys() -> Vec<String> {
    provisioning::list_ssh_keys()
}

#[tauri::command]
fn register_peer(
    ssh_host: String,
    ssh_user: String,
    ssh_key: String,
    server_iface: String,
    client_pubkey: String,
    client_allowed_ips: String,
) -> Result<String, String> {
    provisioning::register_peer(
        &ssh_host,
        &ssh_user,
        &ssh_key,
        &server_iface,
        &client_pubkey,
        &client_allowed_ips,
    )
}

#[tauri::command]
fn check_connectivity(host: String, port: u16) -> Result<String, String> {
    provisioning::check_server_connectivity(&host, port)
}

// ── VPN commands ────────────────────────────────────────────────────

#[tauri::command]
fn connect(state: State<AppState>, profile_id: String, _allow_lan: bool) -> Result<(), String> {
    let profile = {
        let store = state.store.lock().map_err(|e| e.to_string())?;
        store
            .get(&profile_id)
            .ok_or_else(|| "Perfil nao encontrado".to_string())?
    };

    match profile.vpn_type {
        VpnType::Wireguard => {
            let iface_name = format!("bvpn-{}", &profile.id[..8]);
            let config_path = wireguard::write_config(&iface_name, &profile)?;
            wireguard::up(&config_path)?;
            let mut active = state.active_interface.lock().map_err(|e| e.to_string())?;
            *active = Some(iface_name);
        }
        VpnType::Openvpn => {
            openvpn::up(&profile.id)?;
            let mut active = state.active_ovpn.lock().map_err(|e| e.to_string())?;
            *active = Some(profile.id.clone());
        }
    }

    // Track active profile
    {
        let mut ap = state.active_profile_id.lock().map_err(|e| e.to_string())?;
        *ap = Some(profile_id.clone());
    }

    // Apply cascading DNS protection only when profile has DNS configured.
    // Lab/split-tunnel profiles (no DNS) skip all DNS protection to avoid
    // breaking system resolution with iptables rules.
    if !profile.dns.is_empty() {
        let blocker = {
            let ads = state.db.get_setting("block_ads").as_deref() == Some("true");
            let trackers = state.db.get_setting("block_trackers").as_deref() == Some("true");
            let malware = state.db.get_setting("block_malware").as_deref() == Some("true");
            let gambling = state.db.get_setting("block_gambling").as_deref() == Some("true");
            let social = state.db.get_setting("block_social").as_deref() == Some("true");
            let adult = state.db.get_setting("block_adult").as_deref() == Some("true");
            dns::blocker_dns(ads, trackers, malware, gambling, social, adult)
        };
        let has_content_blocker = blocker.is_some();
        let dns_target = blocker.or_else(|| {
            if state.db.get_setting("dns_auto_protect").as_deref() == Some("true") {
                Some("1.1.1.1".to_string())
            } else {
                None
            }
        });
        if let Some(dns_server) = dns_target {
            match dns::protect_cascading(&dns_server, has_content_blocker) {
                Ok(level) => eprintln!("[DNS] protection active: {:?}", level),
                Err(e) => eprintln!("[DNS] cascading protection failed: {}", e),
            }
        }
    } else {
        eprintln!("[DNS] skipped - split-tunnel profile (no DNS)");
    }

    // Auto-start SSH tunnels linked to this profile
    auto_start_tunnels(&state, &profile_id);

    // Start DAITA traffic padding if enabled on this profile
    if profile.daita {
        let gw = profile.endpoint.split(':').next().unwrap_or("").to_string();
        if !gw.is_empty() {
            if let Err(e) = daita::start(&gw) {
                eprintln!("[DAITA] failed to start: {}", e);
            }
        }
    }

    Ok(())
}

fn auto_start_tunnels(state: &AppState, profile_id: &str) {
    let tunnels = state.db.list_ssh_tunnels();
    for tunnel in &tunnels {
        if !tunnel.profile_id.is_empty() && tunnel.profile_id != profile_id {
            continue;
        }
        if ssh::is_running(&tunnel.id) {
            continue;
        }
        if let Err(e) = ssh::start(tunnel) {
            eprintln!("[SSH] failed to auto-start tunnel {}: {}", tunnel.name, e);
        }
    }
}

fn auto_stop_tunnels(state: &AppState, profile_id: &str) {
    let tunnels = state.db.list_ssh_tunnels();
    for tunnel in &tunnels {
        if !tunnel.profile_id.is_empty() && tunnel.profile_id != profile_id {
            continue;
        }
        if !ssh::is_running(&tunnel.id) {
            continue;
        }
        if let Err(e) = ssh::stop(&tunnel.id) {
            eprintln!("[SSH] failed to auto-stop tunnel {}: {}", tunnel.name, e);
        }
    }
}

#[tauri::command]
fn disconnect(state: State<AppState>) -> Result<(), String> {
    // Auto-stop SSH tunnels linked to the active profile
    let profile_id = {
        let mut ap = state.active_profile_id.lock().map_err(|e| e.to_string())?;
        ap.take()
    };
    if let Some(ref pid) = profile_id {
        auto_stop_tunnels(&state, pid);
    }

    connection_guard::stop();

    if killswitch::is_active() {
        let _ = killswitch::disable();
    }
    let _ = dns::restore_cascading();
    if split_tunnel::is_active() {
        let _ = split_tunnel::teardown();
    }
    if obfuscation::is_running() {
        obfuscation::stop();
    }
    if daita::is_active() {
        daita::stop();
    }
    connection_guard::stop();

    let wg_iface = {
        let mut active = state.active_interface.lock().map_err(|e| e.to_string())?;
        active.take()
    };
    if let Some(iface) = wg_iface {
        wireguard::down(&iface)?;
    }

    let ovpn_id = {
        let mut active = state.active_ovpn.lock().map_err(|e| e.to_string())?;
        active.take()
    };
    if let Some(id) = ovpn_id {
        openvpn::down(&id)?;
    }

    Ok(())
}

#[tauri::command]
fn teardown_conflicts() -> Result<Vec<String>, String> {
    wireguard::teardown_conflicts()
}

#[derive(serde::Serialize)]
struct ConnectionStatus {
    connected: bool,
    vpn_type: String,
    interface_name: String,
    handshake_ago: String,
    transfer_rx: String,
    transfer_tx: String,
    endpoint: String,
}

#[tauri::command]
fn get_status(state: State<AppState>) -> Result<Option<ConnectionStatus>, String> {
    let wg_active = state.active_interface.lock().map_err(|e| e.to_string())?;
    if let Some(iface) = wg_active.as_deref() {
        // Use non-privileged status (reads /proc/net/dev) to avoid sudo
        // blocking the UI thread on every 2s poll cycle
        if let Some(st) = wireguard::status(iface) {
            return Ok(Some(ConnectionStatus {
                connected: st.connected,
                vpn_type: "wireguard".to_string(),
                interface_name: st.interface_name,
                handshake_ago: st.handshake_ago,
                transfer_rx: st.transfer_rx,
                transfer_tx: st.transfer_tx,
                endpoint: st.endpoint,
            }));
        }
    }

    let ovpn_active = state.active_ovpn.lock().map_err(|e| e.to_string())?;
    if let Some(id) = ovpn_active.as_deref() {
        if openvpn::is_running(id) {
            let (rx, tx) = read_tun_transfer();
            return Ok(Some(ConnectionStatus {
                connected: true,
                vpn_type: "openvpn".to_string(),
                interface_name: "tun0".to_string(),
                handshake_ago: "ativo".to_string(),
                transfer_rx: rx,
                transfer_tx: tx,
                endpoint: String::new(),
            }));
        }
    }

    Ok(None)
}

// ── Permissions commands ────────────────────────────────────────────

#[tauri::command]
fn check_permissions() -> bool {
    permissions::is_installed()
}

#[tauri::command]
fn install_permissions() -> Result<(), String> {
    permissions::install()
}

#[tauri::command]
fn uninstall_permissions() -> Result<(), String> {
    permissions::uninstall()
}

// ── Kill switch commands ────────────────────────────────────────────

#[tauri::command]
fn enable_killswitch(iface: String, endpoint_ip: String, allow_lan: bool) -> Result<(), String> {
    killswitch::enable(&iface, &endpoint_ip, allow_lan)
}

#[tauri::command]
fn disable_killswitch() -> Result<(), String> {
    killswitch::disable()
}

#[tauri::command]
fn killswitch_status() -> bool {
    killswitch::is_active()
}

// ── Lockdown commands ───────────────────────────────────────────────

#[tauri::command]
fn enable_lockdown(allow_lan: bool) -> Result<(), String> {
    lockdown::enable(allow_lan)
}

#[tauri::command]
fn disable_lockdown() -> Result<(), String> {
    lockdown::disable()
}

#[tauri::command]
fn lockdown_status() -> bool {
    lockdown::is_active()
}

#[tauri::command]
fn restore_lockdown() -> Result<(), String> {
    lockdown::restore_on_boot()
}

// ── DNS protection commands ─────────────────────────────────────────

#[tauri::command]
fn enable_dns_protection(dns_server: String) -> Result<(), String> {
    dns::protect(&dns_server)
}

#[tauri::command]
fn disable_dns_protection() -> Result<(), String> {
    dns::restore()
}

#[tauri::command]
fn dns_protection_status() -> bool {
    dns::is_active()
}

#[tauri::command]
fn check_dns_leak() -> Result<Vec<String>, String> {
    dns::check_leak()
}

// ── DNS cascade commands ──────────────────────────────────────────

#[tauri::command]
fn check_dns_blocking() -> doh::DnsBlockingStatus {
    doh::detect_blocking()
}

#[tauri::command]
fn get_dns_protection_level() -> String {
    match dns::protection_level() {
        dns::DnsProtectionLevel::None => "none".to_string(),
        dns::DnsProtectionLevel::Iptables => "iptables".to_string(),
        dns::DnsProtectionLevel::DohProxy => "doh_proxy".to_string(),
        dns::DnsProtectionLevel::SystemResolved => "system_resolved".to_string(),
    }
}

// ── Content blocker commands ───────────────────────────────────────

#[tauri::command]
fn get_blocker_dns(state: State<AppState>) -> Result<Option<String>, String> {
    let block_ads = state.db.get_setting("block_ads").as_deref() == Some("true");
    let block_trackers = state.db.get_setting("block_trackers").as_deref() == Some("true");
    let block_malware = state.db.get_setting("block_malware").as_deref() == Some("true");
    let block_gambling = state.db.get_setting("block_gambling").as_deref() == Some("true");
    let block_social = state.db.get_setting("block_social").as_deref() == Some("true");
    let block_adult = state.db.get_setting("block_adult").as_deref() == Some("true");
    Ok(dns::blocker_dns(
        block_ads,
        block_trackers,
        block_malware,
        block_gambling,
        block_social,
        block_adult,
    ))
}

#[tauri::command]
fn save_blocker_settings(
    state: State<AppState>,
    block_ads: bool,
    block_trackers: bool,
    block_malware: bool,
    block_gambling: bool,
    block_social: bool,
    block_adult: bool,
) -> Result<(), String> {
    let b = |v: bool| if v { "true" } else { "false" };
    state.db.set_settings_batch(&[
        ("block_ads", b(block_ads)),
        ("block_trackers", b(block_trackers)),
        ("block_malware", b(block_malware)),
        ("block_gambling", b(block_gambling)),
        ("block_social", b(block_social)),
        ("block_adult", b(block_adult)),
    ])?;
    if block_gambling {
        let local_list = include_str!("../blocklists/gambling-br.txt");
        if let Err(e) = hosts_blocker::enable(local_list) {
            eprintln!("[HOSTS] failed to enable gambling blocklist: {}", e);
        }
    } else {
        if let Err(e) = hosts_blocker::disable() {
            eprintln!("[HOSTS] failed to disable gambling blocklist: {}", e);
        }
    }

    Ok(())
}

#[tauri::command]
fn gambling_blocklist_enable() -> Result<usize, String> {
    let local_list = include_str!("../blocklists/gambling-br.txt");
    hosts_blocker::enable(local_list)
}

#[tauri::command]
fn gambling_blocklist_disable() -> Result<(), String> {
    hosts_blocker::disable()
}

#[tauri::command]
fn gambling_blocklist_status() -> hosts_blocker::BlocklistStatus {
    hosts_blocker::status()
}

#[tauri::command]
fn gambling_blocklist_update() -> Result<usize, String> {
    let local_list = include_str!("../blocklists/gambling-br.txt");
    hosts_blocker::update(local_list)
}

// ── Process list for split tunnel ──────────────────────────────────

#[derive(serde::Serialize)]
struct ProcessInfo {
    pid: u32,
    name: String,
}

#[tauri::command]
fn list_processes() -> Vec<ProcessInfo> {
    let mut procs = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return procs;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        let comm_path = entry.path().join("comm");
        if let Ok(comm) = std::fs::read_to_string(&comm_path) {
            let comm = comm.trim().to_string();
            if !comm.is_empty() {
                procs.push(ProcessInfo { pid, name: comm });
            }
        }
    }
    procs.sort_by_key(|a| a.name.to_lowercase());
    procs.dedup_by(|a, b| a.name == b.name);
    procs
}

// ── Split tunnel commands ──────────────────────────────────────────

#[tauri::command]
fn setup_split_tunnel(iface: String) -> Result<(), String> {
    split_tunnel::setup(&iface)
}

#[tauri::command]
fn teardown_split_tunnel() -> Result<(), String> {
    split_tunnel::teardown()
}

#[tauri::command]
fn split_tunnel_add_pid(pid: u32) -> Result<(), String> {
    split_tunnel::add_pid(pid)
}

#[tauri::command]
fn split_tunnel_remove_pid(pid: u32) -> Result<(), String> {
    split_tunnel::remove_pid(pid)
}

#[tauri::command]
fn split_tunnel_list_pids() -> Vec<u32> {
    split_tunnel::list_pids()
}

// ── Connection guard commands ──────────────────────────────────────

#[tauri::command]
fn enable_connection_guard(
    iface: String,
    vpn_type: Option<String>,
    profile_id: Option<String>,
) -> Result<(), String> {
    if vpn_type.as_deref() == Some("openvpn") {
        let pid = profile_id.ok_or("profile_id necessário para OpenVPN guard")?;
        connection_guard::start(connection_guard::VpnGuard::Openvpn { profile_id: pid });
    } else {
        let config_path = dirs::config_dir()
            .unwrap_or_default()
            .join("bullet-vpn")
            .join("interfaces")
            .join(format!("{}.conf", iface));
        if !config_path.exists() {
            return Err(format!("Config not found for interface {}", iface));
        }
        connection_guard::start(connection_guard::VpnGuard::Wireguard {
            iface_name: iface,
            config_path: config_path.to_string_lossy().to_string(),
        });
    }
    Ok(())
}

#[tauri::command]
fn disable_connection_guard() {
    connection_guard::stop();
}

#[tauri::command]
fn connection_guard_status() -> bool {
    connection_guard::is_active()
}

// ── OpenVPN log command ─────────────────────────────────────────────

#[tauri::command]
fn read_ovpn_log(state: State<AppState>) -> String {
    let active = state.active_ovpn.lock().unwrap_or_else(|e| e.into_inner());
    match active.as_deref() {
        Some(id) => openvpn::read_log(id),
        None => String::new(),
    }
}

// ── Diagnostics commands ───────────────────────────────────────────

#[tauri::command]
fn generate_diagnostic_report() -> String {
    diagnostics::generate_report()
}

#[tauri::command]
fn ping_profile_endpoint(endpoint: String) -> Result<u32, String> {
    diagnostics::ping_host(&endpoint)
}

// ── Obfuscation commands ──────────────────────────────────────────

#[tauri::command]
fn start_obfuscation(
    obfuscation_type: String,
    local_port: u16,
    remote_endpoint: String,
) -> Result<u16, String> {
    match obfuscation_type.as_str() {
        "udp2tcp" => obfuscation::start_udp2tcp(local_port, &remote_endpoint),
        "shadowsocks" => {
            let parts: Vec<&str> = remote_endpoint.split(':').collect();
            if parts.len() != 2 {
                return Err("Invalid endpoint format, expected host:port".into());
            }
            let remote_host = parts[0];
            let remote_port: u16 = parts[1]
                .parse()
                .map_err(|_| "Invalid port in endpoint".to_string())?;
            obfuscation::start_shadowsocks(local_port, remote_host, remote_port, "")
        }
        "obfs4" => obfuscation::start_obfs4(local_port, &remote_endpoint, "", 0),
        _ => Err(format!("Unknown obfuscation type: {}", obfuscation_type)),
    }
}

#[tauri::command]
fn stop_obfuscation() -> Result<(), String> {
    obfuscation::stop();
    Ok(())
}

#[tauri::command]
fn obfuscation_status() -> bool {
    obfuscation::is_running()
}

// ── DAITA commands ────────────────────────────────────────────────

#[tauri::command]
fn enable_daita(gateway_ip: String) -> Result<(), String> {
    daita::start(&gateway_ip)
}

#[tauri::command]
fn disable_daita() {
    daita::stop();
}

#[tauri::command]
fn daita_status() -> bool {
    daita::is_active()
}

// ── SSH tunnel commands ─────────────────────────────────────────────

#[tauri::command]
fn list_ssh_tunnels(state: State<AppState>) -> Result<Vec<SshTunnel>, String> {
    let store = state.tunnel_store.lock().map_err(|e| e.to_string())?;
    Ok(store.list())
}

#[tauri::command]
fn add_ssh_tunnel(state: State<AppState>, tunnel: SshTunnel) -> Result<(), String> {
    let mut store = state.tunnel_store.lock().map_err(|e| e.to_string())?;
    store.add(tunnel);
    store.save()
}

#[tauri::command]
fn remove_ssh_tunnel(state: State<AppState>, tunnel_id: String) -> Result<(), String> {
    if ssh::is_running(&tunnel_id) {
        let _ = ssh::stop(&tunnel_id);
    }
    let mut store = state.tunnel_store.lock().map_err(|e| e.to_string())?;
    store.remove(&tunnel_id);
    store.save()
}

#[tauri::command]
fn start_ssh_tunnel(state: State<AppState>, tunnel_id: String) -> Result<u32, String> {
    let store = state.tunnel_store.lock().map_err(|e| e.to_string())?;
    let tunnel = store.get(&tunnel_id).ok_or("Tunnel nao encontrado")?;
    drop(store);
    ssh::start(&tunnel)
}

#[tauri::command]
fn stop_ssh_tunnel(tunnel_id: String) -> Result<(), String> {
    ssh::stop(&tunnel_id)
}

#[tauri::command]
fn check_ssh_tunnel(tunnel_id: String) -> bool {
    ssh::is_running(&tunnel_id)
}

// ── Helpers ─────────────────────────────────────────────────────────

fn read_tun_transfer() -> (String, String) {
    let content = match std::fs::read_to_string("/proc/net/dev") {
        Ok(c) => c,
        Err(_) => return ("0 B".to_string(), "0 B".to_string()),
    };

    for line in content.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("tun0:") {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() >= 9 {
                let rx: u64 = parts[0].parse().unwrap_or(0);
                let tx: u64 = parts[8].parse().unwrap_or(0);
                return (format_bytes(rx), format_bytes(tx));
            }
        }
    }
    ("0 B".to_string(), "0 B".to_string())
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.2} GiB", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.2} MiB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.2} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{} B", bytes)
    }
}

// ── Update check ──────────────────────────────────────────────────

#[derive(serde::Serialize)]
struct UpdateInfo {
    current: String,
    latest: String,
    has_update: bool,
    url: String,
}

fn fetch_release_json() -> Result<String, String> {
    let output = std::process::Command::new("curl")
        .args([
            "-sL",
            "-H",
            "Accept: application/vnd.github.v3+json",
            "https://api.github.com/repos/Bulletdev/Bullet-VPN/releases/latest",
        ])
        .output()
        .map_err(|e| format!("curl falhou: {}", e))?;
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

#[tauri::command]
fn get_app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

#[tauri::command]
fn check_update() -> Result<UpdateInfo, String> {
    let current = env!("CARGO_PKG_VERSION").to_string();
    let body = fetch_release_json()?;

    let latest = body
        .split("\"tag_name\"")
        .nth(1)
        .and_then(|s| s.split('"').nth(1))
        .unwrap_or("")
        .trim_start_matches('v')
        .to_string();

    let download_url = body
        .split("\"html_url\"")
        .nth(1)
        .and_then(|s| s.split('"').nth(1))
        .unwrap_or("https://github.com/Bulletdev/Bullet-VPN/releases")
        .to_string();

    let has_update = !latest.is_empty() && latest != current;

    Ok(UpdateInfo {
        current,
        latest,
        has_update,
        url: download_url,
    })
}

#[tauri::command]
async fn self_update(app: tauri::AppHandle) -> Result<String, String> {
    let emit = |step: &str| {
        let _ = app.emit("update-progress", step);
    };

    emit("fetching");
    let body = tauri::async_runtime::spawn_blocking(fetch_release_json)
        .await
        .map_err(|e| e.to_string())??;

    let asset_url = find_asset_url(&body, ".deb")
        .or_else(|| find_asset_url(&body, ".AppImage"))
        .ok_or("Nenhum asset compatível encontrado na release.")?;

    let ext = if asset_url.contains(".AppImage") {
        ".AppImage"
    } else {
        ".deb"
    };
    let tmp_dir = std::env::temp_dir().join("bullet-vpn-update");
    std::fs::create_dir_all(&tmp_dir).map_err(|e| e.to_string())?;
    let dest = tmp_dir.join(format!("bullet-vpn-latest{}", ext));

    emit("downloading");
    let dest_clone = dest.clone();
    let status = tauri::async_runtime::spawn_blocking(move || {
        std::process::Command::new("curl")
            .args([
                "-fSL",
                "--connect-timeout",
                "15",
                "--max-time",
                "600",
                "-o",
                &dest_clone.to_string_lossy(),
                &asset_url,
            ])
            .status()
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("download falhou: {}", e))?;
    if !status.success() {
        return Err("Falha no download do update.".into());
    }

    let file_size = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
    if file_size < 1_000_000 {
        return Err("Arquivo baixado é muito pequeno ou inválido.".into());
    }

    emit("installing");
    if ext == ".deb" {
        let dest_clone = dest.clone();
        let out = tauri::async_runtime::spawn_blocking(move || {
            std::process::Command::new("pkexec")
                .args(["dpkg", "-i", &dest_clone.to_string_lossy()])
                .output()
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("dpkg falhou: {}", e))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(format!("Instalação falhou: {}", stderr.trim()));
        }
        emit("done");
        Ok("Atualizado via .deb. Reinicie o app.".into())
    } else {
        let dest_clone = dest.clone();
        let out = tauri::async_runtime::spawn_blocking(move || {
            std::process::Command::new("pkexec")
                .args([
                    "cp",
                    &dest_clone.to_string_lossy(),
                    &std::env::current_exe().unwrap().to_string_lossy(),
                ])
                .output()
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("Falha ao instalar AppImage: {}", e))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(format!("Instalação falhou: {}", stderr.trim()));
        }
        emit("done");
        Ok("Atualizado via AppImage. Reinicie o app.".into())
    }
}

fn find_asset_url(json: &str, suffix: &str) -> Option<String> {
    for chunk in json.split("\"browser_download_url\"") {
        if let Some(url) = chunk.split('"').nth(1) {
            if url.ends_with(suffix) {
                return Some(url.to_string());
            }
        }
    }
    None
}

// ── Entry point ─────────────────────────────────────────────────────

pub fn run() {
    if killswitch::is_active() {
        let _ = killswitch::disable();
    }
    let _ = dns::restore_cascading();
    if split_tunnel::is_active() {
        let _ = split_tunnel::teardown();
    }
    connection_guard::stop();

    // Restore persistent lockdown rules if they were active
    let _ = lockdown::restore_on_boot();

    let database = Arc::new(db::Database::open().expect("failed to open database"));
    let store = ProfileStore::new(database.clone());
    let tunnel_store = TunnelStore::new(database.clone());

    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .manage(AppState {
            store: Mutex::new(store),
            tunnel_store: Mutex::new(tunnel_store),
            db: database,
            active_interface: Mutex::new(None),
            active_ovpn: Mutex::new(None),
            active_profile_id: Mutex::new(None),
        })
        .setup(|app| {
            let label = MenuItem::with_id(app, "label", "Bullet VPN v3.2.6", false, None::<&str>)?;
            let show = MenuItem::with_id(app, "show", "Mostrar", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Sair", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&label, &show, &quit])?;

            TrayIconBuilder::new()
                .menu(&menu)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    }
                    "quit" => {
                        let state: State<AppState> = app.state();
                        if let Ok(iface) = state.active_interface.lock() {
                            if let Some(name) = iface.as_deref() {
                                let _ = wireguard::down(name);
                            }
                        }
                        if let Ok(ovpn) = state.active_ovpn.lock() {
                            if let Some(id) = ovpn.as_deref() {
                                let _ = openvpn::down(id);
                            }
                        }
                        let _ = dns::restore();
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let tauri::tray::TrayIconEvent::Click { .. } = event {
                        if let Some(w) = tray.app_handle().get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    }
                })
                .build(app)?;

            if let Some(window) = app.get_webview_window("main") {
                {
                    let png_bytes = include_bytes!("../icons/icon.png");
                    if let Ok(icon) = tauri::image::Image::from_bytes(png_bytes) {
                        let _ = window.set_icon(icon);
                    }
                }

                let w = window.clone();
                window.on_window_event(move |event| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        api.prevent_close();
                        let _ = w.hide();
                    }
                });
            }

            // Clean up orphaned bvpn interfaces and nftables from prior crash/kill
            let iface_conf_dir = dirs::config_dir()
                .unwrap_or_else(|| std::path::PathBuf::from("."))
                .join("bullet-vpn")
                .join("interfaces");
            for entry in std::fs::read_dir("/sys/class/net")
                .into_iter()
                .flatten()
                .flatten()
            {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("bvpn-") {
                    let conf = iface_conf_dir.join(format!("{}.conf", name));
                    if conf.exists() {
                        let _ = std::process::Command::new(permissions::priv_cmd())
                            .args(["wg-quick", "down", &conf.to_string_lossy()])
                            .output();
                    } else {
                        let _ = std::process::Command::new(permissions::priv_cmd())
                            .args(["ip", "link", "delete", "dev", &name])
                            .output();
                    }
                    eprintln!("[CLEANUP] removed orphan interface {}", name);
                }
            }
            // Clean up orphaned wg-quick nftables tables (left by crashed sessions)
            if let Ok(output) = std::process::Command::new("nft")
                .args(["list", "tables"])
                .output()
            {
                let tables = String::from_utf8_lossy(&output.stdout);
                for line in tables.lines() {
                    if line.contains("wg-quick-bvpn-") {
                        let parts: Vec<&str> = line.split_whitespace().collect();
                        if parts.len() >= 3 {
                            let family = parts[1];
                            let table_name = parts[2];
                            let _ = std::process::Command::new(permissions::priv_cmd())
                                .args(["nft", "delete", "table", family, table_name])
                                .output();
                            eprintln!("[CLEANUP] removed orphan nftables {}", line.trim());
                        }
                    }
                }
            }

            // Auto-connect on startup if configured
            let app_state: State<AppState> = app.state();
            let should_connect = app_state.db.get_setting("auto_connect");
            if should_connect.as_deref() == Some("true") {
                if let Some(pid) = app_state.db.get_setting("default_profile_id") {
                    let profile = {
                        let store = app_state.store.lock().unwrap_or_else(|e| e.into_inner());
                        store.get(&pid)
                    };
                    if let Some(profile) = profile {
                        let handle = app.handle().clone();
                        std::thread::spawn(move || {
                            let _ = handle.emit("auto-connect", &pid);
                        });
                        eprintln!("[AUTO-CONNECT] scheduled for profile: {}", profile.name);
                    }
                }
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            list_profiles,
            add_profile,
            remove_profile,
            import_ovpn,
            get_setting,
            get_all_settings,
            set_setting,
            generate_keypair,
            derive_public_key,
            connect,
            disconnect,
            get_status,
            teardown_conflicts,
            check_permissions,
            install_permissions,
            uninstall_permissions,
            enable_killswitch,
            disable_killswitch,
            killswitch_status,
            enable_lockdown,
            disable_lockdown,
            lockdown_status,
            restore_lockdown,
            enable_dns_protection,
            disable_dns_protection,
            dns_protection_status,
            check_dns_leak,
            check_dns_blocking,
            get_dns_protection_level,
            list_ssh_tunnels,
            add_ssh_tunnel,
            remove_ssh_tunnel,
            start_ssh_tunnel,
            stop_ssh_tunnel,
            check_ssh_tunnel,
            read_ovpn_log,
            setup_split_tunnel,
            teardown_split_tunnel,
            split_tunnel_add_pid,
            split_tunnel_remove_pid,
            split_tunnel_list_pids,
            list_processes,
            list_ssh_keys,
            register_peer,
            check_connectivity,
            enable_connection_guard,
            disable_connection_guard,
            connection_guard_status,
            get_app_version,
            check_update,
            self_update,
            generate_diagnostic_report,
            ping_profile_endpoint,
            start_obfuscation,
            stop_obfuscation,
            obfuscation_status,
            get_blocker_dns,
            save_blocker_settings,
            gambling_blocklist_enable,
            gambling_blocklist_disable,
            gambling_blocklist_status,
            gambling_blocklist_update,
            enable_daita,
            disable_daita,
            daita_status,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
