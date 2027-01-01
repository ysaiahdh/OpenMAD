//! Rapport de diagnostic : preuve lisible par un humain de ce que sait faire
//! un board que personne ici ne possède.
//!
//! Miroir de `build_diagnostic_report` / `_write_probe` / `_probe_summary` /
//! `_diagnostic_issue_url` de `src/mad68/hud.py`.
//!
//! Volontairement exclus : le numéro de série (il identifie une unité
//! physique précise et ne sert à rien pour décoder un protocole) et tout
//! ce qui vient des profils ou des règles de l'utilisateur.

use serde_json::{json, Value};

use crate::device::Mad68;
use crate::protocol::{FlashOp, VENDOR_ID, KNOWN_PROTOCOL_VERSION};
use crate::version::{app_version, github_repo};

use super::sampler::round_prec;

/// Rapport de diagnostic complet pour le board branché (fonction pure côté
/// structure : toutes les lectures device sont tolérantes aux erreurs, comme
/// le `safe()` de Python).
pub fn build_report(kb: &mut Mad68, write_probe: bool) -> Value {
    let spec = kb.spec.clone();
    // Clone : `kb.info` doit rester empruntable pendant que `iter_probe_reads`
    // prend `&mut kb`.
    let info = kb.info.clone();

    // Quels sous-commandes vendeur répondent avec des données réelles, et
    // lesquelles reviennent en écho « unhandled » 0xFF. C'est la carte qui
    // dit ce qu'un board sait faire. `ProbeReads` encode déjà les erreurs en
    // `ERROR: …` (miroir du `yield` Python), l'itération ne peut pas casser.
    let mut probes = serde_json::Map::new();
    for (name, raw) in kb.iter_probe_reads() {
        let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        probes.insert(name, json!({ "ok": true, "hex": hex }));
    }

    // Longueurs relues : une mauvaise hypothèse sur la taille de matrice
    // apparaît immédiatement comme un tableau trop court ou trop long.
    let actuation_len = kb.read_actuation_bulk(0, None).map(|v| v.len()).unwrap_or(0);
    let rapid_trigger_len = kb
        .read_rapid_trigger_bulk(0, None)
        .map(|v| v.len())
        .unwrap_or(0);
    let key_colors_len = kb.read_all_key_colors().map(|v| v.len()).unwrap_or(0);
    let populated_mask: String = kb
        .populated_mask()
        .iter()
        .map(|&b| if b { '1' } else { '0' })
        .collect();

    json!({
        "report_version": 1,
        "app_version": app_version(),
        "generated_utc": crate::timestamp::utc_now_iso(),
        "driver_known_protocol": KNOWN_PROTOCOL_VERSION,
        "device": {
            "vendor_id": format!("{VENDOR_ID:#06x}"),
            "product_id": format!("{:#06x}", spec.product_id),
            "registry_name": spec.name.to_string(),
            "in_registry": crate::devices::lookup(spec.product_id).is_some(),
            "verified": spec.verified,
            "rows": spec.rows,
            "cols": spec.cols,
            "layers": spec.layers,
            "product_string": info.product_string,
            "manufacturer_string": info.manufacturer_string,
            "release_number": info.release_number,
            "interface_number": info.interface_number,
            "usage_page": info.usage_page,
            "usage": info.usage,
        },
        "firmware": {
            "protocol_version": kb.protocol_version().unwrap_or(0),
            "layer_count": kb.layer_count().unwrap_or(0),
            "macro_count": kb.macro_count().unwrap_or(0),
            "macro_buffer_size": kb.macro_buffer_size().unwrap_or(0),
        },
        "geometry_readback": {
            "actuation_len": actuation_len,
            "rapid_trigger_len": rapid_trigger_len,
            "key_colors_len": key_colors_len,
            "populated_mask": populated_mask,
        },
        "probes": probes,
        // Absent sauf si l'utilisateur l'a demandé ; son absence est en
        // elle-même significative à la lecture d'un rapport : aucune voie
        // d'écriture n'a été exercée.
        "write_probe": if write_probe { write_probe_result(kb) } else { json!({ "ran": false }) },
    })
}

/// Job d'endpoint pour `POST /api/diagnostic-report` : miroir de la closure
/// `_run` de Python (`hud.py:1755`).
///
/// La sonde d'écriture prouve que les écritures atterrissent où le pilote
/// croit : sur un board non vérifié, elle ne peut pas passer par le handle
/// normal — ce handle est justement bloqué parce que personne ne l'a encore
/// prouvé. Elle ouvre donc son propre handle explicitement non vérifié, pour
/// une écriture volatile auto-restaurante.
pub fn run_report_job(kb: &mut Mad68, probe: bool) -> Result<Value, String> {
    let mut report = build_report(kb, false);
    if probe {
        let mut probe_kb = Mad68::new(true, false, 1000, None, true);
        probe_kb.open().map_err(|e| e.to_string())?;
        report["write_probe"] = write_probe_result(&mut probe_kb);
        // Le `with` Python ferme le handle de sonde en sortant du bloc.
    }
    Ok(report)
}

/// `_write_probe` de Python : prouve que les écritures atterrissent où le
/// pilote croit. Une écriture volatile (`FlashOp::Normal`, aucune endurance
/// flash) d'une valeur d'actuation sur la touche 0, relecture, puis remise
/// de la valeur d'origine — même dans un « finally » : la restauration est
/// tentée même si la relecture échoue.
fn write_probe_result(kb: &mut Mad68) -> Value {
    let mut result = json!({ "ran": true });
    let original = match kb.read_actuation_bulk(0, Some(1)) {
        Ok(v) => v.first().copied(),
        Err(e) => {
            result["error"] = json!(e.to_string());
            result["match"] = json!(false);
            return result;
        }
    };
    let Some(orig) = original else {
        result["error"] = json!("actuation read returned no value");
        result["match"] = json!(false);
        return result;
    };

    // Une valeur ailleurs dans la plage légale, pour qu'une relecture qui
    // répète simplement l'ancienne valeur ne puisse pas être prise pour un
    // succès.
    let target = if (orig - 1.50).abs() > 0.10 { 1.50 } else { 2.20 };
    match kb
        .write_actuation_bulk(&[target], 0, FlashOp::Normal)
        .and_then(|_| kb.read_actuation_bulk(0, Some(1)))
    {
        Ok(rb) => {
            // Le firmware quantise la course : même tolérance que le diff de
            // profils, plutôt que d'exiger l'égalité.
            let readback = rb.first().copied().unwrap_or(f64::NAN);
            result["original_mm"] = json!(round_prec(orig, 3));
            result["wrote_mm"] = json!(round_prec(target, 3));
            result["read_back_mm"] = json!(round_prec(readback, 3));
            result["match"] = json!((readback - target).abs() <= 0.05);
        }
        Err(e) => {
            result["error"] = json!(e.to_string());
            result["match"] = json!(false);
        }
    }

    // « finally » : la valeur d'origine revient même si la relecture a échoué.
    match kb
        .write_actuation_bulk(&[orig], 0, FlashOp::Normal)
        .and_then(|_| kb.read_actuation_bulk(0, Some(1)))
    {
        Ok(rb) => {
            let restored_mm = round_prec(rb.first().copied().unwrap_or(f64::NAN), 3);
            result["restored_mm"] = json!(restored_mm);
            result["restored"] = json!((restored_mm - orig).abs() <= 0.05);
        }
        Err(e) => {
            result["restored"] = json!(false);
            result["restore_error"] = json!(e.to_string());
        }
    }
    result
}

/// `_probe_summary` de Python : une ligne pour le titre de l'issue GitHub.
/// L'absence de sonde est une réponse significative ici.
pub fn probe_summary(wp: &Value) -> String {
    if wp.get("ran").and_then(|v| v.as_bool()) != Some(true) {
        return "not run (read-only report)".to_string();
    }
    if let Some(err) = wp.get("error").and_then(|v| v.as_str()) {
        return format!("FAILED - {err}");
    }
    let wrote = wp.get("wrote_mm").map(fmt_num).unwrap_or_default();
    let read_back = wp.get("read_back_mm").map(fmt_num).unwrap_or_default();
    if wp.get("match").and_then(|v| v.as_bool()) == Some(true) {
        format!("PASSED - wrote {wrote} mm, read back {read_back} mm")
    } else {
        format!("MISMATCH - wrote {wrote} mm, read back {read_back} mm")
    }
}

/// Un nombre JSON tel que l'affiche un f-string Python (`1.5`, pas `1.500000`).
fn fmt_num(v: &Value) -> String {
    match v {
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}
/// Encodage percent d'une URL — miroir de `urllib.parse.quote(s)` (safe par
/// défaut `/`) : alphanumériques et `_.-~ /` conservés, tout le reste en
/// `%XX` sur les octets UTF-8, majuscules.
pub fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' | b'/' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// `_diagnostic_issue_url` de Python : une issue GitHub pré-remplie pour un
/// board inconnu. Une URL plutôt qu'un endpoint d'upload : aucun serveur,
/// l'utilisateur voit tout le corps avant tout envoi, et la soumission atterrit
/// dans un espace public et traçable. GitHub tronquant les très longues query
/// strings, seul le résumé est inliné ; le JSON complet est joints par
/// l'utilisateur en fichier.
///
/// Déviation cosmétique assumée : Python interpolte des repr Python
/// (`True`/`None`) ; ici les booléens JSON s'affichent `true`/`false`.
pub fn diagnostic_issue_url(report: &Value) -> String {
    let null = Value::Null;
    let dev = report.get("device").unwrap_or(&null);
    let fw = report.get("firmware").unwrap_or(&null);
    let geo = report.get("geometry_readback").unwrap_or(&null);
    let str_field = |v: &Value, key: &str| {
        v.get(key).and_then(|x| x.as_str()).unwrap_or("?").to_string()
    };
    let name = dev
        .get("registry_name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown board");
    let pid = str_field(dev, "product_id");
    let title = format!("Board report: {name} ({pid})");
    let bool_field = |v: &Value, key: &str| {
        v.get(key).and_then(|x| x.as_bool()).map(|b| b.to_string()).unwrap_or_else(|| "None".to_string())
    };
    let body = format!(
        "Board: **{name}**\n\
         VID:PID: `{vid}:{pid}`\n\
         In registry: {reg}  ·  Verified: {ver}\n\
         Matrix: {rows} x {cols}, {layers} layers\n\
         Protocol version: **{proto}** (driver built against {known})\n\
         Readback lengths: actuation={act}, rt={rt}, colours={colors}\n\
         Write test: {summary}\n\
         OpenMAD {app}\n\n\
         ---\n\n\
         Please attach the JSON file the app just saved (drag it into this box).\n\n\
         Anything odd on screen? Keys drawn in the wrong place, values that look \
         wrong, panels that are empty:\n\n",
        vid = str_field(dev, "vendor_id"),
        pid = pid,
        reg = bool_field(dev, "in_registry"),
        ver = bool_field(dev, "verified"),
        rows = dev.get("rows").map(fmt_num).unwrap_or_default(),
        cols = dev.get("cols").map(fmt_num).unwrap_or_default(),
        layers = dev.get("layers").map(fmt_num).unwrap_or_default(),
        proto = fw.get("protocol_version").map(fmt_num).unwrap_or_default(),
        known = report.get("driver_known_protocol").map(fmt_num).unwrap_or_default(),
        act = geo.get("actuation_len").map(fmt_num).unwrap_or_default(),
        rt = geo.get("rapid_trigger_len").map(fmt_num).unwrap_or_default(),
        colors = geo.get("key_colors_len").map(fmt_num).unwrap_or_default(),
        summary = probe_summary(report.get("write_probe").unwrap_or(&null)),
        app = report.get("app_version").and_then(|v| v.as_str()).unwrap_or("?"),
    );
    format!(
        "https://github.com/{}/issues/new?title={}&body={}&labels={}",
        github_repo(),
        url_encode(&title),
        url_encode(&body),
        url_encode("board report")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_encode_matches_python_quote() {
        // Caractères toujours sûrs conservés tels quels.
        assert_eq!(url_encode("abcXYZ019_.-~/"), "abcXYZ019_.-~/");
        // Espace → %20 (pas '+', comme quote et pas quote_plus).
        assert_eq!(url_encode("board report"), "board%20report");
        // Sauts de ligne et ponctuation.
        assert_eq!(url_encode("a\nb"), "a%0Ab");
        assert_eq!(url_encode(":"), "%3A");
        assert_eq!(url_encode("*"), "%2A");
        // Non-ASCII : UTF-8 puis percent-encode en majuscules.
        assert_eq!(url_encode("·"), "%C2%B7"); // · MIDDLE DOT
        assert_eq!(url_encode("é"), "%C3%A9");
    }

    #[test]
    fn probe_summary_covers_all_branches() {
        // Pas de sonde : l'absence est la réponse.
        assert_eq!(probe_summary(&json!({ "ran": false })), "not run (read-only report)");
        assert_eq!(probe_summary(&json!({})), "not run (read-only report)");
        // Échec.
        assert_eq!(
            probe_summary(&json!({ "ran": true, "error": "boom" })),
            "FAILED - boom"
        );
        // Succès et mismatch avec les valeurs en repr Python (1.5, pas 1.50).
        assert_eq!(
            probe_summary(&json!({ "ran": true, "match": true, "wrote_mm": 1.5, "read_back_mm": 1.5 })),
            "PASSED - wrote 1.5 mm, read back 1.5 mm"
        );
        assert_eq!(
            probe_summary(&json!({ "ran": true, "match": false, "wrote_mm": 2.2, "read_back_mm": 1.4 })),
            "MISMATCH - wrote 2.2 mm, read back 1.4 mm"
        );
    }

    #[test]
    fn report_shape_without_device() {
        // Handle jamais ouvert : toutes les lectures device échouent et sont
        // tolérées (safe() de Python). La structure du rapport doit malgré
        // tout être complète — c'est le contrat avec l'issue GitHub.
        let mut kb = Mad68::new(false, false, 100, None, false);
        let report = build_report(&mut kb, false);

        assert_eq!(report["report_version"], 1);
        assert_eq!(report["driver_known_protocol"], KNOWN_PROTOCOL_VERSION);
        assert!(report["app_version"].is_string());
        assert!(report["generated_utc"].as_str().unwrap().ends_with("+00:00"));

        // Section device : board de développement (0x1058, dans la table).
        let dev = &report["device"];
        assert_eq!(dev["vendor_id"], "0x373b");
        assert_eq!(dev["product_id"], format!("{:#06x}", crate::protocol::PRODUCT_ID));
        assert_eq!(dev["in_registry"], true);
        assert!(!dev["registry_name"].as_str().unwrap().is_empty());
        assert!(dev["rows"].is_number() && dev["cols"].is_number());

        // Firmware : tout à zéro sans device (safe(..., 0)).
        for key in ["protocol_version", "layer_count", "macro_count", "macro_buffer_size"] {
            assert_eq!(report["firmware"][key], 0, "firmware.{key}");
        }

        // Readback géométrique : longueurs à zéro sans device. Le masque
        // populated retombe sur le fallback Python (`[True] * total_keys`
        // quand la calibration est illisible) : 75 « 1 ».
        assert_eq!(report["geometry_readback"]["actuation_len"], 0);
        assert_eq!(
            report["geometry_readback"]["populated_mask"],
            "1".repeat(crate::protocol::TOTAL_KEYS)
        );

        // Les 9 probe reads sûres sont tentées ; sans device chacune encode
        // son erreur en « ERROR: … » (hex de la chaîne), jamais d'absence.
        let probes = report["probes"].as_object().unwrap();
        assert_eq!(probes.len(), crate::device::PROBE_SUBCOMMANDS.len());
        for (name, v) in probes {
            assert_eq!(v["ok"], true, "probe {name}");
            assert!(v["hex"].as_str().unwrap().starts_with("4552524f52"), "probe {name} : hex de 'ERROR'");
        }

        // Sonde d'écriture : absente sauf demande explicite.
        assert_eq!(report["write_probe"]["ran"], false);
    }

    #[test]
    fn issue_url_is_prefilled_github_issue() {
        let mut kb = Mad68::new(false, false, 100, None, false);
        let report = build_report(&mut kb, false);
        let url = diagnostic_issue_url(&report);
        assert!(url.starts_with(&format!("https://github.com/{}/issues/new?", github_repo())));
        assert!(url.contains("title=Board%20report%3A"));
        assert!(url.contains("labels=board%20report"));
        // Le corps est entièrement percent-encodé : ni espace ni newline nus.
        let body_at = url.find("body=").expect("body=");
        let body_part = &url[body_at + 5..];
        assert!(!body_part.contains(' '));
        assert!(!body_part.contains('\n'));
        assert!(body_part.contains("%0A"), "sauts de ligne encodés");
    }
}
