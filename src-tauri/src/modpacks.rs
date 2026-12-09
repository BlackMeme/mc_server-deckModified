use reqwest::Client;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

fn api_key_path() -> Result<PathBuf, String> {
    let root = dirs::config_dir().ok_or("Impossible de trouver le dossier de configuration utilisateur")?;
    let dir = root.join("mc-server-deck");
    fs::create_dir_all(&dir).map_err(|e| format!("Création du dossier de configuration impossible: {e}"))?;
    Ok(dir.join("curseforge_api_key"))
}

pub fn save_curseforge_api_key(key: &str) -> Result<(), String> {
    let key = key.trim();
    if key.is_empty() {
        return Err("La clé API ne peut pas être vide.".into());
    }
    let path = api_key_path()?;
    fs::write(&path, key).map_err(|e| format!("Impossible d'enregistrer la clé API: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("Impossible de protéger la clé API: {e}"))?;
    }
    Ok(())
}

pub fn has_curseforge_api_key() -> bool {
    api_key_path().ok().and_then(|p| fs::read_to_string(p).ok())
        .map(|s| !s.trim().is_empty()).unwrap_or(false)
}

fn read_curseforge_api_key() -> Result<String, String> {
    let path = api_key_path()?;
    let key = fs::read_to_string(path).map_err(|_| "Aucune clé CurseForge enregistrée. Ajoute-la dans Paramètres > Sources de modpacks.".to_string())?;
    if key.trim().is_empty() {
        return Err("La clé CurseForge enregistrée est vide.".into());
    }
    Ok(key.trim().to_string())
}

pub async fn search_modpacks(provider: &str, query: &str, game_version: Option<String>, loader: Option<String>) -> Result<Value, String> {
    let client = Client::builder()
        .user_agent("MC-Server-Deck/1.0 (SteamOS Minecraft server manager)")
        .build().map_err(|e| e.to_string())?;
    match provider {
        "modrinth" => {
            let facets = json!([["project_type:modpack"]]).to_string();
            let mut request = client.get("https://api.modrinth.com/v2/search")
                .query(&[("query", query), ("facets", facets.as_str()), ("limit", "20")]);
            if let Some(version) = game_version.as_deref().filter(|s| !s.is_empty()) {
                request = request.query(&[("versions", json!([version]).to_string())]);
            }
            if let Some(loader) = loader.as_deref().filter(|s| !s.is_empty() && *s != "any") {
                request = request.query(&[("categories", json!([loader]).to_string())]);
            }
            let response = request.send().await.map_err(|e| format!("Erreur Modrinth: {e}"))?;
            let status = response.status();
            if !status.is_success() {
                return Err(format!("Modrinth a répondu avec le statut {status}"));
            }
            response.json::<Value>().await.map_err(|e| format!("Réponse Modrinth invalide: {e}"))
        }
        "curseforge" => {
            let key = read_curseforge_api_key()?;
            let mut request = client.get("https://api.curseforge.com/v1/mods/search")
                .header("x-api-key", key)
                .query(&[("gameId", "432"), ("classId", "4471"), ("pageSize", "20"), ("searchFilter", query)]);
            if let Some(version) = game_version.as_deref().filter(|s| !s.is_empty()) {
                request = request.query(&[("gameVersion", version)]);
            }
            let response = request.send().await.map_err(|e| format!("Erreur CurseForge: {e}"))?;
            let status = response.status();
            if !status.is_success() {
                return Err(format!("CurseForge a répondu avec le statut {status}. Vérifie ta clé API et ses autorisations."));
            }
            response.json::<Value>().await.map_err(|e| format!("Réponse CurseForge invalide: {e}"))
        }
        _ => Err("Source inconnue. Utilise modrinth ou curseforge.".into())
    }
}
