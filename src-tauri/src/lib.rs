pub mod commands;
pub mod minecraft;
pub mod models;
pub mod network;
pub mod modpacks;
pub mod worlds;
pub mod podman;
pub mod steamos;
pub mod web_manager;

use podman::{PodmanEngine, SharedPodmanEngine};
use std::sync::Arc;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let podman_engine: SharedPodmanEngine = Arc::new(PodmanEngine::new());
    // Le tableau de bord LAN démarre indépendamment de la fenêtre Tauri.
    if let Err(error) = web_manager::start(podman_engine.clone()) { log::warn!("Web manager LAN non démarré: {}", error); }

    tauri::Builder::default()
        .manage(podman_engine)
        .plugin(
            tauri_plugin_log::Builder::default()
                .level(log::LevelFilter::Info)
                .build(),
        )
        .invoke_handler(tauri::generate_handler![
            commands::get_status,
            commands::get_system_metrics,
            commands::get_web_manager_info,
            commands::deploy_server,
            commands::set_server_loader,
            commands::detect_server_loader,
            commands::start_server,
            commands::stop_server,
            commands::restart_server,
            commands::repair_pod,
            commands::reset_modpack_environment,
            commands::send_rcon,
            commands::get_logs,
            commands::get_minecraft_versions,
            commands::get_network_info,
            commands::test_upnp,
            commands::load_config,
            commands::get_active_modpack_info,
            commands::save_config,
            commands::install_shortcuts,
            commands::open_server_folder,
            commands::search_modpacks,
            commands::save_curseforge_api_key,
            commands::has_curseforge_api_key,
            commands::import_world,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
