//! Routes POST/GET « profils & règles » du HUD (lot 2b-2).
//!
//! Miroir des handlers de profils de `src/mad68/hud.py` : lecture unitaire et
//! liste (`GET /api/profile`, `GET /api/profiles`), création (depuis le board
//! ou à partir de zéro), édition par patch, duplication, suppression,
//! renommage, onboard flashé, keymap (apply/capture), export/import, profil
//! par défaut du switcher et sauvegarde des règles.
//!
//! Convention d'erreur commune (héritée de `do_POST`) : nom de profil
//! invalide ou absent → `ValueError` → 400 ; fichier introuvable → 400 avec
//! le message Python (« profile 'X' does not exist ») ; `GET /api/profile`
//! absent → 404 `{"error": "no such profile"}`.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::profile::{default_profile, fit_key_colors, Profile, PROFILE_VERSION};
use crate::timestamp::utc_now_iso_seconds;

use super::api_config::{read_onboard, write_onboard};
use super::rules::sync_rule_for;
use super::sampler::Sampler;
use super::server::{
    opt_str, py_int, py_truthy, read_json_file, req_bool, req_int, req_num, write_json_file,
    HttpError,
};

/// Regex Python : `^[A-Za-z0-9][A-Za-z0-9 _-]{0,39}$`.
fn is_safe_name(name: &str) -> bool {
    let b = name.as_bytes();
    if b.is_empty() || b.len() > 40 {
        return false;
    }
    let first_ok = b[0].is_ascii_alphanumeric();
    let rest_ok = b[1..]
        .iter()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b' ' | b'_' | b'-'));
    first_ok && rest_ok
}

/// Validation du nom de profil : il devient un nom de fichier, donc boring et
/// sans chemin (Python : `_safe_profile_name`). Invalide → `ValueError` → 400.
pub fn safe_profile_name(name: &str) -> Result<String, HttpError> {
    let trimmed = name.trim();
    if !is_safe_name(trimmed) {
        return Err(HttpError::BadRequest(
            "profile name must be 1-40 chars of letters, digits, space, - or _".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Lecture du document d'un profil (BOM toléré), pour les routes qui ont déjà
/// résolu le chemin.
fn load_doc(path: &Path) -> Result<Value, HttpError> {
    read_json_file(path).map_err(HttpError::BadRequest)
}

/// Écriture d'un document de profil (indentation 2, comme Python).
fn save_doc(path: &Path, doc: &Value) -> Result<(), HttpError> {
    write_json_file(path, doc).map_err(HttpError::BadRequest)
}

/// `GET /api/profiles` (Python : `/api/profiles`). Une entrée par profil,
/// chaque chargement raté porté en `{"name", "error"}` plutôt que de faire
/// tomber toute la liste.
pub fn list(sampler: &Sampler) -> Value {
    let mut out: Vec<Value> = Vec::new();
    for name in sampler.available_profiles() {
        let path = sampler.profile_dir.join(format!("{name}.json"));
        match Profile::load(&path) {
            Ok(p) => out.push(json!({
                "name": name,
                "description": p.description,
                "actuation_default": p.actuation.default_mm,
                "actuation_overrides": p.actuation.overrides_mm.len(),
                "rt_overrides": p.rapid_trigger.overrides.len(),
                "rt_default": serde_json::to_value(p.rapid_trigger.default).unwrap_or(Value::Null),
                "has_keymap": p.keymap_hex.is_some(),
            })),
            Err(exc) => out.push(json!({ "name": name, "error": exc.to_string() })),
        }
    }
    json!({
        "profiles": out,
        "onboard": read_onboard(&sampler.profile_dir),
    })
}

/// `POST /api/profile/create` (Python : `/api/profile/create`) — capture du
/// board connecté. `include_keymap` vaut vrai par défaut ; le keymap capturé
/// ne s'applique que sur action délibérée, le stocker ne coûte rien.
pub fn create(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let name = safe_profile_name(d.get("name").and_then(|v| v.as_str()).unwrap_or(""))?;
    let dest = sampler.profile_dir.join(format!("{name}.json"));
    if dest.exists() && !py_truthy(d.get("overwrite")) {
        return Err(HttpError::BadRequest(format!(
            "profile '{name}' already exists"
        )));
    }
    let include_keymap = super::server::opt_py_bool(d, "include_keymap", true);
    let description = d
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    sampler
        .submit_timeout(
            move |kb| {
                // Défauts Python : include_lighting=True, include_advanced=True.
                let mut prof = Profile::from_device(
                    kb,
                    name.clone(),
                    include_keymap,
                    true,
                    true,
                    description.clone(),
                )
                .map_err(|e| e.to_string())?;
                prof.save(&dest).map_err(|e| e.to_string())?;
                Ok(json!({ "name": name }))
            },
            std::time::Duration::from_secs(40),
        )
        .map_err(HttpError::BadRequest)
}

/// `POST /api/profile/create-blank` (Python : `/api/profile/create-blank`).
pub fn create_blank(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let name = safe_profile_name(d.get("name").and_then(|v| v.as_str()).unwrap_or(""))?;
    let dest = sampler.profile_dir.join(format!("{name}.json"));
    if dest.exists() {
        return Err(HttpError::BadRequest(format!(
            "profile '{name}' already exists"
        )));
    }
    let mut prof = default_profile(&name);
    prof.description = d
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    prof.save(&dest).map_err(|e| HttpError::BadRequest(e.to_string()))?;
    Ok(json!({ "name": name }))
}

/// `POST /api/profile/duplicate` (Python : `/api/profile/duplicate`) — copie
/// du document brut, sans les triggers (le switcher gardera l'original).
pub fn duplicate(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let name = safe_profile_name(d.get("name").and_then(|v| v.as_str()).unwrap_or(""))?;
    let new = safe_profile_name(d.get("new_name").and_then(|v| v.as_str()).unwrap_or(""))?;
    let src = sampler.profile_dir.join(format!("{name}.json"));
    let dst = sampler.profile_dir.join(format!("{new}.json"));
    if !src.exists() {
        return Err(HttpError::BadRequest(format!(
            "profile '{name}' does not exist"
        )));
    }
    if dst.exists() {
        return Err(HttpError::BadRequest(format!(
            "profile '{new}' already exists"
        )));
    }
    let mut doc = load_doc(&src)?;
    doc["name"] = json!(new);
    if let Some(o) = doc.as_object_mut() {
        o.remove("triggers");
        o.remove("trigger_exe");
        o.remove("trigger_title");
    }
    save_doc(&dst, &doc)?;
    Ok(json!({ "name": new }))
}

/// `POST /api/profile/delete` (Python : `/api/profile/delete`).
pub fn delete(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let name = safe_profile_name(d.get("name").and_then(|v| v.as_str()).unwrap_or(""))?;
    let dest = sampler.profile_dir.join(format!("{name}.json"));
    if !dest.exists() {
        return Err(HttpError::BadRequest(format!(
            "profile '{name}' does not exist"
        )));
    }
    // Les références sont calculées avant la suppression (Python).
    let referenced = switcher_references(&sampler.profile_dir, &name);
    fs::remove_file(&dest).map_err(|e| HttpError::BadRequest(e.to_string()))?;
    if sampler.active_profile().as_deref() == Some(name.as_str()) {
        sampler.set_active_profile(None);
    }
    Ok(json!({ "deleted": name, "referenced_by_rules": referenced }))
}

/// `POST /api/profile/rename` (Python : `/api/profile/rename`).
pub fn rename(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let name = safe_profile_name(d.get("name").and_then(|v| v.as_str()).unwrap_or(""))?;
    let new = safe_profile_name(d.get("new_name").and_then(|v| v.as_str()).unwrap_or(""))?;
    let src = sampler.profile_dir.join(format!("{name}.json"));
    let dst = sampler.profile_dir.join(format!("{new}.json"));
    if !src.exists() {
        return Err(HttpError::BadRequest(format!(
            "profile '{name}' does not exist"
        )));
    }
    if dst.exists() {
        return Err(HttpError::BadRequest(format!(
            "profile '{new}' already exists"
        )));
    }
    let mut prof = Profile::load(&src).map_err(|e| HttpError::BadRequest(e.to_string()))?;
    prof.name = new.clone();
    prof.save(&dst).map_err(|e| HttpError::BadRequest(e.to_string()))?;
    fs::remove_file(&src).map_err(|e| HttpError::BadRequest(e.to_string()))?;
    if sampler.active_profile().as_deref() == Some(name.as_str()) {
        sampler.set_active_profile(Some(new.clone()));
    }
    // Les références sont calculées après le renommage : le switcher cite
    // encore l'ancien nom (Python).
    Ok(json!({
        "renamed": [name, new],
        "referenced_by_rules": switcher_references(&sampler.profile_dir, &name),
    }))
}

/// Quelles règles du switcher citent ce profil, pour avertir à la suppression
/// (Python : `_switcher_references`).
pub fn switcher_references(profile_dir: &Path, name: &str) -> Vec<String> {
    let cfg = profile_dir.parent().map(|p| p.join("switcher.json"));
    let Some(cfg) = cfg else { return Vec::new() };
    if !cfg.exists() {
        return Vec::new();
    }
    let Ok(data) = read_json_file(&cfg) else {
        return Vec::new();
    };
    let mut hits: Vec<String> = Vec::new();
    if data.get("default_profile").and_then(|v| v.as_str()) == Some(name) {
        hits.push("default_profile".to_string());
    }
    if let Some(rules) = data.get("rules").and_then(|v| v.as_array()) {
        for rule in rules {
            if rule.get("profile").and_then(|v| v.as_str()) == Some(name) {
                let exe = rule.get("exe").and_then(|v| v.as_str()).unwrap_or("");
                let title = rule
                    .get("title_contains")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                hits.push(if !exe.is_empty() {
                    exe.to_string()
                } else if !title.is_empty() {
                    title.to_string()
                } else {
                    "rule".to_string()
                });
            }
        }
    }
    hits
}
// ---------------------------------------------------------------------------
// Édition par patch (`POST /api/profile/edit`)
// ---------------------------------------------------------------------------

/// `doc[key]` objet, créé si absent (Python : `setdefault(key, {})`). Présent
/// mais non-object → `AttributeError` Python → 400.
fn ensure_obj(doc: &mut Value, key: &str) -> Result<(), HttpError> {
    match doc.get(key) {
        None => {
            doc[key] = json!({});
            Ok(())
        }
        Some(v) if v.is_object() => Ok(()),
        Some(_) => Err(HttpError::BadRequest(format!(
            "'{key}' section must be an object"
        ))),
    }
}

/// `doc.key_colors` en tableau RGB (Python : `_fit_colors` passe
/// `stored or []` à `fit_key_colors`).
fn doc_colors(doc: &Value) -> Vec<[u8; 3]> {
    let Some(arr) = doc.get("key_colors").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|c| {
            let a = c.as_array()?;
            if a.len() < 3 {
                return None;
            }
            Some([
                a[0].as_u64()? as u8,
                a[1].as_u64()? as u8,
                a[2].as_u64()? as u8,
            ])
        })
        .collect()
}

/// Écriture d'une couleur à un index, sémantique Python : négatif depuis la
/// fin, hors plage → `IndexError` → 400.
fn set_color_at(
    colors: &mut [[u8; 3]],
    index: i64,
    rgb: [u8; 3],
) -> Result<(), HttpError> {
    let len = colors.len() as i64;
    let idx = if index < 0 { len + index } else { index };
    if idx < 0 || idx as usize >= colors.len() {
        return Err(HttpError::BadRequest(format!(
            "key color index {index} out of range"
        )));
    }
    colors[idx as usize] = rgb;
    Ok(())
}

/// `{enabled, press_mm, release_mm}` validé (Python : construction du dict
/// rapid trigger dans les patches).
fn rt_spec_value(item: &Value) -> Result<Value, HttpError> {
    Ok(json!({
        "enabled": req_bool(item, "enabled")?,
        "press_mm": req_num(item, "press_mm")?,
        "release_mm": req_num(item, "release_mm")?,
    }))
}

/// Fusion par index d'une entrée (Python : `by_i[int(value["index"])] = value`
/// puis tri par index). `doc_key` vaut `tap_dance`, `dks` ou `advanced_keys`.
fn merge_by_index(doc: &mut Value, doc_key: &str, value: &Value) -> Result<(), HttpError> {
    let index = req_int(value, "index")?;
    let entries = doc
        .get(doc_key)
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut by_i: std::collections::BTreeMap<i64, Value> = std::collections::BTreeMap::new();
    for entry in entries {
        // Python : `{t["index"]: t for t in tds}` — index absent → KeyError → 400.
        let idx = py_int(entry.get("index").unwrap_or(&Value::Null)).ok_or_else(|| {
            HttpError::BadRequest(format!("'{doc_key}' entry without int index"))
        })?;
        by_i.insert(idx, entry);
    }
    by_i.insert(index, value.clone());
    doc[doc_key] = json!(by_i.values().collect::<Vec<_>>());
    Ok(())
}

/// `POST /api/profile/edit` (Python : `/api/profile/edit`).
///
/// Les profils sont la source de vérité : on patche le document, puis on le
/// pousse vers le clavier (`apply`, vrai par défaut) pour que ce qu'on ressent
/// corresponde à ce que dit le profil.
///
/// Différence assumée avec Python : le dictionnaire `patch` est itéré dans
/// l'ordre JSON d'origine côté Python, ici dans l'ordre alphabétique des clés
/// (`serde_json` sans `preserve_order`). Sans interaction entre clés (le cas
/// de l'UI), les deux ordres produisent le même document.
pub fn edit(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let name = safe_profile_name(d.get("name").and_then(|v| v.as_str()).unwrap_or(""))?;
    let dest = sampler.profile_dir.join(format!("{name}.json"));
    if !dest.exists() {
        return Err(HttpError::BadRequest(format!(
            "profile '{name}' does not exist"
        )));
    }
    let mut doc = load_doc(&dest)?;
    if !doc.is_object() {
        return Err(HttpError::BadRequest(
            "profile document must be a JSON object".to_string(),
        ));
    }

    // `patch = d.get("patch") or {}`.
    let patch = match d.get("patch") {
        None | Some(Value::Null) => serde_json::Map::new(),
        Some(v) if py_truthy(Some(v)) => v
            .as_object()
            .cloned()
            .ok_or_else(|| HttpError::BadRequest("patch must be an object".to_string()))?,
        Some(_) => serde_json::Map::new(),
    };

    for (key, value) in &patch {
        match key.as_str() {
            // Édition en masse : l'UI sélectionne plusieurs touches.
            "actuation_keys" => {
                ensure_obj(&mut doc, "actuation")?;
                ensure_sub_obj(&mut doc, "actuation", "overrides_mm")?;
                let items = value
                    .as_array()
                    .ok_or_else(|| HttpError::BadRequest("actuation_keys must be a list".to_string()))?;
                for item in items {
                    let k = item
                        .get("key")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| HttpError::BadRequest("actuation_keys item without key".to_string()))?
                        .to_string();
                    let mm = req_num(item, "mm")?;
                    doc["actuation"]["overrides_mm"][k] = json!(mm);
                }
            }
            "rt_keys" => {
                ensure_obj(&mut doc, "rapid_trigger")?;
                ensure_sub_obj(&mut doc, "rapid_trigger", "overrides")?;
                let items = value
                    .as_array()
                    .ok_or_else(|| HttpError::BadRequest("rt_keys must be a list".to_string()))?;
                for item in items {
                    let k = item
                        .get("key")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| HttpError::BadRequest("rt_keys item without key".to_string()))?
                        .to_string();
                    doc["rapid_trigger"]["overrides"][k] = rt_spec_value(item)?;
                }
            }
            // L'UI envoie des indices dans l'ordre linéaire du board connecté :
            // le tableau stocké doit être dans le même ordre avant d'être indexé.
            "key_colors_keys" => {
                let mut colors = fit_colors_for_board(&doc, sampler);
                let items = value
                    .as_array()
                    .ok_or_else(|| HttpError::BadRequest("key_colors_keys must be a list".to_string()))?;
                for item in items {
                    let idx = req_int(item, "index")?;
                    let rgb = [
                        req_int(item, "r")? as u8,
                        req_int(item, "g")? as u8,
                        req_int(item, "b")? as u8,
                    ];
                    set_color_at(&mut colors, idx, rgb)?;
                }
                doc["key_colors"] = json!(colors);
            }
            "actuation_override" => {
                ensure_obj(&mut doc, "actuation")?;
                ensure_sub_obj(&mut doc, "actuation", "overrides_mm")?;
                let k = value
                    .get("key")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| HttpError::BadRequest("actuation_override without key".to_string()))?
                    .to_string();
                match value.get("mm") {
                    None | Some(Value::Null) => {
                        doc["actuation"]["overrides_mm"]
                            .as_object_mut()
                            .map(|o| o.remove(&k));
                    }
                    Some(mm) => {
                        let mm = super::server::py_float(mm)
                            .ok_or_else(|| HttpError::BadRequest("actuation_override mm must be a number".to_string()))?;
                        doc["actuation"]["overrides_mm"][k] = json!(mm);
                    }
                }
            }
            "actuation_default" => {
                ensure_obj(&mut doc, "actuation")?;
                let mm = super::server::py_float(value)
                    .ok_or_else(|| HttpError::BadRequest("actuation_default must be a number".to_string()))?;
                doc["actuation"]["default_mm"] = json!(mm);
                // Changer la valeur par défaut efface les exceptions (Python).
                doc["actuation"]["overrides_mm"] = json!({});
            }
            "rt_override" => {
                ensure_obj(&mut doc, "rapid_trigger")?;
                ensure_sub_obj(&mut doc, "rapid_trigger", "overrides")?;
                let k = value
                    .get("key")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| HttpError::BadRequest("rt_override without key".to_string()))?
                    .to_string();
                if py_truthy(value.get("clear")) {
                    doc["rapid_trigger"]["overrides"]
                        .as_object_mut()
                        .map(|o| o.remove(&k));
                } else {
                    doc["rapid_trigger"]["overrides"][k] = rt_spec_value(value)?;
                }
            }
            "rt_default" => {
                ensure_obj(&mut doc, "rapid_trigger")?;
                doc["rapid_trigger"]["default"] = rt_spec_value(value)?;
                doc["rapid_trigger"]["overrides"] = json!({});
            }
            "key_color" => {
                let mut colors = fit_colors_for_board(&doc, sampler);
                let idx = req_int(value, "index")?;
                let rgb = [
                    req_int(value, "r")? as u8,
                    req_int(value, "g")? as u8,
                    req_int(value, "b")? as u8,
                ];
                set_color_at(&mut colors, idx, rgb)?;
                doc["key_colors"] = json!(colors);
            }
            "key_colors_all" => {
                let rgb = [
                    req_int(value, "r")? as u8,
                    req_int(value, "g")? as u8,
                    req_int(value, "b")? as u8,
                ];
                doc["key_colors"] = json!(vec![rgb; sampler.total_keys()]);
            }
            "light" | "performance" => {
                ensure_obj(&mut doc, key)?;
                let obj = value
                    .as_object()
                    .ok_or_else(|| HttpError::BadRequest(format!("'{key}' patch must be an object")))?;
                if let Some(slot) = doc.get_mut(key).and_then(|v| v.as_object_mut()) {
                    for (k2, v2) in obj {
                        slot.insert(k2.clone(), v2.clone());
                    }
                }
            }
            "tap_dance" => merge_by_index(&mut doc, "tap_dance", value)?,
            "dks" => merge_by_index(&mut doc, "dks", value)?,
            "advanced_key" => merge_by_index(&mut doc, "advanced_keys", value)?,
            "description" | "triggers" | "trigger_exe" | "trigger_title" => {
                doc[key] = value.clone();
                if key == "triggers" {
                    // Les mono-champs legacy masqueraient la liste pour tout
                    // lecteur de l'ancien schéma.
                    if let Some(o) = doc.as_object_mut() {
                        o.remove("trigger_exe");
                        o.remove("trigger_title");
                    }
                }
            }
            "keymap_hex" => doc["keymap_hex"] = value.clone(),
            other => {
                return Err(HttpError::BadRequest(format!(
                    "unknown patch key '{other}'"
                )))
            }
        }
    }

    save_doc(&dest, &doc)?;
    // Le profil possède « quelles apps me lancent », mais le tray lit
    // switcher.json : les deux restent synchronisés ici.
    sync_rule_for(&sampler.profile_dir, &name, &doc).map_err(HttpError::BadRequest)?;

    // Python : `applied = 0` puis substitution par le résultat du job — donc
    // `apply: false` répond `0`, pas `null`.
    let mut applied = json!(0);
    if super::server::opt_py_bool(d, "apply", true) {
        let dest2 = dest.clone();
        let name2 = name.clone();
        let sampler_job = sampler.clone();
        applied = sampler
            .submit_timeout(
                move |kb| {
                    let prof = Profile::load(&dest2).map_err(|e| e.to_string())?;
                    let n = prof
                        .plan(kb, false)
                        .map_err(|e| e.to_string())?
                        .execute(kb, false)
                        .map_err(|e| e.to_string())?;
                    sampler_job.set_active_profile(Some(name2.clone()));
                    Ok(json!(n))
                },
                std::time::Duration::from_secs(60),
            )
            .map_err(HttpError::BadRequest)?;
    }
    Ok(json!({ "applied_packets": applied }))
}

/// `doc["actuation"]["overrides_mm"]` (ou l'équivalent rapid trigger) objet.
fn ensure_sub_obj(doc: &mut Value, key: &str, sub: &str) -> Result<(), HttpError> {
    ensure_obj(doc, key)?;
    match doc.get(key).and_then(|v| v.get(sub)) {
        None => {
            doc[key][sub] = json!({});
            Ok(())
        }
        Some(v) if v.is_object() => Ok(()),
        Some(_) => Err(HttpError::BadRequest(format!(
            "'{key}.{sub}' must be an object"
        ))),
    }
}

/// Couleurs du profil ajustées à la matrice du board connecté (Python :
/// `_fit_colors(s, doc.get("key_colors"))`).
fn fit_colors_for_board(doc: &Value, sampler: &Sampler) -> Vec<[u8; 3]> {
    fit_key_colors(&doc_colors(doc), sampler.rows(), sampler.cols())
}

// ---------------------------------------------------------------------------
// Onboard flashé, keymap, export/import, défaut du switcher, règles
// ---------------------------------------------------------------------------

/// `POST /api/profile/set-onboard` (Python : `/api/profile/set-onboard`).
///
/// Le seul plan qui porte le keymap : écrire un profil en mémoire flash doit
/// faire se comporter le clavier comme ce profil seul, bindings inclus — et
/// c'est déjà une écriture flash explicite derrière confirmation.
pub fn set_onboard(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let name = safe_profile_name(d.get("name").and_then(|v| v.as_str()).unwrap_or(""))?;
    if !sampler.available_profiles().contains(&name) {
        return Err(HttpError::BadRequest("unknown profile".to_string()));
    }
    let profile_dir = sampler.profile_dir.clone();
    let name2 = name.clone();
    let sampler_job = sampler.clone();
    let packets = sampler
        .submit_timeout(
            move |kb| {
                let prof = Profile::load(&profile_dir.join(format!("{name2}.json")))
                    .map_err(|e| e.to_string())?;
                let plan = prof.plan(kb, true).map_err(|e| e.to_string())?;
                // `ApplyPlan.is_empty` de Python, miré champ par champ.
                let empty = plan.actuation.is_none()
                    && plan.rapid_trigger.is_none()
                    && plan.keymap.is_none()
                    && plan.key_colors.is_none()
                    && plan.light.is_none()
                    && plan.advanced_keys.is_empty()
                    && plan.performance_patch.is_none()
                    && plan.tap_dance.is_empty()
                    && plan.dks.is_empty();
                let packets = if empty {
                    // Le board correspond déjà : rien à écrire, mais « déjà
                    // appliqué » ne dit rien du flash. On force les valeurs
                    // actuelles en flash, sinon définir le profil actif comme
                    // onboard ne ferait rien de visible.
                    kb.commit_to_flash().map_err(|e| e.to_string())?;
                    0
                } else {
                    // persist=true écrit déjà en ERASE_AND_WRITE : un commit
                    // supplémentaire consumerait un second cycle flash.
                    plan.execute(kb, true).map_err(|e| e.to_string())?
                };
                sampler_job.set_active_profile(Some(name2.clone()));
                Ok(json!(packets))
            },
            std::time::Duration::from_secs(90),
        )
        .map_err(HttpError::BadRequest)?;
    let state = write_onboard(&sampler.profile_dir, &name).map_err(HttpError::BadRequest)?;
    Ok(json!({ "packets": packets, "onboard": state }))
}

/// `POST /api/profile/keymap/apply` (Python : `/api/profile/keymap/apply`).
///
/// Le seul endroit où un keymap atteint le clavier. Volontaire, et écriture
/// EEPROM — c'est pourquoi rien ne l'appelle automatiquement.
pub fn keymap_apply(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let name = safe_profile_name(d.get("name").and_then(|v| v.as_str()).unwrap_or(""))?;
    let dest = sampler.profile_dir.join(format!("{name}.json"));
    if !dest.exists() {
        return Err(HttpError::BadRequest(format!(
            "profile '{name}' does not exist"
        )));
    }
    let prof = Profile::load(&dest).map_err(|e| HttpError::BadRequest(e.to_string()))?;
    sampler
        .submit_timeout(
            move |kb| {
                let packets = prof.apply_keymap(kb).map_err(|e| e.to_string())?;
                Ok(json!({ "packets": packets }))
            },
            std::time::Duration::from_secs(60),
        )
        .map_err(HttpError::BadRequest)
}

/// `POST /api/profile/keymap/capture` (Python : `/api/profile/keymap/capture`).
///
/// Stocke ce qui est actuellement sur le board comme keymap du profil. Ne
/// touche aucun matériel en écriture.
pub fn keymap_capture(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let name = safe_profile_name(d.get("name").and_then(|v| v.as_str()).unwrap_or(""))?;
    let dest = sampler.profile_dir.join(format!("{name}.json"));
    if !dest.exists() {
        return Err(HttpError::BadRequest(format!(
            "profile '{name}' does not exist"
        )));
    }
    sampler
        .submit_timeout(
            move |kb| {
                let map = kb.read_keymap().map_err(|e| e.to_string())?;
                let mut doc = read_json_file(&dest).map_err(|e| e.to_string())?;
                doc["keymap_hex"] = json!(super::server::hex(&map));
                write_json_file(&dest, &doc).map_err(|e| e.to_string())?;
                Ok(json!({ "captured": true }))
            },
            std::time::Duration::from_secs(40),
        )
        .map_err(HttpError::BadRequest)
}

/// Nom de collision Python : `« name (2) »`, puis `(3)`… jusqu'au premier
/// libre. Extrait pour testabilité.
fn unique_name(profile_dir: &Path, name: &str) -> String {
    let mut n = 2;
    while profile_dir
        .join(format!("{name} ({n}).json"))
        .exists()
    {
        n += 1;
    }
    format!("{name} ({n})")
}

/// `str(doc.get("name"))[:40]` de Python pour les noms rejetés à l'import.
fn json_display(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(_) => String::new(),
    }
}

/// Validation avant écriture (Python : `Profile.from_json`) : version 1 ou
/// courante, structure déserialisable. Un profil imparsable sur disque
/// casserait la sidebar à chaque chargement suivant.
fn validate_profile_doc(doc: &Value) -> Result<(), String> {
    let version = match doc.get("profile_version") {
        None | Some(Value::Null) => "None".to_string(),
        Some(v) => v.to_string(),
    };
    if version != "1" && version != PROFILE_VERSION.to_string() {
        return Err(format!(
            "unsupported profile_version {version}, expected 1 or {PROFILE_VERSION}"
        ));
    }
    serde_json::from_value::<Profile>(doc.clone())
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// `POST /api/profile/export` (Python : `/api/profile/export`).
///
/// Un profil, ou tous les profils dans un seul bundle. Both are plain JSON :
/// un bundle est simplement une liste de profils avec un marqueur pour que
/// l'import sache les distinguer.
pub fn export(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let which = opt_str(d, "name");
    let (payload, default_name): (Value, String) = if let Some(name) = &which {
        let name = safe_profile_name(name)?;
        let src = sampler.profile_dir.join(format!("{name}.json"));
        if !src.exists() {
            return Err(HttpError::BadRequest(format!(
                "profile '{name}' does not exist"
            )));
        }
        let payload = load_doc(&src)?;
        (payload, format!("{name}.json"))
    } else {
        let mut paths: Vec<PathBuf> = Vec::new();
        if let Ok(entries) = fs::read_dir(&sampler.profile_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("json") {
                    paths.push(path);
                }
            }
        }
        paths.sort();
        let mut profiles: Vec<Value> = Vec::new();
        for path in paths {
            profiles.push(load_doc(&path)?);
        }
        let payload = json!({
            "kind": "mad68-profile-bundle",
            "exported": utc_now_iso_seconds(),
            "profiles": profiles,
        });
        (payload, "mad68-profiles.json".to_string())
    };

    let dest = super::api_system::browse_save_json(
        if which.is_some() {
            "Export profile"
        } else {
            "Export all profiles"
        },
        &default_name,
    );
    let Some(dest) = dest else {
        return Ok(json!({ "saved": null }));
    };
    write_json_file(Path::new(&dest), &payload).map_err(HttpError::BadRequest)?;
    let count = if which.is_some() {
        1
    } else {
        payload["profiles"].as_array().map(|a| a.len()).unwrap_or(0)
    };
    Ok(json!({ "saved": dest, "count": count }))
}

/// `POST /api/profile/import` (Python : `/api/profile/import`).
pub fn import(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let src = match opt_str(d, "path") {
        Some(p) => p,
        None => match super::api_system::browse_open_json("Import profile") {
            Some(p) => p,
            // Annulation du dialogue : Python renvoie `{"imported": []}`.
            None => return Ok(json!({ "imported": [] })),
        },
    };
    let data = read_json_file(Path::new(&src)).map_err(HttpError::BadRequest)?;
    // Bundle marqué, ou document unique.
    let docs: Vec<Value> = if data.is_object()
        && data.get("kind").and_then(|v| v.as_str()) == Some("mad68-profile-bundle")
    {
        data.get("profiles")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
    } else {
        vec![data]
    };

    let mut imported: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    for doc in docs {
        let raw_name = json_display(doc.get("name"));
        let name = match safe_profile_name(&raw_name) {
            Ok(n) => n,
            Err(_) => {
                // Python : `skipped.append(str(doc.get("name"))[:40])`.
                skipped.push(raw_name.chars().take(40).collect());
                continue;
            }
        };
        if let Err(e) = validate_profile_doc(&doc) {
            skipped.push(format!("{name} ({e})"));
            continue;
        }
        let mut doc = doc;
        let mut final_name = name.clone();
        let mut dest = sampler.profile_dir.join(format!("{final_name}.json"));
        if dest.exists() && !py_truthy(d.get("overwrite")) {
            // Never silently replace someone's tuning.
            final_name = unique_name(&sampler.profile_dir, &name);
            doc["name"] = json!(final_name);
            dest = sampler.profile_dir.join(format!("{final_name}.json"));
        }
        if let Some(o) = doc.as_object_mut() {
            o.remove("triggers");
            o.remove("trigger_exe");
            o.remove("trigger_title");
        }
        save_doc(&dest, &doc)?;
        imported.push(final_name);
    }
    Ok(json!({ "imported": imported, "skipped": skipped }))
}

/// `POST /api/profile/default` (Python : `/api/profile/default`).
///
/// switcher.json Holds a single `default_profile` string, so exclusivity is
/// structural : marking one profile necessarily unmarks whichever held it
/// before.
pub fn set_default(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let name = safe_profile_name(d.get("name").and_then(|v| v.as_str()).unwrap_or(""))?;
    let dest = sampler.profile_dir.join(format!("{name}.json"));
    if !dest.exists() {
        return Err(HttpError::BadRequest(format!(
            "profile '{name}' does not exist"
        )));
    }
    // `bool(d.get("default", True))` : absent → vrai.
    let want = super::server::opt_py_bool(d, "default", true);

    let cfg_path = sampler
        .profile_dir
        .parent()
        .map(|p| p.join("switcher.json"))
        .ok_or_else(|| HttpError::BadRequest("no data directory".to_string()))?;
    // Config illisible → repartir de la défaut (Python : `except: cfg = ...`).
    let mut cfg = if cfg_path.exists() {
        crate::switcher::SwitcherConfig::load(&cfg_path).unwrap_or_default()
    } else {
        crate::switcher::SwitcherConfig::default()
    };
    let previous = cfg.default_profile.clone();

    if want {
        cfg.default_profile = name.clone();
        // Le profil par défaut est le repli « aucune app correspondante » :
        // un trigger app dessus serait contradictoire, et l'UI grise ces
        // champs — on les retire.
        let mut doc = load_doc(&dest)?;
        doc["triggers"] = json!([]);
        if let Some(o) = doc.as_object_mut() {
            o.remove("trigger_exe");
            o.remove("trigger_title");
        }
        save_doc(&dest, &doc)?;
        cfg.rules.retain(|r| r.profile != name);
    } else if cfg.default_profile == name {
        cfg.default_profile = String::new();
    }

    cfg.save(&cfg_path).map_err(|e| HttpError::BadRequest(e.to_string()))?;
    Ok(json!({
        "default_profile": cfg.default_profile,
        "previous": previous,
    }))
}

/// `POST /api/rules/save` (Python : `/api/rules/save`).
pub fn rules_save(d: &Value, sampler: &Sampler) -> Result<Value, HttpError> {
    let cfg_path = sampler
        .profile_dir
        .parent()
        .map(|p| p.join("switcher.json"))
        .ok_or_else(|| HttpError::BadRequest("no data directory".to_string()))?;
    let mut cfg = if cfg_path.exists() {
        crate::switcher::SwitcherConfig::load(&cfg_path).unwrap_or_default()
    } else {
        crate::switcher::SwitcherConfig::default()
    };
    if let Some(dp) = d.get("default_profile").and_then(|v| v.as_str()) {
        cfg.default_profile = dp.to_string();
    }
    if let Some(v) = d.get("enabled") {
        cfg.enabled = py_truthy(Some(v));
    }
    let mut rules = Vec::new();
    if let Some(arr) = d.get("rules").and_then(|v| v.as_array()) {
        for r in arr {
            let prof = match r.get("profile").and_then(|v| v.as_str()) {
                Some(p) if !p.is_empty() => p.to_string(),
                // Python : `if not prof: continue`.
                _ => continue,
            };
            rules.push(crate::switcher::Rule {
                profile: prof,
                exe: r
                    .get("exe")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string()),
                title_contains: r
                    .get("title_contains")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string()),
            });
        }
    }
    cfg.rules = rules;
    cfg.save(&cfg_path).map_err(|e| HttpError::BadRequest(e.to_string()))?;
    Ok(json!({ "rules": cfg.rules.len() }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("openmad-apiprofiles-{name}"));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn safe_names_accept_and_reject() {
        assert!(safe_profile_name("Mon Profil").is_ok());
        assert!(safe_profile_name("  A  ").unwrap() == "A");
        assert!(safe_profile_name("a-b_c 1").is_ok());
        // 40 caractères : OK ; 41 : refus.
        assert!(safe_profile_name(&"a".repeat(40)).is_ok());
        assert!(safe_profile_name(&"a".repeat(41)).is_err());
        // Premier caractère alphanumeric uniquement.
        assert!(safe_profile_name("_x").is_err());
        assert!(safe_profile_name(" 9lives").is_ok());
        // Chemins et caractères interdits.
        assert!(safe_profile_name("../etc").is_err());
        assert!(safe_profile_name("a/b").is_err());
        assert!(safe_profile_name("émoji").is_err());
        assert!(safe_profile_name("").is_err());
    }

    #[test]
    fn switcher_references_finds_default_and_rules() {
        let dir = tmp_dir("refs");
        // switcher.json vit à la RACINE de profile_dir (Python :
        // `Path(profile_dir).parent / "switcher.json"`).
        std::fs::create_dir_all(dir.join("profiles")).unwrap();
        std::fs::write(
            dir.join("switcher.json"),
            r#"{
                "default_profile": "X",
                "rules": [
                    {"profile": "X", "exe": "game.exe"},
                    {"profile": "Y", "title_contains": "Chat"},
                    {"profile": "X"}
                ]
            }"#,
        )
        .unwrap();
        let hits = switcher_references(&dir.join("profiles"), "X");
        assert_eq!(hits, vec!["default_profile", "game.exe", "rule"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn switcher_references_missing_file_is_empty() {
        let dir = tmp_dir("refs-missing");
        assert!(switcher_references(&dir, "X").is_empty());
    }

    #[test]
    fn rt_spec_value_validates_fields() {
        let ok = rt_spec_value(&json!({"enabled": true, "press_mm": 0.5, "release_mm": 0.4})).unwrap();
        assert_eq!(ok["enabled"], true);
        assert_eq!(ok["press_mm"], 0.5);
        // Champ manquant → 404 (KeyError Python).
        let err = rt_spec_value(&json!({"enabled": true})).unwrap_err();
        assert!(matches!(err, HttpError::NotFound));
    }

    #[test]
    fn merge_by_index_sorts_and_replaces() {
        let mut doc = json!({
            "tap_dance": [
                {"index": 2, "tap": 1},
                {"index": 0, "tap": 2}
            ]
        });
        merge_by_index(&mut doc, "tap_dance", &json!({"index": 1, "tap": 3})).unwrap();
        let arr = doc["tap_dance"].as_array().unwrap();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0]["index"], 0);
        assert_eq!(arr[1]["index"], 1);
        assert_eq!(arr[2]["index"], 2);
        // Remplacement d'un index existant.
        merge_by_index(&mut doc, "tap_dance", &json!({"index": 1, "tap": 9})).unwrap();
        let arr = doc["tap_dance"].as_array().unwrap();
        assert_eq!(arr[1]["tap"], 9);
    }

    #[test]
    fn merge_by_index_requires_int_index() {
        let mut doc = json!({});
        // Index présent mais non entier → ValueError Python → 400.
        let err = merge_by_index(&mut doc, "dks", &json!({"index": "x"})).unwrap_err();
        assert!(matches!(err, HttpError::BadRequest(_)));
        // Index absent → KeyError Python → 404.
        let err2 = merge_by_index(&mut doc, "dks", &json!({})).unwrap_err();
        assert!(matches!(err2, HttpError::NotFound));
    }

    #[test]
    fn set_color_at_python_semantics() {
        let mut colors = vec![[0u8; 3]; 3];
        set_color_at(&mut colors, 0, [1, 2, 3]).unwrap();
        set_color_at(&mut colors, -1, [4, 5, 6]).unwrap(); // Python : depuis la fin
        assert_eq!(colors[2], [4, 5, 6]);
        assert!(set_color_at(&mut colors, 7, [0, 0, 0]).is_err());
        assert!(set_color_at(&mut colors, -9, [0, 0, 0]).is_err());
    }

    #[test]
    fn doc_colors_tolerates_garbage() {
        let doc = json!({"key_colors": [[1, 2, 3], [4, 5], "nope", [7, 8, 9]]});
        assert_eq!(doc_colors(&doc), vec![[1, 2, 3], [7, 8, 9]]);
        let empty = json!({});
        assert!(doc_colors(&empty).is_empty());
    }

    #[test]
    fn unique_name_skips_taken_suffixes() {
        let dir = tmp_dir("unique");
        std::fs::write(dir.join("P (2).json"), "{}").unwrap();
        assert_eq!(unique_name(&dir, "P"), "P (3)");
        assert_eq!(unique_name(&dir, "Q"), "Q (2)");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_profile_doc_checks_version_and_shape() {
        // Version inconnue → message Python.
        let bad_version = json!({"profile_version": 99, "name": "x"});
        let err = validate_profile_doc(&bad_version).unwrap_err();
        assert!(err.contains("unsupported profile_version 99"));
        // Version absente → « None » (repr Python).
        let no_version = json!({"name": "x"});
        assert!(validate_profile_doc(&no_version)
            .unwrap_err()
            .contains("None"));
        // Structure incomplète (actuation/rapid_trigger requis) → erreur serde.
        let incomplete = json!({"profile_version": 2, "name": "x"});
        assert!(validate_profile_doc(&incomplete).is_err());
    }

    #[test]
    fn json_display_mirrors_python_str() {
        assert_eq!(json_display(None), "None");
        assert_eq!(json_display(Some(&Value::Null)), "None");
        assert_eq!(json_display(Some(&json!("abc"))), "abc");
        assert_eq!(json_display(Some(&json!(5))), "5");
    }
}
