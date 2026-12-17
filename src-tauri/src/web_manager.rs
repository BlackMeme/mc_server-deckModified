use crate::podman::SharedPodmanEngine;
use crate::models::ServerConfig;
use serde::Serialize;
use serde_json::Value;
use sha1::Sha1;
use sha2::{Digest, Sha512};
use std::{fs, io::{BufRead, BufReader, Read, Write}, net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream}, path::{Path, PathBuf, Component}, sync::{Mutex, OnceLock}, thread, time::{Duration, Instant}};

const WEB_PORT: u16 = 8787;
const MAX_UPLOAD_BYTES: u64 = 12 * 1024 * 1024 * 1024;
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

fn response_bytes(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let header = format!("HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\nCache-Control: public, max-age=86400\r\n\r\n", status, content_type, body.len());
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
}

fn safe_upload_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    if name.is_empty() || name.len() > 180 || name == "." || name == ".." { return None; }
    if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-') { return None; }
    let lower = name.to_ascii_lowercase();
    if ![ ".mrpack", ".zip", ".rar" ].iter().any(|ext| lower.ends_with(ext)) { return None; }
    Some(name.to_string())
}

fn import_inbox() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join("minecraft-server").join("data").join(".modpack-imports")
}

// Répertoire d'arrivée dédié aux envois HTTP, possédé par l'utilisateur SteamOS.
fn web_import_inbox(engine: &SharedPodmanEngine) -> Result<PathBuf, String> {
    let inbox = engine.base_dir.join("web-imports");
    fs::create_dir_all(&inbox)
        .map_err(|e| format!("Création du dossier web-imports impossible : {}", e))?;
    #[cfg(unix)] {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&inbox, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("Configuration des permissions de web-imports impossible : {}", e))?;
    }
    Ok(inbox)
}

fn find_import_file(engine: &SharedPodmanEngine, name: &str) -> PathBuf {
    let web_file = engine.base_dir.join("web-imports").join(name);
    if web_file.is_file() { web_file } else { import_inbox().join(name) }
}

fn validate_mrpack(path: &std::path::Path, progress_engine: Option<&SharedPodmanEngine>) -> Result<Value, String> {
    let file = fs::File::open(path).map_err(|e| format!("Impossible d'ouvrir le modpack : {}", e))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("Archive MRPACK invalide : {}", e))?;
    if archive.len() > 20000 { return Err("Archive refusée : trop de fichiers".into()); }
    let mut total_uncompressed = 0u64;
    for position in 0..archive.len() {
        if position == 0 || position % 250 == 0 || position + 1 == archive.len() {
            if let Some(engine) = progress_engine {
                let percent = 2 + ((position + 1) * 5 / archive.len().max(1)) as u8;
                set_install_progress(engine, "validation", percent, &format!("Vérification de l'archive : {}/{} entrées…", position + 1, archive.len()), false, false);
            }
        }
        let entry = archive.by_index(position).map_err(|e| format!("Entrée ZIP invalide : {}", e))?;
        let entry_name = entry.name();
        if entry_name.starts_with('/') || entry_name.chars().any(|ch| ch == char::from(92))
            || entry_name.split('/').any(|part| part == ".." || part == ".")
            || entry_name.as_bytes().get(1) == Some(&b':') {
            return Err(format!("Chemin dangereux dans l'archive : {}", entry_name));
        }
        total_uncompressed = total_uncompressed.saturating_add(entry.size());
        if total_uncompressed > 20 * 1024 * 1024 * 1024 {
            return Err("Archive refusée : taille décompressée supérieure à 20 Gio".into());
        }
    }
    let mut index = archive.by_name("modrinth.index.json")
        .map_err(|_| "Ce fichier ne contient pas modrinth.index.json : ce n'est pas un .mrpack valide".to_string())?;
    if index.size() > 4 * 1024 * 1024 { return Err("Manifeste du modpack trop volumineux".into()); }
    let mut raw = String::new();
    index.read_to_string(&mut raw).map_err(|e| format!("Lecture du manifeste impossible : {}", e))?;
    let manifest: Value = serde_json::from_str(&raw).map_err(|e| format!("Manifeste Modrinth invalide : {}", e))?;
    if manifest.get("formatVersion").and_then(Value::as_u64) != Some(1)
        || manifest.get("game").and_then(Value::as_str) != Some("minecraft") {
        return Err("Format MRPACK non pris en charge (Minecraft formatVersion 1 requis)".into());
    }
    let dependencies = manifest.get("dependencies").and_then(Value::as_object)
        .ok_or("Le manifeste ne contient pas les dépendances Minecraft")?;
    if !dependencies.contains_key("minecraft") {
        return Err("Version Minecraft absente du manifeste".into());
    }
    if !["neoforge", "forge", "fabric-loader", "quilt-loader"].iter().any(|key| dependencies.contains_key(*key)) {
        return Err("Loader absent ou non pris en charge. Loader attendu : NeoForge, Forge, Fabric ou Quilt.".into());
    }
    let files = manifest.get("files").and_then(Value::as_array)
        .ok_or("Liste des fichiers du modpack invalide")?;
    if files.len() > 20000 { return Err("Le modpack contient trop de fichiers référencés".into()); }
    for entry in files {
        let path = entry.get("path").and_then(Value::as_str).ok_or("Chemin de fichier manquant dans le manifeste")?;
        if path.is_empty() || path.starts_with('/') || path.chars().any(|ch| ch == char::from(92))
            || path.split('/').any(|part| part == ".." || part == "." || part.is_empty())
            || path.as_bytes().get(1) == Some(&b':') {
            return Err(format!("Chemin dangereux détecté dans le modpack : {}", path));
        }
    }
    Ok(manifest)
}

pub fn active_modpack_info(engine: &SharedPodmanEngine) -> Option<Value> {
    let metadata_path = engine.base_dir.join("active_modpack.json");
    if let Ok(content) = fs::read_to_string(&metadata_path) {
        if let Ok(value) = serde_json::from_str::<Value>(&content) { return Some(value); }
    }

    // Migration douce : les anciennes installations stockaient déjà le chemin du MRPACK
    // dans la configuration, mais pas encore son manifeste résumé.
    let mut config = engine.load_config();
    let local_path = config.custom_env.get("MODRINTH_MODPACK")?.strip_prefix("/data/")?.to_string();
    let archive_path = engine.data_dir.join(&local_path);
    let manifest = validate_mrpack(&archive_path, None).ok()?;
    let dependencies = manifest.get("dependencies")?.as_object()?;
    let minecraft = dependencies.get("minecraft")?.as_str()?.to_string();
    let (loader_name, loader_version) = ["neoforge", "forge", "fabric-loader", "quilt-loader"].iter()
        .find_map(|key| dependencies.get(*key).and_then(Value::as_str).map(|v| ((*key).to_string(), v.to_string())))?;
    let java_image = java_image_for_minecraft(&minecraft);
    config.version = minecraft.clone();
    config.server_type = "MODRINTH".into();
    config.custom_env.insert("JAVA_IMAGE_TAG".into(), java_image.into());
    let loader_key = match loader_name.as_str() {
        "forge" => Some("forge"), "fabric-loader" => Some("fabric"),
        "quilt-loader" => Some("quilt"), "neoforge" => Some("neoforge"), _ => None
    };
    if let Some(key) = loader_key { config.custom_env.insert("MODRINTH_LOADER".into(), key.into()); }
    engine.save_config(&config);

    let info = serde_json::json!({
        "name": manifest.get("name").and_then(Value::as_str).unwrap_or("Modpack Modrinth"),
        "minecraft": minecraft,
        "loader": {"name": loader_name, "version": loader_version},
        "java_image": java_image,
        "filename": archive_path.file_name().and_then(|n| n.to_str()).unwrap_or("modpack.mrpack"),
        "installed_at": chrono::Utc::now().to_rfc3339(),
        "migrated": true
    });
    let _ = fs::write(&metadata_path, serde_json::to_vec_pretty(&info).ok()?);
    Some(info)
}

fn java_image_for_minecraft(version: &str) -> &'static str {
    let mut parts = version.split('.').filter_map(|p| p.parse::<u32>().ok());
    let major = parts.next().unwrap_or(1);
    let minor = parts.next().unwrap_or(21);
    let patch = parts.next().unwrap_or(0);
    if major != 1 { return "java21"; }
    match minor {
        0..=16 => "java8",
        17 => "java16",
        18..=20 if minor < 20 || patch <= 4 => "java17",
        20..=21 => "java21",
        _ => "java21",
    }
}

fn install_progress_path(engine: &SharedPodmanEngine) -> PathBuf {
    engine.base_dir.join("install_progress.json")
}

fn set_install_progress(engine: &SharedPodmanEngine, phase: &str, percent: u8, message: &str, done: bool, error: bool) {
    let path = install_progress_path(engine);
    let value = serde_json::json!({
        "phase": phase, "percent": percent.min(100), "message": message,
        "done": done, "error": error, "updated_at": chrono::Local::now().format("%H:%M:%S").to_string()
    });
    let temporary = path.with_extension("json.tmp");
    if let Ok(bytes) = serde_json::to_vec(&value) {
        if fs::write(&temporary, bytes).is_ok() { let _ = fs::rename(temporary, path); }
    }
}

const SERVER_PROPERTY_KEYS: &[&str] = &[
    "motd", "max-players", "difficulty", "gamemode", "pvp", "online-mode",
    "white-list", "view-distance", "simulation-distance", "spawn-protection",
    "enable-command-block", "allow-flight", "level-name", "generate-structures",
    "allow-nether", "force-gamemode", "hardcore", "spawn-monsters", "spawn-animals",
];

async fn read_container_data_file(engine: &SharedPodmanEngine, filename: &str) -> Result<String, String> {
    let path = engine.data_dir.join(filename).to_string_lossy().to_string();
    let (ok, output) = engine.run_podman(&["unshare", "cat", "--", &path]).await;
    if ok { return Ok(output); }
    if output.to_ascii_lowercase().contains("no such file") { return Ok(String::new()); }
    Err(format!("Lecture de {} dans le volume Podman impossible : {}", filename, output))
}

async fn write_container_data_file(engine: &SharedPodmanEngine, filename: &str, bytes: &[u8]) -> Result<(), String> {
    if !["server.properties", "server-icon.png"].contains(&filename) {
        return Err("Nom de fichier de configuration non autorisé.".into());
    }
    let staging = engine.base_dir.join("staging");
    fs::create_dir_all(&staging).map_err(|e| format!("Création du staging impossible : {}", e))?;
    let temporary = staging.join(format!(".{}-{}.tmp", filename.replace('.', "-"), chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)));
    fs::write(&temporary, bytes).map_err(|e| format!("Écriture du fichier temporaire impossible : {}", e))?;
    let source = temporary.to_string_lossy().to_string();
    let destination = engine.data_dir.join(filename).to_string_lossy().to_string();
    let (copied, detail) = engine.run_podman(&["unshare", "cp", "--", &source, &destination]).await;
    let _ = fs::remove_file(&temporary);
    if !copied {
        return Err(format!("Écriture de {} dans le volume Podman impossible : {}", filename, detail));
    }
    let (chmod_ok, chmod_detail) = engine.run_podman(&["unshare", "chmod", "0644", &destination]).await;
    if !chmod_ok { return Err(format!("Fichier copié, mais configuration des permissions de {} impossible : {}", filename, chmod_detail)); }
    Ok(())
}

async fn read_server_properties(engine: &SharedPodmanEngine) -> Result<Value, String> {
    let raw = read_container_data_file(engine, "server.properties").await?;
    let mut values = serde_json::Map::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        if let Some((key, value)) = line.split_once('=') {
            if SERVER_PROPERTY_KEYS.contains(&key.trim()) {
                values.insert(key.trim().to_string(), Value::String(value.trim().to_string()));
            }
        }
    }
    Ok(Value::Object(values))
}

async fn write_server_properties(engine: &SharedPodmanEngine, updates: &Value) -> Result<Value, String> {
    let object = updates.as_object().ok_or("Paramètres invalides : objet JSON attendu")?;
    let existing = read_container_data_file(engine, "server.properties").await?;
    let mut lines: Vec<String> = existing.lines().map(str::to_string).collect();
    for (key, value) in object {
        if !SERVER_PROPERTY_KEYS.contains(&key.as_str()) {
            return Err(format!("Paramètre server.properties non autorisé : {}", key));
        }
        let value = match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        if value.contains('\r') || value.contains('\n') || value.len() > 1024 {
            return Err(format!("Valeur invalide pour {}", key));
        }
        let valid = match key.as_str() {
            "max-players" => value.parse::<u16>().map(|n| (1..=500).contains(&n)).unwrap_or(false),
            "view-distance" | "simulation-distance" => value.parse::<u8>().map(|n| (2..=32).contains(&n)).unwrap_or(false),
            "spawn-protection" => value.parse::<u16>().map(|n| n <= 1000).unwrap_or(false),
            "difficulty" => ["peaceful", "easy", "normal", "hard"].contains(&value.as_str()),
            "gamemode" => ["survival", "creative", "adventure", "spectator"].contains(&value.as_str()),
            "pvp" | "online-mode" | "white-list" | "enable-command-block" | "allow-flight"
            | "generate-structures" | "allow-nether" | "force-gamemode" | "hardcore"
            | "spawn-monsters" | "spawn-animals" => ["true", "false"].contains(&value.as_str()),
            "level-name" => !value.is_empty() && !value.contains('/') && !value.contains('\\') && value != "." && value != "..",
            "motd" => value.chars().count() <= 120,
            _ => true,
        };
        if !valid { return Err(format!("Valeur non valide pour {} : {}", key, value)); }
        let mut found = false;
        for line in &mut lines {
            if line.trim_start().starts_with('#') { continue; }
            if let Some((existing_key, _)) = line.split_once('=') {
                if existing_key.trim() == key {
                    *line = format!("{}={}", key, value);
                    found = true;
                    break;
                }
            }
        }
        if !found { lines.push(format!("{}={}", key, value)); }
    }
    let mut content = lines.join("\n");
    content.push('\n');
    write_container_data_file(engine, "server.properties", content.as_bytes()).await?;
    read_server_properties(engine).await
}

async fn save_server_icon(engine: &SharedPodmanEngine, bytes: &[u8]) -> Result<Value, String> {
    const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 24 || bytes.len() > 256 * 1024 || &bytes[..8] != PNG_SIGNATURE {
        return Err("Image refusée : le navigateur doit fournir un PNG valide de 64 × 64 pixels (256 Kio maximum).".into());
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
    let height = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
    if width != 64 || height != 64 {
        return Err(format!("Dimensions incorrectes : {} × {}. L'image doit être préparée en 64 × 64 pixels.", width, height));
    }
    fs::create_dir_all(engine.base_dir.join("backups")).map_err(|e| e.to_string())?;
    let destination = engine.data_dir.join("server-icon.png").to_string_lossy().to_string();
    let backup_dir = engine.base_dir.join("backups");
    let backup = backup_dir.join(format!("server-icon-{}.png", chrono::Utc::now().format("%Y%m%d-%H%M%S")));
    let backup_raw = backup.to_string_lossy().to_string();
    let (backed_up, _) = engine.run_podman(&["unshare", "cp", "--", &destination, &backup_raw]).await;
    write_container_data_file(engine, "server-icon.png", bytes).await?;
    Ok(serde_json::json!({"message":"Icône installée. L'image a été convertie en 64 × 64 pixels et les permissions du volume ont été prises en compte. Redémarre Minecraft pour voir le changement.","filename":"server-icon.png","bytes":bytes.len(),"width":64,"height":64,"previous_icon_backed_up":backed_up}))
}

fn available_disk_bytes(path: &Path) -> Option<u64> {
    let output = std::process::Command::new("df")
        .args(["-B1", "--output=avail"])
        .arg(path)
        .output().ok()?;
    if !output.status.success() { return None; }
    String::from_utf8_lossy(&output.stdout).lines().nth(1)?.trim().parse().ok()
}

fn ensure_disk_space(path: &Path, required: u64, description: &str) -> Result<(), String> {
    let Some(available) = available_disk_bytes(path) else {
        return Err("Impossible de vérifier l'espace disque disponible. Installation annulée par sécurité.".into());
    };
    if available < required {
        return Err(format!(
            "Espace disque insuffisant pour {} : environ {:.1} Gio nécessaires (marge de sécurité incluse), {:.1} Gio disponibles. Libère de l'espace puis réessaie.",
            description, required as f64 / 1_073_741_824.0, available as f64 / 1_073_741_824.0
        ));
    }
    Ok(())
}

fn safe_archive_relative(raw: &str) -> Result<PathBuf, String> {
    let path = Path::new(raw);
    if raw.is_empty() || raw.starts_with('/') || raw.contains('\\')
        || path.components().any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
        || raw.as_bytes().get(1) == Some(&b':') {
        return Err(format!("Chemin dangereux dans le modpack : {}", raw));
    }
    Ok(path.to_path_buf())
}

fn extract_mrpack_overrides(archive_path: &Path, prefix: &str, destination: &Path) -> Result<(), String> {
    let file = fs::File::open(archive_path).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|e| e.to_string())?;
        let entry_name = entry.name().to_string();
        let Some(relative) = entry_name.strip_prefix(prefix) else { continue };
        if relative.is_empty() { continue; }
        let safe = safe_archive_relative(relative)?;
        if entry.unix_mode().map(|m| (m & 0o170000) == 0o120000).unwrap_or(false) {
            return Err(format!("Lien symbolique refusé dans le modpack : {}", relative));
        }
        let target = destination.join(safe);
        if entry.is_dir() {
            fs::create_dir_all(&target).map_err(|e| format!("Création du dossier {} impossible : {}", relative, e))?;
        } else {
            if let Some(parent) = target.parent() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
            let mut output = fs::File::create(&target).map_err(|e| format!("Création de {} impossible : {}", relative, e))?;
            std::io::copy(&mut entry, &mut output).map_err(|e| format!("Extraction de {} impossible : {}", relative, e))?;
        }
    }
    Ok(())
}

async fn install_mrpack(engine: &SharedPodmanEngine, filename: &str) -> Result<Value, String> {
    let name = safe_upload_name(filename).filter(|n| n.to_ascii_lowercase().ends_with(".mrpack"))
        .ok_or("Nom de fichier MRPACK invalide")?;
    let source = find_import_file(engine, &name);

    // Les fichiers déposés par le conteneur SFTP rootless peuvent appartenir à un UID
    // mappé et être illisibles depuis le processus Flatpak. podman unshare les copie
    // dans un staging appartenant à l'utilisateur hôte avant toute lecture.
    let stage_root = engine.base_dir.join("staging").join(format!("mrpack-{}-{}", std::process::id(), chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)));
    let stage_parent = stage_root.parent().ok_or("Dossier temporaire invalide")?;
    fs::create_dir_all(stage_parent).map_err(|e| format!("Création du staging impossible : {}", e))?;
    let source_copy = stage_root.with_extension("source.mrpack");
    let source_raw = source.to_string_lossy().to_string();
    let source_copy_raw = source_copy.to_string_lossy().to_string();
    set_install_progress(engine, "permissions", 1, "Accès au fichier reçu via l'espace Podman…", false, false);
    let (copied_source, copy_detail) = engine.run_podman(&["unshare", "cp", "--", &source_raw, &source_copy_raw]).await;
    if !copied_source {
        let message = format!("Impossible de lire le fichier reçu depuis SFTP via Podman : {}. Vérifie les droits du dossier .modpack-imports.", copy_detail);
        set_install_progress(engine, "error", 100, &message, true, true);
        return Err(message);
    }
    // Les fichiers créés dans l'espace utilisateur Podman peuvent garder un mode 0600
    // et un UID mappé inaccessible au processus hôte/Flatpak. Rendre la copie lisible
    // par le processus hôte (l'archive ne contient que des fichiers publics du pack).
    let (readable, chmod_detail) = engine.run_podman(&["unshare", "chmod", "0644", "--", &source_copy_raw]).await;
    if !readable {
        let message = format!("Copie du modpack créée mais impossible de corriger ses permissions de lecture : {}", chmod_detail);
        let _ = fs::remove_file(&source_copy);
        set_install_progress(engine, "error", 100, &message, true, true);
        return Err(message);
    }
    set_install_progress(engine, "validation", 3, "Ouverture et vérification du manifeste Modrinth…", false, false);
    let manifest = match validate_mrpack(&source_copy, Some(engine)) {
        Ok(value) => value,
        Err(error) => {
            let _ = fs::remove_file(&source_copy);
            set_install_progress(engine, "error", 100, &error, true, true);
            return Err(error);
        }
    };
    let pack_name = manifest.get("name").and_then(Value::as_str).unwrap_or("Modpack Minecraft").to_string();
    let dependencies = manifest.get("dependencies").and_then(Value::as_object).ok_or("Dépendances du modpack absentes")?;
    let minecraft = dependencies.get("minecraft").and_then(Value::as_str).ok_or("Version Minecraft absente")?.to_string();
    let loader = ["neoforge", "forge", "fabric-loader", "quilt-loader"].iter()
        .find_map(|key| dependencies.get(*key).and_then(Value::as_str).map(|v| ((*key).to_string(), v.to_string())))
        .ok_or("Loader manquant")?;
    let (server_type, loader_env) = match loader.0.as_str() {
        "neoforge" => ("NEOFORGE", "NEOFORGE_VERSION"),
        "forge" => ("FORGE", "FORGE_VERSION"),
        "fabric-loader" => ("FABRIC", "FABRIC_LOADER_VERSION"),
        "quilt-loader" => ("QUILT", "QUILT_LOADER_VERSION"),
        _ => return Err("Loader non pris en charge".into())
    };
    let java_image = java_image_for_minecraft(&minecraft);

    if stage_root.exists() { fs::remove_dir_all(&stage_root).map_err(|e| e.to_string())?; }
    fs::create_dir_all(&stage_root).map_err(|e| format!("Création du dossier temporaire impossible : {}", e))?;
    let result = async {
        let files = manifest.get("files").and_then(Value::as_array).ok_or("Liste des fichiers invalide")?;
        let expected_total: u64 = files.iter().filter(|f| f.pointer("/env/server").and_then(Value::as_str) != Some("unsupported"))
            .map(|f| f.get("fileSize").and_then(Value::as_u64).unwrap_or(0)).sum();
        if expected_total > 20 * 1024 * 1024 * 1024 {
            return Err("Les fichiers serveur du modpack dépassent la limite totale de 20 Gio.".into());
        }
        // Les téléchargements, overrides et sauvegardes temporaires coexistent pendant l'installation.
        // Prévoir 25 % de marge et 1 Gio pour éviter un échec après plusieurs minutes de transfert.
        let required_space = expected_total.saturating_add(expected_total / 4).saturating_add(1024 * 1024 * 1024);
        ensure_disk_space(&engine.data_dir, required_space, "le modpack")?;
        let client = reqwest::Client::builder().user_agent("MCServerDeck/1.0 (Modrinth server installer)")
            .build().map_err(|e| e.to_string())?;
        let mut downloaded_total = 0u64;
        let download_started = Instant::now();
        let mut last_progress_update = Instant::now();
        let mut last_progress_bytes = 0u64;
        for (index, item) in files.iter().enumerate() {
            if item.pointer("/env/server").and_then(Value::as_str) == Some("unsupported") { continue; }
            let relative = item.get("path").and_then(Value::as_str).ok_or("Chemin de mod manquant")?;
            let safe = safe_archive_relative(relative)?;
            let urls = item.get("downloads").and_then(Value::as_array).ok_or_else(|| format!("Aucun lien de téléchargement pour {}", relative))?;
            let download_url = urls.first().and_then(Value::as_str).ok_or_else(|| format!("Lien de téléchargement invalide pour {}", relative))?;
            let parsed = reqwest::Url::parse(download_url).map_err(|e| e.to_string())?;
            if parsed.scheme() != "https" { return Err(format!("URL non sécurisée refusée pour {}", relative)); }
            let expected_size = item.get("fileSize").and_then(Value::as_u64).unwrap_or(0);
            if expected_size > 2 * 1024 * 1024 * 1024 { return Err(format!("Fichier trop volumineux : {}", relative)); }
            let response = client.get(download_url).send().await.map_err(|e| format!("Téléchargement de {} impossible : {}", relative, e))?;
            if !response.status().is_success() { return Err(format!("Téléchargement de {} : HTTP {}", relative, response.status())); }
            if response.content_length().map(|n| n > 2 * 1024 * 1024 * 1024).unwrap_or(false) {
                return Err(format!("Fichier trop volumineux : {}", relative));
            }
            let hashes = item.get("hashes").and_then(Value::as_object).ok_or_else(|| format!("Hash absent pour {}", relative))?;
            let expected_sha1 = hashes.get("sha1").and_then(Value::as_str);
            let expected_sha512 = hashes.get("sha512").and_then(Value::as_str);
            if expected_sha1.is_none() && expected_sha512.is_none() {
                return Err(format!("Aucun hash SHA-1/SHA-512 pour {}", relative));
            }
            let target = stage_root.join(&safe);
            if let Some(parent) = target.parent() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
            let mut output = fs::File::create(&target).map_err(|e| format!("Création de {} impossible : {}", relative, e))?;
            let mut sha1 = Sha1::new();
            let mut sha512 = Sha512::new();
            let mut actual_size = 0u64;
            let mut response = response;
            while let Some(chunk) = response.chunk().await.map_err(|e| format!("Réception de {} interrompue : {}", relative, e))? {
                actual_size = actual_size.saturating_add(chunk.len() as u64);
                if actual_size > 2 * 1024 * 1024 * 1024 { return Err(format!("Fichier trop volumineux : {}", relative)); }
                output.write_all(&chunk).map_err(|e| format!("Écriture de {} impossible : {}", relative, e))?;
                sha1.update(&chunk);
                sha512.update(&chunk);
                let progress_total = downloaded_total.saturating_add(actual_size);
                if expected_total > 0 && (progress_total.saturating_sub(last_progress_bytes) >= 2 * 1024 * 1024 || last_progress_update.elapsed() >= Duration::from_secs(1)) {
                    let percent = 8 + ((progress_total.min(expected_total) * 62 / expected_total) as u8);
                    let elapsed = download_started.elapsed().as_secs_f64().max(0.5);
                    let bytes_per_second = progress_total as f64 / elapsed;
                    let remaining_seconds = if bytes_per_second > 0.0 { (expected_total.saturating_sub(progress_total) as f64 / bytes_per_second).ceil() as u64 } else { 0 };
                    let eta = if remaining_seconds >= 60 { format!("~{} min restantes", (remaining_seconds + 59) / 60) } else { format!("~{} s restantes", remaining_seconds) };
                    set_install_progress(engine, "downloads", percent, &format!("Téléchargement : {:.2}/{:.2} Gio · {} · fichier {}/{}", progress_total as f64 / 1_073_741_824.0, expected_total as f64 / 1_073_741_824.0, eta, index + 1, files.len()), false, false);
                    last_progress_update = Instant::now();
                    last_progress_bytes = progress_total;
                }
            }
            output.flush().map_err(|e| e.to_string())?;
            if expected_size > 0 && actual_size != expected_size {
                return Err(format!("Taille incorrecte pour {} : {} au lieu de {} octets", relative, actual_size, expected_size));
            }
            if let Some(expected) = expected_sha1 {
                if !hex::encode(sha1.finalize()).eq_ignore_ascii_case(expected) {
                    return Err(format!("Vérification SHA-1 échouée pour {}", relative));
                }
            } else if let Some(expected) = expected_sha512 {
                if !hex::encode(sha512.finalize()).eq_ignore_ascii_case(expected) {
                    return Err(format!("Vérification SHA-512 échouée pour {}", relative));
                }
            }
            downloaded_total = downloaded_total.saturating_add(actual_size);
            if downloaded_total > 20 * 1024 * 1024 * 1024 {
                return Err("Les fichiers téléchargés dépassent la limite totale de 20 Gio.".into());
            }
            let percent = if expected_total > 0 { 8 + ((downloaded_total.min(expected_total) * 62 / expected_total) as u8) } else { 8 + ((index + 1) * 62 / files.len().max(1)) as u8 };
            set_install_progress(engine, "downloads", percent, &format!("Téléchargement des mods : {}/{} fichiers…", index + 1, files.len()), false, false);
        }

        set_install_progress(engine, "overrides", 72, "Installation des configurations et fichiers du modpack…", false, false);
        extract_mrpack_overrides(&source_copy, "overrides/", &stage_root)?;
        extract_mrpack_overrides(&source_copy, "server-overrides/", &stage_root)?;
        // Conserver le point de montage de la boîte SFTP après remplacement du dossier data.
        fs::create_dir_all(stage_root.join(".modpack-imports")).map_err(|e| e.to_string())?;

        let status = engine.get_pod_status_detailed().await;
        let running = status.containers.get("mc-server").map(|c| c.status.eq_ignore_ascii_case("running")).unwrap_or(false);
        if running {
            set_install_progress(engine, "stopping", 76, "Arrêt propre du serveur Minecraft…", false, false);
            engine.stop_pod().await.map_err(|e| format!("Arrêt du serveur impossible : {}", e))?;
        }
        let status_after = engine.get_pod_status_detailed().await;
        if status_after.containers.get("mc-server").map(|c| c.status.eq_ignore_ascii_case("running")).unwrap_or(false) {
            return Err("Le serveur Minecraft tourne encore. Aucun fichier actif n'a été remplacé.".into());
        }

        set_install_progress(engine, "backup", 80, "Sauvegarde du monde et mémorisation du profil actuel…", false, false);
        set_install_progress(engine, "backup", 65, "Sauvegarde du profil et du monde actuels…", false, false);
    let _profile_snapshot = save_profile_snapshot(engine)?;
        let backup = create_world_backup(engine, "before-modrinth").await?;
        let backup_path = backup.to_string_lossy().to_string();
        let rollback = create_temporary_rollback(engine, "mrpack").await?;
        let rollback_path = rollback.to_string_lossy().to_string();
        set_install_progress(engine, "copying", 82, "Installation des fichiers dans le dossier du serveur…", false, false);
    let data_path = engine.data_dir.to_string_lossy().to_string();
        let stage_path = stage_root.to_string_lossy().to_string();

        set_install_progress(engine, "copying", 84, "Préparation du dossier serveur…", false, false);
        let (cleared, output) = engine.run_podman(&["unshare", "find", &data_path, "-mindepth", "1", "-maxdepth", "1", "-exec", "rm", "-rf", "--", "{}", "+"]).await;
        if !cleared { return Err(format!("Sauvegarde créée dans {} mais nettoyage impossible : {}", backup_path, output)); }
        let (copied, output) = engine.run_podman(&["unshare", "cp", "-a", &format!("{}/.", stage_path), &format!("{}/", data_path)]).await;
        if !copied {
            let _ = engine.run_podman(&["unshare", "find", &data_path, "-mindepth", "1", "-maxdepth", "1", "-exec", "rm", "-rf", "--", "{}", "+"]).await;
            let (restored, restore_output) = engine.run_podman(&["unshare", "tar", "-C", &data_path, "-xpf", &rollback_path]).await;
            return Err(format!("Copie des fichiers du modpack impossible : {}. Restauration {} : {}", output, if restored {"OK"} else {"ÉCHEC"}, restore_output));
        }

        set_install_progress(engine, "configuration", 91, "Configuration de Minecraft, du loader et de Java…", false, false);
        let old_config = engine.load_config();
        let mut config = old_config.clone();
        config.server_type = server_type.into();
        config.version = minecraft.clone();
        config.motd = pack_name.clone();
        config.crossplay = false;
        for key in ["MODRINTH_MODPACK", "MODRINTH_LOADER", "SERVER_PACK_START_SCRIPT", "SERVER_PACK_LOADER", "NEOFORGE_VERSION", "FORGE_VERSION", "FABRIC_LOADER_VERSION", "QUILT_LOADER_VERSION"] {
            config.custom_env.remove(key);
        }
        config.custom_env.insert("JAVA_IMAGE_TAG".into(), java_image.into());
        config.custom_env.insert(loader_env.into(), loader.1.clone());
        if let Err(error) = engine.deploy_server(config).await {
            let _ = engine.stop_pod().await;
            let _ = engine.run_podman(&["unshare", "find", &data_path, "-mindepth", "1", "-maxdepth", "1", "-exec", "rm", "-rf", "--", "{}", "+"]).await;
            let (restored, restore_output) = engine.run_podman(&["unshare", "tar", "-C", &data_path, "-xpf", &rollback_path]).await;
            let rollback_deploy = engine.deploy_server(old_config).await;
            return Err(format!("Configuration du serveur impossible : {}. Restauration {} : {}. Retour à l'ancienne configuration : {}",
                error, if restored {"OK"} else {"ÉCHEC"}, restore_output, if rollback_deploy.is_ok() {"OK"} else {"ÉCHEC"}));
        }
        let _ = fs::remove_file(&rollback);

        let metadata = serde_json::json!({
            "name": pack_name, "minecraft": minecraft,
            "loader": {"name": loader.0, "version": loader.1},
            "java_image": java_image, "filename": name,
            "installed_at": chrono::Utc::now().to_rfc3339(),
            "source": "mrpack", "backup": backup_path
        });
        fs::write(engine.base_dir.join("active_modpack.json"), serde_json::to_vec_pretty(&metadata).map_err(|e| e.to_string())?)
            .map_err(|e| format!("Modpack installé mais métadonnées non enregistrées : {}", e))?;
        Ok(serde_json::json!({
            "message":"Fichiers du modpack installés. Le serveur est arrêté et prêt à être démarré manuellement.",
            "name":pack_name, "minecraft":minecraft, "loader":metadata["loader"],
            "java_image":java_image, "backup":backup_path, "filename":name
        }))
    }.await;
    let _ = fs::remove_dir_all(&stage_root);
    let _ = fs::remove_file(&source_copy);
    match result {
        Ok(value) => {
            set_install_progress(engine, "complete", 100, "Installation terminée. Le serveur reste arrêté jusqu'à ton ordre.", true, false);
            Ok(value)
        }
        Err(error) => {
            set_install_progress(engine, "error", 100, &error, true, true);
            Err(error)
        }
    }
}



fn detect_server_pack_minecraft_version(root: &Path) -> Option<String> {
    let versions_dir = root.join("versions");
    if let Ok(entries) = fs::read_dir(&versions_dir) {
        let mut candidates = entries.flatten().filter(|entry| entry.path().is_dir())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| {
                let parts: Vec<_> = name.split('.').collect();
                parts.len() >= 2 && parts.len() <= 4 && parts.first() == Some(&"1")
                    && parts.iter().all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            }).collect::<Vec<_>>();
        candidates.sort();
        if let Some(version) = candidates.into_iter().next() { return Some(version); }
    }
    None
}

fn detect_server_pack_loader(root: &Path, script: &str) -> String {
    let mut pending = vec![root.to_path_buf()];
    let mut visited = 0usize;
    let mut found = String::new();
    let script_text = fs::read_to_string(root.join(script)).unwrap_or_default().to_ascii_lowercase();
    while let Some(dir) = pending.pop() {
        if visited >= 12000 { break; }
        let entries = match fs::read_dir(&dir) { Ok(v) => v, Err(_) => continue };
        for entry in entries.flatten() {
            visited += 1;
            let path = entry.path();
            let lower = path.to_string_lossy().to_ascii_lowercase();
            let filename = path.file_name().and_then(|v| v.to_str()).unwrap_or("").to_ascii_lowercase();
            if path.is_dir() {
                if visited < 12000 { pending.push(path); }
                continue;
            }
            if lower.contains("/net/neoforged/neoforge/") || lower.contains("/net/neoforged/forge/")
                || (filename.starts_with("neoforge-") && filename.ends_with("-installer.jar")) {
                return "NEOFORGE".into();
            }
            if lower.contains("/net/minecraftforge/forge/") || (filename.starts_with("forge-") && filename.ends_with("-installer.jar")) {
                found = "FORGE".into();
            }
            if lower.contains("/net/fabricmc/fabric-loader/") || filename == "fabric-server-launch.jar" {
                if found.is_empty() { found = "FABRIC".into(); }
            }
            if lower.contains("/org/quiltmc/quilt-loader/") || filename == "quilt-server-launch.jar" {
                if found.is_empty() { found = "QUILT".into(); }
            }
            if filename == "startserver.bat" || filename == "run.bat" || filename == "manifest.json" || filename == "modrinth.index.json" {
                let contents = fs::read_to_string(&path).unwrap_or_default().to_ascii_lowercase();
                if contents.contains("neoforge_version") || contents.contains("net/neoforged")
                    || contents.contains("neoforge-") || contents.contains("\"neoforge\"") {
                    return "NEOFORGE".into();
                }
                if contents.contains("minecraftforge") || contents.contains("forge-") || contents.contains("\"forge\"") {
                    found = "FORGE".into();
                }
                if contents.contains("fabric-loader") || contents.contains("\"fabric-loader\"") {
                    if found.is_empty() { found = "FABRIC".into(); }
                }
                if contents.contains("quilt-loader") || contents.contains("\"quilt-loader\"") {
                    if found.is_empty() { found = "QUILT".into(); }
                }
            }
        }
    }
    if !found.is_empty() { return found; }
    if script_text.contains("neoforge") || script_text.contains("net/neoforged") { return "NEOFORGE".into(); }
    if script_text.contains("minecraftforge") || script_text.contains("forge-") { return "FORGE".into(); }
    if script_text.contains("fabric-loader") || script_text.contains("fabric-server-launch") { return "FABRIC".into(); }
    if script_text.contains("quilt-loader") { return "QUILT".into(); }
    "CUSTOM".into()
}

fn detect_server_pack_loader_version(root: &Path, loader: &str) -> Option<String> {
    for filename in ["manifest.json", "modrinth.index.json"] {
        let path = root.join(filename);
        let bytes = match fs::read(&path) { Ok(v) => v, Err(_) => continue };
        let manifest: Value = match serde_json::from_slice(&bytes) { Ok(v) => v, Err(_) => continue };
        if let Some(loaders) = manifest.get("modLoaders").and_then(Value::as_array) {
            for entry in loaders {
                let id = entry.get("id").and_then(Value::as_str).unwrap_or("");
                let prefix = match loader { "NEOFORGE" => "neoforge-", "FORGE" => "forge-", "FABRIC" => "fabric-", "QUILT" => "quilt-", _ => "" };
                if !prefix.is_empty() && id.to_ascii_lowercase().starts_with(prefix) {
                    return Some(id[prefix.len()..].to_string());
                }
            }
        }
        if let Some(deps) = manifest.get("dependencies").and_then(Value::as_object) {
            let key = match loader { "NEOFORGE" => "neoforge", "FORGE" => "forge", "FABRIC" => "fabric-loader", "QUILT" => "quilt-loader", _ => "" };
            if let Some(version) = deps.get(key).and_then(Value::as_str) { return Some(version.to_string()); }
        }
    }
    let mut pending = vec![root.to_path_buf()];
    let mut visited = 0usize;
    while let Some(dir) = pending.pop() {
        if visited >= 12000 { break; }
        let entries = match fs::read_dir(&dir) { Ok(v) => v, Err(_) => continue };
        for entry in entries.flatten() {
            visited += 1;
            let path = entry.path();
            if path.is_dir() { pending.push(path); continue; }
            let filename = path.file_name().and_then(|v| v.to_str()).unwrap_or("").to_ascii_lowercase();
            match loader {
                "NEOFORGE" if filename.starts_with("neoforge-") && filename.ends_with("-installer.jar") =>
                    return filename.strip_prefix("neoforge-")?.strip_suffix("-installer.jar").map(str::to_string),
                "FORGE" if filename.starts_with("forge-") && filename.ends_with("-installer.jar") =>
                    return filename.strip_prefix("forge-")?.strip_suffix("-installer.jar").map(str::to_string),
                _ => {}
            }
            if loader == "NEOFORGE" && (filename == "startserver.bat" || filename == "run.bat") {
                let text = fs::read_to_string(&path).unwrap_or_default();
                if let Some(value) = text.lines().find_map(|line| {
                    let line = line.trim();
                    if line.to_ascii_uppercase().starts_with("SET NEOFORGE_VERSION=") {
                        line.split_once('=').map(|(_, v)| v.trim().trim_matches('"').to_string())
                    } else { None }
                }) { if !value.is_empty() { return Some(value); } }
            }
        }
    }
    None
}

pub fn detect_active_loader(engine: &SharedPodmanEngine) -> Value {
    let loader = detect_server_pack_loader(&engine.data_dir, "startserver.sh");
    if loader == "CUSTOM" {
        return serde_json::json!({"detected":false,"loader":null,"version":null,"source":"Aucun installeur ou manifeste de loader reconnu dans le dossier actif."});
    }
    let version = detect_server_pack_loader_version(&engine.data_dir, &loader);
    serde_json::json!({
        "detected":true,
        "loader":loader,
        "version":version,
        "source":"Fichiers du modpack actif : installeur, manifeste ou bibliothèques."
    })
}

fn install_server_zip(engine: &SharedPodmanEngine, filename: &str) -> Result<Value, String> {
    let name = safe_upload_name(filename).filter(|n| n.to_ascii_lowercase().ends_with(".zip"))
        .ok_or("Archive ZIP de serveur invalide")?;
    let source = find_import_file(engine, &name);

    let stage_parent = dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join("minecraft-server").join("staging");
    fs::create_dir_all(&stage_parent).map_err(|e| format!("Préparation du dossier temporaire impossible : {}", e))?;
    let stage = stage_parent.join(format!("server-zip-{}-{}", std::process::id(), chrono::Utc::now().timestamp()));
    if stage.exists() { fs::remove_dir_all(&stage).map_err(|e| e.to_string())?; }
    fs::create_dir_all(&stage).map_err(|e| format!("Préparation de l'extraction impossible : {}", e))?;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()
        .map_err(|e| format!("Runtime Podman indisponible : {}", e))?;
    let source_copy = stage_parent.join(format!("server-zip-{}-{}.source.zip", std::process::id(), chrono::Utc::now().timestamp()));
    let source_raw = source.to_string_lossy().to_string();
    let source_copy_raw = source_copy.to_string_lossy().to_string();
    let (copied_source, copy_detail) = runtime.block_on(engine.run_podman(&["unshare", "cp", "--", &source_raw, &source_copy_raw]));
    if !copied_source {
        let _ = fs::remove_dir_all(&stage);
        return Err(format!("Impossible de lire l'archive reçue via SFTP : {}", copy_detail));
    }
    let (readable, chmod_detail) = runtime.block_on(engine.run_podman(&["unshare", "chmod", "0644", "--", &source_copy_raw]));
    if !readable {
        let _ = fs::remove_dir_all(&stage);
        let _ = fs::remove_file(&source_copy);
        return Err(format!("Copie ZIP créée mais permissions de lecture impossibles : {}", chmod_detail));
    }

    set_install_progress(engine, "validation", 3, "Ouverture et vérification de l'archive Server Pack…", false, false);
    let extract_result = (|| -> Result<(), String> {
        let file = fs::File::open(&source_copy).map_err(|e| format!("Ouverture de l'archive copiée impossible : {}", e))?;
        let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("ZIP invalide : {}", e))?;
        if archive.len() == 0 || archive.len() > 20000 { return Err("Archive vide ou contenant trop d'entrées (maximum 20 000).".into()); }
        let mut total = 0u64;
        for i in 0..archive.len() {
            if i == 0 || i % 100 == 0 || i + 1 == archive.len() {
                let percent = 5 + (((i + 1) * 45) / archive.len().max(1)) as u8;
                set_install_progress(engine, "extraction", percent, &format!("Extraction du Server Pack : {}/{} fichiers…", i + 1, archive.len()), false, false);
            }
            let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
            total = total.saturating_add(entry.size());
            if total > 20 * 1024 * 1024 * 1024 { return Err("Archive refusée : plus de 20 Gio décompressés.".into()); }
            let relative = entry.enclosed_name().ok_or("Chemin dangereux détecté dans le ZIP.")?.to_path_buf();
            if relative.as_os_str().is_empty() { continue; }
            if entry.unix_mode().map(|m| (m & 0o170000) == 0o120000).unwrap_or(false) {
                return Err(format!("Lien symbolique refusé dans l'archive : {}", relative.display()));
            }
            let destination = stage.join(&relative);
            if entry.is_dir() {
                fs::create_dir_all(&destination).map_err(|e| e.to_string())?;
            } else {
                if let Some(parent) = destination.parent() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
                let mut out = fs::OpenOptions::new().write(true).create_new(true).open(&destination)
                    .map_err(|e| format!("Création de {} impossible : {}", relative.display(), e))?;
                std::io::copy(&mut entry, &mut out).map_err(|e| format!("Extraction de {} impossible : {}", relative.display(), e))?;
            }
        }
        Ok(())
    })();
    let _ = fs::remove_file(&source_copy);
    if let Err(error) = extract_result {
        let _ = fs::remove_dir_all(&stage);
        return Err(error);
    }

    let mut server_root = stage.clone();
    let top_entries: Vec<_> = fs::read_dir(&stage).map_err(|e| e.to_string())?.filter_map(Result::ok).collect();
    if top_entries.len() == 1 && top_entries[0].path().is_dir() {
        server_root = top_entries[0].path();
    }

    let candidates = ["startserver.sh", "run.sh", "start.sh", "ServerStart.sh", "LaunchServer.sh", "startserver.bat", "run.bat"];
    let mut script = candidates.iter().find(|candidate| server_root.join(candidate).is_file()).copied();
    if script.is_none() {
        if let Ok(entries) = fs::read_dir(&server_root) {
            for entry in entries.flatten().filter(|entry| entry.path().is_dir()) {
                let nested = entry.path();
                if let Some(found) = candidates.iter().find(|candidate| nested.join(candidate).is_file()) {
                    server_root = nested;
                    script = Some(*found);
                    break;
                }
            }
        }
    }
    let script = match script {
        Some(value) => value,
        None => {
            let _ = fs::remove_dir_all(&stage);
            return Err("ZIP extrait, mais aucun script serveur reconnu (startserver.sh, run.sh ou start.sh). Utilise le Server Pack officiel, pas l'archive du launcher/client.".into());
        }
    };
    // Les Server Packs CurseForge/ATM livrent souvent uniquement des .bat.
    // Ne jamais tenter de lancer un .bat sous Linux : convertir le manifeste NeoForge en script natif.
    let script = if script.to_ascii_lowercase().ends_with(".bat") {
        let batch = fs::read_to_string(server_root.join(script)).unwrap_or_default();
        let version = batch.lines().find_map(|line| {
            let upper = line.trim().to_ascii_uppercase();
            if upper.starts_with("SET NEOFORGE_VERSION=") {
                Some(line.split_once('=').map(|(_, value)| value.trim().trim_matches('"').to_string()).unwrap_or_default())
            } else { None }
        }).filter(|v| !v.is_empty() && v.len() <= 32 && v.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
          .or_else(|| {
            let mut pending = vec![server_root.to_path_buf()];
            while let Some(dir) = pending.pop() {
                let entries = fs::read_dir(dir).ok()?;
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() { pending.push(path); continue; }
                    let file = path.file_name()?.to_string_lossy().to_ascii_lowercase();
                    if file.starts_with("neoforge-") && file.ends_with("-installer.jar") {
                        return file.strip_prefix("neoforge-")?.strip_suffix("-installer.jar").map(str::to_string);
                    }
                }
            }
            None
          });
        if let Some(version) = version {
            let installer = format!("neoforge-{}-installer.jar", version);
            let linux_script = format!(r#"#!/usr/bin/env bash
set -euo pipefail
cd /data
INSTALLER="{installer}"
VERSION="{version}"
if [ ! -f "libraries/net/neoforged/neoforge/$VERSION/unix_args.txt" ]; then
  if [ ! -f "$INSTALLER" ]; then
    curl -fL "https://maven.neoforged.net/releases/net/neoforged/neoforge/$VERSION/$INSTALLER" -o "$INSTALLER"
  fi
  java -jar "$INSTALLER" -installServer
fi
if [ ! -f "libraries/net/neoforged/neoforge/$VERSION/unix_args.txt" ]; then
  echo "NeoForge installer finished but unix_args.txt is missing" >&2
  exit 1
fi
exec java @user_jvm_args.txt @libraries/net/neoforged/neoforge/$VERSION/unix_args.txt nogui
"#);
            fs::write(server_root.join("startserver.sh"), linux_script).map_err(|e| format!("Impossible de créer le lanceur Linux NeoForge : {}", e))?;
            #[cfg(unix)] {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(server_root.join("startserver.sh"), fs::Permissions::from_mode(0o755));
            }
            "startserver.sh"
        } else {
            let _ = fs::remove_dir_all(&stage);
            return Err("Archive Windows détectée, mais aucun numéro NEOFORGE_VERSION ou installeur NeoForge identifiable. Impossible de générer un lanceur Linux sûr.".into());
        }
    } else { script };
    fs::create_dir_all(server_root.join(".modpack-imports")).map_err(|e| e.to_string())?;

    let config_old = engine.load_config();
    let filename_upper = name.to_ascii_uppercase();
    let is_atm10_aero = filename_upper.contains("ATM10AERO") || filename_upper.contains("ATM10-AERO");
    let version = detect_server_pack_minecraft_version(&server_root)
        .or_else(|| if is_atm10_aero { Some("1.21.1".to_string()) } else { None })
        .unwrap_or_else(|| config_old.version.clone());
    let java_image = java_image_for_minecraft(&version);
    let detected_loader = detect_server_pack_loader(&server_root, script);
    let loader_name = match detected_loader.as_str() {
        "NEOFORGE" => "NeoForge",
        "FORGE" => "Forge",
        "FABRIC" => "Fabric",
        "QUILT" => "Quilt",
        _ => "Loader fourni par l'archive",
    };
    let loader_version = detect_server_pack_loader_version(&server_root, &detected_loader);
    let display_pack_name = if is_atm10_aero {
        "All The Mods 10 Aeronautics".to_string()
    } else {
        name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(&name).to_string()
    };

    set_install_progress(engine, "preparation", 55, "Détection du script serveur et préparation du remplacement…", false, false);
    let status = runtime.block_on(engine.get_pod_status_detailed());
    let server_running = status.containers.get("mc-server").map(|c| c.status.eq_ignore_ascii_case("running")).unwrap_or(false);
    if server_running {
        runtime.block_on(engine.stop_pod()).map_err(|e| format!("Arrêt propre de Minecraft impossible : {}", e))?;
    }
    let status_after = runtime.block_on(engine.get_pod_status_detailed());
    if status_after.containers.get("mc-server").map(|c| c.status.eq_ignore_ascii_case("running")).unwrap_or(false) {
        let _ = fs::remove_dir_all(&stage);
        return Err("Minecraft tourne encore après la demande d'arrêt. Aucun fichier n'a été remplacé.".into());
    }

    let _profile_snapshot = save_profile_snapshot(engine)?;
    let backup = match runtime.block_on(create_world_backup(engine, "before-zip")) {
        Ok(path) => path,
        Err(error) => { let _ = fs::remove_dir_all(&stage); return Err(error); }
    };
    let backup_path = backup.to_string_lossy().to_string();
    let rollback = match runtime.block_on(create_temporary_rollback(engine, "server-zip")) {
        Ok(path) => path,
        Err(error) => { let _ = fs::remove_dir_all(&stage); return Err(error); }
    };
    let rollback_path = rollback.to_string_lossy().to_string();
    let data_path = engine.data_dir.to_string_lossy().to_string();
    let stage_path = server_root.to_string_lossy().to_string();
    let (cleared, detail) = runtime.block_on(engine.run_podman(&["unshare", "find", &data_path, "-mindepth", "1", "-maxdepth", "1", "-exec", "rm", "-rf", "--", "{}", "+"]));
    if !cleared {
        let _ = fs::remove_dir_all(&stage);
        return Err(format!("Sauvegarde créée, mais nettoyage impossible : {}", detail));
    }
    let (copied, detail) = runtime.block_on(engine.run_podman(&["unshare", "cp", "-a", &format!("{}/.", stage_path), &format!("{}/", data_path)]));
    if !copied {
        let _ = runtime.block_on(engine.run_podman(&["unshare", "tar", "-C", &data_path, "-xpf", &rollback_path]));
        let _ = fs::remove_dir_all(&stage);
        return Err(format!("Copie des fichiers serveur impossible. Sauvegarde : {}. Détail : {}", backup_path, detail));
    }

    set_install_progress(engine, "configuration", 94, "Configuration du conteneur, du loader et de Java…", false, false);
    let mut config = config_old.clone();
    config.server_type = detected_loader.clone();
    config.version = version.clone();
    config.motd = display_pack_name.clone();
    config.crossplay = false;
    for key in ["MODRINTH_MODPACK", "MODRINTH_LOADER", "SERVER_PACK_START_SCRIPT", "SERVER_PACK_LOADER",
        "NEOFORGE_VERSION", "FORGE_VERSION", "FABRIC_LOADER_VERSION", "QUILT_LOADER_VERSION"] {
        config.custom_env.remove(key);
    }
    config.custom_env.insert("JAVA_IMAGE_TAG".into(), java_image.into());
    let loader_env = match detected_loader.as_str() {
        "NEOFORGE" => Some("NEOFORGE_VERSION"),
        "FORGE" => Some("FORGE_VERSION"),
        "FABRIC" => Some("FABRIC_LOADER_VERSION"),
        "QUILT" => Some("QUILT_LOADER_VERSION"),
        _ => None,
    };
    if let (Some(key), Some(version)) = (loader_env, loader_version.as_ref()) {
        config.custom_env.insert(key.into(), version.clone());
    }
    if let Err(error) = runtime.block_on(engine.deploy_server(config)) {
        let _ = runtime.block_on(engine.stop_pod());
        let _ = runtime.block_on(engine.run_podman(&["unshare", "find", &data_path, "-mindepth", "1", "-maxdepth", "1", "-exec", "rm", "-rf", "--", "{}", "+"]));
        let (restored, restore_detail) = runtime.block_on(engine.run_podman(&["unshare", "tar", "-C", &data_path, "-xpf", &rollback_path]));
        let _ = fs::remove_dir_all(&stage);
        return Err(format!("Déploiement du ZIP impossible : {}. Restauration {} : {}", error, if restored { "OK" } else { "ÉCHEC" }, restore_detail));
    }
    let _ = fs::remove_file(&rollback_path);

    let _ = fs::remove_dir_all(&stage);
    let metadata = serde_json::json!({
        "name": display_pack_name,
        "minecraft": version,
        "loader": {"name": loader_name, "version": loader_version.as_deref().unwrap_or("version fournie par l'archive")},
        "java_image": java_image,
        "filename": name,
        "installed_at": chrono::Utc::now().to_rfc3339(),
        "source": "server-zip",
        "backup": backup_path
    });
    let metadata_path = engine.base_dir.join("active_modpack.json");
    fs::write(&metadata_path, serde_json::to_vec_pretty(&metadata).map_err(|e| e.to_string())?)
        .map_err(|e| format!("ZIP installé, mais métadonnées non enregistrées : {}", e))?;
    Ok(serde_json::json!({"message":"Archive serveur installée. Le démarrage continue dans les logs.", "name":metadata["name"], "minecraft":version, "loader":loader_name, "java_image":java_image, "backup":backup_path, "filename":name}))
}

static PLAYER_STATUS_CACHE: OnceLock<Mutex<Option<(Instant, Value)>>> = OnceLock::new();

async fn player_status(engine: &SharedPodmanEngine) -> Value {
    // Le tableau de bord interroge les joueurs toutes les quelques secondes.
    // Mettre le résultat en cache évite d'ouvrir une nouvelle session RCON à chaque rafraîchissement.
    let cache = PLAYER_STATUS_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((updated, value)) = guard.as_ref() {
            if updated.elapsed() < Duration::from_secs(12) {
                return value.clone();
            }
        }
    }

    let (ok, output) = engine.run_podman(&["exec", "mc-server", "rcon-cli", "list"]).await;
    let result = if ok {
        let clean = output.replace("\u{1b}[0m", "");
        if let Some(rest) = clean.split("There are ").nth(1) {
            let count = rest.split_whitespace().next()
                .and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
            // Vanilla répond habituellement « There are X of a max of Y players online ».
            // Le mot « a » explique l'ancien affichage « ? » pour le maximum.
            let max = rest.split("max of ").nth(1)
                .or_else(|| rest.split(" of ").nth(1))
                .and_then(|v| v.split_whitespace().next())
                .and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
            let names = rest.split_once("online:")
                .map(|(_, v)| v.trim())
                .or_else(|| rest.split_once(':').map(|(_, v)| v.trim()))
                .unwrap_or("");
            let players: Vec<&str> = if names.is_empty() { Vec::new() }
                else { names.split(", ").filter(|name| !name.is_empty()).collect() };
            serde_json::json!({"available":true,"online":count,"max":max,"players":players,"source":"RCON"})
        } else {
            serde_json::json!({"available":false,"online":0,"max":0,"players":[],"message":"Réponse RCON inattendue : le nombre de joueurs n'a pas pu être lu."})
        }
    } else {
        serde_json::json!({"available":false,"online":0,"max":0,"players":[],"message":"Le serveur Minecraft n'est pas prêt ou RCON n'est pas encore disponible."})
    };

    if let Ok(mut guard) = cache.lock() {
        *guard = Some((Instant::now(), result.clone()));
    }
    result
}

fn decode_query_value(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = u8::from_str_radix(&raw[i + 1..i + 3], 16) {
                out.push(hex); i += 3; continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn query_value(target: &str, key: &str) -> String {
    target.split_once('?').map(|(_, query)| {
        query.split('&').find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            if decode_query_value(k) == key { Some(decode_query_value(v)) } else { None }
        }).unwrap_or_default()
    }).unwrap_or_default()
}

fn safe_data_relative(relative: &str) -> Result<PathBuf, String> {
    let rel = Path::new(relative);
    if rel.is_absolute() || rel.components().any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_))) {
        return Err("Chemin non autorisé".into());
    }
    if relative.bytes().any(|b| b == 0) { return Err("Chemin non autorisé".into()); }
    Ok(rel.to_path_buf())
}

async fn resolve_container_data_path(engine: &SharedPodmanEngine, relative: &str) -> Result<PathBuf, String> {
    let rel = safe_data_relative(relative)?;
    let root = engine.data_dir.to_string_lossy().to_string();
    let candidate = engine.data_dir.join(rel).to_string_lossy().to_string();
    let (root_ok, canonical_root) = engine.run_podman(&["unshare", "realpath", "-e", "--", &root]).await;
    if !root_ok { return Err(format!("Dossier serveur inaccessible dans l'espace Podman : {}", canonical_root)); }
    let (path_ok, canonical) = engine.run_podman(&["unshare", "realpath", "-e", "--", &candidate]).await;
    if !path_ok { return Err(format!("Chemin introuvable ou inaccessible : {}", canonical)); }
    let root_prefix = canonical_root.trim_end_matches('/');
    if canonical != root_prefix && !canonical.starts_with(&format!("{}/", root_prefix)) {
        return Err("Accès en dehors du dossier serveur refusé".into());
    }
    Ok(PathBuf::from(canonical))
}

async fn list_data_files(engine: &SharedPodmanEngine, relative: &str) -> Result<Value, String> {
    let dir = resolve_container_data_path(engine, relative).await?;
    let dir_raw = dir.to_string_lossy().to_string();
    let format = "%f\t%y\t%s\n";
    let (ok, output) = engine.run_podman(&["unshare", "find", &dir_raw, "-mindepth", "1", "-maxdepth", "1", "-printf", format]).await;
    if !ok { return Err(format!("Lecture du dossier impossible via Podman : {}", output)); }
    let mut entries = Vec::new();
    for line in output.lines() {
        let mut fields = line.splitn(3, '\t');
        let name = fields.next().unwrap_or("");
        let kind = fields.next().unwrap_or("");
        let bytes = fields.next().unwrap_or("0").parse::<u64>().unwrap_or(0);
        if name.is_empty() || name == "." || name == ".." || name.chars().any(|c| c.is_control()) || kind == "l" { continue; }
        let child = if relative.is_empty() { name.to_string() } else { format!("{}/{}", relative.trim_end_matches('/'), name) };
        entries.push(serde_json::json!({"name":name,"path":child,"directory":kind=="d","bytes":if kind=="f"{bytes}else{0}}));
    }
    entries.sort_by(|a,b| {
        let ad = a["directory"].as_bool().unwrap_or(false);
        let bd = b["directory"].as_bool().unwrap_or(false);
        bd.cmp(&ad).then_with(|| a["name"].as_str().unwrap_or("").to_lowercase().cmp(&b["name"].as_str().unwrap_or("").to_lowercase()))
    });
    Ok(serde_json::json!({"path":relative,"entries":entries}))
}

async fn read_data_file(engine: &SharedPodmanEngine, relative: &str) -> Result<Value, String> {
    let file = resolve_container_data_path(engine, relative).await?;
    let file_raw = file.to_string_lossy().to_string();
    let (stat_ok, size_text) = engine.run_podman(&["unshare", "stat", "-c", "%s", "--", &file_raw]).await;
    if !stat_ok { return Err(format!("Lecture des métadonnées impossible : {}", size_text)); }
    let size = size_text.trim().parse::<u64>().map_err(|_| "Taille de fichier invalide")?;
    if size > 1024 * 1024 { return Err("Aperçu limité aux fichiers de 1 Mio. Télécharge ce fichier avec SFTP pour le consulter.".into()); }
    let (read_ok, content) = engine.run_podman(&["unshare", "cat", "--", &file_raw]).await;
    if !read_ok { return Err(format!("Lecture du fichier impossible via Podman : {}", content)); }
    if content.contains('\u{fffd}') { return Err("Fichier binaire ou encodage non UTF-8 : consulte-le avec SFTP.".into()); }
    Ok(serde_json::json!({"path":relative,"content":content,"bytes":size}))
}

async fn write_data_file(engine: &SharedPodmanEngine, relative: &str, content: &str) -> Result<Value, String> {
    const MAX_TEXT_BYTES: usize = 1024 * 1024;
    let extension = Path::new(relative).extension().and_then(|v| v.to_str()).unwrap_or("").to_ascii_lowercase();
    if !["txt", "json", "properties", "cfg", "toml", "yaml", "yml", "ini"].contains(&extension.as_str()) {
        return Err("Édition autorisée uniquement pour les fichiers texte .txt, .json, .properties, .cfg, .toml, .yaml, .yml et .ini.".into());
    }
    if content.len() > MAX_TEXT_BYTES || content.contains('\0') || content.contains('\u{fffd}') {
        return Err("Contenu refusé : maximum 1 Mio, texte UTF-8 uniquement.".into());
    }
    let file = resolve_container_data_path(engine, relative).await?;
    let file_raw = file.to_string_lossy().to_string();
    let (stat_ok, kind) = engine.run_podman(&["unshare", "stat", "-c", "%F", "--", &file_raw]).await;
    if !stat_ok || !kind.trim().contains("regular file") {
        return Err("Seuls les fichiers existants et ordinaires peuvent être modifiés.".into());
    }
    let staging = engine.base_dir.join("staging");
    fs::create_dir_all(&staging).map_err(|e| format!("Création du staging impossible : {}", e))?;
    let temporary = staging.join(format!(".file-edit-{}.tmp", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)));
    fs::write(&temporary, content.as_bytes()).map_err(|e| format!("Écriture temporaire impossible : {}", e))?;
    let source = temporary.to_string_lossy().to_string();
    let (copied, detail) = engine.run_podman(&["unshare", "cp", "--", &source, &file_raw]).await;
    let _ = fs::remove_file(&temporary);
    if !copied {
        return Err(format!("Écriture dans le volume Podman impossible : {}", detail));
    }
    let (chmod_ok, chmod_detail) = engine.run_podman(&["unshare", "chmod", "0644", "--", &file_raw]).await;
    if !chmod_ok {
        return Err(format!("Fichier copié, mais permissions impossibles à régler : {}", chmod_detail));
    }
    Ok(serde_json::json!({"path":relative,"bytes":content.len(),"message":"Fichier enregistré. Redémarre le serveur si cette configuration est lue uniquement au démarrage."}))
}

async fn modrinth_search(query: &str) -> Result<Value, String> {
    let query = query.trim();
    if query.is_empty() || query.len() > 120 { return Err("Saisis un nom de modpack (120 caractères maximum).".into()); }
    let client = reqwest::Client::builder().user_agent("MCServerDeck/1.0 (Steam Deck modpack browser)").build().map_err(|e| e.to_string())?;
    let response = client.get("https://api.modrinth.com/v2/search")
        .query(&[("query", query), ("facets", "[[\"project_type:modpack\"]]"), ("limit", "20")])
        .send().await.map_err(|e| format!("Modrinth indisponible : {}", e))?;
    if !response.status().is_success() { return Err(format!("Modrinth a répondu HTTP {}", response.status())); }
    let data: Value = response.json().await.map_err(|e| format!("Réponse Modrinth invalide : {}", e))?;
    let hits = data.get("hits").and_then(Value::as_array).cloned().unwrap_or_default();
    Ok(Value::Array(hits.into_iter().map(|hit| serde_json::json!({
        "project_id": hit.get("project_id").cloned().unwrap_or(Value::Null),
        "slug": hit.get("slug").cloned().unwrap_or(Value::Null),
        "title": hit.get("title").cloned().unwrap_or(Value::Null),
        "description": hit.get("description").cloned().unwrap_or(Value::Null),
        "downloads": hit.get("downloads").cloned().unwrap_or(Value::Null),
        "icon_url": hit.get("icon_url").cloned().unwrap_or(Value::Null)
    })).collect()))
}

async fn modrinth_versions(project_id: &str) -> Result<Value, String> {
    if project_id.is_empty() || !project_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err("Identifiant Modrinth invalide".into());
    }
    let url = format!("https://api.modrinth.com/v2/project/{}/version", project_id);
    let response = reqwest::Client::new().get(url).header("User-Agent", "MCServerDeck/1.0").send().await.map_err(|e| e.to_string())?;
    if !response.status().is_success() { return Err(format!("Modrinth a répondu HTTP {}", response.status())); }
    let data: Value = response.json().await.map_err(|e| e.to_string())?;
    let versions = data.as_array().cloned().unwrap_or_default();
    Ok(Value::Array(versions.into_iter().filter_map(|version| {
        let files = version.get("files")?.as_array()?;
        let file = files.iter().find(|f| f.get("filename").and_then(Value::as_str).map(|n| n.to_ascii_lowercase().ends_with(".mrpack")).unwrap_or(false))?;
        Some(serde_json::json!({
            "id": version.get("id")?,
            "version_number": version.get("version_number")?,
            "name": version.get("name"),
            "game_versions": version.get("game_versions"),
            "loaders": version.get("loaders"),
            "filename": file.get("filename"),
            "primary": file.get("primary")
        }))
    }).collect()))
}

async fn install_modrinth_version(engine: &SharedPodmanEngine, version_id: &str) -> Result<Value, String> {
    if version_id.is_empty() || !version_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err("Identifiant de version Modrinth invalide".into());
    }
    let url = format!("https://api.modrinth.com/v2/version/{}", version_id);
    let client = reqwest::Client::builder().user_agent("MCServerDeck/1.0 (Steam Deck modpack manager)").build().map_err(|e| e.to_string())?;
    let response = client.get(url).send().await.map_err(|e| format!("Impossible de récupérer la version Modrinth : {}", e))?;
    if !response.status().is_success() { return Err(format!("Modrinth a répondu HTTP {}", response.status())); }
    let version: Value = response.json().await.map_err(|e| e.to_string())?;
    let files = version.get("files").and_then(Value::as_array).ok_or("Aucun fichier dans cette version Modrinth")?;
    let file = files.iter().filter(|f| f.get("filename").and_then(Value::as_str).map(|n| n.to_ascii_lowercase().ends_with(".mrpack")).unwrap_or(false))
        .max_by_key(|f| f.get("primary").and_then(Value::as_bool).unwrap_or(false))
        .ok_or("Cette version ne propose pas de fichier serveur .mrpack")?;
    let filename = file.get("filename").and_then(Value::as_str).ok_or("Nom de fichier manquant")?;
    let download_url = file.get("url").and_then(Value::as_str).ok_or("Lien de téléchargement manquant")?;
    let parsed = reqwest::Url::parse(download_url).map_err(|e| e.to_string())?;
    if parsed.scheme() != "https" || parsed.host_str() != Some("cdn.modrinth.com") {
        return Err("Hôte de téléchargement Modrinth non autorisé".into());
    }
    if file.get("size").and_then(Value::as_u64).unwrap_or(0) > MAX_UPLOAD_BYTES {
        return Err("Le modpack dépasse la limite de 12 Gio".into());
    }
    let mut download = client.get(download_url).send().await.map_err(|e| format!("Téléchargement impossible : {}", e))?;
    if !download.status().is_success() { return Err(format!("Échec du téléchargement HTTP {}", download.status())); }
    if download.content_length().map(|n| n > MAX_UPLOAD_BYTES).unwrap_or(false) {
        return Err("Le modpack dépasse la limite de 12 Gio".into());
    }
    let inbox = web_import_inbox(engine)?;
    let version_number = version.get("version_number").and_then(Value::as_str).unwrap_or("version");
    let clean_version = version_number.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect::<String>();
    let safe_name = format!("modrinth-{}-{}.mrpack", version_id, clean_version);
    let safe_name = safe_upload_name(&safe_name).ok_or("Nom du fichier Modrinth invalide")?;
    let destination = inbox.join(&safe_name);
    let temporary = inbox.join(format!(".{}.{}.part", safe_name, std::process::id()));
    let mut output = fs::OpenOptions::new().write(true).create_new(true).open(&temporary)
        .map_err(|e| format!("Création du fichier temporaire impossible : {}", e))?;
    let mut total = 0u64;
    while let Some(chunk) = download.chunk().await.map_err(|e| {
        let _ = fs::remove_file(&temporary);
        format!("Téléchargement interrompu : {}", e)
    })? {
        total = total.saturating_add(chunk.len() as u64);
        if total > MAX_UPLOAD_BYTES {
            drop(output); let _ = fs::remove_file(&temporary);
            return Err("Le modpack dépasse la limite de 12 Gio".into());
        }
        if let Err(error) = output.write_all(&chunk) {
            drop(output); let _ = fs::remove_file(&temporary);
            return Err(format!("Écriture du modpack impossible : {}", error));
        }
    }
    if total == 0 {
        drop(output); let _ = fs::remove_file(&temporary);
        return Err("Le fichier téléchargé est vide".into());
    }
    output.flush().map_err(|e| e.to_string())?;
    drop(output);
    fs::rename(&temporary, &destination).map_err(|e| {
        let _ = fs::remove_file(&temporary);
        format!("Finalisation du téléchargement impossible : {}", e)
    })?;
    install_mrpack(engine, &safe_name).await
}

async fn import_world_from_inbox(engine: &SharedPodmanEngine, filename: &str, world_name: &str) -> Result<Value, String> {
    let name = safe_upload_name(filename).filter(|n| n.to_ascii_lowercase().ends_with(".zip"))
        .ok_or("Sélectionne un fichier ZIP contenant un monde Minecraft.")?;
    crate::worlds::validate_world_name(world_name)?;
    let source = find_import_file(engine, &name);

    let status = engine.get_pod_status_detailed().await;
    if status.containers.get("mc-server").map(|c| c.status.eq_ignore_ascii_case("running")).unwrap_or(false) {
        engine.stop_pod().await.map_err(|e| format!("Arrêt du serveur impossible avant import du monde : {}", e))?;
    }

    let properties = read_container_data_file(engine, "server.properties").await.unwrap_or_default();
    let mut current_backup = None;
    if properties.lines().any(|line| line.starts_with("level-name=")) {
        current_backup = Some(create_world_backup(engine, "before-world-import").await?);
    }

    let stamp = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
    let staging = engine.base_dir.join("staging").join(format!("world-import-{}-{}", std::process::id(), stamp));
    fs::create_dir_all(&staging).map_err(|e| format!("Création du dossier temporaire impossible : {}", e))?;
    let source_copy = staging.join("world-source.zip");
    let source_raw = source.to_string_lossy().to_string();
    let source_copy_raw = source_copy.to_string_lossy().to_string();
    let (copied_source, copy_detail) = engine.run_podman(&["unshare", "cp", "--", &source_raw, &source_copy_raw]).await;
    if !copied_source { let _ = fs::remove_dir_all(&staging); return Err(format!("Impossible de lire l'archive SFTP via Podman : {}", copy_detail)); }
    let (readable, chmod_detail) = engine.run_podman(&["unshare", "chmod", "0644", "--", &source_copy_raw]).await;
    if !readable { let _ = fs::remove_dir_all(&staging); return Err(format!("Copie ZIP créée mais lecture impossible : {}", chmod_detail)); }
    let extracted = match crate::worlds::extract_world_zip_to(&source_copy, &staging) {
        Ok(path) => path,
        Err(error) => { let _ = fs::remove_dir_all(&staging); return Err(error); }
    };

    let destination = engine.data_dir.join(world_name).to_string_lossy().to_string();
    let source_path = extracted.to_string_lossy().to_string();
    let mut replaced_backup = None;
    let (exists, _) = engine.run_podman(&["unshare", "test", "-d", &destination]).await;
    if exists {
        let backups = engine.base_dir.join("backups");
        fs::create_dir_all(&backups).map_err(|e| e.to_string())?;
        let backup = backups.join(format!("world-{}-before-import-{}.tar", world_name, chrono::Utc::now().format("%Y%m%d-%H%M%S")));
        let backup_raw = backup.to_string_lossy().to_string();
        let data_raw = engine.data_dir.to_string_lossy().to_string();
        let (saved, detail) = engine.run_podman(&["unshare", "tar", "-C", &data_raw, "-cpf", &backup_raw, world_name]).await;
        if !saved { let _ = fs::remove_dir_all(&staging); return Err(format!("Sauvegarde du monde existant impossible : {}", detail)); }
        replaced_backup = Some(backup);
        let (removed, detail) = engine.run_podman(&["unshare", "rm", "-rf", "--", &destination]).await;
        if !removed { let _ = fs::remove_dir_all(&staging); return Err(format!("Impossible de remplacer l'ancien dossier monde : {}", detail)); }
    }
    let (copied, detail) = engine.run_podman(&["unshare", "cp", "-a", "--", &source_path, &destination]).await;
    let _ = fs::remove_dir_all(&staging);
    if !copied { return Err(format!("Copie du monde dans le volume Podman impossible : {}", detail)); }

    let update = serde_json::json!({"level-name":world_name});
    write_server_properties(engine, &update).await
        .map_err(|e| format!("Monde copié, mais impossible de sélectionner le monde dans server.properties : {}", e))?;
    let _ = fs::remove_file(&source);
    Ok(serde_json::json!({
        "message":format!("Monde '{}' importé. Le serveur reste arrêté.", world_name),
        "world":world_name,
        "previous_world_backup":current_backup.map(|p|p.file_name().unwrap_or_default().to_string_lossy().to_string()),
        "replaced_world_backup":replaced_backup.map(|p|p.file_name().unwrap_or_default().to_string_lossy().to_string())
    }))
}

pub async fn reset_modpack_environment(engine: &SharedPodmanEngine) -> Result<Value, String> {
    let status = engine.get_pod_status_detailed().await;
    if status.containers.get("mc-server").map(|c| c.status.eq_ignore_ascii_case("running")).unwrap_or(false) {
        engine.stop_pod().await.map_err(|e| format!("Arrêt du serveur impossible : {}", e))?;
    }

    let data_path = engine.data_dir.to_string_lossy().to_string();
    let (size_ok, size_output) = engine.run_podman(&["unshare", "du", "-sb", "--", &data_path]).await;
    if !size_ok { return Err(format!("Impossible d'évaluer la taille des données avant sauvegarde : {}", size_output)); }
    let data_bytes = size_output.split_whitespace().next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    ensure_disk_space(&engine.base_dir, data_bytes.saturating_add(512 * 1024 * 1024), "la sauvegarde de sécurité avant réinitialisation")?;

    let backups = engine.base_dir.join("backups");
    fs::create_dir_all(&backups).map_err(|e| format!("Création du dossier de sauvegarde impossible : {}", e))?;
    let backup = backups.join(format!("pre-reset-modpack-{}.tar", chrono::Local::now().format("%Y%m%d-%H%M%S")));
    let backup_raw = backup.to_string_lossy().to_string();
    let (saved, detail) = engine.run_podman(&["unshare", "tar", "-C", &data_path, "-cpf", &backup_raw, "."]).await;
    if !saved { let _ = fs::remove_file(&backup); return Err(format!("Sauvegarde de sécurité impossible ; aucune donnée n'a été effacée : {}", detail)); }

    let pack_dirs = ["mods","plugins","config","defaultconfigs","kubejs","scripts","resourcepacks","shaderpacks","libraries","versions","crash-reports"];
    let paths = pack_dirs.iter().map(|name| engine.data_dir.join(name).to_string_lossy().to_string()).collect::<Vec<_>>();
    let mut remove_args: Vec<&str> = vec!["unshare","rm","-rf","--"];
    remove_args.extend(paths.iter().map(|p| p.as_str()));
    let (removed_dirs, remove_detail) = engine.run_podman(&remove_args).await;
    if !removed_dirs { return Err(format!("Sauvegarde créée ({}), mais suppression des dossiers du modpack impossible : {}", backup.file_name().unwrap_or_default().to_string_lossy(), remove_detail)); }

    let (removed_files, file_detail) = engine.run_podman(&[
        "unshare","find",&data_path,"-maxdepth","1","-type","f","(",
        "-iname","*.jar","-o","-iname","*.sh","-o","-iname","user_jvm_args.txt",
        "-o","-iname","unix_args.txt","-o","-iname","modrinth.index.json","-o","-iname","manifest.json",
        ")", "-delete"
    ]).await;
    if !removed_files { return Err(format!("Les dossiers du modpack ont été supprimés et sauvegardés, mais certains fichiers de démarrage n'ont pas pu être retirés : {}", file_detail)); }

    let mut config = engine.load_config();
    config.server_type = "PAPER".into();
    config.motd = "Nozomi Express | Serveur Minecraft".into();
    config.custom_env.clear();
    engine.save_config(&config);
    let metadata = engine.base_dir.join("active_modpack.json");
    let _ = fs::remove_file(metadata);
    let _ = fs::remove_file(engine.base_dir.join("install_progress.json"));

    let deployment = engine.deploy_server(config).await
        .map_err(|e| format!("Fichiers du modpack nettoyés et sauvegardés, mais recréation du serveur vierge impossible : {}", e))?;
    Ok(serde_json::json!({
        "message":"Environnement du modpack réinitialisé. Le monde, server.properties et les listes d'administration ont été conservés. Le serveur est recréé et reste arrêté.",
        "backup":backup.file_name().unwrap_or_default().to_string_lossy(),
        "deployment":deployment,
        "world_preserved":true
    }))
}

async fn delete_import_file(engine: &SharedPodmanEngine, filename: &str) -> Result<(), String> {
    let name = safe_upload_name(filename).ok_or("Nom de fichier invalide.")?;
    let path = find_import_file(engine, &name);
    if path.starts_with(engine.base_dir.join("web-imports")) {
        if !path.is_file() { return Err("Fichier reçu introuvable.".into()); }
        fs::remove_file(&path).map_err(|e| format!("Suppression du fichier impossible : {}", e))?;
    } else {
        let raw = path.to_string_lossy().to_string();
        let (removed, detail) = engine.run_podman(&["unshare", "rm", "-f", "--", &raw]).await;
        if !removed { return Err(format!("Suppression du fichier SFTP impossible via Podman : {}", detail)); }
    }
    append_upload_log(engine, &format!("Fichier supprimé de la boîte d'import : {}", name));
    Ok(())
}

async fn list_import_files(engine: &SharedPodmanEngine) -> Value {
    let mut files = Vec::new();
    let web_inbox = engine.base_dir.join("web-imports");
    if let Ok(entries) = fs::read_dir(&web_inbox) {
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if safe_upload_name(&name).is_some() {
                        files.push(serde_json::json!({"filename":name,"bytes":meta.len()}));
                    }
                }
            }
        }
    }
    let sftp_inbox = import_inbox().to_string_lossy().to_string();
    let (listed, output) = engine.run_podman(&["unshare","find",&sftp_inbox,"-mindepth","1","-maxdepth","1","-type","f","-printf","%f\t%s\n"]).await;
    if listed {
        for line in output.lines() {
            let mut fields = line.splitn(2, '\t');
            let name = fields.next().unwrap_or("");
            let bytes = fields.next().unwrap_or("0").parse::<u64>().unwrap_or(0);
            if safe_upload_name(name).is_some() && !files.iter().any(|item: &Value| item.get("filename").and_then(Value::as_str)==Some(name)) {
                files.push(serde_json::json!({"filename":name,"bytes":bytes}));
            }
        }
    }
    Value::Array(files)
}

fn save_profile_snapshot(engine: &SharedPodmanEngine) -> Result<Option<PathBuf>, String> {
    let metadata_path = engine.base_dir.join("active_modpack.json");
    let metadata = match fs::read_to_string(&metadata_path) {
        Ok(raw) => match serde_json::from_str::<Value>(&raw) { Ok(value) => value, Err(_) => Value::Null },
        Err(_) => Value::Null,
    };
    let profiles_dir = engine.base_dir.join("profiles");
    fs::create_dir_all(&profiles_dir).map_err(|e| format!("Création du dossier des profils impossible : {}", e))?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let fallback_name = format!("serveur-minecraft-{}", engine.load_config().version);
    let safe_name = metadata.get("name").and_then(Value::as_str).unwrap_or(&fallback_name)
        .chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect::<String>();
    let path = profiles_dir.join(format!("{}-{}.json", safe_name.trim_matches('-'), stamp));
    let mut config = serde_json::to_value(engine.load_config()).map_err(|e| e.to_string())?;
    if let Some(object) = config.as_object_mut() {
        object.insert("ssh_pass".into(), Value::String(String::new()));
        object.insert("playit_key".into(), Value::String(String::new()));
    }
    let snapshot = serde_json::json!({
        "kind": "profile",
        "saved_at": chrono::Utc::now().to_rfc3339(),
        "modpack": metadata,
        "server_config": config
    });
    fs::write(&path, serde_json::to_vec_pretty(&snapshot).map_err(|e| e.to_string())?)
        .map_err(|e| format!("Enregistrement du profil impossible : {}", e))?;
    Ok(Some(path))
}

async fn create_temporary_rollback(engine: &SharedPodmanEngine, prefix: &str) -> Result<PathBuf, String> {
    let staging = engine.base_dir.join("staging");
    fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S-%f");
    let rollback = staging.join(format!("{}-rollback-{}.tar", prefix, stamp));
    let data_path = engine.data_dir.to_string_lossy().to_string();
    let rollback_path = rollback.to_string_lossy().to_string();
    let (ok, output) = engine.run_podman(&["unshare", "tar", "-C", &data_path, "-cpf", &rollback_path, "."]).await;
    if !ok {
        let _ = fs::remove_file(&rollback);
        return Err(format!("Snapshot temporaire de sécurité impossible ; aucun fichier remplacé : {}", output));
    }
    Ok(rollback)
}

async fn create_world_backup(engine: &SharedPodmanEngine, prefix: &str) -> Result<PathBuf, String> {
    let backups_dir = engine.base_dir.join("backups");
    fs::create_dir_all(&backups_dir).map_err(|e| e.to_string())?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S-%f");
    let backup = backups_dir.join(format!("{}-world-{}.tar", prefix, stamp));
    let data_path = engine.data_dir.to_string_lossy().to_string();

    // Lire level-name dans l'espace Podman pour respecter les UID rootless.
    let properties_path = engine.data_dir.join("server.properties").to_string_lossy().to_string();
    let (properties_ok, properties) = engine.run_podman(&["unshare", "cat", &properties_path]).await;
    let world_name = if properties_ok {
        properties.lines().find_map(|line| line.strip_prefix("level-name="))
            .filter(|value| !value.is_empty() && !value.contains("..") && !value.starts_with('/'))
            .unwrap_or("world")
    } else { "world" };
    let backup_path = backup.to_string_lossy().to_string();
    let (ok, output) = engine.run_podman(&[
        "unshare", "tar", "--ignore-failed-read", "-C", &data_path, "-cpf", &backup_path,
        world_name, "server.properties", "ops.json", "whitelist.json", "banned-players.json", "banned-ips.json"
    ]).await;
    if !ok {
        let _ = fs::remove_file(&backup);
        return Err(format!("Sauvegarde du monde impossible : {}", output));
    }
    Ok(backup)
}

fn list_server_backups(engine: &SharedPodmanEngine) -> Value {
    let dir = engine.base_dir.join("backups");
    let mut backups = Vec::new();
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() && entry.file_name().to_string_lossy().ends_with(".tar") {
                    let filename = entry.file_name().to_string_lossy().to_string();
                    backups.push(serde_json::json!({"kind":"world","filename":filename,"bytes":meta.len(),"modified":meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0)}));
                }
            }
        }
    }
    let profiles_dir = engine.base_dir.join("profiles");
    if let Ok(entries) = fs::read_dir(profiles_dir) {
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() && entry.path().extension().and_then(|e| e.to_str()) == Some("json") {
                    let filename = entry.file_name().to_string_lossy().to_string();
                    let value = fs::read_to_string(entry.path()).ok().and_then(|raw| serde_json::from_str::<Value>(&raw).ok()).unwrap_or(Value::Null);
                    let source_filename = value.pointer("/modpack/filename").and_then(Value::as_str).unwrap_or("").to_string();
                    let restorable = source_filename.to_ascii_lowercase().ends_with(".mrpack")
                        && safe_upload_name(&source_filename).map(|name| find_import_file(engine, &name).is_file()).unwrap_or(false);
                    backups.push(serde_json::json!({"kind":"profile","filename":filename,"name":value.pointer("/modpack/name").cloned().unwrap_or(Value::String("Profil serveur".into())),"minecraft":value.pointer("/modpack/minecraft").cloned().unwrap_or(Value::Null),"source_filename":source_filename,"restorable":restorable,"bytes":meta.len(),"modified":meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0)}));
                }
            }
        }
    }
    backups.sort_by(|a,b| b["modified"].as_u64().cmp(&a["modified"].as_u64()));
    Value::Array(backups)
}

fn connection_diagnostic(engine: &SharedPodmanEngine) -> Value {
    let (server_state, sftp_state) = {
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => return serde_json::json!({"ready":false,"error":e.to_string()}),
        };
        let status = runtime.block_on(engine.get_pod_status_detailed());
        (
            status.containers.get("mc-server").map(|c| c.status.clone()).unwrap_or_else(|| "absent".into()),
            status.containers.get("mc-ssh").map(|c| c.status.clone()).unwrap_or_else(|| "absent".into())
        )
    };
    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 25565);
    let tcp_reachable = TcpStream::connect_timeout(&address, Duration::from_millis(900)).is_ok();
    let running = server_state.eq_ignore_ascii_case("running");
    let ready = running && tcp_reachable;
    let message = if ready {
        "Le serveur accepte les connexions TCP sur le port 25565 depuis le Steam Deck. Le test ne garantit pas encore l'accessibilité depuis un autre appareil."
    } else if !running {
        "Le conteneur Minecraft n'est pas en cours d'exécution. Démarre-le puis consulte les logs."
    } else {
        "Le conteneur tourne, mais le port TCP 25565 ne répond pas encore localement. Le serveur est peut-être encore en chargement ou a rencontré une erreur."
    };
    serde_json::json!({
        "ready": ready,
        "container_status": server_state,
        "tcp_port": 25565,
        "tcp_reachable_from_deck": tcp_reachable,
        "sftp_status": sftp_state,
        "sftp_port": 2222,
        "message": message,
        "bedrock_udp_note": "Le test UDP 19132 ne peut pas confirmer une session Bedrock complète.",
        "checked_at": chrono::Local::now().format("%H:%M:%S").to_string()
    })
}

fn sftp_diagnostic(engine: &SharedPodmanEngine) -> Value {
    let config = engine.load_config();
    let sftp_username = if config.ssh_user.is_empty() { "adminmc".to_string() } else { config.ssh_user.clone() };
    let sftp_password = if config.ssh_pass.is_empty() { "deckcraft123".to_string() } else { config.ssh_pass.clone() };
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(error) => return serde_json::json!({"available":false,"error":error.to_string()}),
    };
    // Le diagnostic automatique doit rester strictement en lecture seule :
    // ne jamais recréer/redémarrer le conteneur pendant un simple rafraîchissement.
    let repair_message = "Diagnostic en lecture seule. Utilise « Réparer SFTP » uniquement si nécessaire.".to_string();
    let (inspect_ok, inspect) = runtime.block_on(engine.run_podman(&["inspect", "mc-ssh", "--format", "json"]));
    let item = if inspect_ok {
        serde_json::from_str::<Value>(&inspect).ok().and_then(|v| v.as_array().and_then(|a| a.first().cloned()).or(Some(v)))
    } else { None };
    let state = item.as_ref().and_then(|v| v.pointer("/State/Status")).and_then(Value::as_str).unwrap_or("absent");
    let running = item.as_ref().and_then(|v| v.pointer("/State/Running")).and_then(Value::as_bool).unwrap_or(false);
    let expected_source = engine.data_dir.to_string_lossy().to_string();
    let data_mount = item.as_ref().and_then(|v| v.get("Mounts")).and_then(Value::as_array).map(|mounts| {
        mounts.iter().any(|mount| mount.get("Destination").and_then(Value::as_str) == Some("/config/serveur-minecraft")
            && mount.get("Source").and_then(Value::as_str) == Some(expected_source.as_str()))
    }).unwrap_or(false);
    let mut ssh_banner_valid = false;
    let tcp_reachable = if let Ok(mut socket) = TcpStream::connect_timeout(
        &SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 2222),
        Duration::from_millis(1200)
    ) {
        let _ = socket.set_read_timeout(Some(Duration::from_millis(1200)));
        let mut banner = [0u8; 256];
        if let Ok(size) = socket.read(&mut banner) {
            ssh_banner_valid = std::str::from_utf8(&banner[..size]).map(|s| s.starts_with("SSH-2.0-")).unwrap_or(false);
        }
        true
    } else { false };
    let (_, logs) = runtime.block_on(engine.run_podman(&["logs", "--tail", "35", "mc-ssh"]));
    let message = if !running {
        "Le conteneur SFTP n'est pas démarré. Consulte les logs du conteneur."
    } else if !tcp_reachable {
        "Le conteneur tourne, mais le port TCP 2222 ne répond pas sur le Steam Deck."
    } else if !ssh_banner_valid {
        "Le port 2222 répond, mais ne présente pas la bannière SSH attendue. Un autre service peut occuper ce port."
    } else if !data_mount {
        "Le service SSH répond, mais le dossier du serveur n'est pas monté dans le dossier personnel SFTP."
    } else {
        "Le service SSH répond et le dossier du serveur est monté. Il reste à confirmer l'authentification avec le client SFTP."
    };
    serde_json::json!({
        "available": running && tcp_reachable && ssh_banner_valid && data_mount,
        "container_status": state,
        "tcp_reachable": tcp_reachable,
        "ssh_banner_valid": ssh_banner_valid,
        "data_mount": data_mount,
        "host": "IP_LOCALE_DU_STEAM_DECK",
        "port": 2222,
        "username": sftp_username,
        "password": sftp_password,
        "remote_path": "/config/serveur-minecraft",
        "message": format!("{} {}", repair_message, message),
        "logs": logs,
        "checked_at": chrono::Local::now().format("%H:%M:%S").to_string()
    })
}

fn append_upload_log(engine: &SharedPodmanEngine, message: &str) {
    use std::io::Write as _;
    let path = engine.base_dir.join("web_upload.log");
    if let Some(parent) = path.parent() { let _ = fs::create_dir_all(parent); }
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "[{}] {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), message);
    }
}
fn handle_client(mut stream: TcpStream, peer: SocketAddr, engine: SharedPodmanEngine, secret: &str) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(90)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1800)));
    let mut reader = BufReader::with_capacity(16 * 1024, &mut stream);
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
    let mut request_body = Vec::new();
    let body_limit = if method == "POST" && target == "/api/loader" { Some(4096u64) }
        else if method == "POST" && target == "/api/command" { Some(4096u64) }
        else if method == "POST" && target == "/api/server-properties" { Some(16 * 1024u64) }
        else if method == "PUT" && target.starts_with("/api/file?") { Some((1024 * 1024 + 8192) as u64) }
        else if method == "POST" && target == "/api/world-import" { Some(16 * 1024u64) }
        else if method == "PUT" && target == "/api/server-icon" { Some(256 * 1024u64) }
        else { None };
    if let Some(limit) = body_limit {
        if content_length == 0 || content_length > limit {
            drop(reader);
            response(&mut stream, "413 Payload Too Large", "application/json", &serde_json::json!({"error":format!("Corps vide ou trop volumineux (maximum {} octets).", limit)}).to_string());
            return;
        }
        request_body.resize(content_length as usize, 0);
        if let Err(error) = reader.read_exact(&mut request_body) {
            drop(reader);
            response(&mut stream, "400 Bad Request", "application/json", &serde_json::json!({"error":format!("Corps de requête incomplet : {}", error)}).to_string());
            return;
        }
    }
    let local_peer = peer.ip().is_loopback() || match peer.ip() { IpAddr::V4(v) => v.is_private() || v.is_link_local(), IpAddr::V6(v) => v.is_loopback() || v.is_unique_local() };
    if !local_peer { drop(reader); response(&mut stream, "403 Forbidden", "text/plain", "LAN only"); return; }
    if target.starts_with("/api/") && auth != format!("Bearer {}", secret) {
        drop(reader); response(&mut stream, "401 Unauthorized", "application/json", "{\"error\":\"Unauthorized\"}"); return;
    }
    if method == "GET" && target == "/assets/liquid-toggle.js" {
        const LIQUID_TOGGLE_JS: &[u8] = include_bytes!("../../web/liquid-toggle.js");
        drop(reader);
        response_bytes(&mut stream, "200 OK", "text/javascript; charset=utf-8", LIQUID_TOGGLE_JS);
        return;
    }
    if method == "GET" && target == "/assets/nozomi-portrait.webp" {
        const NOZOMI_PORTRAIT: &[u8] = include_bytes!("../../assets/nozomi-portrait.webp");
        drop(reader);
        response_bytes(&mut stream, "200 OK", "image/webp", NOZOMI_PORTRAIT);
        return;
    }
    if method == "GET" && target == "/assets/nozomi-character.webp" {
        const NOZOMI_CHARACTER: &[u8] = include_bytes!("../../assets/nozomi-character.webp");
        drop(reader);
        response_bytes(&mut stream, "200 OK", "image/webp", NOZOMI_CHARACTER);
        return;
    }
    if method == "GET" && target == "/assets/nozomi-railway.svg" {
        const NOZOMI_RAILWAY: &[u8] = include_bytes!("../../assets/nozomi-railway.svg");
        drop(reader);
        response_bytes(&mut stream, "200 OK", "image/svg+xml; charset=utf-8", NOZOMI_RAILWAY);
        return;
    }
    if method == "GET" && target == "/assets/nozomi-modpack-train.svg" {
        const ART: &[u8] = include_bytes!("../../assets/nozomi-modpack-train.svg");
        drop(reader); response_bytes(&mut stream, "200 OK", "image/svg+xml; charset=utf-8", ART); return;
    }
    if method == "GET" && target == "/assets/nozomi-modpack-crates.svg" {
        const ART: &[u8] = include_bytes!("../../assets/nozomi-modpack-crates.svg");
        drop(reader); response_bytes(&mut stream, "200 OK", "image/svg+xml; charset=utf-8", ART); return;
    }
    if method == "GET" && target == "/assets/nozomi-modpack-console.svg" {
        const ART: &[u8] = include_bytes!("../../assets/nozomi-modpack-console.svg");
        drop(reader); response_bytes(&mut stream, "200 OK", "image/svg+xml; charset=utf-8", ART); return;
    }
    if method == "GET" && target == "/assets/nozomi-modpack-adventure.svg" {
        const ART: &[u8] = include_bytes!("../../assets/nozomi-modpack-adventure.svg");
        drop(reader); response_bytes(&mut stream, "200 OK", "image/svg+xml; charset=utf-8", ART); return;
    }
    if method == "GET" && target == "/assets/nozomi-train.svg" {
        const NOZOMI_TRAIN: &[u8] = include_bytes!("../../assets/nozomi-train.svg");
        drop(reader);
        response_bytes(&mut stream, "200 OK", "image/svg+xml; charset=utf-8", NOZOMI_TRAIN);
        return;
    }

    if method == "PUT" && target == "/api/upload" {
        append_upload_log(&engine, &format!("Requête reçue depuis {} : fichier={}, Content-Length={} octets", peer, upload_name, content_length));
        // Stream the whole file directly to disk. This avoids browser/server chunk
        // handshakes and keeps memory usage bounded even for multi-gigabyte packs.
        if content_length == 0 || content_length > MAX_UPLOAD_BYTES {
            append_upload_log(&engine, &format!("Taille refusée : {} octets", content_length));
            drop(reader); response(&mut stream, "413 Payload Too Large", "application/json", "{\"error\":\"Fichier vide ou supérieur à 12 Gio\"}"); return;
        }
        let Some(name) = safe_upload_name(&upload_name) else {
            append_upload_log(&engine, &format!("Nom de fichier refusé : {:?}", upload_name));
            drop(reader); response(&mut stream, "400 Bad Request", "application/json", "{\"error\":\"Nom ou extension invalide. Formats acceptés : .mrpack, .zip, .rar\"}"); return;
        };
        let inbox = match web_import_inbox(&engine) {
            Ok(path) => path,
            Err(e) => {
                append_upload_log(&engine, &format!("Préparation de web-imports impossible : {}", e));
                drop(reader); response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":e}).to_string()); return;
            }
        };
        let destination = inbox.join(&name);
        let temp = inbox.join(format!(".{}.uploading", name));
        if destination.exists() {
            append_upload_log(&engine, &format!("Fichier déjà présent : {}", name));
            drop(reader); response(&mut stream, "409 Conflict", "application/json", "{\"error\":\"Un fichier portant ce nom existe déjà dans la boîte d'import\"}"); return;
        }
        let mut output = match fs::OpenOptions::new().write(true).create(true).truncate(true).open(&temp) {
            Ok(f) => f,
            Err(e) => { append_upload_log(&engine, &format!("Ouverture du fichier temporaire impossible : {}", e)); drop(reader); response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":format!("Impossible de créer le fichier temporaire : {}",e)}).to_string()); return; }
        };
        // Large uploads can take many minutes over Wi-Fi. Timeout is per read,
        // so a slow but progressing transfer is not cut off by a short deadline.
        let _ = reader.get_ref().set_read_timeout(Some(Duration::from_secs(1800)));
        let mut remaining = content_length;
        let mut received = 0u64;
        let mut buffer = [0u8; 256 * 1024];
        let mut failed = None;
        while remaining > 0 {
            let take = std::cmp::min(remaining, buffer.len() as u64) as usize;
            match reader.read(&mut buffer[..take]) {
                Ok(0) => { failed = Some("Connexion interrompue avant la fin du fichier".to_string()); break; }
                Ok(n) => {
                    if let Err(e) = output.write_all(&buffer[..n]) { failed = Some(format!("Écriture interrompue : {}", e)); break; }
                    remaining -= n as u64;
                    received += n as u64;
                }
                Err(e) => { failed = Some(format!("Lecture du fichier impossible : {}", e)); break; }
            }
        }
        drop(reader);
        if let Some(error) = failed {
            append_upload_log(&engine, &format!("Lecture interrompue après {} / {} octets : {}", received, content_length, error));
            drop(output);
            let _ = fs::remove_file(&temp);
            response(&mut stream, "400 Bad Request", "application/json", &serde_json::json!({"error":format!("Transfert interrompu : {} octets reçus sur {}. {}", received, content_length, error)}).to_string()); return;
        }
        if let Err(e) = output.flush().and_then(|_| output.sync_all()) {
            append_upload_log(&engine, &format!("Synchronisation disque impossible après réception complète : {}", e));
            drop(output); let _ = fs::remove_file(&temp);
            response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":format!("Écriture finale impossible : {}",e)}).to_string()); return;
        }
        drop(output);
        let actual = fs::metadata(&temp).map(|m|m.len()).unwrap_or(0);
        if actual != content_length {
            append_upload_log(&engine, &format!("Taille finale incorrecte : {} / {} octets", actual, content_length));
            let _ = fs::remove_file(&temp);
            response(&mut stream, "400 Bad Request", "application/json", &serde_json::json!({"error":format!("Taille finale incorrecte : {} sur {} octets",actual,content_length)}).to_string()); return;
        }
        if let Err(e) = fs::rename(&temp, &destination) {
            append_upload_log(&engine, &format!("Renommage final impossible : {}", e));
            let _ = fs::remove_file(&temp);
            response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":format!("Impossible de finaliser le transfert : {}",e)}).to_string()); return;
        }
        #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = fs::set_permissions(&destination, fs::Permissions::from_mode(0o660)); }
        append_upload_log(&engine, &format!("Transfert terminé : {} ({} octets)", name, content_length));
        response(&mut stream, "201 Created", "application/json", &serde_json::json!({"message":"Fichier reçu et vérifié","filename":name,"bytes":content_length,"path":destination.to_string_lossy()}).to_string());
        return;
    }

    if method == "GET" && target == "/api/upload-log" {
        let path = engine.base_dir.join("web_upload.log");
        let logs = fs::read_to_string(path).unwrap_or_else(|_| "Aucun journal de transfert pour le moment.".into());
        response(&mut stream, "200 OK", "application/json", &serde_json::json!({"logs":logs}).to_string());
        return;
    }
    if method == "GET" && target == "/api/install-progress" {
        let path = install_progress_path(&engine);
        let body = fs::read_to_string(path).unwrap_or_else(|_| serde_json::json!({"phase":"idle","percent":0,"message":"Aucune installation en cours.","done":true,"error":false}).to_string());
        response(&mut stream, "200 OK", "application/json", &body);
        return;
    }
    if method == "GET" && target == "/api/server-properties" {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime {
            Ok(rt) => match rt.block_on(read_server_properties(&engine)) {
                Ok(data) => response(&mut stream, "200 OK", "application/json", &data.to_string()),
                Err(error) => response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":error}).to_string()),
            },
            Err(error) => response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":error.to_string()}).to_string()),
        }
        return;
    }
    if method == "POST" && target == "/api/server-properties" {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        let running = runtime.ok().map(|rt| rt.block_on(engine.get_pod_status_detailed()).containers.get("mc-server").map(|c| c.status.eq_ignore_ascii_case("running")).unwrap_or(false)).unwrap_or(false);
        if running {
            response(&mut stream, "409 Conflict", "application/json", &serde_json::json!({"error":"Arrête Minecraft avant de modifier server.properties. Les changements seront pris en compte au prochain démarrage."}).to_string());
        } else {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
            match runtime {
                Ok(rt) => match serde_json::from_slice::<Value>(&request_body).map_err(|e| e.to_string()) {
                    Ok(values) => match rt.block_on(write_server_properties(&engine, &values)) {
                        Ok(data) => response(&mut stream, "200 OK", "application/json", &serde_json::json!({"message":"Paramètres enregistrés. Ils seront appliqués au prochain démarrage.","properties":data}).to_string()),
                        Err(error) => response(&mut stream, "400 Bad Request", "application/json", &serde_json::json!({"error":error}).to_string()),
                    },
                    Err(error) => response(&mut stream, "400 Bad Request", "application/json", &serde_json::json!({"error":error}).to_string()),
                },
                Err(error) => response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":error.to_string()}).to_string()),
            }
        }
        return;
    }
    if method == "PUT" && target == "/api/server-icon" {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime {
            Ok(rt) => match rt.block_on(save_server_icon(&engine, &request_body)) {
                Ok(data) => response(&mut stream, "200 OK", "application/json", &data.to_string()),
                Err(error) => response(&mut stream, "400 Bad Request", "application/json", &serde_json::json!({"error":error}).to_string()),
            },
            Err(error) => response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":error.to_string()}).to_string()),
        }
        return;
    }
    if method == "POST" && target == "/api/reset-modpack" {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime {
            Ok(rt) => match rt.block_on(reset_modpack_environment(&engine)) {
                Ok(data) => response(&mut stream, "200 OK", "application/json", &data.to_string()),
                Err(error) => response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":error}).to_string())
            },
            Err(error) => response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":error.to_string()}).to_string())
        }
        return;
    }
    if method == "DELETE" && target.starts_with("/api/imports?filename=") {
        let filename = query_value(target, "filename");
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime {
            Ok(rt) => match rt.block_on(delete_import_file(&engine, &filename)) {
                Ok(()) => response(&mut stream, "200 OK", "application/json", &serde_json::json!({"message":"Fichier supprimé de la boîte d'import.","filename":filename}).to_string()),
                Err(error) => response(&mut stream, "400 Bad Request", "application/json", &serde_json::json!({"error":error}).to_string())
            },
            Err(error) => response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":error.to_string()}).to_string())
        }
        return;
    }
    if method == "GET" && target == "/api/imports" {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime {
            Ok(rt) => response(&mut stream, "200 OK", "application/json", &rt.block_on(list_import_files(&engine)).to_string()),
            Err(error) => response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":error.to_string()}).to_string())
        }
        return;
    }
    if method == "GET" && target == "/api/backups" {
        response(&mut stream, "200 OK", "application/json", &list_server_backups(&engine).to_string());
        return;
    }
    if method == "POST" && target.starts_with("/api/profile-restore?filename=") {
        let filename = query_value(target, "filename");
        let safe = filename.ends_with(".json") && !filename.contains('/') && !filename.contains('\\') && !filename.contains("..");
        if !safe {
            response(&mut stream, "400 Bad Request", "application/json", &serde_json::json!({"error":"Nom de profil invalide"}).to_string());
            return;
        }
        let profile_path = engine.base_dir.join("profiles").join(&filename);
        let snapshot = match fs::read_to_string(&profile_path).ok().and_then(|raw| serde_json::from_str::<Value>(&raw).ok()) {
            Some(value) => value,
            None => { response(&mut stream, "404 Not Found", "application/json", &serde_json::json!({"error":"Profil introuvable ou invalide"}).to_string()); return; }
        };
        let source_filename = snapshot.pointer("/modpack/filename").and_then(Value::as_str).unwrap_or("");
        let source_name = match safe_upload_name(source_filename).filter(|name| name.to_ascii_lowercase().ends_with(".mrpack")) {
            Some(name) if find_import_file(&engine, &name).is_file() => name,
            _ => { response(&mut stream, "409 Conflict", "application/json", &serde_json::json!({"error":"Archive MRPACK d'origine indisponible. Réimporte-la pour restaurer ce profil."}).to_string()); return; }
        };
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => { response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":error.to_string()}).to_string()); return; }
        };
        match runtime.block_on(install_mrpack(&engine, &source_name)) {
            Ok(data) => response(&mut stream, "200 OK", "application/json", &data.to_string()),
            Err(error) => response(&mut stream, "400 Bad Request", "application/json", &serde_json::json!({"error":error}).to_string()),
        }
        return;
    }
    if method == "POST" && target == "/api/profile-save" {
        match save_profile_snapshot(&engine) {
            Ok(Some(path)) => response(&mut stream, "201 Created", "application/json", &serde_json::json!({"message":"Profil léger mémorisé","filename":path.file_name().and_then(|n| n.to_str()).unwrap_or("profile.json")}).to_string()),
            Ok(None) => response(&mut stream, "400 Bad Request", "application/json", &serde_json::json!({"error":"Impossible de mémoriser le profil."}).to_string()),
            Err(error) => response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":error}).to_string()),
        }
        return;
    }
    if method == "POST" && target == "/api/world-import" {
        let parsed: Value = match serde_json::from_slice(&request_body) {
            Ok(value) => value,
            Err(error) => { response(&mut stream, "400 Bad Request", "application/json", &serde_json::json!({"error":format!("JSON invalide : {}", error)}).to_string()); return; }
        };
        let filename = parsed.get("filename").and_then(Value::as_str).unwrap_or("");
        let world_name = parsed.get("world_name").and_then(Value::as_str).unwrap_or("");
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime {
            Ok(rt) => match rt.block_on(import_world_from_inbox(&engine, filename, world_name)) {
                Ok(data) => response(&mut stream, "200 OK", "application/json", &data.to_string()),
                Err(error) => response(&mut stream, "400 Bad Request", "application/json", &serde_json::json!({"error":error}).to_string()),
            },
            Err(error) => response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":error.to_string()}).to_string()),
        }
        return;
    }

    if method == "POST" && target == "/api/backup-world" {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime {
            Ok(rt) => match rt.block_on(create_world_backup(&engine, "manual")) {
                Ok(path) => response(&mut stream, "201 Created", "application/json", &serde_json::json!({"message":"Sauvegarde du monde créée","filename":path.file_name().and_then(|n| n.to_str()).unwrap_or("backup.tar")}).to_string()),
                Err(error) => response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":error}).to_string()),
            },
            Err(error) => response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":error.to_string()}).to_string()),
        }
        return;
    }
    if method == "POST" && target.starts_with("/api/install-zip?filename=") {
        set_install_progress(&engine, "queued", 1, "Installation du Server Pack demandée…", false, false);
        let filename = query_value(target, "filename");
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime {
            Ok(rt) => match install_server_zip(&engine, &filename) {
                Ok(data) => {
                    set_install_progress(&engine, "complete", 100, "Installation terminée. Le serveur reste arrêté jusqu'à ton ordre.", true, false);
                    response(&mut stream, "200 OK", "application/json", &data.to_string())
                },
                Err(error) => {
                    set_install_progress(&engine, "error", 100, &error, true, true);
                    response(&mut stream, "400 Bad Request", "application/json", &serde_json::json!({"error":error}).to_string())
                },
            },
            Err(error) => response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":error.to_string()}).to_string()),
        }
        return;
    }

    if method == "POST" && target.starts_with("/api/install-mrpack?filename=") {
        set_install_progress(&engine, "queued", 1, "Installation demandée…", false, false);
        let filename = target.split_once('=').map(|(_, v)| v).unwrap_or("");
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime {
            Ok(rt) => match rt.block_on(install_mrpack(&engine, filename)) {
                Ok(data) => response(&mut stream, "200 OK", "application/json", &data.to_string()),
                Err(error) => response(&mut stream, "400 Bad Request", "application/json", &serde_json::json!({"error":error}).to_string()),
            },
            Err(error) => response(&mut stream, "500 Internal Server Error", "application/json", &serde_json::json!({"error":error.to_string()}).to_string()),
        }
        return;
    }

    let (status, content_type, body) = if method == "GET" && target == "/" {
        ("200 OK", "text/html; charset=utf-8", PAGE.to_string())
    } else if method == "GET" && target.starts_with("/api/modrinth/search") {
        let query = query_value(target, "q");
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime { Ok(rt) => match rt.block_on(modrinth_search(&query)) {
            Ok(data) => ("200 OK", "application/json", data.to_string()),
            Err(error) => ("502 Bad Gateway", "application/json", serde_json::json!({"error":error}).to_string())
        }, Err(error) => ("500 Internal Server Error", "application/json", serde_json::json!({"error":error.to_string()}).to_string()) }
    } else if method == "GET" && target.starts_with("/api/modrinth/versions") {
        let project_id = query_value(target, "project_id");
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime { Ok(rt) => match rt.block_on(modrinth_versions(&project_id)) {
            Ok(data) => ("200 OK", "application/json", data.to_string()),
            Err(error) => ("502 Bad Gateway", "application/json", serde_json::json!({"error":error}).to_string())
        }, Err(error) => ("500 Internal Server Error", "application/json", serde_json::json!({"error":error.to_string()}).to_string()) }
    } else if method == "POST" && target.starts_with("/api/modrinth/install") {
        let version_id = query_value(target, "version_id");
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime { Ok(rt) => match rt.block_on(install_modrinth_version(&engine, &version_id)) {
            Ok(data) => ("200 OK", "application/json", data.to_string()),
            Err(error) => ("400 Bad Request", "application/json", serde_json::json!({"error":error}).to_string())
        }, Err(error) => ("500 Internal Server Error", "application/json", serde_json::json!({"error":error.to_string()}).to_string()) }
    } else if method == "GET" && target == "/api/loader/detect" {
        let detected = detect_active_loader(&engine);
        ("200 OK", "application/json", detected.to_string())
    } else if method == "POST" && target == "/api/loader" {
        let parsed: Value = match serde_json::from_slice(&request_body) {
            Ok(value) => value,
            Err(error) => return response(&mut stream, "400 Bad Request", "application/json", &serde_json::json!({"error":format!("JSON invalide : {}", error)}).to_string()),
        };
        let loader = parsed.get("loader").and_then(Value::as_str).unwrap_or("").trim().to_uppercase();
        if !["PAPER", "PURPUR", "SPIGOT", "VANILLA", "FABRIC", "FORGE", "NEOFORGE", "QUILT"].contains(&loader.as_str()) {
            ("400 Bad Request", "application/json", serde_json::json!({"error":"Loader invalide."}).to_string())
        } else {
            let mut config = engine.load_config();
            config.server_type = loader.clone();
            for key in ["MODRINTH_MODPACK", "MODRINTH_LOADER", "SERVER_PACK_START_SCRIPT", "SERVER_PACK_LOADER",
                "NEOFORGE_VERSION", "FORGE_VERSION", "FABRIC_LOADER_VERSION", "QUILT_LOADER_VERSION"] {
                config.custom_env.remove(key);
            }
            config.custom_env.remove("JAVA_IMAGE_TAG");
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
            match runtime {
                Ok(rt) => match rt.block_on(engine.deploy_server(config)) {
                    Ok(message) => ("200 OK", "application/json", serde_json::json!({"ok":true,"loader":loader,"message":message,"note":"Le loader sélectionné est appliqué. Si les fichiers d'un ancien modpack sont incompatibles, réimporte son Server Pack."}).to_string()),
                    Err(error) => ("500 Internal Server Error", "application/json", serde_json::json!({"error":error}).to_string())
                },
                Err(error) => ("500 Internal Server Error", "application/json", serde_json::json!({"error":error.to_string()}).to_string())
            }
        }
    } else if method == "GET" && target.starts_with("/api/instance") {
        let modpack = active_modpack_info(&engine);
        let config = engine.load_config();
        ("200 OK", "application/json", serde_json::json!({"config":config,"modpack":modpack}).to_string())
    } else if method == "GET" && target.starts_with("/api/files") {
        let relative = query_value(target, "path");
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime {
            Ok(rt) => match rt.block_on(list_data_files(&engine, &relative)) {
                Ok(data) => ("200 OK", "application/json", data.to_string()),
                Err(error) => ("400 Bad Request", "application/json", serde_json::json!({"error":error}).to_string())
            },
            Err(error) => ("500 Internal Server Error", "application/json", serde_json::json!({"error":error.to_string()}).to_string())
        }
    } else if method == "GET" && target.starts_with("/api/file?") {
        let relative = query_value(target, "path");
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime {
            Ok(rt) => match rt.block_on(read_data_file(&engine, &relative)) {
                Ok(data) => ("200 OK", "application/json", data.to_string()),
                Err(error) => ("400 Bad Request", "application/json", serde_json::json!({"error":error}).to_string())
            },
            Err(error) => ("500 Internal Server Error", "application/json", serde_json::json!({"error":error.to_string()}).to_string())
        }
    } else if method == "PUT" && target.starts_with("/api/file?") {
        let relative = query_value(target, "path");
        let parsed: Value = match serde_json::from_slice(&request_body) {
            Ok(value) => value,
            Err(error) => return response(&mut stream, "400 Bad Request", "application/json", &serde_json::json!({"error":format!("JSON invalide : {}", error)}).to_string()),
        };
        let Some(content) = parsed.get("content").and_then(Value::as_str) else {
            return response(&mut stream, "400 Bad Request", "application/json", "{\"error\":\"Champ content manquant\"}");
        };
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime {
            Ok(rt) => match rt.block_on(write_data_file(&engine, &relative, content)) {
                Ok(data) => ("200 OK", "application/json", data.to_string()),
                Err(error) => ("400 Bad Request", "application/json", serde_json::json!({"error":error}).to_string())
            },
            Err(error) => ("500 Internal Server Error", "application/json", serde_json::json!({"error":error.to_string()}).to_string())
        }
    } else if method == "GET" && target == "/api/status" {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime { Ok(rt) => { let s = rt.block_on(engine.get_pod_status_detailed()); ("200 OK", "application/json", serde_json::to_string(&s).unwrap_or_else(|_| "{}".into())) }, Err(e) => ("500 Internal Server Error", "text/plain", e.to_string()) }
    } else if method == "GET" && target == "/api/diagnostic" {
        ("200 OK", "application/json", connection_diagnostic(&engine).to_string())
    } else if method == "POST" && target == "/api/sftp/repair" {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime {
            Ok(rt) => match rt.block_on(engine.ensure_sftp_running()) {
                Ok(message) => ("200 OK", "application/json", serde_json::json!({"ok":true,"message":message}).to_string()),
                Err(error) => ("503 Service Unavailable", "application/json", serde_json::json!({"ok":false,"error":error}).to_string())
            },
            Err(error) => ("500 Internal Server Error", "application/json", serde_json::json!({"error":error.to_string()}).to_string())
        }
    } else if method == "GET" && target == "/api/sftp" {
        ( "200 OK", "application/json", sftp_diagnostic(&engine).to_string() )
    } else if method == "GET" && target == "/api/players" {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime { Ok(rt) => { let data = rt.block_on(player_status(&engine)); ("200 OK", "application/json", data.to_string()) }, Err(e) => ("500 Internal Server Error", "application/json", serde_json::json!({"error":e.to_string()}).to_string()) }
    } else if method == "GET" && target == "/api/metrics" {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        match runtime { Ok(rt) => { let m = rt.block_on(collect_metrics(&engine)); ("200 OK", "application/json", serde_json::to_string(&m).unwrap_or_else(|_| "{}".into())) }, Err(e) => ("500 Internal Server Error", "text/plain", e.to_string()) }
    } else if method == "POST" && target == "/api/command" {
        let parsed: Value = match serde_json::from_slice(&request_body) {
            Ok(value) => value,
            Err(error) => return response(&mut stream, "400 Bad Request", "application/json", &serde_json::json!({"error":format!("JSON invalide : {}", error)}).to_string()),
        };
        let command = parsed.get("command").and_then(Value::as_str).unwrap_or("").trim().trim_start_matches('/');
        if command.is_empty() || command.len() > 512 || command.chars().any(|ch| ch.is_control()) {
            ("400 Bad Request", "application/json", serde_json::json!({"error":"Commande invalide. Maximum 512 caractères, sans retour à la ligne."}).to_string())
        } else {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
            match runtime {
                Ok(rt) => match rt.block_on(engine.send_rcon(command)) {
                    Ok(output) => ("200 OK", "application/json", serde_json::json!({"ok":true,"command":command,"output":output}).to_string()),
                    Err(error) => ("503 Service Unavailable", "application/json", serde_json::json!({"error":error}).to_string())
                },
                Err(error) => ("500 Internal Server Error", "application/json", serde_json::json!({"error":error.to_string()}).to_string())
            }
        }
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
    minecraft_data_gb: f64, worlds_gb: f64, modpack_data_gb: f64,
    container_cpu_percent: Option<f64>, container_memory: Option<String>,
}
fn directory_size(path: &Path) -> u64 {
    let mut total = 0u64;
    let entries = match fs::read_dir(path) { Ok(entries) => entries, Err(_) => return 0 };
    for entry in entries.flatten() {
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) { Ok(metadata) => metadata, Err(_) => continue };
        if metadata.file_type().is_symlink() { continue; }
        if metadata.is_file() { total = total.saturating_add(metadata.len()); }
        else if metadata.is_dir() { total = total.saturating_add(directory_size(&path)); }
    }
    total
}
fn world_directories_size(data_dir: &Path) -> u64 {
    let entries = match fs::read_dir(data_dir) { Ok(entries) => entries, Err(_) => return 0 };
    entries.flatten().filter_map(|entry| {
        let path = entry.path();
        if path.is_dir() && path.join("level.dat").is_file() { Some(directory_size(&path)) } else { None }
    }).fold(0u64, u64::saturating_add)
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
pub async fn system_metrics(engine: &SharedPodmanEngine) -> Value {
    serde_json::to_value(collect_metrics(engine).await).unwrap_or_else(|_| serde_json::json!({}))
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
    // La partition /home est celle qui contient les mondes et les modpacks sur SteamOS.
    // Ne pas se limiter au HOME privé de Flatpak : il peut être un sous-dossier de /home.
    let disk_path = if Path::new("/home").exists() { PathBuf::from("/home") } else { dirs::home_dir().unwrap_or_else(|| PathBuf::from("/")) };
    let mut df = if std::env::var_os("FLATPAK_ID").is_some() {
        let mut command = std::process::Command::new("flatpak-spawn");
        command.args(["--host", "df", "-B1", "--output=used,size"]);
        command
    } else {
        let mut command = std::process::Command::new("df");
        command.args(["-B1", "--output=used,size"]);
        command
    };
    let (disk_used,disk_total)=match df.arg(&disk_path).output() {
        Ok(o) if o.status.success()=>String::from_utf8_lossy(&o.stdout).lines().nth(1).and_then(|l|{let mut p=l.split_whitespace();Some((p.next()?.parse::<u64>().ok()?,p.next()?.parse::<u64>().ok()?))}).unwrap_or((0,0)),
        _=>(0,0)
    };
    let minecraft_data_bytes = directory_size(&engine.data_dir);
    let worlds_bytes = world_directories_size(&engine.data_dir);
    let modpack_data_bytes = minecraft_data_bytes.saturating_sub(worlds_bytes);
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
        minecraft_data_gb:minecraft_data_bytes as f64/1_000_000_000.0,
        worlds_gb:worlds_bytes as f64/1_000_000_000.0,
        modpack_data_gb:modpack_data_bytes as f64/1_000_000_000.0,
        container_cpu_percent, container_memory
    }
}

pub fn info() -> Option<WebManagerInfo> { WEB_INFO.get().cloned() }
