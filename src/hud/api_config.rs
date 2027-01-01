//! Routes de lecture « état & configuration » du HUD (lot 2b-2).
//!
//! Miroir des fonctions de `src/mad68/hud.py` :
//! - `read_onboard` / `write_onboard` / `_onboard_path` (état onboard flashé) ;
//! - `device_identity` (`GET /api/device`) ;
//! - `_connected_pid` (product ID du board branché, pour `/api/board/unlock`) ;
//! - `_keymap_overview` (`GET /api/keymap-status`) ;
//! - `read_full_config` (`GET /api/config`).
//!
//! Tout accès HID passe par [`Sampler::submit_timeout`] côté `server.rs` :
//! ces fonctions reçoivent le `&mut Mad68` du thread device.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::device::{find_config_interface, in_bootloader, Mad68};
use crate::keycodes::label;
use crate::timestamp::utc_now_iso;

use super::server::{hex, read_json_file, write_json_file};

/// Nombre d'entrées dynamic-keystroke (Python : `DKS_SLOTS = 16` de `hud.py`).
pub const DKS_SLOTS: u8 = 16;

/// Nom du fichier d'état onboard (Python : `ONBOARD_STATE`).
const ONBOARD_STATE: &str = "onboard.json";

/// Chemin de l'état onboard : à côté des profils, comme en Python
/// (`profile_dir.parent / ONBOARD_STATE`).
pub fn onboard_path(profile_dir: &Path) -> PathBuf {
    profile_dir
        .parent()
        .map(|p| p.join(ONBOARD_STATE))
        .unwrap_or_else(|| profile_dir.join(ONBOARD_STATE))
}

/// Lecture de l'état onboard (Python : `read_onboard`). Fichier absent ou
/// illisible → `{"profile": null, "committed_utc": null}`.
pub fn read_onboard(profile_dir: &Path) -> Value {
    let p = onboard_path(profile_dir);
    if !p.exists() {
        return json!({ "profile": null, "committed_utc": null });
    }
    read_json_file(&p).unwrap_or_else(|_| json!({ "profile": null, "committed_utc": null }))
}

/// Écrit l'état onboard (Python : `write_onboard`) : le profil commité et
/// l'horodatage UTC du commit. Renvoie l'état écrit.
pub fn write_onboard(profile_dir: &Path, name: &str) -> Result<Value, String> {
    let state = json!({
        "profile": name,
        "committed_utc": utc_now_iso(),
    });
    write_json_file(&onboard_path(profile_dir), &state)?;
    Ok(state)
}

/// Product ID de ce qui est branché, ou 0 (Python : `_connected_pid`).
pub fn connected_pid() -> u16 {
    find_config_interface(None)
        .map(|d| d.product_id())
        .unwrap_or(0)
}

/// Identité du board détecté, sans ouvrir le transport en I/O (Python :
/// `device_identity`). Le PID est relu depuis l'interface et cherché dans le
/// registre plutôt que supposé : l'interface de configuration est une feature
/// contrôleur partagée par toute la famille.
pub fn device_identity() -> Value {
    match find_config_interface(None) {
        Ok(iface) => {
            let pid = iface.product_id();
            let spec = crate::devices::describe(pid);
            json!({
                "present": true,
                "vendor_id": format!("{:#06x}", crate::protocol::VENDOR_ID),
                "product_id": format!("{pid:#06x}"),
                // Le nom du registre, pas celui du descripteur USB : plusieurs
                // boards rapportent une chaîne produit générique.
                "board": spec.name,
                "rows": spec.rows,
                "cols": spec.cols,
                "layers": spec.layers,
                "total_keys": spec.total_keys(),
                "form_factor": spec.form_factor().as_str(),
                "known_board": crate::devices::lookup(pid).is_some(),
                "verified_board": spec.verified,
                "product": iface.product_string(),
                "manufacturer": iface.manufacturer_string(),
                "serial": iface.serial_number(),
                "bootloader": false,
            })
        }
        Err(exc) => json!({
            "present": false,
            "bootloader": in_bootloader(),
            "reason": exc.to_string(),
            "vendor_id": format!("{:#06x}", crate::protocol::VENDOR_ID),
            "board": null,
            "supported_boards": crate::devices::BOARDS.len(),
        }),
    }
}

/// Forme JSON de `KeymapStatus` (Python : `prof.keymap_status(kb)` renvoie un
/// dict — la structure Rust n'a pas de `to_json` dédié).
fn keymap_status_json(ks: &crate::profile::KeymapStatus) -> Value {
    json!({
        "has_keymap": ks.has_keymap,
        "matches": ks.matches,
        "keys_differ": ks.keys_differ,
        "incompatible": ks.incompatible,
        "reason": ks.reason,
    })
}

/// Comment le keymap stocké de chaque profil se compare à celui du clavier
/// (Python : `_keymap_overview`). Une seule lecture board, comparée à tous les
/// `*.json` du dossier de profils, pour que l'UI sache vers quels profils il
/// est sûr de basculer sans que les bindings ne changent.
pub fn keymap_overview(
    profile_dir: &Path,
    kb: &mut Mad68,
    name: &str,
) -> Result<Value, String> {
    let live = kb.read_keymap().map_err(|e| e.to_string())?;
    let live_hex = hex(&live);
    let (same, differ, none) = classify_keymaps(profile_dir, &live_hex);

    let mut out = json!({ "same": same, "differs": differ, "no_keymap": none });
    if !name.is_empty() {
        let dest = profile_dir.join(format!("{name}.json"));
        if dest.exists() {
            // Deux types d'erreur distincts (ProfileError / DeviceError) : on
            // normalise en chaîne avant le match.
            let res = crate::profile::Profile::load(&dest)
                .map_err(|e| e.to_string())
                .and_then(|prof| prof.keymap_status(kb).map_err(|e| e.to_string()));
            match res {
                Ok(ks) => out["profile"] = keymap_status_json(&ks),
                Err(msg) => out["profile"] = json!({ "error": msg }),
            }
        }
    }
    Ok(out)
}

/// `safe()` de Python : la valeur par défaut en cas d'échec de la lecture.
/// En Rust le `Result` est évalué avant l'appel (la fermeture Python appelait
/// `fn()` à l'intérieur de `safe`) — sémantique identique.
fn safe<T>(res: Result<T, crate::device::DeviceError>, default: T) -> T {
    res.unwrap_or(default)
}

/// Classification des profils face au keymap live (cœur pur de
/// [`keymap_overview`], testable sans device).
fn classify_keymaps(profile_dir: &Path, live_hex: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut same: Vec<String> = Vec::new();
    let mut differ: Vec<String> = Vec::new();
    let mut none: Vec<String> = Vec::new();

    // Tri déterministe des fichiers (Python : `sorted(profile_dir.glob("*.json"))`).
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = fs::read_dir(profile_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                paths.push(path);
            }
        }
    }
    paths.sort();

    for path in paths {
        let doc = match read_json_file(&path) {
            Ok(v) => v,
            // Fichier illisible : ignoré (Python : `except Exception: continue`).
            Err(_) => continue,
        };
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let stored = doc.get("keymap_hex").and_then(|v| v.as_str()).unwrap_or("");
        if stored.is_empty() {
            none.push(stem);
        } else if stored == live_hex {
            same.push(stem);
        } else {
            differ.push(stem);
        }
    }
    (same, differ, none)
}

/// Tout ce dont les onglets de configuration ont besoin, en une passe du
/// thread device (Python : `read_full_config`).
pub fn read_full_config(kb: &mut Mad68) -> Result<Value, String> {
    // --- keymap : couches × lignes × colonnes, u16 big-endian par cellule ---
    let keymap = kb.read_keymap().map_err(|e| e.to_string())?;
    let rows = kb.matrix_rows();
    let cols = kb.matrix_cols();
    let spec_layers = kb.spec.layers;
    let mut layers: Vec<Value> = Vec::new();
    for layer in 0..spec_layers as usize {
        let mut row_out: Vec<Vec<Value>> = Vec::new();
        for r in 0..rows {
            let mut cells: Vec<Value> = Vec::new();
            for c in 0..cols {
                let off = ((layer * rows + r) * cols + c) * 2;
                let kc = if off + 1 < keymap.len() {
                    u16::from_be_bytes([keymap[off], keymap[off + 1]])
                } else {
                    0
                };
                cells.push(json!({ "kc": kc, "name": label(kc) }));
            }
            row_out.push(cells);
        }
        layers.push(json!(row_out));
    }

    // Touches avancées actives seulement ; on s'arrête à la première exception
    // (board qui n'implémente pas la sous-commande — Python : `break`).
    let mut advanced: Vec<Value> = Vec::new();
    for i in 0..crate::profile::ADVANCED_KEY_SLOTS as u8 {
        match kb.read_advanced_key(i) {
            Ok(ak) => {
                if ak.is_active() {
                    advanced.push(ak.to_json());
                }
            }
            Err(_) => break,
        }
    }

    // Idem pour les DKS.
    let mut dks: Vec<Value> = Vec::new();
    for i in 0..DKS_SLOTS {
        match kb.read_dks(i) {
            Ok(d) => {
                if !d.is_empty() {
                    dks.push(json!({
                        "index": d.index,
                        "actions": d.actions.iter().map(|a| a.to_json()).collect::<Vec<_>>(),
                    }));
                }
            }
            Err(_) => break,
        }
    }

    // Macros : une exception remplace tout par `[{"error": …}]` (Python).
    let macros: Value = match kb.read_macro_steps() {
        Ok(steps) => json!(
            steps
                .iter()
                .map(|slot| json!(slot.iter().map(|s| s.to_json()).collect::<Vec<_>>()))
                .collect::<Vec<_>>()
        ),
        Err(exc) => json!([{ "error": exc.to_string() }]),
    };

    let proto_version = safe(kb.protocol_version(), 0u16);
    // Géométrie du board extraite avant les lectures mutables : `kb.spec`
    // emprunte `kb` immuablement, or `read_*` exige `&mut`.
    let spec_name = kb.spec.name.clone();
    let spec_pid = kb.spec.product_id;
    let spec_rows = kb.spec.rows;
    let spec_cols = kb.spec.cols;
    let spec_total = kb.spec.total_keys();
    let spec_form: &'static str = kb.spec.form_factor().as_str();
    let spec_verified = kb.spec.verified;

    // Lecture une fois dans des locaux pour que la carte de capacités puisse
    // distinguer « le board a répondu » de « le board n'a rien renvoyé ».
    //
    // Quirk du Python miré à l'identique : `safe(fn)` sans défaut renvoie
    // `{"error": msg}` en cas d'échec — donc `config_light is not None` est
    // toujours vrai, et les capacités light/box/dead/feature le sont aussi.
    let config_colors: Value = match kb.read_all_key_colors() {
        Ok(colors) => json!(colors.iter().map(|c| json!([c[0], c[1], c[2]])).collect::<Vec<_>>()),
        Err(_) => json!([]),
    };
    let config_light = match kb.read_light_info() {
        Ok(info) => info.to_json(),
        Err(exc) => json!({ "error": exc.to_string() }),
    };
    let config_box = match kb.read_box_light() {
        Ok(b) => b.to_json(),
        Err(exc) => json!({ "error": exc.to_string() }),
    };
    let config_dead = match kb.read_dead_band() {
        Ok(d) => d.to_json(),
        Err(exc) => json!({ "error": exc.to_string() }),
    };
    let config_feature = match kb.read_feature() {
        Ok(f) => f.to_json(),
        Err(exc) => json!({ "error": exc.to_string() }),
    };

    // Ce que ce board précis a réellement répondu (Python : `caps`).
    let caps = json!({
        "light": !config_light.is_null(),
        "box_light": !config_box.is_null(),
        "dead_band": !config_dead.is_null(),
        "feature": !config_feature.is_null(),
        // Python : `bool(advanced) or advanced == []` — toujours vrai ; la
        // tautologie est mirée telle quelle.
        "advanced_keys": true,
        "dks": true,
        "macros": !macros
            .get(0)
            .map(|m| m.is_object() && m.get("error").is_some())
            .unwrap_or(false),
        "key_colors": config_colors.as_array().map(|a| !a.is_empty()).unwrap_or(false),
    });

    Ok(json!({
        "actuation": kb.read_actuation_bulk(0, None).map_err(|e| e.to_string())?,
        "rapid_trigger": kb
            .read_rapid_trigger_bulk(0, None)
            .map_err(|e| e.to_string())?
            .iter()
            .map(|rt| serde_json::to_value(rt).unwrap_or(Value::Null))
            .collect::<Vec<_>>(),
        "key_colors": config_colors,
        "light": config_light,
        "box_light": config_box,
        "dead_band": config_dead,
        "feature": config_feature,
        "game_mode": safe(kb.read_game_mode(), 0u8),
        "bottom_optimize": safe(kb.read_bottom_optimize(), 0u8),
        "layers": layers,
        "advanced_keys": advanced,
        "dks": dks,
        "macros": macros,
        "protocol_version": proto_version,
        "protocol_version_known":
            proto_version == u16::from(crate::protocol::KNOWN_PROTOCOL_VERSION),
        "macro_count": safe(kb.macro_count(), 0u8),
        "macro_buffer_size": safe(kb.macro_buffer_size(), 0u16),
        // Quel board, et combien on peut lui faire confiance.
        "board": spec_name,
        "product_id": format!("{:#06x}", spec_pid),
        "rows": spec_rows,
        "cols": spec_cols,
        "matrix_layers": spec_layers,
        "total_keys": spec_total,
        "form_factor": spec_form,
        "board_verified": spec_verified,
        // Slots de matrice qui portent réellement un switch, d'après les
        // drapeaux de calibration du firmware (Python : `populated_mask`).
        "populated": kb.populated_mask(),
        // Miroir exact du garde de `Mad68._check` : firmware confirmé ET modèle
        // confirmé, sauf déverrouillage manuel de ce board.
        "writes_allowed": (kb.firmware_verified() && spec_verified) || kb.allow_unverified,
        "board_unlocked": crate::devices::is_unlocked(spec_pid),
        "capabilities": caps,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("openmad-apiconfig-{name}"));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn onboard_path_sits_beside_profiles() {
        let dir = tmp_dir("path");
        let profiles = dir.join("profiles");
        assert_eq!(onboard_path(&profiles), dir.join("onboard.json"));
    }

    #[test]
    fn read_onboard_missing_file_is_default_doc() {
        let dir = tmp_dir("read-missing");
        let doc = read_onboard(&dir.join("profiles"));
        assert_eq!(doc["profile"], Value::Null);
        assert_eq!(doc["committed_utc"], Value::Null);
    }

    #[test]
    fn read_onboard_corrupt_file_is_default_doc() {
        let dir = tmp_dir("read-corrupt");
        std::fs::write(dir.join("onboard.json"), b"{pas du json").unwrap();
        let doc = read_onboard(&dir.join("profiles"));
        assert_eq!(doc["profile"], Value::Null);
    }

    #[test]
    fn write_onboard_roundtrips() {
        let dir = tmp_dir("write");
        let state = write_onboard(&dir.join("profiles"), "Mon Profil").unwrap();
        assert_eq!(state["profile"], "Mon Profil");
        assert!(state["committed_utc"].as_str().unwrap().ends_with("+00:00"));
        // Relecture via read_onboard : même document.
        let again = read_onboard(&dir.join("profiles"));
        assert_eq!(again["profile"], "Mon Profil");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn keymap_status_json_has_python_keys() {
        let ks = crate::profile::KeymapStatus {
            has_keymap: true,
            matches: false,
            keys_differ: 3,
            incompatible: false,
            reason: String::new(),
        };
        let v = keymap_status_json(&ks);
        assert_eq!(v["has_keymap"], true);
        assert_eq!(v["keys_differ"], 3);
        assert_eq!(v["reason"], "");
    }

    #[test]
    fn device_identity_is_an_object_either_way() {
        // Sans clavier branché (CI) : `present: false` + raison ; avec : le
        // board détecté. Dans les deux cas, les clés communes sont présentes.
        let v = device_identity();
        assert!(v.is_object());
        assert!(v.get("present").is_some());
        assert!(v.get("vendor_id").is_some());
        assert_eq!(v["vendor_id"], format!("{:#06x}", crate::protocol::VENDOR_ID));
    }

    #[test]
    fn classify_keymaps_groups_same_differs_none() {
        let dir = tmp_dir("overview");
        let profiles = dir.join("profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        // Trois profils : même keymap, keymap différent, sans keymap.
        std::fs::write(profiles.join("a.json"), r#"{"keymap_hex": "abcd"}"#).unwrap();
        std::fs::write(profiles.join("b.json"), r#"{"keymap_hex": "eeee"}"#).unwrap();
        std::fs::write(profiles.join("c.json"), r#"{"name": "c"}"#).unwrap();
        // Fichier illisible : ignoré (Python : continue).
        std::fs::write(profiles.join("broken.json"), b"{").unwrap();
        // Fichier non-JSON : ignoré aussi.
        std::fs::write(profiles.join("notes.txt"), b"x").unwrap();

        let (same, differ, none) = classify_keymaps(&profiles, "abcd");
        assert_eq!(same, vec!["a".to_string()]);
        assert_eq!(differ, vec!["b".to_string()]);
        assert_eq!(none, vec!["c".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }
}