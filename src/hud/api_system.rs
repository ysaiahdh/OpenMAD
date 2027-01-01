//! Routes « système » du HUD (lot 2b-2) : réglages de l'application, liste des
//! processus, règles du switcher en lecture et dialogues de fichier natifs
//! Win32.
//!
//! Miroir de `src/mad68/hud.py` : `/api/settings` (GET), `/api/settings/save`,
//! `/api/processes`, `/api/rules` (GET), `browse_for_exe` / `browse_open_json`
//! / `browse_save_json` (`_file_dialog` via comdlg32 — en Python c'est ctypes,
//! ici la crate `windows`, même dialogue qu'Explorer).

use serde_json::{json, Value};

use super::sampler::Sampler;
use super::server::{py_truthy, HttpError};

/// Chemin de `settings.json` : à côté des profils (Python :
/// `Path(sampler.profile_dir).parent / "settings.json"`).
fn settings_path(sampler: &Sampler) -> Option<std::path::PathBuf> {
    sampler
        .profile_dir
        .parent()
        .map(|p| p.join("settings.json"))
}

/// Chemin de `switcher.json` (même racine que settings).
fn switcher_path(sampler: &Sampler) -> Option<std::path::PathBuf> {
    sampler
        .profile_dir
        .parent()
        .map(|p| p.join("switcher.json"))
}

/// `GET /api/settings` (Python : `/api/settings`).
///
/// Le registre fait foi pour start-at-login : l'utilisateur peut retirer
/// l'entrée du Gestionnaire des tâches en silence.
pub fn settings_get(sampler: &Sampler) -> Result<Value, HttpError> {
    let s_path = settings_path(sampler)
        .ok_or_else(|| HttpError::Internal("no data directory".to_string()))?;
    let st = crate::settings::AppSettings::load(&s_path);
    Ok(json!({
        "check_updates": st.check_updates,
        "start_at_login": crate::settings::get_start_at_login(),
        "version": crate::version::app_version(),
    }))
}

/// `POST /api/settings/save` (Python : `/api/settings/save`).
pub fn settings_save(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let s_path = settings_path(sampler)
        .ok_or_else(|| HttpError::BadRequest("no data directory".to_string()))?;
    let mut st = crate::settings::AppSettings::load(&s_path);
    if d.get("check_updates").is_some() {
        st.check_updates = py_truthy(d.get("check_updates"));
    }
    if d.get("start_at_login").is_some() {
        // `set_start_at_login` renvoie l'état réellement écrit au registre.
        st.start_at_login = crate::settings::set_start_at_login(py_truthy(
            d.get("start_at_login"),
        ));
    }
    st.save(&s_path).map_err(|e| HttpError::BadRequest(e.to_string()))?;
    Ok(json!({
        "check_updates": st.check_updates,
        "start_at_login": crate::settings::get_start_at_login(),
    }))
}

/// `GET /api/processes` (Python : `/api/processes`).
///
/// Toute processus possédant une fenêtre de premier plan visible, agrégé par
/// exe : c'est ce qui rend « associer un profil à une app » utilisable.
///
/// Différence assumée avec Python : le détecteur Rust déduplique déjà par exe
/// en ne conservant que le premier titre, donc `titles` ne contient qu'une
/// entrée par exe là où Python agrège tous les titres uniques. La forme JSON
/// (`{exe, path, titles[]}`) est identique.
pub fn processes_value() -> Value {
    #[cfg(windows)]
    {
        use crate::switcher::{ForegroundDetector, WindowsForegroundDetector};
        let detector = WindowsForegroundDetector;
        let apps = detector.list_windowed_processes();
        let mut grouped: Vec<Value> = Vec::new();
        for app in apps {
            grouped.push(json!({
                "exe": app.exe,
                "path": app.path,
                "titles": [app.title],
            }));
        }
        json!({ "processes": grouped })
    }
    #[cfg(not(windows))]
    {
        // Python : `RuntimeError("list_windowed_processes() requires Windows")`
        // attrapée par la route → liste vide + erreur.
        json!({
            "processes": [],
            "error": "list_windowed_processes() requires Windows",
        })
    }
}

/// `GET /api/rules` (Python : `/api/rules`). Config absente → défaut ;
/// config illisible → 500.
pub fn rules_value(sampler: &Sampler) -> Result<Value, HttpError> {
    let cfg_path = switcher_path(sampler)
        .ok_or_else(|| HttpError::Internal("no data directory".to_string()))?;
    let cfg = if cfg_path.exists() {
        crate::switcher::SwitcherConfig::load(&cfg_path)
            .map_err(|e| HttpError::Internal(e.to_string()))?
    } else {
        crate::switcher::SwitcherConfig::default()
    };
    serde_json::to_value(&cfg).map_err(|e| HttpError::Internal(e.to_string()))
}

// ---------------------------------------------------------------------------
// Dialogues de fichier natifs (comdlg32)
// ---------------------------------------------------------------------------

/// Filtres comdlg32 : paires label/pattern séparées par NUL, terminées par
/// NUL-NUL (Python : `_ofn_filter`).
fn ofn_filter(pairs: &[(&str, &str)]) -> Vec<u16> {
    let mut v: Vec<u16> = Vec::new();
    for (label, pattern) in pairs {
        v.extend(label.encode_utf16());
        v.push(0);
        v.extend(pattern.encode_utf16());
        v.push(0);
    }
    v.push(0);
    v
}

/// Chaîne wide NUL-terminée.
fn wide(s: &str) -> Vec<u16> {
    let mut v: Vec<u16> = s.encode_utf16().collect();
    v.push(0);
    v
}

// Drapeaux comdlg32 : la crate `windows` 0.58 les expose en constantes
// `OPEN_FILENAME_FLAGS` (mêmes valeurs que les `_OFN_*` de Python), mais le
// type n'a pas d'opérateur `|` fiable ici — on combine les bits à la main.

/// Affiche un dialogue d'ouverture ou d'enregistrement et renvoie le chemin
/// choisi, ou `None` (Python : `_file_dialog`).
///
/// NOCHANGEDIR parce que le déplace sinon le répertoire de travail de tout le
/// processus ; hwndOwner = fenêtre au premier plan (normalement le navigateur
/// où le HUD est ouvert) pour que le dialogue apparaisse dessus plutôt que de
/// ne faire que clignoter dans la barre des tâches.
#[cfg(windows)]
fn file_dialog(
    title: &str,
    filters: &[(&str, &str)],
    save: bool,
    default_name: &str,
    default_ext: &str,
) -> Option<String> {
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, GetSaveFileNameW, OPEN_FILENAME_FLAGS, OPENFILENAMEW, OFN_EXPLORER,
        OFN_FILEMUSTEXIST, OFN_HIDEREADONLY, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT,
        OFN_PATHMUSTEXIST,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

    // Buffer de fichier : 32768 units, initialisé au nom par défaut (Python :
    // `create_unicode_buffer(default_name, 32768)`).
    let mut buf: Vec<u16> = default_name.encode_utf16().collect();
    buf.resize(32768, 0);
    let filter = ofn_filter(filters);
    let title_w = wide(title);
    let ext_w = if default_ext.is_empty() {
        Vec::new()
    } else {
        wide(default_ext)
    };

    // `Default` est implémenté pour x86/x86_64 (zeroed) — on remplit ensuite
    // les champs qui comptent.
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        ..Default::default()
    };
    ofn.hwndOwner = unsafe { GetForegroundWindow() };
    ofn.lpstrFilter = PCWSTR(filter.as_ptr());
    ofn.lpstrFile = PWSTR(buf.as_mut_ptr());
    ofn.nMaxFile = 32768;
    ofn.lpstrTitle = PCWSTR(title_w.as_ptr());
    ofn.lpstrDefExt = if ext_w.is_empty() {
        PCWSTR::null()
    } else {
        PCWSTR(ext_w.as_ptr())
    };
    ofn.Flags = OPEN_FILENAME_FLAGS(
        OFN_EXPLORER.0
            | OFN_HIDEREADONLY.0
            | OFN_NOCHANGEDIR.0
            | OFN_PATHMUSTEXIST.0
            | if save { OFN_OVERWRITEPROMPT.0 } else { OFN_FILEMUSTEXIST.0 },
    );

    // Annuler renvoie 0 sans être une erreur : le résultat est simplement
    // l'absence de chemin.
    let ok = unsafe {
        if save {
            GetSaveFileNameW(&mut ofn)
        } else {
            GetOpenFileNameW(&mut ofn)
        }
    };
    if !ok.as_bool() {
        return None;
    }
    // Le chemin revient NUL-terminé dans le buffer.
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let path = String::from_utf16_lossy(&buf[..end]);
    if path.is_empty() {
        None
    } else {
        Some(path)
    }
}

/// Plateforme sans comdlg32 : pas de dialogue (Python : `sys.platform !=
/// "win32"` → `None`).
#[cfg(not(windows))]
#[allow(clippy::too_many_arguments)]
fn file_dialog(
    _title: &str,
    _filters: &[(&str, &str)],
    _save: bool,
    _default_name: &str,
    _default_ext: &str,
) -> Option<String> {
    None
}

/// `GET /api/browse-exe` (Python : `browse_for_exe`).
pub fn browse_exe() -> Value {
    let path = file_dialog(
        "Pick the game or app executable",
        &[("Executables", "*.exe"), ("All files", "*.*")],
        false,
        "",
        "",
    );
    json!({ "path": path })
}

/// Dialogue d'ouverture de fichier JSON (Python : `browse_open_json`).
pub fn browse_open_json(title: &str) -> Option<String> {
    file_dialog(
        title,
        &[("Profile files", "*.json"), ("All files", "*.*")],
        false,
        "",
        "",
    )
}

/// Dialogue d'enregistrement de fichier JSON (Python : `browse_save_json`).
pub fn browse_save_json(title: &str, default_name: &str) -> Option<String> {
    file_dialog(
        title,
        &[("Profile files", "*.json")],
        true,
        default_name,
        "json",
    )
}