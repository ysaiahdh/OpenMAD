//! Routes POST « device & features » du HUD (lot 2b-2).
//!
//! Miroir des handlers de `src/mad68/hud.py` (`_dispatch`) : actuation, rapid
//! trigger, éclairage, couleurs de touches, dead band, features, game mode,
//! bottom optimize, touches avancées, keycodes, macros, gain LED, calibration,
//! réinitialisation d'usine, déverrouillage de board et application de profil.
//!
//! Conventions communes (héritées de `do_POST` de Python) :
//! - champ numérique absent → `KeyError` → 404 (`req_num`/`req_int`/`req_bool`) ;
//! - champ de type invalide → `ValueError` → 400 ;
//! - toute écriture HID passe par [`Sampler::submit`] / `submit_timeout`
//!   (le thread HTTP ne touche jamais le transport directement) ;
//! - les routes qui renvoient `None` côté Python renvoient [`Value::Null`].

use std::time::Duration;

use serde_json::{json, Value};

use crate::device::{Mad68, RapidTrigger};
use crate::features::{AdvancedKey, BoxLight, DeadBand, KeyboardFeature, LightInfo, MacroStep, MacroStepKind};
use crate::profile::Profile;
use crate::protocol::{AdvancedKeyMode, Cmd, FlashOp, Vendor};
use crate::timestamp::{utc_backup_stamp, utc_now_iso};

use super::api_config::connected_pid;
use super::api_profiles::safe_profile_name;
use super::sampler::Sampler;
use super::server::{
    hex, opt_int, opt_num, opt_str, py_truthy, read_json_file, req_bool, req_int, req_num,
    write_json_file, HttpError,
};

/// Timeout explicite le plus fréquent des routes device (Python :
/// `s.submit(…, timeout=40)`).
const T40: Duration = Duration::from_secs(40);
/// `timeout=30` (preview LED, application de profil, lighting).
const T30: Duration = Duration::from_secs(30);
/// `timeout=60` (keymap, wipe d'usine, calibration).
const T60: Duration = Duration::from_secs(60);

/// Arrondi à 3 décimales comme `_persist_gain` de Python
/// (`round(gain[i], 3)`).
fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

/// Chemin du fichier de persistance du gain LED (à côté des profils).
fn gain_file(profile_dir: &std::path::Path) -> std::path::PathBuf {
    profile_dir
        .parent()
        .map(|p| p.join("led_gain.json"))
        .unwrap_or_else(|| profile_dir.join("led_gain.json"))
}

/// Snapshot minimal écrit juste avant une opération destructrice (Python :
/// `_emergency_backup`). Renvoie le chemin du fichier écrit.
pub fn emergency_backup(kb: &mut Mad68, profile_dir: &std::path::Path) -> Result<String, String> {
    let stamp = utc_backup_stamp();
    let backups = profile_dir
        .parent()
        .map(|p| p.join("backups"))
        .unwrap_or_else(|| profile_dir.join("backups"));
    let dest = backups.join(format!("pre-factory-reset-{stamp}.json"));

    // Toutes les lectures peuvent échouer : l'exception remonte et la route
    // répond 400 sans rien effacer (Python : `s.submit(…)` avant le wipe).
    let keymap_hex = hex(&kb.read_keymap().map_err(|e| e.to_string())?);
    let macros_hex = hex(&kb.read_macros().map_err(|e| e.to_string())?);
    let actuation = kb.read_actuation_bulk(0, None).map_err(|e| e.to_string())?;
    let rapid_trigger: Vec<Value> = kb
        .read_rapid_trigger_bulk(0, None)
        .map_err(|e| e.to_string())?
        .iter()
        .map(|r| serde_json::to_value(r).unwrap_or(Value::Null))
        .collect();
    let mut advanced_keys: Vec<Value> = Vec::new();
    for i in 0..crate::profile::ADVANCED_KEY_SLOTS as u8 {
        advanced_keys.push(
            kb.read_advanced_key(i)
                .map(|ak| ak.to_json())
                .map_err(|e| e.to_string())?,
        );
    }
    let key_colors: Vec<Value> = kb
        .read_all_key_colors()
        .map_err(|e| e.to_string())?
        .iter()
        .map(|c| json!([c[0], c[1], c[2]]))
        .collect();
    let light = kb.read_light_info().map_err(|e| e.to_string())?.to_json();

    let data = json!({
        "captured_utc": utc_now_iso(),
        "note": "taken automatically immediately before a factory reset",
        "keymap_hex": keymap_hex,
        "macros_hex": macros_hex,
        "actuation": actuation,
        "rapid_trigger": rapid_trigger,
        "advanced_keys": advanced_keys,
        "key_colors": key_colors,
        "light": light,
    });
    write_json_file(&dest, &data)?;
    Ok(dest.to_string_lossy().to_string())
}

/// Conversion d'une étape de macro JSON (Python : `_macro_step`).
///
/// `kind` inconnu → `ValueError` → 400. Les champs optionnels suivent la
/// vérité Python : `int(d.get("delay_ms", 0))` élève si la valeur est
/// présente mais non convertible.
pub fn macro_step_from_value(d: &Value) -> Result<MacroStep, HttpError> {
    let kind = d.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    match kind {
        "text" => {
            // Python : `str(d.get("text", ""))` — n'importe quelle valeur
            // devient sa chaîne ; les types JSON non textuels sont rendus tels
            // quels (les nombres via leur notation décimale).
            let text = match d.get("text") {
                None | Some(Value::Null) => String::new(),
                Some(v) => match v {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    Value::Bool(b) => b.to_string(),
                    _ => String::new(),
                },
            };
            Ok(MacroStep::text(text))
        }
        "delay" => {
            let ms = match d.get("delay_ms") {
                None | Some(Value::Null) => 0,
                Some(v) => py_int_or(v)?,
            };
            // Troncature bornée : l'encodage final clampe déjà à 65279 ms
            // (Python : `_encode_delay`), mais `MacroStep.delay_ms` est un
            // `u16` ici.
            Ok(MacroStep::delay(ms.clamp(0, i64::from(u16::MAX)) as u16))
        }
        "tap" => Ok(MacroStep::press(MacroStepKind::Tap, keycode_or(d)? as u16)),
        "down" => Ok(MacroStep::press(MacroStepKind::Down, keycode_or(d)? as u16)),
        "up" => Ok(MacroStep::press(MacroStepKind::Up, keycode_or(d)? as u16)),
        other => Err(HttpError::BadRequest(format!(
            "unknown macro step kind '{other}'"
        ))),
    }
}

/// `int(d.get("keycode", 0))` à la Python (absent → 0, invalide → 400).
fn keycode_or(d: &Value) -> Result<i64, HttpError> {
    match d.get("keycode") {
        None | Some(Value::Null) => Ok(0),
        Some(v) => py_int_or(v),
    }
}

/// Conversion `int` stricte avec erreur 400 formatée Python.
fn py_int_or(v: &Value) -> Result<i64, HttpError> {
    super::server::py_int(v)
        .ok_or_else(|| HttpError::BadRequest("could not convert to int".to_string()))
}
// ---------------------------------------------------------------------------
// Routes d'écriture device
// ---------------------------------------------------------------------------

/// `POST /api/actuation` (Python : `/api/actuation`).
///
/// `all: true` → une écriture bulk de tout le board ; sinon une touche
/// (`row`, `col`). Le bulk renvoie `{"packets": n}`, la touche simple renvoie
/// `None` (Python : `write_actuation_mm` ne renvoie rien).
pub fn actuation(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let mm = req_num(d, "mm")?;
    if py_truthy(d.get("all")) {
        sampler
            .submit_timeout(
                move |kb| {
                    let packets = kb
                        .write_actuation_bulk(&vec![mm; kb.total_keys()], 0, FlashOp::Normal)
                        .map_err(|e| e.to_string())?;
                    Ok(json!({ "packets": packets }))
                },
                super::sampler::DEFAULT_JOB_TIMEOUT,
            )
            .map_err(HttpError::BadRequest)
    } else {
        let row = req_int(d, "row")? as u8;
        let col = req_int(d, "col")? as u8;
        sampler
            .submit_timeout(
                move |kb| {
                    kb.write_actuation_mm(row, col, mm).map_err(|e| e.to_string())?;
                    Ok(Value::Null)
                },
                super::sampler::DEFAULT_JOB_TIMEOUT,
            )
            .map_err(HttpError::BadRequest)
    }
}

/// `POST /api/rapid-trigger` (Python : `/api/rapid-trigger`).
pub fn rapid_trigger(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let enabled = req_bool(d, "enabled")?;
    let press = req_num(d, "press_mm")?;
    let release = req_num(d, "release_mm")?;
    if py_truthy(d.get("all")) {
        sampler
            .submit_timeout(
                move |kb| {
                    // Les colonnes/lignes viennent du board actuel : seules les
                    // valeurs changent (Python conserve `r.row`/`r.col`).
                    let cur = kb
                        .read_rapid_trigger_bulk(0, None)
                        .map_err(|e| e.to_string())?;
                    let new: Vec<RapidTrigger> = cur
                        .iter()
                        .map(|r| RapidTrigger {
                            row: r.row,
                            col: r.col,
                            enabled,
                            press_mm: press,
                            release_mm: release,
                        })
                        .collect();
                    let packets = kb
                        .write_rapid_trigger_bulk(&new, 0, FlashOp::Normal)
                        .map_err(|e| e.to_string())?;
                    Ok(json!({ "packets": packets }))
                },
                super::sampler::DEFAULT_JOB_TIMEOUT,
            )
            .map_err(HttpError::BadRequest)
    } else {
        let row = req_int(d, "row")? as u8;
        let col = req_int(d, "col")? as u8;
        sampler
            .submit_timeout(
                move |kb| {
                    kb.write_rapid_trigger(&RapidTrigger {
                        row,
                        col,
                        enabled,
                        press_mm: press,
                        release_mm: release,
                    })
                    .map_err(|e| e.to_string())?;
                    Ok(Value::Null)
                },
                super::sampler::DEFAULT_JOB_TIMEOUT,
            )
            .map_err(HttpError::BadRequest)
    }
}

/// `POST /api/light` (Python : `/api/light`).
pub fn light(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let info = LightInfo {
        effect: req_int(d, "effect")? as u8,
        speed: req_int(d, "speed")? as u8,
        r: req_int(d, "r")? as u8,
        g: req_int(d, "g")? as u8,
        b: req_int(d, "b")? as u8,
        brightness: req_int(d, "brightness")? as u8,
    };
    sampler
        .submit_timeout(
            move |kb| {
                kb.write_light_info(&info).map_err(|e| e.to_string())?;
                Ok(Value::Null)
            },
            super::sampler::DEFAULT_JOB_TIMEOUT,
        )
        .map_err(HttpError::BadRequest)
}

/// `POST /api/box-light` (Python : `/api/box-light`).
pub fn box_light(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let box_light = BoxLight {
        mode: req_int(d, "mode")? as u8,
        colorful: req_int(d, "colorful")? as u8,
        brightness: req_int(d, "brightness")? as u8,
        speed: req_int(d, "speed")? as u8,
    };
    sampler
        .submit_timeout(
            move |kb| {
                kb.write_box_light(&box_light).map_err(|e| e.to_string())?;
                Ok(Value::Null)
            },
            super::sampler::DEFAULT_JOB_TIMEOUT,
        )
        .map_err(HttpError::BadRequest)
}

/// `POST /api/key-colors` (Python : `/api/key-colors`).
pub fn key_colors(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let rgb = [
        req_int(d, "r")? as u8,
        req_int(d, "g")? as u8,
        req_int(d, "b")? as u8,
    ];
    if py_truthy(d.get("all")) {
        sampler
            .submit_timeout(
                move |kb| {
                    let packets = kb
                        .write_all_key_colors(&vec![rgb; kb.total_keys()])
                        .map_err(|e| e.to_string())?;
                    Ok(json!({ "packets": packets }))
                },
                super::sampler::DEFAULT_JOB_TIMEOUT,
            )
            .map_err(HttpError::BadRequest)
    } else {
        let row = req_int(d, "row")? as u8;
        let col = req_int(d, "col")? as u8;
        sampler
            .submit_timeout(
                move |kb| {
                    kb.write_key_colors(row, col, &[rgb])
                        .map_err(|e| e.to_string())?;
                    Ok(Value::Null)
                },
                super::sampler::DEFAULT_JOB_TIMEOUT,
            )
            .map_err(HttpError::BadRequest)
    }
}

/// `POST /api/dead-band` (Python : `/api/dead-band`).
pub fn dead_band(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let band = DeadBand {
        top_mm: req_num(d, "top_mm")?,
        bottom_mm: req_num(d, "bottom_mm")?,
    };
    sampler
        .submit_timeout(
            move |kb| {
                kb.write_dead_band(&band).map_err(|e| e.to_string())?;
                Ok(Value::Null)
            },
            super::sampler::DEFAULT_JOB_TIMEOUT,
        )
        .map_err(HttpError::BadRequest)
}

/// `POST /api/feature` (Python : `/api/feature`) — les cinq drapeaux sont
/// exigés (Python lit `d["rgb_area"]` etc. sans défaut).
pub fn feature(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let f = KeyboardFeature {
        rgb_area: req_int(d, "rgb_area")? as u8,
        wasd_switch: req_int(d, "wasd_switch")? as u8,
        mac_switch: req_int(d, "mac_switch")? as u8,
        win_lock: req_int(d, "win_lock")? as u8,
        nkro_switch: req_int(d, "nkro_switch")? as u8,
    };
    sampler
        .submit_timeout(
            move |kb| {
                kb.write_feature(&f).map_err(|e| e.to_string())?;
                Ok(Value::Null)
            },
            super::sampler::DEFAULT_JOB_TIMEOUT,
        )
        .map_err(HttpError::BadRequest)
}

/// `POST /api/game-mode` (Python : `/api/game-mode`).
pub fn game_mode(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let value = req_int(d, "value")? as u8;
    sampler
        .submit_timeout(
            move |kb| {
                kb.write_game_mode(value).map_err(|e| e.to_string())?;
                Ok(Value::Null)
            },
            super::sampler::DEFAULT_JOB_TIMEOUT,
        )
        .map_err(HttpError::BadRequest)
}

/// `POST /api/bottom-optimize` (Python : `/api/bottom-optimize`).
pub fn bottom_optimize(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let value = req_int(d, "value")? as u8;
    sampler
        .submit_timeout(
            move |kb| {
                kb.write_bottom_optimize(value).map_err(|e| e.to_string())?;
                Ok(Value::Null)
            },
            super::sampler::DEFAULT_JOB_TIMEOUT,
        )
        .map_err(HttpError::BadRequest)
}

/// `POST /api/advanced-key` (Python : `/api/advanced-key`).
///
/// `mode` est un id d'enum (`AdvancedKeyMode(int(d["mode"]))`) : inconnu →
/// `ValueError` → 400. Les champs optionnels valent 0 par défaut ;
/// `rs_apc_lv` est un u16 sur le fil (Python : entier arbitraire, masqué à
/// l'encodage — la troncature ici est équivalente).
pub fn advanced_key(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let index = req_int(d, "index")? as u8;
    let mode_id = req_int(d, "mode")?;
    let mode = AdvancedKeyMode::from_id(mode_id.clamp(0, 255) as u8).ok_or_else(|| {
        HttpError::BadRequest(format!("unknown advanced-key mode {mode_id}"))
    })?;
    let ak = AdvancedKey {
        index,
        mode,
        id: opt_int(d, "id", 0)? as u8,
        rs_apc_lv: opt_int(d, "rs_apc_lv", 0)? as u16,
        gapc_sw: opt_int(d, "gapc_sw", 0)? as u8,
        rt_sw: opt_int(d, "rt_sw", 0)? as u8,
        key1_row: opt_int(d, "key1_row", 0)? as u8,
        key1_col: opt_int(d, "key1_col", 0)? as u8,
        key2_row: opt_int(d, "key2_row", 0)? as u8,
        key2_col: opt_int(d, "key2_col", 0)? as u8,
        layer: opt_int(d, "layer", 0)? as u8,
    };
    sampler
        .submit_timeout(
            move |kb| {
                kb.write_advanced_key(&ak).map_err(|e| e.to_string())?;
                Ok(Value::Null)
            },
            super::sampler::DEFAULT_JOB_TIMEOUT,
        )
        .map_err(HttpError::BadRequest)
}

/// `POST /api/keycode` (Python : `/api/keycode`).
///
/// Écrit le keycode sur le board **et** reflète le keymap dans le document du
/// profil édité (sinon l'édition serait annulée à la prochaine application du
/// keymap du profil). L'échec du mirror est ignoré : l'écriture board a déjà
/// réussi (Python : `except Exception: pass`).
pub fn keycode(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let layer = req_int(d, "layer")? as u8;
    let row = req_int(d, "row")? as u8;
    let col = req_int(d, "col")? as u8;
    let kc = req_int(d, "keycode")? as u16;
    let prof_name = opt_str(d, "profile");
    let profile_dir = sampler.profile_dir.clone();

    sampler
        .submit_timeout(
            move |kb| {
                kb.write_keycode(layer, row, col, kc)
                    .map_err(|e| e.to_string())?;
                if let Some(name) = prof_name.as_deref() {
                    if let Ok(safe_name) = safe_profile_name(name) {
                        let path = profile_dir.join(format!("{safe_name}.json"));
                        if path.exists() {
                            if let Ok(map) = kb.read_keymap() {
                                if let Ok(mut doc) = read_json_file(&path) {
                                    doc["keymap_hex"] = json!(hex(&map));
                                    let _ = write_json_file(&path, &doc);
                                }
                            }
                        }
                    }
                }
                Ok(json!(true))
            },
            super::sampler::DEFAULT_JOB_TIMEOUT,
        )
        .map_err(HttpError::BadRequest)
}

// ---------------------------------------------------------------------------
// Gain LED, flash, opérations dangereuses, macros, déverrouillage, application
// ---------------------------------------------------------------------------

/// `GET /api/led-gain` (Python : lecture de `proto.LED_CHANNEL_GAIN`).
pub fn led_gain_get() -> Value {
    let g = crate::protocol::current_channel_gain();
    json!({ "r": g[0], "g": g[1], "b": g[2] })
}

/// `POST /api/led-gain` (Python : `/api/led-gain`).
///
/// Calibration couleur en direct : le gain temps réel s'applique dès la très
/// prochaine écriture (Python : réassignation du global de module). `preview`
/// repeint tout le board avec la couleur donnée ; `persist` écrit le gain sur
/// disque.
///
/// Différence assumée avec Python : `_persist_gain` réécrit le source de
/// `protocol.py` ; ici le gain est écrit dans `led_gain.json` à côté des
/// profils, rechargé au démarrage (`hud::load_persisted_gain`). Como en Python,
/// le booléen `persisted` renvoyé reflète la demande, pas le succès de
/// l'écriture disque.
pub fn led_gain_post(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let r = opt_num(d, "r", 1.0)?;
    let g = opt_num(d, "g", 1.0)?;
    let b = opt_num(d, "b", 1.0)?;
    crate::protocol::set_channel_gain([r, g, b]);

    if py_truthy(d.get("preview")) {
        let preview = d
            .get("preview")
            .filter(|v| v.is_object())
            .ok_or_else(|| HttpError::BadRequest("preview must be an object".to_string()))?;
        let pr = req_int(preview, "r")? as u8;
        let pg = req_int(preview, "g")? as u8;
        let pb = req_int(preview, "b")? as u8;
        let bright_max = i64::from(crate::protocol::BRIGHTNESS_MAX);
        let bright = opt_int(d, "brightness", bright_max)?.min(bright_max) as u8;
        sampler
            .submit_timeout(
                move |kb| {
                    kb.write_light_info(&LightInfo {
                        effect: crate::profile::PER_KEY_EFFECT,
                        speed: 0,
                        r: pr,
                        g: pg,
                        b: pb,
                        brightness: bright,
                    })
                    .map_err(|e| e.to_string())?;
                    kb.write_all_key_colors(&vec![[pr, pg, pb]; kb.total_keys()])
                        .map_err(|e| e.to_string())?;
                    Ok(json!(true))
                },
                T30,
            )
            .map_err(HttpError::BadRequest)?;
    }

    let persisted = py_truthy(d.get("persist"));
    if persisted {
        let _ = write_json_file(
            &gain_file(&sampler.profile_dir),
            &json!({ "r": round3(r), "g": round3(g), "b": round3(b) }),
        );
    }
    Ok(json!({ "gain": [r, g, b], "persisted": persisted }))
}

/// `POST /api/save-flash` (Python : `/api/save-flash`).
///
/// `what == "lighting"` → sauvegarde de l'éclairage seul (30 s) ; sinon
/// commit complet du keymap/actionnement en flash (60 s). Les deux branches
/// renvoient `None` côté Python → [`Value::Null`].
pub fn save_flash(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let what = opt_str(d, "what").unwrap_or_else(|| "he".to_string());
    if what == "lighting" {
        sampler
            .submit_timeout(
                |kb| {
                    kb.save_lighting().map_err(|e| e.to_string())?;
                    Ok(Value::Null)
                },
                T30,
            )
    } else {
        sampler
            .submit_timeout(
                |kb| {
                    kb.commit_to_flash().map_err(|e| e.to_string())?;
                    Ok(Value::Null)
                },
                T60,
            )
    }
    .map_err(HttpError::BadRequest)
}

/// `POST /api/calibrate` (Python : `/api/calibrate`).
///
/// La seule opération qui peut vraiment dégrader un board Hall : porte
/// `dangerous` + confirmation tapée, comme la réinitialisation d'usine.
pub fn calibrate(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let action = d.get("action").and_then(|v| v.as_str()).unwrap_or("");
    if action != "start" && action != "finish" {
        return Err(HttpError::BadRequest(
            "action must be 'start' or 'finish'".to_string(),
        ));
    }
    if d.get("confirm").and_then(|v| v.as_str()) != Some("CALIBRATE") {
        return Err(HttpError::BadRequest(
            "calibration needs confirm == 'CALIBRATE'".to_string(),
        ));
    }
    let sub = if action == "start" {
        Vendor::CALIBRATION_START
    } else {
        Vendor::CALIBRATION_FINISH
    };
    let action = action.to_string();
    sampler
        .submit_timeout(
            move |_kb| {
                // Handle « dangerous » dédié : le handle du sampler n'est pas
                // ouvert pour les écritures de calibration (Python :
                // `_M(writes=True, dangerous=True)` dans le job).
                let mut danger = Mad68::new(true, true, 1000, None, false);
                danger.open().map_err(|e| e.to_string())?;
                // Le résultat du job est ignoré : la route renvoie l'action.
                danger
                    .vendor_set(sub, &[])
                    .map(|_| Value::Null)
                    .map_err(|e| e.to_string())
            },
            T60,
        )
        .map_err(HttpError::BadRequest)?;
    Ok(json!(action))
}

/// `POST /api/factory-reset` (Python : `/api/factory-reset`).
///
/// Volontairement inconfortable : confirmation tapée, snapshot d'abord (pour
/// qu'il y ait un chemin de retour), puis wipe via le transport dangerous.
pub fn factory_reset(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    if d.get("confirm").and_then(|v| v.as_str()) != Some("ERASE") {
        return Err(HttpError::BadRequest(
            "factory reset needs confirm == 'ERASE'".to_string(),
        ));
    }
    let profile_dir = sampler.profile_dir.clone();
    // Snapshot first so there is a way back (Python : timeout 120 s).
    let backup = sampler
        .submit_timeout(
            move |kb| emergency_backup(kb, &profile_dir).map(Value::String),
            Duration::from_secs(120),
        )
        .map_err(HttpError::BadRequest)?;
    sampler
        .submit_timeout(
            |_kb| {
                let mut danger = Mad68::new(true, true, 1000, None, false);
                danger.open().map_err(|e| e.to_string())?;
                danger
                    .cmd(Cmd::EEPROM_RESET, &[])
                    .map(|_| Value::Null)
                    .map_err(|e| e.to_string())
            },
            T60,
        )
        .map_err(HttpError::BadRequest)?;
    Ok(json!({ "backup": backup }))
}

/// `POST /api/macro/set` (Python : `/api/macro/set`).
pub fn macro_set(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let index = req_int(d, "index")? as usize;
    let steps_val = match d.get("steps") {
        None | Some(Value::Null) => Vec::new(),
        Some(v) if py_truthy(Some(v)) => v
            .as_array()
            .cloned()
            .ok_or_else(|| HttpError::BadRequest("steps must be a list".to_string()))?,
        Some(_) => Vec::new(),
    };
    let mut steps: Vec<MacroStep> = Vec::new();
    for item in &steps_val {
        steps.push(macro_step_from_value(item)?);
    }
    sampler
        .submit_timeout(move |kb| {
            kb.write_macro_slot(index, &steps).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }, T40)
        .map_err(HttpError::BadRequest)
}

/// `POST /api/macro/clear` (Python : `/api/macro/clear`).
pub fn macro_clear(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let index = req_int(d, "index")? as usize;
    sampler
        .submit_timeout(move |kb| {
            kb.write_macro_slot(index, &[]).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }, T40)
        .map_err(HttpError::BadRequest)
}

/// `POST /api/board/unlock` (Python : `/api/board/unlock`).
///
/// Volontairement inconfortable comme la réinitialisation d'usine :
/// confirmation tapée (`I UNDERSTAND`), pas une case à cocher. Écrire avec des
/// offsets de paquets que personne n'a confirmés sur ce modèle est exactement
/// le risque que la porte existe pour couvrir.
pub fn board_unlock(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    // `int(d.get("product_id") or 0) or _connected_pid()` de Python.
    let provided: i64 = match d.get("product_id") {
        None => 0,
        Some(v) if py_truthy(Some(v)) => {
            super::server::py_int(v)
                .ok_or_else(|| HttpError::BadRequest("product_id must be an int".to_string()))?
        }
        Some(_) => 0,
    };
    let pid = if provided != 0 {
        provided as u16
    } else {
        connected_pid()
    };
    // `bool(d.get("enabled", True))` : absent → vrai.
    let on = super::server::opt_py_bool(d, "enabled", true);
    if on && d.get("confirm").and_then(|v| v.as_str()) != Some("I UNDERSTAND") {
        return Err(HttpError::BadRequest(
            "unlocking needs confirm == 'I UNDERSTAND'".to_string(),
        ));
    }
    crate::devices::set_unlocked(pid, on);
    let save_path = sampler
        .profile_dir
        .parent()
        .map(|p| p.join("unlocked_boards.json"))
        .unwrap_or_else(|| sampler.profile_dir.join("unlocked_boards.json"));
    crate::devices::save_unlocked(&save_path)
        .map_err(|e| HttpError::BadRequest(e.to_string()))?;
    Ok(json!({
        "product_id": format!("{pid:#06x}"),
        "unlocked": crate::devices::is_unlocked(pid),
    }))
}

/// `POST /api/apply-profile` (Python : `/api/apply-profile`).
///
/// Le nom doit exister dans les profils disponibles ; `persist` (défaut faux)
/// écrit en ERASE_AND_WRITE. Le profil actif est mis à jour après application.
pub fn apply_profile(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let name = opt_str(d, "profile").unwrap_or_default();
    if !sampler.available_profiles().contains(&name) {
        return Err(HttpError::BadRequest("unknown profile".to_string()));
    }
    let persist = py_truthy(d.get("persist"));
    let profile_dir = sampler.profile_dir.clone();
    // Le job tourne sur le thread device ; il a besoin du sampler pour poser
    // le profil actif (Python : `s.active_profile = name` dans la closure).
    let sampler_job = sampler.clone();
    sampler
        .submit_timeout(
            move |kb| {
                let prof = Profile::load(&profile_dir.join(format!("{name}.json")))
                    .map_err(|e| e.to_string())?;
                let packets = prof
                    .plan(kb, false)
                    .map_err(|e| e.to_string())?
                    .execute(kb, persist)
                    .map_err(|e| e.to_string())?;
                sampler_job.set_active_profile(Some(name.clone()));
                Ok(json!({ "packets": packets }))
            },
            T30,
        )
        .map_err(HttpError::BadRequest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round3_matches_python_round() {
        assert_eq!(round3(1.23456), 1.235);
        assert_eq!(round3(0.23), 0.23);
        assert_eq!(round3(-1.0), -1.0);
    }

    #[test]
    fn macro_step_text() {
        let s = macro_step_from_value(&json!({ "kind": "text", "text": "gg" })).unwrap();
        assert!(matches!(s.kind, MacroStepKind::Text));
        assert_eq!(s.text, "gg");
    }

    #[test]
    fn macro_step_text_defaults_to_empty() {
        let s = macro_step_from_value(&json!({ "kind": "text" })).unwrap();
        assert_eq!(s.text, "");
    }

    #[test]
    fn macro_step_delay() {
        let s = macro_step_from_value(&json!({ "kind": "delay", "delay_ms": 250 })).unwrap();
        assert!(matches!(s.kind, MacroStepKind::Delay));
        assert_eq!(s.delay_ms, 250);
        // Absent → 0 (Python : `int(d.get("delay_ms", 0))`).
        let s2 = macro_step_from_value(&json!({ "kind": "delay" })).unwrap();
        assert_eq!(s2.delay_ms, 0);
    }

    #[test]
    fn macro_step_press_kinds() {
        let tap = macro_step_from_value(&json!({ "kind": "tap", "keycode": 43 })).unwrap();
        assert!(matches!(tap.kind, MacroStepKind::Tap));
        assert_eq!(tap.keycode, 43);
        let down = macro_step_from_value(&json!({ "kind": "down" })).unwrap();
        assert!(matches!(down.kind, MacroStepKind::Down));
        assert_eq!(down.keycode, 0);
        let up = macro_step_from_value(&json!({ "kind": "up", "keycode": 9 })).unwrap();
        assert!(matches!(up.kind, MacroStepKind::Up));
    }

    #[test]
    fn macro_step_unknown_kind_is_400() {
        let err = macro_step_from_value(&json!({ "kind": "fly" })).unwrap_err();
        assert!(matches!(err, HttpError::BadRequest(_)));
    }

    #[test]
    fn macro_step_bad_keycode_is_400() {
        let err = macro_step_from_value(&json!({ "kind": "tap", "keycode": "abc" })).unwrap_err();
        assert!(matches!(err, HttpError::BadRequest(_)));
    }

    #[test]
    fn gain_file_sits_beside_profiles() {
        let dir = std::env::temp_dir().join("rustmad-devices-gain");
        let _ = std::fs::create_dir_all(&dir);
        let profiles = dir.join("profiles");
        assert_eq!(gain_file(&profiles), dir.join("led_gain.json"));
    }

    #[test]
    fn led_gain_get_mirrors_constant_without_override() {
        // Lecture seule : sans override actif (ou égal à la constante), la
        // réponse GET doit refléter `LED_CHANNEL_GAIN`.
        let v = led_gain_get();
        let g = crate::protocol::current_channel_gain();
        assert_eq!(v["r"], g[0]);
        assert_eq!(v["g"], g[1]);
        assert_eq!(v["b"], g[2]);
    }
}
