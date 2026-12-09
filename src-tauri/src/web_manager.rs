use crate::podman::SharedPodmanEngine;
use serde::Serialize;
use serde_json::Value;
use std::{fs, io::{Read, Write}, net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener}, path::PathBuf, sync::{Arc, OnceLock}, thread, time::Duration};

const WEB_PORT: u16 = 8787;
static WEB_INFO: OnceLock<WebManagerInfo> = OnceLock::new();
const PAGE: &str = include_str!("../../web/index.html");

#[derive(Clone, Serialize)]
pub struct WebManagerInfo { pub url: String, pub token: String, pub running: bool }

fn token_file() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join("minecraft-server").join("web_manager.token")
}
fn load_or_create_token() -> Result<String, String> {
    let path = token_file();
    if let Ok(value) = fs::read_to_string(&path) {
        let value = value.trim().to_string();
        if value.len() >= 32 { return Ok(value); }
    }
    let mut bytes = [0u8; 32];
    #[cfg(unix)] {
        use std::io::Read;
        fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes)).map_err(|e| e.to_string())?;
    }
    #[cfg(not(unix))] {
        for (i, b) in bytes.iter_mut().enumerate() { *b = (std::process::id() as u8).wrapping_add(i as u8).wrapping_add((chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0) >> (i % 8)) as u8); }
    }
    let token = bytes.iter().map(|b| format!("{:02x}", b)).collect::<String>();
    fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    fs::write(&path, &token).map_err(|e| e.to_string())?;
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?; }
    Ok(token)
}

pub fn start(engine: SharedPodmanEngine) -> Result<WebManagerInfo, String> {
    if let Some(info) = WEB_INFO.get() { return Ok(info.clone()); }
    let ip = crate::network::get_local_ip().ok_or("Impossible de détecter l'adresse IP locale")?;
    let parsed: Ipv4Addr = ip.parse().map_err(|_| "Adresse IPv4 locale indisponible")?;
    if parsed.is_unspecified() || parsed.is_loopback() { return Err("Aucune interface réseau LAN détectée".into()); }
    let token = load_or_create_token()?;
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(parsed), WEB_PORT)).map_err(|e| format!("Impossible de démarrer le gestionnaire web sur {}:{} : {}", ip, WEB_PORT, e))?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let info = WebManagerInfo { url: format!("http://{}:{}", ip, WEB_PORT), token, running: true };
    let _ = WEB_INFO.set(info.clone());
    let thread_token = info.token.clone();
    thread::Builder::new().name("mcdeck-web".into()).spawn(move || {
        loop {
            match listener.accept() {
                Ok((mut stream, peer)) => {
                    let engine = engine.clone();
                    let secret = thread_token.clone();
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
                    let mut buf = [0u8; 8192];
                    let n = match stream.read(&mut buf) { Ok(n) => n, Err(_) => continue };
                    if n == 0 { continue; }
                    let request = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first = request.lines().next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("/");
                    let auth_ok = request.lines().find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                        .map(|l| l.trim().strip_prefix("Authorization:").or_else(|| l.trim().strip_prefix("authorization:")).unwrap_or("").trim() == format!("Bearer {}", secret))
                        .unwrap_or(false);
                    let local_peer = peer.ip().is_loopback() || match peer.ip() { IpAddr::V4(v) => v.is_private() || v.is_link_local(), IpAddr::V6(v) => v.is_loopback() || v.is_unique_local() };
                    let (status, content_type, body) = if !local_peer {
                        ("403 Forbidden", "text/plain", "LAN only".to_string())
                    } else if method == "GET" && path == "/" {
                        ("200 OK", "text/html; charset=utf-8", PAGE.to_string())
                    } else if path.starts_with("/api/") && !auth_ok {
                        ("401 Unauthorized", "application/json", "{\"error\":\"Unauthorized\"}".into())
                    } else if method == "GET" && path == "/api/status" {
                        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
                        match runtime { Ok(rt) => { let s = rt.block_on(engine.get_pod_status_detailed()); ("200 OK", "application/json", serde_json::to_string(&s).unwrap_or_else(|_| "{}".into())) }, Err(e) => ("500 Internal Server Error", "text/plain", e.to_string()) }
                    } else if method == "GET" && path == "/api/metrics" {
                        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
                        match runtime { Ok(rt) => { let m = rt.block_on(collect_metrics(&engine)); ("200 OK", "application/json", serde_json::to_string(&m).unwrap_or_else(|_| "{}".into())) }, Err(e) => ("500 Internal Server Error", "text/plain", e.to_string()) }
                    } else if method == "GET" && path == "/api/logs" {
                        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
                        match runtime { Ok(rt) => { let logs = rt.block_on(engine.get_server_logs(100)).unwrap_or_default(); ("200 OK", "application/json", serde_json::to_string(&logs).unwrap_or_else(|_| "null".into())) }, Err(e) => ("500 Internal Server Error", "text/plain", e.to_string()) }
                    } else if method == "POST" && ["/api/start", "/api/stop", "/api/restart"].contains(&path) {
                        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
                        match runtime {
                            Ok(rt) => { let result = rt.block_on(async { match path { "/api/start" => engine.start_pod().await, "/api/stop" => engine.stop_pod().await, _ => engine.restart_pod().await } }); match result { Ok(message) => ("200 OK", "application/json", serde_json::json!({"message":message}).to_string()), Err(e) => ("500 Internal Server Error", "application/json", serde_json::json!({"error":e}).to_string()) } },
                            Err(e) => ("500 Internal Server Error", "text/plain", e.to_string())
                        }
                    } else { ("404 Not Found", "text/plain", "Not found".into()) };
                    let response = format!("HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\n\r\n{}", status, content_type, body.len(), body);
                    let _ = stream.write_all(response.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(100)),
                Err(_) => thread::sleep(Duration::from_millis(500)),
            }
        }
    }).map_err(|e| e.to_string())?;
    Ok(info)
}


#[derive(Serialize)]
struct Metrics {
    cpu_percent: f64, ram_used_mb: u64, ram_total_mb: u64, ram_percent: f64,
    disk_used_gb: f64, disk_total_gb: f64, disk_percent: f64,
    container_cpu_percent: Option<f64>, container_memory: Option<String>,
}
fn cpu_snapshot() -> Option<(u64,u64)> {
    let s=fs::read_to_string("/proc/stat").ok()?;
    let l=s.lines().next()?;
    let mut n=l.split_whitespace().skip(1).map(|v|v.parse::<u64>().ok());
    let user=n.next()??; let nice=n.next()??; let system=n.next()??; let idle=n.next()??;
    let iowait=n.next().flatten().unwrap_or(0); let irq=n.next().flatten().unwrap_or(0);
    let softirq=n.next().flatten().unwrap_or(0); let steal=n.next().flatten().unwrap_or(0);
    let idle_all=idle+iowait; let total=user+nice+system+idle_all+irq+softirq+steal;
    Some((total,idle_all))
}
fn memory_snapshot() -> Option<(u64,u64)> {
    let s=fs::read_to_string("/proc/meminfo").ok()?;
    let mut total=0; let mut available=0;
    for l in s.lines() {
        let mut p=l.split_whitespace();
        match p.next()? {
            "MemTotal:" => total=p.next()?.parse::<u64>().ok()?,
            "MemAvailable:" => available=p.next()?.parse::<u64>().ok()?,
            _=>{}
        }
    }
    if total==0 {None} else {Some((total.saturating_sub(available),total))}
}
fn parse_percent(v: &Value) -> Option<f64> {
    v.as_str()?.trim().trim_end_matches('%').parse().ok()
}
async fn collect_metrics(engine: &SharedPodmanEngine) -> Metrics {
    let before=cpu_snapshot();
    tokio::time::sleep(Duration::from_millis(180)).await;
    let after=cpu_snapshot();
    let cpu=match (before,after) {
        (Some((t1,i1)),Some((t2,i2))) if t2>t1 => (100.0*(t2-t1).saturating_sub(i2.saturating_sub(i1)) as f64/(t2-t1) as f64).clamp(0.0,100.0),
        _=>0.0
    };
    let (used,total)=memory_snapshot().unwrap_or((0,0));
    let (disk_used,disk_total)=match std::process::Command::new("df").args(["-B1","--output=used,size"]).arg(dirs::home_dir().unwrap_or_else(||PathBuf::from("/"))).output() {
        Ok(o) if o.status.success()=>String::from_utf8_lossy(&o.stdout).lines().nth(1).and_then(|l|{let mut p=l.split_whitespace();Some((p.next()?.parse::<u64>().ok()?,p.next()?.parse::<u64>().ok()?))}).unwrap_or((0,0)),
        _=>(0,0)
    };
    let (_,stats)=engine.run_podman(&["stats","--no-stream","--format","json","mc-server"]).await;
    let value:Value=serde_json::from_str(&stats).unwrap_or(Value::Null);
    let row=value.as_array().and_then(|a|a.first()).unwrap_or(&value);
    let container_cpu_percent=row.get("CPU").or_else(||row.get("CPUPerc")).and_then(parse_percent);
    let container_memory=row.get("MemUsage").or_else(||row.get("Mem")).and_then(|v|v.as_str()).map(str::to_string);
    Metrics {
        cpu_percent:cpu, ram_used_mb:used/1024, ram_total_mb:total/1024,
        ram_percent:if total>0 {used as f64*100.0/total as f64}else{0.0},
        disk_used_gb:disk_used as f64/1_000_000_000.0, disk_total_gb:disk_total as f64/1_000_000_000.0,
        disk_percent:if disk_total>0 {disk_used as f64*100.0/disk_total as f64}else{0.0},
        container_cpu_percent, container_memory
    }
}

pub fn info() -> Option<WebManagerInfo> { WEB_INFO.get().cloned() }
