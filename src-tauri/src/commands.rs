use crate::minecraft::fetch_minecraft_versions;
use crate::models::{MinecraftVersionsResponse, PodStatus, ServerConfig, SystemNetworkInfo};
use crate::network::{get_system_network_info, try_upnp_forwarding};
use crate::modpacks::{has_curseforge_api_key as key_exists, save_curseforge_api_key as store_key, search_modpacks as search_packs};
use serde_json::Value;
use crate::podman::SharedPodmanEngine;
use crate::steamos::SteamOSHelper;
use crate::web_manager::WebManagerInfo;
use tauri::State;

#[tauri::command]
pub fn get_web_manager_info() -> Option<WebManagerInfo> { crate::web_manager::info() }

#[tauri::command]
pub async fn get_status(state: State<'_, SharedPodmanEngine>) -> Result<PodStatus, String> {
    Ok(state.get_pod_status_detailed().await)
}

#[tauri::command]
pub async fn get_system_metrics(state: State<'_, SharedPodmanEngine>) -> Result<Value, String> {
    Ok(crate::web_manager::system_metrics(state.inner()).await)
}

#[tauri::command]
pub async fn deploy_server(
    config: ServerConfig,
    state: State<'_, SharedPodmanEngine>,
) -> Result<String, String> {
    state.deploy_server(config).await
}

#[tauri::command]
pub fn detect_server_loader(state: State<'_, SharedPodmanEngine>) -> Value {
    crate::web_manager::detect_active_loader(state.inner())
}

#[tauri::command]
pub async fn set_server_loader(loader: String, state: State<'_, SharedPodmanEngine>) -> Result<String, String> {
    let loader = loader.trim().to_uppercase();
    if !["PAPER", "PURPUR", "SPIGOT", "VANILLA", "FABRIC", "FORGE", "NEOFORGE", "QUILT"].contains(&loader.as_str()) {
        return Err("Loader invalide.".into());
    }
    let mut config = state.load_config();
    config.server_type = loader;
    for key in ["MODRINTH_MODPACK", "MODRINTH_LOADER", "SERVER_PACK_START_SCRIPT", "SERVER_PACK_LOADER",
        "NEOFORGE_VERSION", "FORGE_VERSION", "FABRIC_LOADER_VERSION", "QUILT_LOADER_VERSION"] {
        config.custom_env.remove(key);
    }
    config.custom_env.remove("JAVA_IMAGE_TAG");
    state.deploy_server(config).await
}

#[tauri::command]
pub async fn start_server(state: State<'_, SharedPodmanEngine>) -> Result<String, String> {
    state.start_pod().await
}

#[tauri::command]
pub async fn stop_server(state: State<'_, SharedPodmanEngine>) -> Result<String, String> {
    state.stop_pod().await
}

#[tauri::command]
pub async fn restart_server(state: State<'_, SharedPodmanEngine>) -> Result<String, String> {
    state.restart_pod().await
}

#[tauri::command]
pub async fn repair_pod(state: State<'_, SharedPodmanEngine>) -> Result<String, String> {
    state.repair_and_reconcile().await
}

#[tauri::command]
pub async fn reset_modpack_environment(state: State<'_, SharedPodmanEngine>) -> Result<String, String> {
    let result = crate::web_manager::reset_modpack_environment(state.inner()).await?;
    Ok(result.get("message").and_then(Value::as_str).unwrap_or("Environnement réinitialisé.").to_string())
}

#[tauri::command]
pub async fn send_rcon(
    command: String,
    state: State<'_, SharedPodmanEngine>,
) -> Result<String, String> {
    state.send_rcon(&command).await
}

#[tauri::command]
pub async fn get_logs(
    tail: usize,
    state: State<'_, SharedPodmanEngine>,
) -> Result<String, String> {
    state.get_server_logs(tail).await
}

#[tauri::command]
pub async fn get_minecraft_versions() -> Result<MinecraftVersionsResponse, String> {
    Ok(fetch_minecraft_versions().await)
}

#[tauri::command]
pub async fn get_network_info() -> Result<SystemNetworkInfo, String> {
    Ok(get_system_network_info().await)
}

#[tauri::command]
pub async fn test_upnp() -> Result<(bool, String), String> {
    Ok(try_upnp_forwarding().await)
}

#[tauri::command]
pub fn load_config(state: State<'_, SharedPodmanEngine>) -> Result<ServerConfig, String> {
    Ok(state.load_config())
}

#[tauri::command]
pub fn get_active_modpack_info(state: State<'_, SharedPodmanEngine>) -> Result<Option<Value>, String> {
    Ok(crate::web_manager::active_modpack_info(state.inner()))
}

#[tauri::command]
pub fn save_config(
    config: ServerConfig,
    state: State<'_, SharedPodmanEngine>,
) -> Result<(), String> {
    state.save_config(&config);
    Ok(())
}


/// Ouvre le dossier de données du serveur dans le gestionnaire de fichiers de SteamOS.
#[tauri::command]
pub fn open_server_folder(state: State<'_, SharedPodmanEngine>) -> Result<String, String> {
    let folder = &state.data_dir;
    if !folder.is_dir() {
        std::fs::create_dir_all(folder)
            .map_err(|e| format!("Impossible de créer le dossier serveur {}: {}", folder.display(), e))?;
    }

    let mut command = if std::env::var_os("FLATPAK_ID").is_some() {
        let mut cmd = std::process::Command::new("flatpak-spawn");
        cmd.args(["--host", "xdg-open"]);
        cmd
    } else {
        std::process::Command::new("xdg-open")
    };

    command.arg(folder)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("Impossible d'ouvrir le gestionnaire de fichiers: {}", e))?;

    Ok(folder.to_string_lossy().to_string())
}

#[tauri::command]
pub fn install_shortcuts() -> Result<String, String> {
    SteamOSHelper::install_desktop_shortcuts(None)
}

#[tauri::command]
pub async fn search_modpacks(
    provider: String,
    query: String,
    game_version: Option<String>,
    loader: Option<String>,
) -> Result<Value, String> {
    search_packs(&provider, &query, game_version, loader).await
}

#[tauri::command]
pub fn save_curseforge_api_key(key: String) -> Result<(), String> {
    store_key(&key)
}

#[tauri::command]
pub fn has_curseforge_api_key() -> bool {
    key_exists()
}

#[tauri::command]
pub async fn import_world(
    archive_path: String,
    world_name: String,
    state: State<'_, SharedPodmanEngine>,
) -> Result<String, String> {
    let status = state.get_pod_status_detailed().await;
    if status.status.eq_ignore_ascii_case("running") || status.status.eq_ignore_ascii_case("degraded") {
        state.stop_pod().await?;
    }
    let archive = std::path::PathBuf::from(archive_path);
    crate::worlds::import_world_zip(&state.data_dir, &archive, &world_name)
}
