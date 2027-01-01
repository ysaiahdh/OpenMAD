//! Application System Tray (barre des tâches) pour claviers MAD68.
//!
//! Ce module implémente l'icône dans la zone de notification Windows :
//! - Surveillance et bascule automatique de profils via `Switcher`.
//! - Menu contextuel interactif (sélection manuelle, bascule auto, key bindings).
//! - Lancement du configurateur web / HUD local.
//! - Options système : "Démarrer avec Windows", "Vérifier les mises à jour".
//! - Icône dynamique avec pastille d'état (vert = actif, orange = pause, rouge = erreur).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use image::{ImageBuffer, Rgba};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder};

use crate::hud::{Sampler, DEFAULT_INTERVAL, DEFAULT_PORT};
use crate::paths::{assets_dir, data_dir, seed_user_data};
use crate::settings::{get_start_at_login, set_start_at_login, AppSettings};
use crate::switcher::{
    ForegroundApp, SwitchEvent, Switcher, SwitcherConfig, WindowsForegroundDetector,
};
#[cfg(not(windows))]
use crate::switcher::MockForegroundDetector;
use crate::updater::{
    check_for_update, frozen_install_supported, ReleaseAsset, Updater, UpdaterState,
};

/// Arguments CLI pour la commande `tray`.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct TrayArgs {
    /// Mode simulation (dry-run) : observe et journalise sans écrire sur le matériel.
    #[arg(long)]
    pub dry_run: bool,
}

/// Point d'entrée principal pour la commande `tray`.
pub fn run(args: &TrayArgs) -> anyhow::Result<i32> {
    let mut app = TrayApp::new(args.dry_run)?;
    app.run()
}

/// Jobs envoyés au thread du switcher, seul propriétaire du `Switcher`.
///
/// En Rust le tray et le thread du switcher possèdent chacun leur copie de
/// `SwitcherConfig` (alors qu'en Python le `Switcher` mutate la config en
/// place) : ces jobs sont le canal de propagation des changements.
enum SwitcherJob {
    /// Application forcée d'un profil (sélection manuelle), miroir de
    /// `_make_apply` de Python.
    ApplyProfile(String),
    /// Rechargement automatique (mtime) : recopie la config sauf `enabled`,
    /// qui reste la switch du tray.
    ReloadRules(SwitcherConfig),
    /// Rechargement manuel (« Recharger la configuration ») : tout compris,
    /// `enabled` inclus (miroir de `_reload_config` de Python).
    ReloadFull(SwitcherConfig),
    /// Bascule auto-switch depuis le menu : propage `enabled` au switcher.
    SetAutoSwitch(bool),
}

/// Handle du serveur HUD lancé **dans le processus** du tray.
///
/// Miroir de `_httpd`/`_sampler` de Python : le configurateur est servi par
/// ce processus plutôt que par un second (évite la création d'un processus,
/// les imports et la réouverture du device avant le bind du port).
struct HudServer {
    sampler: Arc<Sampler>,
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

/// Information de mise à jour disponible : source de l'entrée de menu
/// dynamique « Mise à jour vers vX… ».
#[derive(Clone)]
struct UpdateInfo {
    latest: String,
    asset: ReleaseAsset,
}

pub struct TrayApp {
    pub dry_run: bool,
    config_path: PathBuf,
    profile_dir: PathBuf,
    log_path: PathBuf,
    config: SwitcherConfig,
    state: Arc<Mutex<String>>, // "active", "paused", "error"
    last_note: Arc<Mutex<String>>,
    active_profile: Arc<Mutex<Option<String>>>,
    current_app: Arc<Mutex<Option<ForegroundApp>>>,
    stop: Arc<AtomicBool>,
    // --- Lot 1 : HUD in-process, mises à jour, rechargement auto ---
    /// Serveur HUD démarré par ce tray (None = un serveur externe éventuel
    /// appartient à l'utilisateur, on ne le détruit pas — miroir du `_quit`
    /// de Python).
    hud: Arc<Mutex<Option<HudServer>>>,
    /// Machine à états de mise à jour (lot 3), partagée avec les threads.
    updater: Arc<Updater>,
    /// Dernière mise à jour détectée (alimente l'entrée de menu dynamique).
    update_info: Arc<Mutex<Option<UpdateInfo>>>,
    /// mtime de `switcher.json` au dernier reload : détecte les écritures
    /// externes (HUD) sans re-parser le fichier à chaque tour de boucle.
    cfg_mtime: Option<SystemTime>,
    /// Parité stricte avec `manual_override` de Python (`tools/tray.py:158,485`) :
    /// défini à la sélection manuelle d'un profil, **jamais lu** dans les deux
    /// codebases (vestigial). La pause + application forcée qui l'accompagnent
    /// sont bien implémentées ; une sémantique « override collant » serait une
    /// décision de design à prendre dans un lot ultérieur.
    #[allow(dead_code)]
    manual_override: Option<String>,
}

impl TrayApp {
    pub fn new(dry_run: bool) -> anyhow::Result<Self> {
        let p_dir = seed_user_data()?;
        // Gain LED calibré lors d'une session précédente (même fichier que le
        // HUD : tray et HUD partagent le processus et le gain).
        crate::hud::load_persisted_gain(&p_dir);
        let d_dir = data_dir();
        let cfg_path = d_dir.join("switcher.json");
        let log_p = d_dir.join("switcher.log");

        // Chargement ou création de switcher.json
        let config = if cfg_path.exists() {
            SwitcherConfig::load(&cfg_path).unwrap_or_default()
        } else {
            let default_cfg = SwitcherConfig::default();
            let _ = default_cfg.save(&cfg_path);
            default_cfg
        };

        // Chargement des cartes déverrouillées
        let unlocked_path = d_dir.join("unlocked_boards.json");
        let _ = crate::devices::load_unlocked(&unlocked_path);

        let initial_state = if config.enabled { "active" } else { "paused" };

        // Référence mtime initiale : évite un faux « rechargement » au premier
        // tour de boucle juste après la création du fichier de config.
        let cfg_mtime = fs::metadata(&cfg_path)
            .ok()
            .and_then(|m| m.modified().ok());

        Ok(Self {
            dry_run,
            config_path: cfg_path,
            profile_dir: p_dir,
            log_path: log_p,
            config,
            state: Arc::new(Mutex::new(initial_state.to_string())),
            last_note: Arc::new(Mutex::new(String::new())),
            active_profile: Arc::new(Mutex::new(None)),
            current_app: Arc::new(Mutex::new(None)),
            stop: Arc::new(AtomicBool::new(false)),
            hud: Arc::new(Mutex::new(None)),
            updater: Arc::new(Updater::new()),
            update_info: Arc::new(Mutex::new(None)),
            cfg_mtime,
            manual_override: None,
        })
    }

    /// Charge ou génère l'icône de la barre des tâches avec la pastille d'état.
    pub fn create_icon(&self, state: &str) -> Icon {
        let ico_path = assets_dir().join("icon.ico");
        let png_path = assets_dir().join("icon.png");

        let mut img: ImageBuffer<Rgba<u8>, Vec<u8>> = if ico_path.exists() {
            image::open(&ico_path)
                .map(|i| i.to_rgba8())
                .unwrap_or_else(|_| Self::fallback_icon())
        } else if png_path.exists() {
            image::open(&png_path)
                .map(|i| i.to_rgba8())
                .unwrap_or_else(|_| Self::fallback_icon())
        } else {
            // Fallback embarqué compilé en dur dans le binaire
            let embedded = include_bytes!("../assets/icon.ico");
            image::load_from_memory(embedded)
                .map(|i| i.to_rgba8())
                .unwrap_or_else(|_| Self::fallback_icon())
        };

        // Redimensionner à 64x64 si nécessaire
        if img.width() != 64 || img.height() != 64 {
            img = image::imageops::resize(&img, 64, 64, image::imageops::FilterType::Lanczos3);
        }

        // Dessiner la pastille de notification dans le coin inférieur droit si état non "active"
        if state != "active" {
            let dot_color = match state {
                "paused" => Rgba([245, 152, 32, 255]), // Orange ambré
                "error" => Rgba([220, 53, 69, 255]),   // Rouge erreur
                _ => Rgba([120, 120, 120, 255]),
            };

            // Dessin d'un cercle plein de rayon 6 pixels à (54, 54)
            let cx = 54;
            let cy = 54;
            let radius = 6;
            for x in (cx - radius - 1)..=(cx + radius + 1) {
                for y in (cy - radius - 1)..=(cy + radius + 1) {
                    let dist_sq = (x - cx) * (x - cx) + (y - cy) * (y - cy);
                    if dist_sq <= radius * radius {
                        if x < 64 && y < 64 {
                            img.put_pixel(x as u32, y as u32, dot_color);
                        }
                    } else if dist_sq <= (radius + 1) * (radius + 1) {
                        if x < 64 && y < 64 {
                            img.put_pixel(x as u32, y as u32, Rgba([0, 0, 0, 200]));
                        }
                    }
                }
            }
        }

        let width = img.width();
        let height = img.height();
        Icon::from_rgba(img.into_raw(), width, height).unwrap_or_else(|_| {
            let blank = vec![0u8; 64 * 64 * 4];
            Icon::from_rgba(blank, 64, 64).expect("blank icon")
        })
    }

    fn fallback_icon() -> ImageBuffer<Rgba<u8>, Vec<u8>> {
        let mut buf = ImageBuffer::new(64, 64);
        for pixel in buf.pixels_mut() {
            *pixel = Rgba([56, 142, 60, 255]); // Vert par défaut
        }
        buf
    }

    /// Exécute l'application de barre des tâches avec sa boucle d'événements.
    pub fn run(&mut self) -> anyhow::Result<i32> {
        let initial_state = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let icon = self.create_icon(&initial_state);

        let tray_icon = TrayIconBuilder::new()
            .with_icon(icon)
            .with_tooltip("OpenMAD — Initialisation...")
            .build()?;

        // Démarrage du thread de surveillance Switcher
        #[cfg(windows)]
        let detector = Box::new(WindowsForegroundDetector);
        #[cfg(not(windows))]
        let detector = Box::new(MockForegroundDetector::new());

        let mut switcher = Switcher::new(
            self.config.clone(),
            self.profile_dir.clone(),
            detector,
            self.dry_run,
        );

        let state_arc = self.state.clone();
        let last_note_arc = self.last_note.clone();
        let active_prof_arc = self.active_profile.clone();
        let current_app_arc = self.current_app.clone();
        let log_path_clone = self.log_path.clone();

        switcher.on_event = Some(Box::new(move |event: &SwitchEvent| {
            if event.note.contains("failed")
                || event.note.contains("not found")
                || event.note.contains("unreadable")
            {
                if let Ok(mut s) = state_arc.lock() {
                    *s = "error".to_string();
                }
            }
            if let Ok(mut ln) = last_note_arc.lock() {
                *ln = event.note.clone();
            }
            if let Ok(mut ap) = active_prof_arc.lock() {
                *ap = Some(event.profile.clone());
            }
            if let Ok(mut ca) = current_app_arc.lock() {
                *ca = event.app.clone();
            }

            // Écriture du journal
            if event.writes > 0 || !event.note.is_empty() {
                let app_str = event.app.as_ref().map_or("-", |a| a.exe.as_str());
                let line = format!(
                    "{}  app={:<24} profile={:<12} writes={:<4} {}\n",
                    chrono_timestamp(),
                    app_str,
                    event.profile,
                    event.writes,
                    event.note
                );
                let _ = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&log_path_clone)
                    .and_then(|mut f| f.write_all(line.as_bytes()));
            }
        }));

        // Le thread du switcher pilote lui-même `poll_once` (au lieu de
        // `Switcher::run`) pour entrelacer les jobs manuels — le `_loop` de
        // Python fait exactement la même chose dans la boucle du tray.
        let stop_switcher = switcher.stop.clone();
        let (job_tx, job_rx) = mpsc::channel::<SwitcherJob>();
        // Clone du drapeau d'arrêt : l'original reste accessible dans la
        // boucle principale (exit) pendant que le thread tourne.
        let stop_for_thread = stop_switcher.clone();
        let switcher_handle = std::thread::spawn(move || {
            run_switcher_loop(switcher, stop_for_thread, job_rx);
        });

        // Vérification de mise à jour différée au démarrage (miroir de
        // `_check_for_update` de Python : 8 s, silencieuse sauf s'il y a
        // quelque chose à dire — l'entrée de menu dynamique suffit).
        self.spawn_startup_update_check();

        // Menu ids mapping
        let id_auto_switch = "toggle_auto_switch";
        let id_open_hud = "open_hud";
        let id_open_profiles = "open_profiles";
        let id_start_login = "start_at_login";
        let id_check_updates = "check_updates";
        let id_reread_cfg = "reread_config";
        let id_update_install = "update_install";
        let id_apply_keymap = "apply_keymap";
        let id_quit = "quit";

        let mut last_menu_build = Instant::now() - Duration::from_secs(10);
        let mut last_icon_state = String::new();
        let mut last_up_state = self.updater.state();

        // Boucle principale d'événements
        while !self.stop.load(Ordering::SeqCst) {
            // Re-génération périodique du menu et du tooltip
            let current_state = self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let active_p = self
                .active_profile
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .unwrap_or_else(|| "aucun".to_string());
            let current_a = self
                .current_app
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let note = self
                .last_note
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();

            // Rechargement automatique de switcher.json si le fichier a changé
            // sur disque (écriture externe, ex. HUD) — miroir de `_reload_if_changed`.
            self.reload_config_if_changed(&job_tx);

            // Suivi de la progression de l'Updater : note vivante pendant le
            // téléchargement + notifications aux transitions d'état.
            self.track_updater_progress(&mut last_up_state);

            if last_menu_build.elapsed() > Duration::from_millis(1500) {
                last_menu_build = Instant::now();

                // Mise à jour de l'icône si l'état a changé
                if current_state != last_icon_state {
                    last_icon_state = current_state.clone();
                    let _ = tray_icon.set_icon(Some(self.create_icon(&current_state)));
                }

                // Tooltip
                let mut tooltip = format!("OpenMAD — {active_p}");
                if self.dry_run {
                    tooltip.push_str(" (simulation)");
                }
                if let Some(ref a) = current_a {
                    if !a.exe.is_empty() {
                        tooltip.push_str(&format!("\nApp: {}", a.exe));
                    }
                }
                if !self.config.enabled {
                    tooltip.push_str("\nAuto-switch en pause");
                }
                if !note.is_empty() {
                    tooltip.push_str(&format!("\n{note}"));
                }
                let _ = tray_icon.set_tooltip(Some(tooltip));

                // Construction dynamique du menu
                let menu = Menu::new();
                let _ = menu.append(&MenuItem::new(format!("Actif : {active_p}"), false, None));
                if let Some(ref a) = current_a {
                    if !a.exe.is_empty() {
                        let _ = menu.append(&MenuItem::new(format!("Premier plan : {}", a.exe), false, None));
                    }
                }
                let _ = menu.append(&PredefinedMenuItem::separator());

                let auto_item = CheckMenuItem::with_id(
                    id_auto_switch,
                    "Bascule automatique (Auto-switch)",
                    true,
                    self.config.enabled,
                    None,
                );
                let _ = menu.append(&auto_item);
                let _ = menu.append(&PredefinedMenuItem::separator());

                // Liste des profils
                let profiles = self.list_profiles();
                for p in &profiles {
                    let checked = p == &active_p;
                    let prof_item = CheckMenuItem::with_id(
                        format!("apply_profile_{p}"),
                        format!("Appliquer '{p}'"),
                        true,
                        checked,
                        None,
                    );
                    let _ = menu.append(&prof_item);
                }

                // « Appliquer les touches » : proposé uniquement si le profil
                // actif porte réellement des key bindings (contrôle en
                // lecture-seule du fichier JSON, sans round-trip matériel —
                // miroir de `_active_profile_has_keymap` de Python). Changer de
                // profil n'écrit jamais les key bindings : c'est le seul
                // réglage qui consume la mémoire permanente du clavier.
                if active_p != "aucun" && profile_has_keymap(&self.profile_dir, &active_p) {
                    let _ = menu.append(&PredefinedMenuItem::separator());
                    let _ = menu.append(&MenuItem::with_id(
                        id_apply_keymap,
                        format!("Appliquer les touches de « {active_p} »"),
                        true,
                        None,
                    ));
                }

                let _ = menu.append(&PredefinedMenuItem::separator());

                // Entrée de mise à jour dynamique (lot 1) : présente seulement
                // s'il y a réellement plus récent, libellé piloté par la
                // machine à états `Updater`. Contrairement à Python (qui ouvre
                // le HUD, siège du téléchargement/installation), le clic est
                // branché directement sur l'`Updater` du tray ; le HUD expose
                // désormais les mêmes `/api/update/*` et, en mode in-process,
                // pilote la même instance (singleton `UPDATER` côté Python).
                if let Some(info) = self
                    .update_info
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                {
                    let (label, enabled) = match self.updater.state() {
                        UpdaterState::Downloading => {
                            let snap = self.updater.snapshot();
                            (
                                format!("Téléchargement de la mise à jour… {} %", snap.percent),
                                false,
                            )
                        }
                        UpdaterState::Installing => ("Installation en cours…".to_string(), false),
                        UpdaterState::Ready => {
                            (format!("Installer la mise à jour {}…", info.latest), true)
                        }
                        UpdaterState::Error => ("Mise à jour échouée — réessayer".to_string(), true),
                        _ => (format!("Mise à jour vers {}…", info.latest), true),
                    };
                    let _ = menu.append(&MenuItem::with_id(id_update_install, label, enabled, None));
                }

                let _ = menu.append(&MenuItem::with_id(id_open_hud, "Ouvrir le HUD / Télémétrie", true, None));
                let _ = menu.append(&MenuItem::with_id(id_open_profiles, "Dossier des profils", true, None));

                let login_enabled = get_start_at_login();
                let _ = menu.append(&CheckMenuItem::with_id(
                    id_start_login,
                    "Démarrer avec Windows",
                    true,
                    login_enabled,
                    None,
                ));
                let _ = menu.append(&MenuItem::with_id(id_check_updates, "Vérifier les mises à jour", true, None));
                let _ = menu.append(&MenuItem::with_id(id_reread_cfg, "Recharger la configuration", true, None));
                let _ = menu.append(&PredefinedMenuItem::separator());
                let _ = menu.append(&MenuItem::with_id(id_quit, "Quitter OpenMAD", true, None));

                tray_icon.set_menu(Some(Box::new(menu)));
            }

            // Écoute des clics de menu
            if let Ok(event) = MenuEvent::receiver().try_recv() {
                let id_str = event.id.0.as_str();

                if id_str == id_quit {
                    self.stop.store(true, Ordering::SeqCst);
                    break;
                } else if id_str == id_auto_switch {
                    // Miroir de `_toggle_auto` de Python : la note vide au
                    // réveil, « auto-switch paused » à la mise en pause.
                    self.config.enabled = !self.config.enabled;
                    let _ = self.config.save(&self.config_path);
                    self.set_state(if self.config.enabled { "active" } else { "paused" });
                    self.set_note(if self.config.enabled { "" } else { "auto-switch paused" });
                    // Propage `enabled` au switcher : les deux côtés possèdent
                    // des copies séparées de la config en Rust.
                    let _ = job_tx.send(SwitcherJob::SetAutoSwitch(self.config.enabled));
                    // Notre propre écriture change le mtime : on resynchronise
                    // la référence pour que le rechargement auto ne se redéclenche pas.
                    self.refresh_cfg_mtime();
                    last_menu_build = Instant::now() - Duration::from_secs(10);
                } else if id_str == id_open_hud {
                    // Tout le flux (sonde HTTP, arrêt de l'ancien serveur, bind)
                    // part dans un thread dédié : la boucle du tray ne doit
                    // jamais se bloquer sur des timeouts réseau.
                    self.open_hud();
                } else if id_str == id_open_profiles {
                    #[cfg(windows)]
                    {
                        use std::process::Command;
                        let _ = Command::new("explorer").arg(&self.profile_dir).spawn();
                    }
                } else if id_str == id_start_login {
                    let cur = get_start_at_login();
                    let _ = set_start_at_login(!cur);
                    last_menu_build = Instant::now() - Duration::from_secs(10);
                } else if id_str == id_check_updates {
                    // Vérification manuelle : boîte de dialogue de résultat
                    // (le `println!` précédent était invisible sous
                    // `windows_subsystem = "windows"`).
                    self.check_updates_interactive();
                } else if id_str == id_reread_cfg {
                    // Rechargement manuel complet, `enabled` compris (miroir
                    // de `_reload_config` de Python : `self.switcher.config =
                    // self.config`).
                    match SwitcherConfig::load(&self.config_path) {
                        Ok(reloaded) => {
                            self.config = reloaded.clone();
                            self.set_state(if self.config.enabled { "active" } else { "paused" });
                            let _ = job_tx.send(SwitcherJob::ReloadFull(reloaded));
                            self.set_note("config reloaded");
                        }
                        Err(e) => self.set_note(&format!("config reload failed: {e}")),
                    }
                    self.refresh_cfg_mtime();
                    last_menu_build = Instant::now() - Duration::from_secs(10);
                } else if id_str == id_update_install {
                    self.on_update_menu();
                } else if id_str == id_apply_keymap {
                    if let Ok(ap) = self.active_profile.lock() {
                        if let Some(name) = ap.clone() {
                            self.apply_keybindings(&name);
                        }
                    }
                } else if let Some(p_name) = id_str.strip_prefix("apply_profile_") {
                    self.on_manual_apply(p_name, &job_tx);
                }
            }

            // Pompage minimal des messages Windows
            #[cfg(windows)]
            unsafe {
                use windows::Win32::Foundation::HWND;
                use windows::Win32::UI::WindowsAndMessaging::{
                    DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE, WM_QUIT,
                };
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        self.stop.store(true, Ordering::SeqCst);
                        break;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }

            std::thread::sleep(Duration::from_millis(50));
        }

        stop_switcher.store(true, Ordering::SeqCst);
        let _ = switcher_handle.join();

        // Ne détruire le configurateur que si c'est ce tray qui l'a démarré ;
        // un serveur lancé séparément appartient à l'utilisateur (miroir du
        // `_quit` de Python).
        if let Some(mut srv) = self.hud.lock().unwrap_or_else(|e| e.into_inner()).take() {
            srv.sampler.stop();
            srv.stop.store(true, Ordering::SeqCst);
            if let Some(j) = srv.join.take() {
                let _ = j.join();
            }
        }
        Ok(0)
    }

    fn list_profiles(&self) -> Vec<String> {
        let mut list = Vec::new();
        if let Ok(entries) = fs::read_dir(&self.profile_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) == Some("json") {
                    if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                        list.push(stem.to_string());
                    }
                }
            }
        }
        list.sort();
        list
    }

    // --- Helpers d'état (lot 1) ------------------------------------------

    fn set_note(&self, note: &str) {
        if let Ok(mut ln) = self.last_note.lock() {
            *ln = note.to_string();
        }
    }

    fn set_state(&self, state: &str) {
        if let Ok(mut s) = self.state.lock() {
            *s = state.to_string();
        }
    }

    /// Resynchronise la référence mtime après une écriture par le tray lui-même.
    fn refresh_cfg_mtime(&mut self) {
        self.cfg_mtime = fs::metadata(&self.config_path)
            .ok()
            .and_then(|m| m.modified().ok());
    }

    // --- Rechargement automatique du config (lot 1) -------------------------

    /// Repère les éditions externes de `switcher.json` (ex. règle liée depuis
    /// le HUD) via le mtime, recopie la config **sauf `enabled`** — l'auto-switch
    /// reste la switch du tray — et propage la nouvelle config au thread du
    /// switcher. Miroir de `_reload_if_changed` de Python.
    fn reload_config_if_changed(&mut self, tx: &Sender<SwitcherJob>) {
        let mtime = fs::metadata(&self.config_path)
            .ok()
            .and_then(|m| m.modified().ok());
        // Pas de mtime lisible ou inchangé : rien à faire.
        if mtime.is_none() || mtime == self.cfg_mtime {
            return;
        }
        // On met à jour la référence même en cas d'erreur de parse : ne pas
        // re-tenter un fichier invalide à chaque tour de boucle (miroir Python).
        self.cfg_mtime = mtime;
        let fresh = match SwitcherConfig::load(&self.config_path) {
            Ok(c) => c,
            Err(e) => {
                self.set_note(&format!("config reload failed: {e}"));
                return;
            }
        };
        // Mutation en place côté tray ; `enabled` est exclu : une écriture
        // externe sans rapport (ex. sauvegarde de règles par le HUD) ne doit
        // pas réactiver un tray mis en pause depuis le menu.
        self.config.rules = fresh.rules;
        self.config.default_profile = fresh.default_profile;
        self.config.poll_interval_ms = fresh.poll_interval_ms;
        self.config.debounce_ms = fresh.debounce_ms;
        self.config.min_dwell_ms = fresh.min_dwell_ms;
        let _ = tx.send(SwitcherJob::ReloadRules(self.config.clone()));
        self.set_note("config reloaded");
    }

    // --- HUD in-process (lot 1) ---------------------------------------------

    /// « Ouvrir le HUD » : sonde le port, remplace un serveur périmé, démarre
    /// le configurateur **dans ce processus** si besoin, puis ouvre le
    /// navigateur. Miroir de `_open_hud` de Python.
    ///
    /// Tout tourne dans un thread dédié : les sondes HTTP ont des timeouts
    /// (jusqu'à ~4 s au pire) que la boucle du tray ne doit pas absorber.
    fn open_hud(&self) {
        let hud = self.hud.clone();
        let state = self.state.clone();
        let last_note = self.last_note.clone();
        let profile_dir = self.profile_dir.clone();
        // Le HUD in-process partage la machine à états du tray (Python :
        // singleton `UPDATER` commun au HUD et au tray).
        let updater = self.updater.clone();
        std::thread::spawn(move || {
            let url = format!("http://127.0.0.1:{DEFAULT_PORT}/");

            // 1. Déjà servi par ce processus : rien à démarrer, on ouvre.
            if hud.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
                open_browser(&url);
                return;
            }

            // 2. « Quelque chose écoute » ne suffit pas : un serveur démarré
            //    avant un changement de code garde sa page et sa config en
            //    mémoire. On compare les build stamps et on remplace s'ils
            //    diffèrent (miroir de `server_is_current`).
            if server_is_current(DEFAULT_PORT) {
                open_browser(&url);
                set_note_arc(&last_note, &format!("configurator at {url}"));
                return;
            }

            // 3. Absent ou périmé : arrêt au mieux de l'ancien, puis service
            //    depuis ce processus (comme Python : spawning a fresh
            //    interpreter = création de processus + imports + réouverture du
            //    device avant même le bind du port).
            set_note_arc(&last_note, "starting the configurator...");
            stop_stale_server(DEFAULT_PORT);
            match start_hud_server(&profile_dir, &hud, updater) {
                Ok(()) => {
                    open_browser(&url);
                    set_note_arc(&last_note, &format!("configurator at {url}"));
                }
                Err(e) => {
                    if let Ok(mut s) = state.lock() {
                        *s = "error".to_string();
                    }
                    set_note_arc(
                        &last_note,
                        &format!("could not start the configurator: {e}"),
                    );
                }
            }
        });
    }

    // --- Mises à jour (lots 1 + 3) ------------------------------------------

    /// Vérification différée au démarrage (miroir de `_check_for_update` de
    /// Python) : 8 s d'attente (l'icône doit apparaître immédiatement), au
    /// plus une seule requête GitHub, silencieuse sauf si une mise à jour est
    /// disponible — l'entrée de menu dynamique fait office de notification.
    fn spawn_startup_update_check(&self) {
        let stop = self.stop.clone();
        let updater = self.updater.clone();
        let update_info = self.update_info.clone();
        let last_note = self.last_note.clone();
        let settings_path = data_dir().join("settings.json");
        std::thread::spawn(move || {
            // Attente interrompable (miroir de `self._stop.wait(8.0)`).
            for _ in 0..16 {
                std::thread::sleep(Duration::from_millis(500));
                if stop.load(Ordering::SeqCst) {
                    return;
                }
            }
            // Une vérification de mise à jour ne doit jamais faire tomber le tray.
            let settings = AppSettings::load(&settings_path);
            if !settings.check_updates {
                return;
            }
            let res = match check_for_update(
                crate::version::github_repo(),
                crate::version::app_version(),
            ) {
                Ok(r) => r,
                Err(_) => return,
            };
            updater.begin_check();
            updater.finish_check(&res);
            if res.has_update {
                if let Some(asset) = res.asset {
                    *update_info.lock().unwrap_or_else(|e| e.into_inner()) = Some(UpdateInfo {
                        latest: res.latest_version.clone(),
                        asset,
                    });
                    set_note_arc(
                        &last_note,
                        &format!("update {} available", res.latest_version),
                    );
                }
            }
        });
    }

    /// Vérification manuelle depuis le menu : même flux, mais le résultat est
    /// annoncé dans une boîte de dialogue (le `println!` précédent était
    /// invisible sous `windows_subsystem = "windows"`).
    fn check_updates_interactive(&self) {
        let updater = self.updater.clone();
        let update_info = self.update_info.clone();
        let last_note = self.last_note.clone();
        std::thread::spawn(move || {
            updater.begin_check();
            match check_for_update(
                crate::version::github_repo(),
                crate::version::app_version(),
            ) {
                Ok(res) => {
                    updater.finish_check(&res);
                    if res.has_update {
                        if let Some(asset) = res.asset {
                            *update_info.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(UpdateInfo {
                                    latest: res.latest_version.clone(),
                                    asset,
                                });
                        }
                        set_note_arc(
                            &last_note,
                            &format!("update {} available", res.latest_version),
                        );
                        notify_user(
                            "OpenMAD — mise à jour",
                            &format!(
                                "La version {} est disponible. Ouvrez le menu OpenMAD pour l'installer.",
                                res.latest_version
                            ),
                        );
                    } else {
                        notify_user(
                            "OpenMAD",
                            &format!("OpenMAD est à jour (version {}).", res.current_version),
                        );
                    }
                }
                Err(e) => {
                    updater.fail(e.to_string());
                    notify_user(
                        "OpenMAD — mise à jour",
                        &format!("Vérification échouée : {e}"),
                    );
                }
            }
        });
    }

    /// Clic sur l'entrée de menu dynamique « Mise à jour vers vX… » : branchée
    /// directement sur la machine à états `Updater` du tray (Python ouvre le
    /// HUD ; depuis le lot 2a le HUD expose `/api/update/*` et, en mode
    /// in-process, c'est la même instance — menu et HUD restent cohérents).
    fn on_update_menu(&self) {
        let info = self
            .update_info
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(info) = info else { return };

        // L'installation automatique ne vise qu'une installation « gelée »
        // (miroir de `frozen_install_supported()` de Python côté HUD).
        let (supported, why) = frozen_install_supported();
        if !supported {
            notify_user("OpenMAD — mise à jour", &why);
            return;
        }

        match self.updater.state() {
            UpdaterState::Ready => {
                // Installation + fermeture : le launcher batch attend la
                // disparition de ce processus avant de lancer l'installeur
                // (miroir du `EXIT_HOOK` de Python, branché sur `_quit`).
                let updater = self.updater.clone();
                let stop = self.stop.clone();
                let last_note = self.last_note.clone();
                std::thread::spawn(move || {
                    set_note_arc(&last_note, "installation de la mise à jour...");
                    if let Err(e) = updater.install(Some(Box::new(move || {
                        stop.store(true, Ordering::SeqCst);
                    }))) {
                        // La garde (état/fichier) n'a pas muté l'état : la
                        // boucle ne notifiera pas la transition, on le fait ici.
                        set_note_arc(&last_note, &format!("installation échouée : {e}"));
                        notify_user(
                            "OpenMAD — mise à jour",
                            &format!("Installation échouée : {e}"),
                        );
                    }
                });
            }
            UpdaterState::Downloading | UpdaterState::Installing => {
                // En cours : la progression est déjà affichée dans le menu/tooltip.
            }
            _ => {
                // Available / Idle / Error → (re)démarre le téléchargement.
                let updater = self.updater.clone();
                let last_note = self.last_note.clone();
                let asset = info.asset.clone();
                let version = info.latest.clone();
                std::thread::spawn(move || {
                    set_note_arc(&last_note, "téléchargement de la mise à jour...");
                    if let Err(e) = updater.start(asset, &version) {
                        updater.fail(e.to_string());
                        set_note_arc(&last_note, &format!("téléchargement échoué : {e}"));
                    }
                });
            }
        }
    }

    /// Suivi de la progression de l'Updater depuis la boucle principale :
    /// note vivante pendant le download, notification à l'arrivée en `Ready`,
    /// notification en cas d'échec du download (pas de double notification :
    /// les échecs install sont déjà annoncés par leur thread).
    fn track_updater_progress(&self, last: &mut UpdaterState) {
        let state = self.updater.state();
        if state == *last {
            // Même état : juste rafraîchir la note de progression.
            if state == UpdaterState::Downloading {
                let snap = self.updater.snapshot();
                self.set_note(&format!("update download... {} %", snap.percent));
            }
            return;
        }
        match state {
            UpdaterState::Ready => {
                self.set_note("update downloaded — open the menu to install");
                notify_user(
                    "OpenMAD update",
                    "La mise à jour est téléchargée. Ouvrez le menu OpenMAD pour l'installer.",
                );
            }
            UpdaterState::Error if *last == UpdaterState::Downloading => {
                // Échec survenu dans le thread de download : il ne peut pas
                // notifier (pas d'accès UI), on le fait depuis la boucle.
                let err = self.updater.snapshot().error;
                self.set_note(&format!("update failed: {err}"));
                notify_user("OpenMAD update", &format!("Mise à jour échouée : {err}"));
            }
            _ => {}
        }
        *last = state;
    }

    // --- Sélection manuelle de profil + key bindings (lot 1) -----------------

    /// Sélection manuelle d'un profil : met en pause l'auto-switch (sinon le
    /// prochain poll annulerait au tour suivant le choix de l'utilisateur —
    /// ce serait perçu comme un bug), puis applique le profil en `force`
    /// via la file de jobs du switcher. Miroir de `_make_apply` de Python.
    fn on_manual_apply(&mut self, name: &str, tx: &Sender<SwitcherJob>) {
        if self.config.enabled {
            self.config.enabled = false;
            let _ = self.config.save(&self.config_path);
            self.set_state("paused");
            self.set_note(&format!("auto-switch paused by manual pick of '{name}'"));
            let _ = tx.send(SwitcherJob::SetAutoSwitch(false));
            self.refresh_cfg_mtime();
        }
        // Champ vestigial conservé pour la parité avec Python (jamais lu).
        self.manual_override = Some(name.to_string());
        // L'application forcée passe par le thread du switcher (propriétaire
        // du `Switcher`) : les événements émis mettent à jour note, état et
        // profil actif comme n'importe quelle bascule automatique.
        let _ = tx.send(SwitcherJob::ApplyProfile(name.to_string()));
    }

    /// Écrit les key bindings du profil actif sur le clavier (miroir de
    /// `_apply_keymap` de Python). Tourne dans un thread dédié : l'écriture
    /// matériel peut prendre plusieurs centaines de millisecondes.
    fn apply_keybindings(&self, name: &str) {
        let profile_path = self.profile_dir.join(format!("{name}.json"));
        let state = self.state.clone();
        let last_note = self.last_note.clone();
        // Contrat du `--dry-run` : observer et journaliser, jamais écrire.
        if self.dry_run {
            self.set_note(&format!("dry run: would apply key bindings from '{name}'"));
            return;
        }
        // Copie owned : le nom vit dans le thread détaché ('static).
        let name = name.to_string();
        std::thread::spawn(move || {
            let result = (|| -> anyhow::Result<usize> {
                let prof = crate::profile::Profile::load(&profile_path)?;
                let mut kb = crate::device::Mad68::new(true, false, 1000, None, false);
                kb.open()?;
                let written = prof.apply_keymap(&mut kb)?;
                Ok(written)
            })();
            match result {
                Ok(w) => {
                    let note = if w > 0 {
                        format!("key bindings applied from '{name}'")
                    } else {
                        format!("'{name}' key bindings already active")
                    };
                    set_note_arc(&last_note, &note);
                }
                Err(e) => {
                    if let Ok(mut s) = state.lock() {
                        *s = "error".to_string();
                    }
                    set_note_arc(&last_note, &format!("could not apply key bindings: {e}"));
                }
            }
        });
    }
}

fn chrono_timestamp() -> String {
    use std::time::SystemTime;
    let now = SystemTime::now();
    let dur = now.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
    let secs = dur.as_secs();
    format!("{secs}")
}

// --- Fonctions libres du tray (lot 1) ---------------------------------------

/// Boucle du thread du switcher : pilote `poll_once` sur son propre cadencement
/// et draine les jobs manuels (application forcée, rechargement de config).
///
/// Python fait la même chose dans `_loop` (le `Switcher` n'a pas de thread
/// propre côté tray) ; le cadencement de poll reste `poll_interval_ms`.
fn run_switcher_loop(
    mut switcher: Switcher,
    stop: Arc<AtomicBool>,
    rx: Receiver<SwitcherJob>,
) {
    let mut next_poll = Instant::now();
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        if Instant::now() >= next_poll {
            switcher.poll_once();
            next_poll = Instant::now()
                + Duration::from_millis(switcher.config.poll_interval_ms.max(50));
        }
        // Attente courte pour que les jobs (application manuelle, rechargement)
        // soient servis en ~25 ms sans dérégler le cadencement de poll.
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(SwitcherJob::ApplyProfile(name)) => {
                // force=true : la sélection manuelle s'applique même si le
                // profil est déjà « actif » (miroir de `_make_apply`).
                // Les événements émis passent par `on_event` (note, état,
                // profil actif, journal) comme une bascule automatique.
                switcher.apply_profile(&name, true);
            }
            Ok(SwitcherJob::ReloadRules(fresh)) => {
                // Mutation en place, `enabled` exclu : c'est la switch du tray
                // (miroir de `_reload_if_changed`).
                switcher.config.rules = fresh.rules;
                switcher.config.default_profile = fresh.default_profile;
                switcher.config.poll_interval_ms = fresh.poll_interval_ms;
                switcher.config.debounce_ms = fresh.debounce_ms;
                switcher.config.min_dwell_ms = fresh.min_dwell_ms;
            }
            Ok(SwitcherJob::ReloadFull(fresh)) => {
                // Rechargement manuel : tout compris, `enabled` inclus
                // (miroir de `_reload_config` : `switcher.config = config`).
                switcher.config = fresh;
            }
            Ok(SwitcherJob::SetAutoSwitch(enabled)) => {
                switcher.config.enabled = enabled;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Pose une note depuis un thread détaché (les Arc sont clonés à l'appel).
fn set_note_arc(last_note: &Arc<Mutex<String>>, note: &str) {
    if let Ok(mut ln) = last_note.lock() {
        *ln = note.to_string();
    }
}

/// Le profil nommé porte-t-il des key bindings ?
///
/// Contrôle en lecture-seule du fichier JSON (pas de round-trip matériel) —
/// miroir de `_active_profile_has_keymap` de Python. Le changement de profil
/// n'écrit jamais les key bindings : c'est le seul réglage qui consume la
/// mémoire permanente du clavier, d'où l'entrée de menu dédiée.
fn profile_has_keymap(profile_dir: &Path, name: &str) -> bool {
    let path = profile_dir.join(format!("{name}.json"));
    let Ok(bytes) = fs::read(&path) else {
        return false;
    };
    // Gère le BOM UTF-8 comme le reste du codebase (settings.json).
    let slice = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        &bytes[3..]
    } else {
        &bytes[..]
    };
    let Ok(doc) = serde_json::from_slice::<serde_json::Value>(slice) else {
        return false;
    };
    doc.get("keymap_hex").and_then(|v| v.as_str()).is_some_and(|s| !s.is_empty())
}

/// Build stamp attendu d'un serveur HUD « courant ».
///
/// Python hashe le source du dashboard (`build_stamp()` dans `hud.py`) ; le
/// HUD et le tray Rust étant le même binaire, `/api/version` rapporte
/// `openmad-rs-{version}` : même version = même code.
fn hud_build_stamp() -> String {
    format!("openmad-rs-{}", crate::version::app_version())
}

/// Un serveur HUD à jour écoute-t-il déjà sur `port` ?
///
/// Miroir de `server_is_current(hud.py)` : « quelque chose écoute » ne suffit
/// pas, il faut que ce soit **ce** build qui sert (sinon on servirait une UI
/// et une config périmées).
fn server_is_current(port: u16) -> bool {
    let url = format!("http://127.0.0.1:{port}/api/version");
    let resp = match ureq::get(&url)
        .timeout(Duration::from_millis(1500))
        .call()
    {
        Ok(r) => r,
        Err(_) => return false,
    };
    let json: serde_json::Value = match resp.into_json() {
        Ok(v) => v,
        Err(_) => return false,
    };
    json.get("app").and_then(|v| v.as_str()) == Some("openmad-hud")
        && json.get("build").and_then(|v| v.as_str()) == Some(&hud_build_stamp())
}

/// Arrête au mieux un serveur HUD périmé qui occupe le port (miroir de
/// `stop_stale_server`).
///
/// Le HUD Rust comme le HUD Python implémentent `POST /api/shutdown` ; le
/// drapeau d'arrêt ne tue que la boucle du serveur (dans le mode in-process
/// du tray, tuer le processus emporterait le tray lui-même). Si le port
/// reste occupé après 3 s (serveur tiers sans cet endpoint), l'appelant
/// remonte l'erreur proprement.
fn stop_stale_server(port: u16) {
    let url = format!("http://127.0.0.1:{port}/api/shutdown");
    let _ = ureq::post(&url).timeout(Duration::from_millis(1000)).call();
    // Attend jusqu'à 3 s que le socket se libère (miroir de Python).
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Ouvre le navigateur par défaut sur l'URL donnée.
fn open_browser(url: &str) {
    #[cfg(windows)]
    {
        use std::process::Command;
        // `start "" url` : le titre vide évite qu'une URL entre guillemets
        // soit interprétée comme un titre de fenêtre.
        let _ = Command::new("cmd").args(["/C", "start", "", url]).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

/// Notification « boîte de dialogue légère » : `MessageBoxW` dans un thread
/// dédié (modale : ne jamais bloquer la boucle du tray).
///
/// `tray-icon` 0.19 n'expose aucune API de notification/ballon Windows ; la
/// boîte de dialogue est le mécanisme équivalent disponible sans COM.
fn notify_user(title: &str, body: &str) {
    #[cfg(windows)]
    {
        use windows::core::HSTRING;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            MessageBoxW, MB_ICONINFORMATION, MB_OK,
        };
        let title = title.to_string();
        let body = body.to_string();
        std::thread::spawn(move || {
            let title_h = HSTRING::from(title.as_str());
            let body_h = HSTRING::from(body.as_str());
            let _ = unsafe {
                MessageBoxW(
                    HWND::default(),
                    &body_h,
                    &title_h,
                    MB_OK | MB_ICONINFORMATION,
                )
            };
        });
    }
    #[cfg(not(windows))]
    {
        eprintln!("{title}: {body}");
    }
}

/// Démarre le serveur HUD **dans le processus** du tray et mémorise le handle.
///
/// Miroir de `hud.serve()` : profil par défaut + échantillonnage télémétrie
/// (la discovery des devices est déjà faite par `TrayApp::new`). Le `Updater`
/// partagé est celui du tray : menu et endpoints HUD pilotent la même machine
/// à états (Python : singleton `UPDATER`).
fn start_hud_server(
    profile_dir: &Path,
    hud: &Arc<Mutex<Option<HudServer>>>,
    updater: Arc<Updater>,
) -> anyhow::Result<()> {
    let _ = crate::profile::ensure_default_profile(profile_dir);
    // Règles du switcher rebâties depuis les triggers des profils (Python :
    // `serve()` appelle `_reconcile_rules` avant de démarrer le serveur).
    if let Ok(n) = crate::hud::reconcile_rules(profile_dir) {
        if n > 0 {
            eprintln!("switcher.json rules rebuilt from the profiles' app triggers ({n})");
        }
    }
    let sampler = Arc::new(Sampler::new(profile_dir.to_path_buf(), DEFAULT_INTERVAL));
    sampler.start();
    let stop = Arc::new(AtomicBool::new(false));
    let sampler_t = sampler.clone();
    let stop_t = stop.clone();
    let (tx, rx) = mpsc::channel::<std::io::Result<()>>();
    let join = std::thread::spawn(move || {
        // `serve_http` renvoie `Err` immédiatement si le bind échoue (port
        // toujours occupé par un serveur tiers) ; `Ok` ne revient qu'à
        // l'arrêt, donc un silence prolongé = le serveur tourne.
        let result =
            crate::hud::serve_http(sampler_t, "127.0.0.1", DEFAULT_PORT, stop_t, updater);
        let _ = tx.send(result);
    });
    // Attend le verdict du bind avant de mémoriser le handle : un échec doit
    // remonter comme erreur propre plutôt que de laisser un handle mort.
    match rx.recv_timeout(Duration::from_millis(500)) {
        Ok(Err(e)) => {
            stop.store(true, Ordering::SeqCst);
            let _ = join.join();
            return Err(anyhow::anyhow!("port {DEFAULT_PORT} inaccessible : {e}"));
        }
        Ok(Ok(())) => {}
        Err(_) => {} // timeout : le serveur écoute, tout va bien
    }
    let mut slot = hud.lock().unwrap_or_else(|e| e.into_inner());
    *slot = Some(HudServer {
        sampler,
        stop,
        join: Some(join),
    });
    Ok(())
}
