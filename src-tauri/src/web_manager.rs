use crate::podman::SharedPodmanEngine;
use serde::Serialize;
use serde_json::Value;
use std::{fs, io::{BufRead, BufReader, Read, Write}, net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream}, path::PathBuf, sync::OnceLock, thread, time::Duration};

const WEB_PORT: u16 = 8787;
const MAX_UPLOAD_BYTES: u64 = 8 * 1024 * 1024 * 1024;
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

fn response(stream: &mut TcpStream, status: &str, content_type: &str, body: &str) {
    let header = format!("HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\n\r\n", status, content_type, body.as_bytes().len());
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body.as_bytes());
}

fn safe_upload_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    if name.is_empty() || name.len() > 180 || name == "." || name == ".." { return None; }
    if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-') { return None; }
    let lower = name.to_ascii_lowercase();
    if ![ ".mrpack", ".zip", ".rar" ].iter().any(|ext| lower.ends_with(ext)) { return None; }
    Some(name.to_string())
}

fn handle_client(mut stream: TcpStream, peer: SocketAddr, engine: SharedPodmanEngine, secret: &str) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let mut reader = BufReader::with_capacity(1, &mut stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() || request_line.is_empty() { return; }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    let mut content_length = 0u64;
    let mut auth = String::new();
    let mut upload_name = String::new();
    let mut header_count = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() { return; }
        if line == "\r\n" || line == "\n" || line.is_empty() { break; }
        header_count += line.len();
        if header_count > 16 * 1024 { return; }
        if let Some((key, value)) = line.split_once(':') {
            match key.trim().to_ascii_lowercase().as_str() {
                "content-length" => content_length = value.trim().parse().unwrap_or(u64::MAX),
                "authorization" => auth = value.trim().to_string(),
                "x-upload-filename" => upload_name = value.trim().to_string(),
                _ => {}
            }
        }
    }
    drop(reader);

    let local_peer = peer.ip().is_loopback() || match peer.ip() { IpAddr::V4(v) => v.is_private() || v.is_link_local(), IpAddr::V6(v) => v.is_loopback() || v.is_unique_local() };
    if !local_peer { response(&mut stream, "403 Forbidden", "text/plain", "LAN only"); return; }
    if target.starts_with("/api/") && auth != format!("Bearer {}", secret) {
        response(&mut stream, "401 Unauthorized", "application/json", "{\"error\":\"Unauthorized\"}"); return;
    }

    if method == "PUT" && target == "/api/upload" {
        if content_length == 0 || content_length > MAX_UPLOAD_BYTES {
            response(&mut stream, "413 Payload Too Large", "application/json", "{\"error\":\"Fichier vide ou supérieur à 8 Gio\"}"); return;
        }
        let Some(name) = safe_upload_name(&upload_name) else {
            response(&mut stream, "400 Bad Request", "application/json", "{\"error\":\"Nom ou extension invalide. Formats acceptés : .mrpack, .zip, .rar\"}"); return;
        };
        let inbox = dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join("minecraft-server").join("imports").join("inbox");
        if let Err(e) = fs::create_dir_all(&inbox) {
            response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":format!("Impossible de préparer le dossier d'import : {}",e)}).to_string()); return;
        }
        let destination = inbox.join(&name);
        if destination.exists() {
            response(&mut stream, "409 Conflict", "application/json", "{\"error\":\"Un fichier portant ce nom existe déjà dans la boîte d'import\"}"); return;
        }
        let temp = inbox.join(format!(".{}.{}.part", name, std::process::id()));
        let mut output = match fs::OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(f) => f,
            Err(e) => { response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":format!("Impossible de créer le fichier temporaire : {}",e)}).to_string()); return; }
        };
        let mut remaining = content_length;
        let mut buffer = [0u8; 64 * 1024];
        let mut failed = None;
        while remaining > 0 {
            let take = std::cmp::min(remaining, buffer.len() as u64) as usize;
            match stream.read(&mut buffer[..take]) {
                Ok(0) => { failed = Some("Connexion interrompue avant la fin du transfert".to_string()); break; }
                Ok(n) => {
                    if let Err(e) = output.write_all(&buffer[..n]) { failed = Some(e.to_string()); break; }
                    remaining -= n as u64;
                }
                Err(e) => { failed = Some(e.to_string()); break; }
            }
        }
        if let Some(error) = failed {
            drop(output); let _ = fs::remove_file(&temp);
            response(&mut stream, "400 Bad Request", "application/json", &serde_json::json!({"error":error}).to_string()); return;
        }
        if let Err(e) = output.flush() {
            drop(output); let _ = fs::remove_file(&temp);
            response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":e.to_string()}).to_string()); return;
        }
        drop(output);
        if let Err(e) = fs::rename(&temp, &destination) {
            let _ = fs::remove_file(&temp);
            response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":format!("Impossible de finaliser le transfert : {}",e)}).to_string()); return;
        }
        #[cfg(unix)] {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&destination, fs::Permissions::from_mode(0o660));
        }
        response(&mut stream, "201 Created", "application/json", &serde_json::json!({"message":"Fichier reçu", "filename":name, "bytes":content_length, "path":destination.to_string_lossy()}).to_string());
        return;
    }

    let (status, content_type, body) = if method == "GET" && target == "/" {
        ("200 OK", "text/html; charset=utf-8", PAGE.to_string())
    } else if method == "GET" && target == "/api/status" {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime { Ok(rt) => { let s = rt.block_on(engine.get_pod_status_detailed()); ("200 OK", "application/json", serde_json::to_string(&s).unwrap_or_else(|_| "{}".into())) }, Err(e) => ("500 Internal Server Error", "text/plain", e.to_string()) }
    } else if method == "GET" && target == "/api/metrics" {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime { Ok(rt) => { let m = rt.block_on(collect_metrics(&engine)); ("200 OK", "application/json", serde_json::to_string(&m).unwrap_or_else(|_| "{}".into())) }, Err(e) => ("500 Internal Server Error", "text/plain", e.to_string()) }
    } else if method == "GET" && target == "/api/logs" {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime { Ok(rt) => { let logs = rt.block_on(engine.get_server_logs(100)).unwrap_or_default(); ("200 OK", "application/json", serde_json::to_string(&logs).unwrap_or_else(|_| "null".into())) }, Err(e) => ("500 Internal Server Error", "text/plain", e.to_string()) }
    } else if method == "POST" && ["/api/start", "/api/stop", "/api/restart"].contains(&target) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime {
            Ok(rt) => { let result = rt.block_on(async { match target { "/api/start" => engine.start_pod().await, "/api/stop" => engine.stop_pod().await, _ => engine.restart_pod().await } }); match result { Ok(message) => ("200 OK", "application/json", serde_json::json!({"message":message}).to_string()), Err(e) => ("500 Internal Server Error", "application/json", serde_json::json!({"error":e}).to_string()) } },
            Err(e) => ("500 Internal Server Error", "text/plain", e.to_string())
        }
    } else { ("404 Not Found", "text/plain", "Not found".into()) };
    response(&mut stream, status, content_type, &body);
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
                Ok((stream, peer)) => {
                    let engine = engine.clone();
                    let secret = thread_token.clone();
                    let _ = thread::Builder::new().name("mcdeck-web-client".into()).spawn(move || handle_client(stream, peer, engine, &secret));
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
