use chrono::Local;
use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};
use zip::ZipArchive;

const MAX_WORLD_ARCHIVE_BYTES: u64 = 20 * 1024 * 1024 * 1024;

pub fn validate_world_name(name: &str) -> Result<(), String> {
    let n = name.trim();
    if n.is_empty() || n.len() > 48 || n == "." || n == ".."
        || !n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return Err("Nom de monde invalide. Utilise uniquement lettres, chiffres, _ et - (48 caractères max).".into());
    }
    Ok(())
}

fn find_level_dat(root: &Path) -> Result<PathBuf, String> {
    let direct = root.join("level.dat");
    if direct.is_file() {
        return Ok(root.to_path_buf());
    }
    let mut candidates = Vec::new();
    let entries = fs::read_dir(root).map_err(|e| format!("Lecture de l'archive extraite impossible: {e}"))?;
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.is_dir() && path.join("level.dat").is_file() {
            candidates.push(path);
        }
    }
    if candidates.len() == 1 {
        Ok(candidates.remove(0))
    } else {
        Err("Archive invalide : impossible d'identifier un dossier de monde contenant level.dat.".into())
    }
}

pub fn extract_world_zip_to(archive_path: &Path, destination: &Path) -> Result<PathBuf, String> {
    let file = File::open(archive_path).map_err(|e| format!("Ouverture du ZIP impossible: {e}"))?;
    let mut archive = ZipArchive::new(file).map_err(|e| format!("Archive ZIP invalide: {e}"))?;
    let mut total = 0u64;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
        if entry.is_dir() { continue; }
        if entry.is_symlink() {
            return Err("L'archive contient un lien symbolique, extraction refusée.".into());
        }
        let relative = entry.enclosed_name().ok_or("Chemin dangereux détecté dans le ZIP.")?.to_path_buf();
        if relative.components().any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_))) {
            return Err("Chemin dangereux détecté dans le ZIP.".into());
        }
        total = total.saturating_add(entry.size());
        if total > MAX_WORLD_ARCHIVE_BYTES {
            return Err("Archive trop volumineuse (limite 20 Gio).".into());
        }
        let output = destination.join(relative);
        if let Some(parent) = output.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut out = File::create(&output).map_err(|e| e.to_string())?;
        io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
    }
    find_level_dat(destination)
}

pub fn import_world_zip(data_dir: &Path, archive_path: &Path, world_name: &str) -> Result<String, String> {
    validate_world_name(world_name)?;
    if !archive_path.is_file() || archive_path.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("zip")) != Some(true) {
        return Err("Sélectionne une archive .zip contenant un monde Minecraft.".into());
    }
    fs::create_dir_all(data_dir).map_err(|e| format!("Dossier serveur inaccessible: {e}"))?;
    let stamp = Local::now().format("%Y%m%d-%H%M%S").to_string();
    let staging = data_dir.join(format!(".world-import-{stamp}"));
    if staging.exists() { fs::remove_dir_all(&staging).map_err(|e| e.to_string())?; }
    fs::create_dir_all(&staging).map_err(|e| e.to_string())?;

    let extracted_world = match extract_world_zip_to(archive_path, &staging) {
        Ok(p) => p,
        Err(e) => { let _ = fs::remove_dir_all(&staging); return Err(e); }
    };

    let target = data_dir.join(world_name);
    let backup = data_dir.join(format!("{world_name}.backup-{stamp}"));
    if target.exists() {
        fs::rename(&target, &backup).map_err(|e| format!("Impossible de sauvegarder le monde existant: {e}"))?;
    }
    let move_result = fs::rename(&extracted_world, &target);
    if let Err(e) = move_result {
        if backup.exists() { let _ = fs::rename(&backup, &target); }
        let _ = fs::remove_dir_all(&staging);
        return Err(format!("Installation du monde impossible: {e}"));
    }
    let _ = fs::remove_dir_all(&staging);

    // Keep the imported world's name selected by the Minecraft server.
    let properties = data_dir.join("server.properties");
    let mut lines = fs::read_to_string(&properties).unwrap_or_default()
        .lines()
        .filter(|line| !line.trim_start().starts_with("level-name="))
        .map(str::to_string)
        .collect::<Vec<_>>();
    lines.push(format!("level-name={world_name}"));
    fs::write(&properties, lines.join("\n") + "\n")
        .map_err(|e| format!("Monde importé, mais server.properties n'a pas pu être mis à jour: {e}"))?;

    Ok(if backup.exists() {
        format!("Monde '{world_name}' importé. Ancien monde sauvegardé sous '{}'.", backup.file_name().unwrap_or_default().to_string_lossy())
    } else {
        format!("Monde '{world_name}' importé avec succès.")
    })
}
