//! Overlay HUD et serveur de télémétrie en temps réel pour claviers magnétiques.
//!
//! Découpage interne (lots 2a/2b-1) :
//! - [`sampler`] : possession du handle USB, échantillonnage ~33 Hz, file de
//!   jobs device, salve « focus » et suivi baseline/plage observée ;
//! - [`server`] : serveur HTTP local 127.0.0.1 (dashboard + API JSON) ;
//! - [`diagnostics`] : rapport de diagnostic des boards inconnus ;
//! - [`rules`] : projection des triggers de profils vers `switcher.json` ;
//! - [`overlay`] : fenêtre Win32 transparente toujours au premier plan.
//!
//! L'API publique est ré-exportée ici (`crate::hud::Sampler`,
//! `crate::hud::serve_http`, …) : le découpage en sous-fichiers est interne.

mod api_config;
mod api_device;
mod api_profiles;
mod api_system;
mod diagnostics;
mod overlay;
mod rules;
mod sampler;
mod server;

pub use rules::reconcile_rules;
pub use sampler::{KeyTelemetry, Sampler, Snapshot, DEFAULT_JOB_TIMEOUT};
pub use server::serve_http;

/// Charge le gain LED persisté (`led_gain.json` à côté des profils) et le pose
/// comme gain temps réel du protocole.
///
/// Différence assumée avec Python : `_persist_gain` réécrit le source de
/// `protocol.py` pour survivre au redémarrage ; ici le gain vit dans un
/// fichier, rechargé au démarrage par `hud` **et** par le tray (même
/// processus, même gain appliqué aux écritures des deux côtés).
pub fn load_persisted_gain(profile_dir: &std::path::Path) {
    let Some(path) = profile_dir.parent().map(|p| p.join("led_gain.json")) else {
        return;
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return;
    };
    let gain = [
        v.get("r").and_then(|x| x.as_f64()).unwrap_or(1.0),
        v.get("g").and_then(|x| x.as_f64()).unwrap_or(1.0),
        v.get("b").and_then(|x| x.as_f64()).unwrap_or(1.0),
    ];
    crate::protocol::set_channel_gain(gain);
}

#[cfg(windows)]
pub use overlay::show_overlay;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::updater::Updater;

pub const DEFAULT_PORT: u16 = 8787;
pub const DEFAULT_INTERVAL: f64 = 0.03;

/// Arguments CLI pour la commande `hud`.
#[derive(Debug, Clone, clap::Args)]
pub struct HudArgs {
    /// Port d'écoute du serveur HTTP de télémétrie HUD (défaut: 8787).
    #[arg(long, default_value_t = DEFAULT_PORT)]
    pub port: u16,

    /// Période d'échantillonnage en secondes (défaut: 0.03 = ~33 Hz).
    #[arg(long, default_value_t = DEFAULT_INTERVAL)]
    pub interval: f64,

    /// Ne pas ouvrir le navigateur web automatiquement.
    #[arg(long)]
    pub no_browser: bool,

    /// Afficher l'overlay transparent natif Windows en plus du serveur web.
    #[arg(long)]
    pub overlay: bool,
}

/// Point d'entrée principal pour la commande `hud`.
pub fn run(args: &HudArgs) -> anyhow::Result<i32> {
    // Aligné sur `serve()` de Python (`hud.py:1965`) : le propriétaire du
    // répertoire de données déclare les cartes déverrouillées (le transport
    // les consulte sans savoir d'où vient l'information), le profil par
    // défaut doit exister avant que le sampler ne le lise, et les règles du
    // switcher sont rebâties depuis les triggers app des profils.
    let _ = crate::paths::seed_user_data();
    let profile_dir = crate::paths::profile_dir();
    // Gain LED calibré lors d'une session précédente (Python : le global
    // `LED_CHANNEL_GAIN` relu depuis le `protocol.py` patché).
    load_persisted_gain(&profile_dir);
    let unlocked_path = profile_dir
        .parent()
        .map(|p| p.join("unlocked_boards.json"))
        .unwrap_or_else(|| profile_dir.join("unlocked_boards.json"));
    let _ = crate::devices::load_unlocked(&unlocked_path);
    if crate::profile::ensure_default_profile(&profile_dir)? {
        println!("created the default profile in {}", profile_dir.display());
    }
    // Échec de sauvegarde : on continue (le tray ne doit pas mourir pour ça),
    // contrairement à Python où l'exception remonterait jusqu'à `serve()`.
    match rules::reconcile_rules(&profile_dir) {
        Ok(0) => {}
        Ok(n) => println!("switcher.json rules rebuilt from the profiles' app triggers ({n})"),
        Err(e) => eprintln!("switcher rules not rebuilt: {e}"),
    }

    let sampler = Arc::new(Sampler::new(profile_dir, args.interval));
    sampler.start();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = stop.clone();
    let sampler_srv = sampler.clone();
    let port = args.port;
    // Machine à états de mise à jour : dans le mode in-process du tray, le
    // HUD et le tray partagent la même instance (Python : singleton
    // `UPDATER` de `mad68/updater.py`).
    let updater = Arc::new(Updater::new());
    let updater_srv = updater.clone();

    let srv_handle = std::thread::spawn(move || {
        let _ = serve_http(sampler_srv, "127.0.0.1", port, stop_srv, updater_srv);
    });

    let url = format!("http://127.0.0.1:{port}/");
    println!("HUD OpenMAD démarré sur {url}");
    println!("Appuyez sur des touches pour observer la télémétrie en direct. Ctrl-C pour quitter.");

    if !args.no_browser {
        #[cfg(windows)]
        {
            use std::process::Command;
            let _ = Command::new("cmd").args(["/C", "start", &url]).spawn();
        }
    }

    if args.overlay {
        #[cfg(windows)]
        show_overlay(sampler.clone(), stop.clone());
    } else {
        // Boucle d'attente d'interruption
        while !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    stop.store(true, Ordering::SeqCst);
    sampler.stop();
    let _ = srv_handle.join();
    Ok(0)
}