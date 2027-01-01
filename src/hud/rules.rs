//! Projeter les « apps qui lancent ce profil » déclarées dans les profils
//! vers `switcher.json` (que le switcher lit au Runtime).
//!
//! Miroir de `_doc_triggers` / `_sync_rule_for` / `_reconcile_rules` de
//! `src/mad68/hud.py`. Un profil possède « quelle app me lance » ;
//! switcher.json n'en est qu'une projection pour le tray — les deux chemins
//! d'écriture avaient dérivé : un profil portait `trigger_exe` pendant que
//! switcher.json ne listait aucune règle pour lui, donc le binding existait
//! dans l'UI et ne faisait rien à l'exécution.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::switcher::{Rule, SwitcherConfig};

/// Un trigger tel que déclaré dans un document de profil.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trigger {
    pub exe: String,
    pub title: String,
}

/// Les triggers d'un document de profil, dans les deux schemas.
///
/// `triggers` est la liste ; `trigger_exe`/`trigger_title` sont les champs
/// mono-binding qu'elle a remplacés et sont toujours honorés pour que les
/// anciens profils continuent de fonctionner. Doublons ignorés (une règle
/// dupliquée ne peut jamais se déclencher ; la première gagne), entrées vides
/// sautées, valeurs trimées — miroir de `_doc_triggers`.
pub fn doc_triggers(doc: &Value) -> Vec<Trigger> {
    let raw: Vec<Value> = match doc.get("triggers") {
        Some(Value::Array(arr)) => arr.clone(),
        // `None` (ou toute autre valeur) : schema legacy mono-binding.
        _ => {
            let exe = doc
                .get("trigger_exe")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let title = doc
                .get("trigger_title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if exe.is_empty() && title.is_empty() {
                return Vec::new();
            }
            vec![json!({ "exe": exe, "title": title })]
        }
    };
    let mut out: Vec<Trigger> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for t in raw {
        let exe = t.get("exe").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let title = t
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if exe.is_empty() && title.is_empty() {
            continue;
        }
        // La déduplication est insensible à la casse (Python : `key.lower()`).
        let key = (exe.to_lowercase(), title.to_lowercase());
        if !seen.insert(key) {
            continue;
        }
        out.push(Trigger { exe, title });
    }
    out
}

/// Chemin de `switcher.json` : le frère du dossier des profils
/// (Python : `Path(profile_dir).parent / "switcher.json"`).
fn switcher_path(profile_dir: &Path) -> PathBuf {
    profile_dir
        .parent()
        .unwrap_or(profile_dir)
        .join("switcher.json")
}

/// Reconstruit les règles de `switcher.json` depuis les champs trigger des
/// profils eux-mêmes. Renvoie le nombre de règles écrites (0 = rien changé).
///
/// `default_profile` et les knobs de timing ne sont pas touchés : ils ne
/// dérivent d'aucun profil. Miroir de `_reconcile_rules`.
pub fn reconcile_rules(profile_dir: &Path) -> Result<usize, String> {
    let cfg_path = switcher_path(profile_dir);
    // Config absente ou illisible : rien à réconcilier (Python :
    // `except Exception: return 0`).
    let mut cfg = if cfg_path.exists() {
        match SwitcherConfig::load(&cfg_path) {
            Ok(c) => c,
            Err(_) => return Ok(0),
        }
    } else {
        SwitcherConfig::default()
    };

    let mut wanted: Vec<Rule> = Vec::new();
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
        // Lecture en utf-8-sig comme Python : un BOM en tête ne doit pas
        // casser le parse.
        let text = match fs::read_to_string(&path) {
            Ok(t) => t.trim_start_matches('\u{feff}').to_string(),
            Err(_) => continue, // profil illisible : ignoré (Python)
        };
        let doc: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        for t in doc_triggers(&doc) {
            wanted.push(Rule {
                profile: stem.to_string(),
                exe: if t.exe.is_empty() { None } else { Some(t.exe) },
                title_contains: if t.title.is_empty() { None } else { Some(t.title) },
            });
        }
    }

    // Comparaison avant/après sur les trois champs qui comptent (Python) :
    // réécrire à l'identique ne devrait pas compter comme un changement.
    let sig = |rules: &[Rule]| -> Vec<(String, Option<String>, Option<String>)> {
        rules
            .iter()
            .map(|r| (r.profile.clone(), r.exe.clone(), r.title_contains.clone()))
            .collect()
    };
    if sig(&cfg.rules) == sig(&wanted) {
        return Ok(0);
    }
    cfg.rules = wanted.clone();
    cfg.save(&cfg_path).map_err(|e| e.to_string())?;
    Ok(wanted.len())
}

/// Miroir des apps trigger d'un profil dans `switcher.json`
/// (`_sync_rule_for` de Python).
///
/// Le profil possède « quelles apps me lancent », mais le tray lit
/// switcher.json : les deux sont maintenus en phase ici plutôt que de faire
/// éditer les deux à l'utilisateur. Un profil peut nommer plusieurs apps et
/// obtient une règle chacune.
///
/// Appelé par `POST /api/profile/edit` (lot 2b-2) après écriture du document.
pub fn sync_rule_for(profile_dir: &Path, name: &str, doc: &Value) -> Result<(), String> {
    let cfg_path = switcher_path(profile_dir);
    // Config illisible → repartir de la défaut (Python : `except: cfg = ...`).
    let mut cfg = if cfg_path.exists() {
        SwitcherConfig::load(&cfg_path).unwrap_or_default()
    } else {
        SwitcherConfig::default()
    };
    let triggers = doc_triggers(doc);
    // Exécutables que ce profil s'attribue (sans titre) : les autres règles
    // qui les revendiquent sans titre doivent tomber — la première règle qui
    // correspond gagne, un doublon serait silencieusement mort.
    let exes: HashSet<String> = triggers
        .iter()
        .filter(|t| !t.exe.is_empty() && t.title.is_empty())
        .map(|t| t.exe.to_lowercase())
        .collect();

    cfg.rules.retain(|r| {
        if r.profile == name {
            return false; // les vieilles règles de ce profil partent
        }
        let claims_exe = r
            .exe
            .as_ref()
            .is_some_and(|e| exes.contains(&e.to_lowercase()));
        let no_title = match &r.title_contains {
            None => true,
            Some(s) => s.is_empty(),
        };
        !(claims_exe && no_title)
    });

    for t in triggers {
        cfg.rules.push(Rule {
            profile: name.to_string(),
            exe: if t.exe.is_empty() { None } else { Some(t.exe) },
            title_contains: if t.title.is_empty() { None } else { Some(t.title) },
        });
    }
    cfg.save(&cfg_path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("openmad-rules-{name}"));
        let _ = fs::create_dir_all(&dir);
        if let Ok(entries) = fs::read_dir(&dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_file() && p.extension().and_then(|x| x.to_str()) == Some("json") {
                    let _ = fs::remove_file(p);
                }
            }
        }
        dir
    }

    #[test]
    fn doc_triggers_new_schema_with_dedupe() {
        // Schema courant : liste `triggers`, doublons insensibles à la casse,
        // entrées vides sautées, valeurs trimées.
        let doc = json!({
            "triggers": [
                { "exe": "cs2.exe", "title": "" },
                { "exe": "CS2.EXE", "title": "" },       // doublon → ignoré
                { "exe": "  ", "title": " Discord " },   // trim, garde le titre
                { "exe": "", "title": "" },              // vide → sauté
                { "exe": "obs64.exe", "title": "OBS" }
            ]
        });
        let got = doc_triggers(&doc);
        assert_eq!(
            got,
            vec![
                Trigger { exe: "cs2.exe".into(), title: String::new() },
                Trigger { exe: String::new(), title: "Discord".into() },
                Trigger { exe: "obs64.exe".into(), title: "OBS".into() },
            ]
        );
    }

    #[test]
    fn doc_triggers_legacy_schema() {
        // `trigger_exe`/`trigger_title` : les champs mono-binding hérités.
        let doc = json!({ "trigger_exe": " game.exe ", "trigger_title": "" });
        assert_eq!(
            doc_triggers(&doc),
            vec![Trigger { exe: "game.exe".into(), title: String::new() }]
        );
        // Rien du tout → liste vide.
        assert!(doc_triggers(&json!({ "name": "vidange" })).is_empty());
        // Legacy entièrement vide → vide.
        assert!(doc_triggers(&json!({ "trigger_exe": "  " })).is_empty());
    }

    #[test]
    fn reconcile_rebuilds_from_profiles_and_keeps_knobs() {
        let root = tmp_dir("reconcile");
        let profiles = root.join("profiles");
        let _ = fs::create_dir_all(&profiles);
        // Un profil avec schema courant, un avec legacy, un corrompu.
        let _ = fs::write(
            profiles.join("zed.json"),
            r#"{"triggers": [{"exe": "z.exe", "title": ""}]}"#,
        );
        let _ = fs::write(
            profiles.join("alpha.json"),
            "{\"trigger_exe\": \"a.exe\", \"trigger_title\": \"\"}",
        );
        let _ = fs::write(profiles.join("casse.json"), "{ pas du JSON");
        // switcher.json préexistant avec une règle périmée + knobs à garder.
        let cfg_path = root.join("switcher.json");
        let _ = fs::write(
            &cfg_path,
            r#"{"config_version": 1, "enabled": true, "default_profile": "alpha",
                "poll_interval_ms": 777, "debounce_ms": 800, "min_dwell_ms": 3000,
                "rules": [{"profile": "vieux", "exe": "old.exe"}]}"#,
        );

        let n = reconcile_rules(&profiles).expect("reconcile");
        assert_eq!(n, 2, "deux profils valides → deux règles");
        let cfg = SwitcherConfig::load(&cfg_path).unwrap();
        // Rules triées par nom de profil (glob trié), la règle périmée est partie.
        assert_eq!(cfg.rules.len(), 2);
        assert_eq!(cfg.rules[0].profile, "alpha");
        assert_eq!(cfg.rules[0].exe.as_deref(), Some("a.exe"));
        assert_eq!(cfg.rules[1].profile, "zed");
        // Knobs intouchés (Python : « left alone »).
        assert_eq!(cfg.default_profile, "alpha");
        assert_eq!(cfg.poll_interval_ms, 777);
        assert!(cfg.enabled);

        // Second passage : rien ne change → 0.
        assert_eq!(reconcile_rules(&profiles).unwrap(), 0);
    }

    #[test]
    fn reconcile_corrupt_config_is_noop() {
        let root = tmp_dir("reconcile-bad");
        let profiles = root.join("profiles");
        let _ = fs::create_dir_all(&profiles);
        let _ = fs::write(profiles.join("a.json"), r#"{"triggers": []}"#);
        // Config illisible : Python renvoie 0 sans toucher au fichier.
        let cfg_path = root.join("switcher.json");
        let garbage = "{ ceci n'est pas du JSON";
        let _ = fs::write(&cfg_path, garbage);
        assert_eq!(reconcile_rules(&profiles).unwrap(), 0);
        let kept = fs::read_to_string(&cfg_path).unwrap();
        assert_eq!(kept, garbage, "fichier intact");
    }

    #[test]
    fn reconcile_creates_config_when_missing() {
        let root = tmp_dir("reconcile-missing");
        let profiles = root.join("profiles");
        let _ = fs::create_dir_all(&profiles);
        let _ = fs::write(profiles.join("a.json"), r#"{"trigger_exe": "a.exe"}"#);
        let cfg_path = root.join("switcher.json");
        assert!(!cfg_path.exists());
        assert_eq!(reconcile_rules(&profiles).unwrap(), 1);
        let cfg = SwitcherConfig::load(&cfg_path).unwrap();
        assert_eq!(cfg.rules[0].profile, "a");
    }

    #[test]
    fn sync_rule_replaces_own_and_clashing() {
        let root = tmp_dir("sync");
        let profiles = root.join("profiles");
        let _ = fs::create_dir_all(&profiles);
        let cfg_path = root.join("switcher.json");
        let _ = fs::write(
            &cfg_path,
            r#"{"config_version": 1, "enabled": true, "default_profile": "",
                "poll_interval_ms": 400, "debounce_ms": 800, "min_dwell_ms": 3000,
                "rules": [
                    {"profile": "moi", "exe": "ancien.exe"},
                    {"profile": "autre", "exe": "cs2.exe"},
                    {"profile": "tierce", "exe": "cs2.exe", "title_contains": "OBS"},
                    {"profile": "lointaine", "exe": "obs64.exe"}
                ]}"#,
        );
        let doc = json!({ "triggers": [
            { "exe": "cs2.exe", "title": "" },
            { "exe": "  ", "title": "Discord" }
        ]});
        sync_rule_for(&profiles, "moi", &doc).expect("sync");
        let cfg = SwitcherConfig::load(&cfg_path).unwrap();
        // « moi » a remplacé ses règles ; « autre » (même exe sans titre) est
        // tombée ; « tierce » (avec titre) et « lointaine » sont intactes.
        let profiles_left: Vec<&str> = cfg.rules.iter().map(|r| r.profile.as_str()).collect();
        assert_eq!(profiles_left, vec!["tierce", "lointaine", "moi", "moi"]);
        assert_eq!(cfg.rules[2].exe.as_deref(), Some("cs2.exe"));
        assert_eq!(cfg.rules[3].title_contains.as_deref(), Some("Discord"));
        assert_eq!(cfg.rules[3].exe, None);
    }
}