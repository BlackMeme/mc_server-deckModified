use crate::models::{ContainerState, PodStatus, ServerConfig};
use chrono::Local;
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use tokio::process::Command;
use tokio::sync::Mutex;

pub struct PodmanEngine {
    pub base_dir: PathBuf,
    pub data_dir: PathBuf,
    pub ssh_config_dir: PathBuf,
    pub config_file: PathBuf,
    operation_lock: Mutex<()>,
}

pub type SharedPodmanEngine = Arc<PodmanEngine>;

impl PodmanEngine {
    pub fn new() -> Self {
        let base_dir = dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("minecraft-server");

        let data_dir = base_dir.join("data");
        let ssh_config_dir = base_dir.join("ssh-config");
        let config_file = base_dir.join("mc_server_config.json");

        let _ = fs::create_dir_all(&data_dir);
        let _ = fs::create_dir_all(&ssh_config_dir);

        Self {
            base_dir,
            data_dir,
            ssh_config_dir,
            config_file,
            operation_lock: Mutex::new(()),
        }
    }

    /// Comprueba si podman está disponible en PATH
    pub async fn is_podman_available(&self) -> bool {
        // Flatpak ne voit pas directement les exécutables de l'hôte.
        // On délègue donc Podman à SteamOS via flatpak-spawn, sans privilèges root.
        let mut command = if std::env::var_os("FLATPAK_ID").is_some() {
            let mut cmd = Command::new("flatpak-spawn");
            cmd.args(["--host", "podman"]);
            cmd
        } else {
            Command::new("podman")
        };
        let output = command
            .env_remove("LD_PRELOAD")
            .arg("--version")
            .output()
            .await;
        output.map(|o| o.status.success()).unwrap_or(false)
    }

    /// Ejecuta un comando podman capturando stdout y stderr
    pub async fn run_podman(&self, args: &[&str]) -> (bool, String) {
        let mut cmd = if std::env::var_os("FLATPAK_ID").is_some() {
            let mut command = Command::new("flatpak-spawn");
            command.args(["--host", "podman"]);
            command
        } else {
            Command::new("podman")
        };
        cmd.env_remove("LD_PRELOAD");
        cmd.args(args);
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        match cmd.output().await {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                
                // Filtrar avisos inofensivos de ld.so / Steam overlay en Modo Juego (Game Mode)
                let clean_stderr = stderr
                    .lines()
                    .filter(|l| !l.contains("gameoverlayrenderer.so") && !l.contains("wrong ELF class"))
                    .collect::<Vec<_>>()
                    .join("\n")
                    .trim()
                    .to_string();

                if output.status.success() {
                    (true, if stdout.is_empty() { clean_stderr } else { stdout })
                } else {
                    let err = if !clean_stderr.is_empty() { clean_stderr } else { stdout };
                    (false, err)
                }
            }
            Err(e) => (false, format!("Error al ejecutar podman: {}", e)),
        }
    }

    /// Inspección profunda del pod y sus contenedores para detectar desincronizaciones
    pub async fn get_pod_status_detailed(&self) -> PodStatus {
        let now = Local::now().format("%H:%M:%S").to_string();

        if !self.is_podman_available().await {
            return PodStatus {
                status: "No Podman".to_string(),
                containers: HashMap::new(),
                is_healthy: false,
                desync_detected: true,
                desync_reason: Some("Podman no está instalado o no se encuentra en el PATH de SteamOS.".to_string()),
                last_checked: now,
            };
        }

        // Consultar estado de mc-pod vía JSON estructurado
        let (mut success, mut out) = self.run_podman(&["pod", "inspect", "mc-pod", "--format", "json"]).await;

        // Auto-recuperación si SteamOS suspendió procesos conmon/pause
        if !success && (out.contains("system migrate") || out.contains("no such process") || out.contains("invalid internal status")) {
            let _ = self.run_podman(&["system", "migrate"]).await;
            let (retry_ok, retry_out) = self.run_podman(&["pod", "inspect", "mc-pod", "--format", "json"]).await;
            success = retry_ok;
            out = retry_out;
        }

        if !success {
            return PodStatus {
                status: "Not Created".to_string(),
                containers: HashMap::new(),
                is_healthy: false,
                desync_detected: false,
                desync_reason: None,
                last_checked: now,
            };
        }

        let mut containers_map = HashMap::new();
        let mut desync_detected = false;
        let mut desync_reason: Option<String> = None;
        let mut pod_status_str = "Unknown".to_string();

        if let Ok(parsed) = serde_json::from_str::<Value>(&out) {
            // Podman puede devolver el objeto de inspección directamente o dentro de un array.
            let json_val = parsed.as_array().and_then(|items| items.first()).unwrap_or(&parsed);
            if let Some(status) = json_val.get("State").and_then(|s| s.as_str())
                .or_else(|| json_val.get("Status").and_then(|s| s.as_str())) {
                pod_status_str = status.to_string();
            }

            if let Some(containers) = json_val.get("Containers").and_then(|c| c.as_array()) {
                for c in containers {
                    let name = c.get("Name").and_then(|n| n.as_str())
                        .or_else(|| c.get("Names").and_then(|n| n.as_array()).and_then(|a| a.first()).and_then(|n| n.as_str()))
                        .unwrap_or("").trim_start_matches('/').to_string();
                    let state = c.get("State").and_then(|s| s.as_str())
                        .or_else(|| c.get("Status").and_then(|s| s.as_str())).unwrap_or("").to_string();
                    let id = c.get("Id").and_then(|i| i.as_str()).map(|s| s.to_string());

                    if !name.is_empty() && !name.ends_with("-infra") {
                        containers_map.insert(name.clone(), ContainerState {
                            name: name.clone(), status: state.clone(), exit_code: c.get("ExitCode").and_then(|v| v.as_i64()),
                            uptime: None, id,
                        });
                        // Un serveur arrêté volontairement est un état normal, pas une désynchronisation.
                        if name == "mc-server" && !["running", "exited", "stopped", "created"].contains(&state.to_lowercase().as_str()) {
                            desync_detected = true;
                            desync_reason = Some(format!("Le conteneur mc-server est dans un état inattendu : '{}'.", state));
                        }
                    }
                }
            }
        }

        // Ajouter le conteneur SFTP autonome : il ne fait plus partie du pod Minecraft.
        let (ssh_ok, ssh_out) = self.run_podman(&["inspect", "mc-ssh", "--format", "json"]).await;
        if ssh_ok {
            if let Ok(value) = serde_json::from_str::<Value>(&ssh_out) {
                let item = value.as_array().and_then(|a| a.first()).unwrap_or(&value);
                let name = "mc-ssh".to_string();
                let state = item.pointer("/State/Status").and_then(Value::as_str)
                    .or_else(|| item.pointer("/State/Running").and_then(Value::as_bool).map(|running| if running { "running" } else { "exited" }))
                    .unwrap_or("unknown").to_string();
                containers_map.insert(name.clone(), ContainerState {
                    name, status: state, exit_code: item.pointer("/State/ExitCode").and_then(Value::as_i64),
                    uptime: None, id: item.get("Id").and_then(Value::as_str).map(str::to_string),
                });
            }
        }

        let server_running = containers_map.get("mc-server").map(|c| c.status.eq_ignore_ascii_case("running")).unwrap_or(false);
        if pod_status_str.eq_ignore_ascii_case("degraded") && server_running && !desync_detected {
            desync_detected = true;
            desync_reason = Some("Le pod Minecraft est dégradé alors que le serveur est marqué comme actif.".to_string());
        }
        let display_status = if !server_running && containers_map.get("mc-server").is_some() && !desync_detected {
            "Stopped".to_string()
        } else { pod_status_str };
        let is_healthy = display_status.eq_ignore_ascii_case("running") && server_running && !desync_detected;

        PodStatus {
            status: display_status,
            containers: containers_map,
            is_healthy,
            desync_detected,
            desync_reason,
            last_checked: now,
        }
    }

    /// Despliega o actualiza el servidor de Minecraft de forma atómica y sincronizada
    pub async fn deploy_server(&self, mut config: ServerConfig) -> Result<String, String> {
        // Un .mrpack doit utiliser l'entrypoint normal d'itzg, jamais le script d'un ancien ZIP.
        if config.server_type.eq_ignore_ascii_case("MODRINTH") {
            config.custom_env.remove("SERVER_PACK_START_SCRIPT");
            config.custom_env.remove("SERVER_PACK_LOADER");
        }
        let _guard = self.operation_lock.lock().await;

        if !self.is_podman_available().await {
            return Err("Podman no está disponible en este sistema.".to_string());
        }

        // Ejecutar migración preventiva para sanar el estado de Podman si la consola se suspendió o reinició
        let _ = self.run_podman(&["system", "migrate"]).await;

        let data_path = self.data_dir.to_string_lossy().to_string();
        let ssh_config_path = self.ssh_config_dir.to_string_lossy().to_string();

        // 1. Recréer le pod Minecraft sans SFTP : le SFTP doit rester disponible
        // lorsque le serveur Minecraft est arrêté. Les données sont persistées dans data_dir.
        let _ = self.run_podman(&["stop", "-t", "10", "mc-ssh"]).await;
        let _ = self.run_podman(&["rm", "-f", "mc-ssh"]).await;
        let _ = self.run_podman(&["pod", "stop", "-t", "10", "mc-pod"]).await;
        let _ = self.run_podman(&["pod", "rm", "-f", "mc-pod"]).await;
        let (created, out) = self.run_podman(&[
            "pod", "create",
            "--name", "mc-pod",
            "-p", "25565:25565",
            "-p", "19132:19132/udp",
        ]).await;
        if !created {
            return Err(format!("Impossible de créer le pod Minecraft : {}", out));
        }

        // 2. Limpiar mc-server previo
        let _ = self.run_podman(&["stop", "-t", "10", "mc-server"]).await;
        let _ = self.run_podman(&["rm", "-f", "mc-server"]).await;

        // 3. Preparar variables para itzg/minecraft-server
        let online_str = if config.online_mode { "TRUE" } else { "FALSE" };
        let whitelist_str = if config.enable_whitelist { "TRUE" } else { "FALSE" };
        let memory_str = if config.memory.is_empty() { "4G" } else { &config.memory };
        let max_players_str = config.max_players.to_string();

        let mut server_args = vec![
            "create",
            "--name", "mc-server",
            "--pod", "mc-pod",
            "--restart", "unless-stopped",
            "--user", "0:0",
            "-v",
        ];
        let volume_arg = format!("{}:/data:Z", data_path);
        server_args.push(&volume_arg);

        let eula_arg = "EULA=TRUE";
        let ver_env = format!("VERSION={}", config.version);
        let mem_env = format!("MEMORY={}", memory_str);
        let normalized_type = config.server_type.trim().to_uppercase();
        let safe_type = match normalized_type.as_str() {
            "PAPER" | "PURPUR" | "SPIGOT" | "VANILLA" | "FABRIC" | "FORGE" | "NEOFORGE" | "QUILT" | "MODRINTH" | "CUSTOM" => normalized_type.as_str(),
            _ => "PAPER",
        };
        let type_env = format!("TYPE={}", safe_type);
        let online_env = format!("ONLINE_MODE={}", online_str);
        let wl_env = format!("ENABLE_WHITELIST={}", whitelist_str);
        let enf_wl_env = format!("ENFORCE_WHITELIST={}", whitelist_str);
        let motd_env = format!("MOTD={}", config.motd);
        let diff_env = format!("DIFFICULTY={}", config.difficulty);
        let maxp_env = format!("MAX_PLAYERS={}", max_players_str);
        let rcon_en_env = "ENABLE_RCON=true";
        let rcon_p_env = "RCON_PORT=25575";
        let rcon_pwd_env = "RCON_PASSWORD=deckcraft";

        server_args.extend_from_slice(&[
            "-e", eula_arg,
            "-e", &ver_env,
            "-e", &mem_env,
            "-e", &type_env,
            "-e", &online_env,
            "-e", &wl_env,
            "-e", &enf_wl_env,
            "-e", &motd_env,
            "-e", &diff_env,
            "-e", &maxp_env,
            "-e", rcon_en_env,
            "-e", rcon_p_env,
            "-e", rcon_pwd_env,
        ]);

        // Variables adicionales controladas por la configuración (por ejemplo MODRINTH_MODPACK).
        // Limitar las claves evita que valores arbitrarios se conviertan en argumentos.
        let custom_env_args: Vec<String> = config.custom_env.iter()
            .filter(|(key, value)| {
                !key.is_empty()
                    && key.len() <= 64
                    && key.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                    && !value.chars().any(|ch| ch == char::from(0))
                    && value.len() <= 4096
            })
            .map(|(key, value)| format!("{}={}", key, value))
            .collect();
        for env_arg in &custom_env_args {
            server_args.extend_from_slice(&["-e", env_arg.as_str()]);
        }

        // Crossplay Java + Bedrock (Geyser + Floodgate + SkinsRestorer)
        let plugins_arg;
        let mods_arg;
        if config.crossplay {
            let st = config.server_type.to_uppercase();
            if ["PAPER", "PURPUR", "SPIGOT"].contains(&st.as_str()) {
                plugins_arg = "PLUGINS=https://download.geysermc.org/v2/projects/geyser/versions/latest/builds/latest/downloads/spigot,https://download.geysermc.org/v2/projects/floodgate/versions/latest/builds/latest/downloads/spigot,https://github.com/SkinsRestorer/SkinsRestorer/releases/latest/download/SkinsRestorer.jar".to_string();
                server_args.extend_from_slice(&["-e", &plugins_arg]);
            } else if st == "FABRIC" {
                mods_arg = "MODS=https://download.geysermc.org/v2/projects/geyser/versions/latest/builds/latest/downloads/fabric,https://download.geysermc.org/v2/projects/floodgate/versions/latest/builds/latest/downloads/fabric".to_string();
                server_args.extend_from_slice(&["-e", &mods_arg]);
            }
        }

        let java_tag = config.custom_env.get("JAVA_IMAGE_TAG")
            .filter(|tag| ["java8", "java16", "java17", "java21"].contains(&tag.as_str()))
            .map(String::as_str)
            .unwrap_or("java21");
        let image_name = format!("docker.io/itzg/minecraft-server:{}", java_tag);

        // Les archives de serveur (ZIP) fournissent déjà leur script de lancement et leurs
        // bibliothèques. Dans ce cas, on exécute ce script dans l'image Java sélectionnée
        // au lieu de demander à itzg de réinstaller un loader par-dessus les fichiers.
        // Garder la commande possédée jusqu'à l'appel Podman : server_args contient une référence vers elle.
        let command: String;
        if let Some(script) = config.custom_env.get("SERVER_PACK_START_SCRIPT") {
            if !["startserver.sh", "run.sh", "start.sh", "ServerStart.sh", "LaunchServer.sh"].contains(&script.as_str()) {
                return Err("Script de démarrage d'archive non autorisé.".into());
            }
            server_args.extend_from_slice(&["--entrypoint", "bash"]);
            server_args.push(&image_name);
            // Les Server Packs ZIP lancent leur propre Java et contournent l'entrypoint itzg.
            // Activer RCON explicitement dans server.properties avant de lancer leur script,
            // sinon rcon-cli répond "connection refused" et les commandes web échouent.
            command = format!("cd /data && printf 'eula=true\\n' > eula.txt && touch server.properties && set_prop() {{ if grep -q \"^$1=\" server.properties; then sed -i \"s|^$1=.*|$1=$2|\" server.properties; else printf '%s=%s\\n' \"$1\" \"$2\" >> server.properties; fi; }}; set_prop enable-rcon true; set_prop rcon.port 25575; set_prop rcon.password deckcraft; exec bash './{}' nogui", script);
            server_args.extend_from_slice(&["-lc", &command]);
        } else {
            server_args.push(&image_name);
        }

        let (server_ok, server_out) = self.run_podman(&server_args).await;
        if !server_ok {
            return Err(format!("Error al iniciar mc-server: {}", server_out));
        }

        // 4. Configurar mc-playit (Túnel Playit.gg)
        let _ = self.run_podman(&["stop", "-t", "5", "mc-playit"]).await;
        let _ = self.run_podman(&["rm", "-f", "mc-playit"]).await;

        let playit_key_clean = config.playit_key.trim();
        if config.connection_mode == "playit" || !playit_key_clean.is_empty() {
            let secret_env = format!("SECRET_KEY={}", playit_key_clean);
            let playit_args = vec![
                "create",
                "--name", "mc-playit",
                "--pod", "mc-pod",
                "--restart", "unless-stopped",
                "-e", &secret_env,
                "ghcr.io/playit-cloud/playit-agent:latest",
            ];
            let _ = self.run_podman(&playit_args).await;
        }

        // 5. Configurar mc-ssh (Acceso SSH / SFTP)
        let _ = self.run_podman(&["stop", "-t", "5", "mc-ssh"]).await;
        let _ = self.run_podman(&["rm", "-f", "mc-ssh"]).await;

        if config.enable_ssh {
            let ssh_user = if config.ssh_user.is_empty() { "adminmc" } else { &config.ssh_user };
            let ssh_pass = if config.ssh_pass.is_empty() { "deckcraft123" } else { &config.ssh_pass };

            let u_env = format!("USER_NAME={}", ssh_user);
            let p_env = format!("USER_PASSWORD={}", ssh_pass);
            let sftp_home_data = self.ssh_config_dir.join("serveur-minecraft");
            let _ = fs::create_dir_all(&sftp_home_data);
            let ssh_vol_data = format!("{}:/config/serveur-minecraft:Z", data_path);
            let ssh_vol_conf = format!("{}:/config:Z", ssh_config_path);

            let ssh_args = vec![
                "run", "-d",
                "--name", "mc-ssh",
                "--restart", "unless-stopped",
                "-p", "2222:2222",
                "-e", "PUID=1000",
                "-e", "PGID=1000",
                "-e", "UMASK=002",
                "-e", "PASSWORD_ACCESS=true",
                "-e", &u_env,
                "-e", &p_env,
                "-v", &ssh_vol_data,
                "-v", &ssh_vol_conf,
                "lscr.io/linuxserver/openssh-server:latest",
            ];
            let _ = self.run_podman(&ssh_args).await;
        }

        // 6. Guardar configuración en JSON
        self.save_config(&config);

        Ok("Configuration du serveur créée. Minecraft reste arrêté ; utilise Démarrer pour lancer le serveur. SFTP reste disponible indépendamment.".to_string())
    }

    /// S'assure que SFTP est un conteneur autonome, hors du pod Minecraft.
    /// Migre automatiquement les anciennes installations où mc-ssh était encore membre du pod.
    pub async fn ensure_sftp_running(&self) -> Result<String, String> {
        let (inspected, output) = self.run_podman(&["inspect", "mc-ssh", "--format", "json"]).await;
        let mut must_recreate = !inspected;
        let mut is_running = false;
        if inspected {
            if let Ok(value) = serde_json::from_str::<Value>(&output) {
                let item = value.as_array().and_then(|a| a.first()).unwrap_or(&value);
                is_running = item.pointer("/State/Running").and_then(Value::as_bool).unwrap_or(false);
                let pod = item.get("Pod").and_then(Value::as_str).unwrap_or("");
                let pod_name = item.get("PodName").and_then(Value::as_str).unwrap_or("");
                let userns_mode = item.pointer("/HostConfig/UsernsMode").and_then(Value::as_str).unwrap_or("");
                let forced_user = item.pointer("/Config/User").and_then(Value::as_str).unwrap_or("");
                let expected_source = self.data_dir.to_string_lossy();
                let has_data_mount = item.get("Mounts").and_then(Value::as_array).map(|mounts| {
                    mounts.iter().any(|mount| {
                        mount.get("Destination").and_then(Value::as_str) == Some("/config/serveur-minecraft")
                            && mount.get("Source").and_then(Value::as_str) == Some(expected_source.as_ref())
                    })
                }).unwrap_or(false);
                must_recreate = (!pod.is_empty() && pod != "0") || !pod_name.is_empty()
                    || !has_data_mount || userns_mode.contains("keep-id") || !forced_user.is_empty();
            } else {
                must_recreate = true;
            }
        }

        let config = self.load_config();
        if !config.enable_ssh {
            return Ok("SFTP désactivé dans la configuration.".into());
        }
        if inspected && !must_recreate {
            let expected_user = if config.ssh_user.is_empty() { "adminmc" } else { config.ssh_user.as_str() };
            let expected_pass = if config.ssh_pass.is_empty() { "deckcraft123" } else { config.ssh_pass.as_str() };
            let has_credentials = serde_json::from_str::<Value>(&output).ok()
                .and_then(|v| v.as_array().and_then(|a| a.first().cloned()).or(Some(v)))
                .and_then(|v| v.pointer("/Config/Env").and_then(Value::as_array).cloned())
                .map(|env| {
                    env.iter().any(|v| v.as_str() == Some(format!("USER_NAME={}", expected_user).as_str()))
                        && env.iter().any(|v| v.as_str() == Some(format!("USER_PASSWORD={}", expected_pass).as_str()))
                        && env.iter().any(|v| v.as_str() == Some("PASSWORD_ACCESS=true"))
                }).unwrap_or(false);
            if !has_credentials { must_recreate = true; }
        }

        if must_recreate {
            let _ = self.run_podman(&["stop", "-t", "5", "mc-ssh"]).await;
            let _ = self.run_podman(&["rm", "-f", "mc-ssh"]).await;
            let user = if config.ssh_user.is_empty() { "adminmc" } else { config.ssh_user.as_str() };
            let password = if config.ssh_pass.is_empty() { "deckcraft123" } else { config.ssh_pass.as_str() };
            let user_env = format!("USER_NAME={}", user);
            let pass_env = format!("USER_PASSWORD={}", password);
            let sftp_home_data = self.ssh_config_dir.join("serveur-minecraft");
            let _ = fs::create_dir_all(&sftp_home_data);
            let data_volume = format!("{}:/config/serveur-minecraft:Z", self.data_dir.to_string_lossy());
            let config_volume = format!("{}:/config:Z", self.ssh_config_dir.to_string_lossy());
            let args = [
                "run", "-d", "--name", "mc-ssh", "--restart", "unless-stopped",
                "-p", "2222:2222",
                "-e", "PUID=1000", "-e", "PGID=1000", "-e", "UMASK=002",
                "-e", "PASSWORD_ACCESS=true", "-e", user_env.as_str(), "-e", pass_env.as_str(),
                "-v", data_volume.as_str(), "-v", config_volume.as_str(),
                "lscr.io/linuxserver/openssh-server:latest"
            ];
            let (created, detail) = self.run_podman(&args).await;
            if created { return Ok("Ancien SFTP migré hors du pod Minecraft et démarré sur le port 2222.".into()); }
            return Err(format!("Impossible de recréer le conteneur SFTP indépendant : {}", detail));
        }

        if is_running { return Ok("SFTP actif indépendamment (port 2222).".into()); }
        let (started, detail) = self.run_podman(&["start", "mc-ssh"]).await;
        if started { Ok("SFTP redémarré indépendamment (port 2222).".into()) }
        else { Err(format!("Minecraft a changé d'état, mais SFTP n'a pas pu démarrer : {}", detail)) }
    }

    /// Active RCON dans le fichier de configuration persistant avant chaque démarrage.
    /// Important pour les Server Packs ZIP qui contournent l'entrypoint de l'image itzg.
    async fn ensure_rcon_properties(&self) -> Result<(), String> {
        let properties_path = self.data_dir.join("server.properties").to_string_lossy().to_string();
        let (read_ok, current) = self.run_podman(&["unshare", "cat", "--", &properties_path]).await;
        let mut content = if read_ok { current } else if current.to_lowercase().contains("no such file") { String::new() }
            else { return Err(format!("Lecture de server.properties avant démarrage impossible : {}", current)); };
        for (key, value) in [("enable-rcon", "true"), ("rcon.port", "25575"), ("rcon.password", "deckcraft")] {
            let prefix = format!("{}=", key);
            let mut found = false;
            let mut lines = content.lines().map(str::to_string).collect::<Vec<_>>();
            for line in &mut lines {
                if line.starts_with(&prefix) { *line = format!("{}{}", prefix, value); found = true; break; }
            }
            if !found { lines.push(format!("{}{}", prefix, value)); }
            content = lines.join("\n");
        }
        content.push('\n');
        let staging = self.base_dir.join("staging");
        fs::create_dir_all(&staging).map_err(|e| format!("Création du staging RCON impossible : {}", e))?;
        let temporary = staging.join(format!("server-properties-rcon-{}.tmp", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)));
        fs::write(&temporary, content).map_err(|e| format!("Préparation de server.properties impossible : {}", e))?;
        let source = temporary.to_string_lossy().to_string();
        let (copied, detail) = self.run_podman(&["unshare", "cp", "--", &source, &properties_path]).await;
        let _ = fs::remove_file(&temporary);
        if !copied { return Err(format!("Activation de RCON impossible dans le volume serveur : {}", detail)); }
        let (chmod_ok, detail) = self.run_podman(&["unshare", "chmod", "0644", &properties_path]).await;
        if !chmod_ok { return Err(format!("Configuration des permissions RCON impossible : {}", detail)); }
        Ok(())
    }

    /// Inicia el pod existente
    pub async fn start_pod(&self) -> Result<String, String> {
        let _guard = self.operation_lock.lock().await;
        self.ensure_rcon_properties().await?;
        let (mut ok, mut out) = self.run_podman(&["pod", "start", "mc-pod"]).await;

        // Auto-heal si el proceso pause de Podman quedó huérfano tras suspensión o reinicio de SteamOS
        if !ok && (out.contains("system migrate") || out.contains("no such process") || out.contains("invalid internal status")) {
            let _ = self.run_podman(&["system", "migrate"]).await;
            let (retry_ok, retry_out) = self.run_podman(&["pod", "start", "mc-pod"]).await;
            ok = retry_ok;
            out = retry_out;
        }

        // Ancien pod : son infra publiait aussi le port SFTP 2222. Si mc-ssh
        // autonome utilise déjà ce port, Podman refuse le démarrage du pod.
        // Reconstruire les conteneurs avec les ports actuels ; data_dir (monde,
        // mods et configurations) reste monté et n'est ni supprimé ni déplacé.
        let lower_error = out.to_lowercase();
        if !ok && lower_error.contains("address already in use") && lower_error.contains("2222") {
            let config = self.load_config();
            drop(_guard);
            return self.deploy_server(config).await.map(|message| {
                format!("Ancien mappage SFTP 2222 supprimé. Pod Minecraft recréé sans toucher aux fichiers du monde. {}", message)
            });
        }

        // Si el pod no existe aún, desplegarlo automáticamente usando la configuración guardada
        if !ok && (out.contains("no such pod") || out.contains("no pod with name") || out.contains("not found")) {
            let config = self.load_config();
            drop(_guard);
            return self.deploy_server(config).await;
        }

        if ok {
            let sftp = self.ensure_sftp_running().await.unwrap_or_else(|e| format!("ATTENTION : {}", e));
            Ok(format!("Pod Minecraft démarré. {}", sftp))
        } else {
            Err(format!("Error al iniciar el pod: {}", out))
        }
    }

    /// Detiene el pod de forma limpia y segura
    pub async fn stop_pod(&self) -> Result<String, String> {
        let _guard = self.operation_lock.lock().await;
        let (mut ok, mut out) = self.run_podman(&["pod", "stop", "-t", "15", "mc-pod"]).await;

        if !ok && (out.contains("system migrate") || out.contains("no such process") || out.contains("invalid internal status")) {
            let _ = self.run_podman(&["system", "migrate"]).await;
            let (retry_ok, retry_out) = self.run_podman(&["pod", "stop", "-t", "15", "mc-pod"]).await;
            ok = retry_ok;
            out = retry_out;
        }

        if ok {
            let sftp = self.ensure_sftp_running().await.unwrap_or_else(|e| format!("ATTENTION : {}", e));
            Ok(format!("Minecraft arrêté proprement. Le gestionnaire Web reste actif. {}", sftp))
        } else {
            Err(format!("Error al detener el pod: {}", out))
        }
    }

    /// Reinicia los contenedores del pod
    pub async fn restart_pod(&self) -> Result<String, String> {
        let _guard = self.operation_lock.lock().await;
        let _ = self.run_podman(&["pod", "stop", "-t", "10", "mc-pod"]).await;
        self.ensure_rcon_properties().await?;
        let (mut ok, mut out) = self.run_podman(&["pod", "start", "mc-pod"]).await;

        if !ok && (out.contains("system migrate") || out.contains("no such process") || out.contains("invalid internal status")) {
            let _ = self.run_podman(&["system", "migrate"]).await;
            let (retry_ok, retry_out) = self.run_podman(&["pod", "start", "mc-pod"]).await;
            ok = retry_ok;
            out = retry_out;
        }

        if ok {
            let sftp = self.ensure_sftp_running().await.unwrap_or_else(|e| format!("ATTENTION : {}", e));
            Ok(format!("Pod Minecraft redémarré. {}", sftp))
        } else {
            Err(format!("Error al reiniciar el pod: {}", out))
        }
    }

    /// Motor de Reconciliación y Reparación Anti-Desincronización:
    /// Limpia contenedores bloqueados o corruptos, resetea locks y vuelve a sincronizar el pod
    pub async fn repair_and_reconcile(&self) -> Result<String, String> {
        let _guard = self.operation_lock.lock().await;

        // 0. Ejecutar migración del sistema para sanar procesos pause huérfanos y estados inconsistentes
        let _ = self.run_podman(&["system", "migrate"]).await;

        // 1. Detener forzosamente contenedores
        let _ = self.run_podman(&["stop", "-t", "5", "mc-server", "mc-playit", "mc-ssh"]).await;
        let _ = self.run_podman(&["rm", "-f", "mc-server", "mc-playit", "mc-ssh"]).await;
        let _ = self.run_podman(&["pod", "rm", "-f", "mc-pod"]).await;

        // 2. Corregir permisos de datos si podman unshare está disponible
        let data_path = self.data_dir.to_string_lossy().to_string();
        let _ = self.run_podman(&["unshare", "chown", "-R", "0:0", &data_path]).await;

        // 3. Recrear el pod con los puertos canónicos
        let (created, out) = self.run_podman(&[
            "pod", "create",
            "--name", "mc-pod",
            "-p", "25565:25565",
            "-p", "19132:19132/udp",
        ]).await;

        if !created {
            return Err(format!("Fallo al recrear el pod limpio: {}", out));
        }

        // 4. Si existe configuración guardada previa, re-desplegar de forma limpia
        let config = self.load_config();
        drop(_guard); // Soltar lock temporalmente para llamar a deploy_server
        self.deploy_server(config).await
    }

    /// Ejecuta un comando en la consola RCON del servidor de Minecraft
    pub async fn send_rcon(&self, command: &str) -> Result<String, String> {
        let clean_cmd = command.trim();
        if clean_cmd.is_empty() {
            return Ok(String::new());
        }

        let status = self.get_pod_status_detailed().await;
        let server_state = status.containers.get("mc-server").map(|c| c.status.as_str()).unwrap_or("absent");
        if !server_state.eq_ignore_ascii_case("running") {
            return Err(format!("Le serveur Minecraft n'est pas démarré (état : {}). Les commandes RCON sont disponibles uniquement lorsque Minecraft fonctionne.", server_state));
        }

        let (ok, out) = self.run_podman(&["exec", "mc-server", "rcon-cli", clean_cmd]).await;
        if ok {
            Ok(out)
        } else if out.contains("connection refused") || out.contains("Connection refused") {
            Err("Le conteneur Minecraft fonctionne, mais son port RCON 25575 refuse la connexion. Le prochain démarrage configure automatiquement enable-rcon=true, rcon.port=25575 et le mot de passe RCON du gestionnaire. Arrête puis redémarre le serveur pour appliquer cette correction.".into())
        } else {
            Err(format!("Échec de la commande RCON : {}", out))
        }
    }

    /// Obtiene las últimas líneas de logs de mc-server
    pub async fn get_server_logs(&self, tail_lines: usize) -> Result<String, String> {
        let tail_str = tail_lines.to_string();
        let (ok, out) = self.run_podman(&["logs", "--tail", &tail_str, "mc-server"]).await;
        if ok {
            // Les ouvertures/fermetures RCON de rcon-cli sont du bruit technique
            // généré par le polling du tableau de bord, pas des événements utiles.
            let filtered = out.lines()
                .filter(|line| {
                    let is_rcon_lifecycle = line.contains("[RCON Listener #")
                        || (line.contains("[RCON Client ") && (line.contains(" started") || line.contains(" shutting down")));
                    !is_rcon_lifecycle
                })
                .collect::<Vec<_>>()
                .join("\n");
            Ok(filtered)
        } else {
            Err(out)
        }
    }

    /// Guarda la configuración en disco
    pub fn save_config(&self, config: &ServerConfig) {
        if let Ok(json) = serde_json::to_string_pretty(config) {
            let _ = fs::write(&self.config_file, json);
        }
    }

    /// Carga la configuración guardada o retorna los valores por defecto
    pub fn load_config(&self) -> ServerConfig {
        if let Ok(content) = fs::read_to_string(&self.config_file) {
            if let Ok(cfg) = serde_json::from_str::<ServerConfig>(&content) {
                return cfg;
            }
        }
        ServerConfig::default()
    }
}
