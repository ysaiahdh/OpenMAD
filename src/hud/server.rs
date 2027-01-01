//! Serveur HTTP local (127.0.0.1) : dashboard embarqué + API JSON.
//!
//! Miroir du handler de `src/mad68/hud.py` pour le périmètre du lot 2b-1 :
//! parseur HTTP complet (headers en boucle, body selon `Content-Length`,
//! query strings), un thread par connexion (Python : `ThreadingHTTPServer`),
//! enveloppe POST `{"ok": true, "result": …}`, télémétrie, version, arrêt
//! propre, ranges, focus, rapport de diagnostic et endpoints de mise à jour
//! branchés sur la machine à états [`Updater`](crate::updater::Updater).
//! Lot 2b-2 : les routes de configuration (profils, actuation, lights, macros,
//! réglages…) sont déléguées aux modules `api_config`, `api_device`,
//! `api_profiles` et `api_system` ; ce fichier reste l'aiguillage HTTP et les
//! helpers partagés (parsing de payloads à la Python, fichiers JSON).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::paths;
use crate::updater::{check_for_update, frozen_install_supported, Updater};
use crate::version::{app_version, github_repo};

use super::{api_config, api_device, api_profiles, api_system, diagnostics};
use super::sampler::Sampler;

/// Plafond des en-têtes reçus (octets accumulés avant parsing).
const MAX_HEADERS: usize = 64 * 1024;
/// Plafond du corps POST : 1 Mio — garde contre un client pathologique.
const MAX_BODY: usize = 1024 * 1024;
/// Timeout de lecture par connexion : un client lent ne doit pas retenir
/// un thread indéfiniment (Python : threads daemon, blocage socket borné).
const READ_TIMEOUT: Duration = Duration::from_secs(15);

/// Une requête parsée depuis le socket.
#[derive(Debug)]
pub struct HttpRequest {
    pub method: String,
    /// Chemin sans query (Python : `self.path.split("?")[0]`).
    pub path: String,
    /// Paramètres de query décodés (équivalent `parse_qs`, première valeur).
    /// Consommés par les routes à paramètres (`/api/profile?name=X`) du lot 2b-2.
    #[allow(dead_code)]
    pub query: Vec<(String, String)>,
    /// Corps brut (vide pour GET).
    pub body: Vec<u8>,
}

impl HttpRequest {
    /// Première valeur d'un paramètre de query.
    ///
    /// Miroir de `(q.get(name) or [""])[0]` de Python : absent → `None`
    /// (l'appelant applique son propre défaut). Consommé par les routes à
    /// paramètres du lot 2b-2.
    #[allow(dead_code)]
    pub fn query_first(&self, key: &str) -> Option<&str> {
        self.query.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    /// Corps JSON ; corps vide → `{}` (Python : `json.loads(raw or b"{}")`).
    pub fn json_body(&self) -> Result<Value, ()> {
        if self.body.is_empty() {
            return Ok(json!({}));
        }
        serde_json::from_slice(&self.body).map_err(|_| ())
    }
}

/// Index juste après la fin des en-têtes (`\r\n\r\n`), si présent.
fn split_head(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

/// Première ligne : `METHOD SP TARGET SP HTTP/x.x` → (method, target brut).
fn parse_request_line(line: &str) -> Option<(String, String)> {
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    Some((method, target))
}

/// Valeur d'un en-tête, insensible à la casse (Python : `self.headers.get`,
/// où `email.message.Message` est case-insensitive).
fn header_value(head: &str, name: &str) -> Option<String> {
    let wanted = name.to_lowercase();
    head.lines().skip(1).find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim()
            .eq_ignore_ascii_case(&wanted)
            .then(|| v.trim().to_string())
    })
}

/// Décodage percent d'une query string : `+` → espace, `%XX` en UTF-8.
/// Séquences invalides conservées littérales (robustesse, comme urllib).
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3])
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok());
                match hex {
                    Some(b) => {
                        out.push(b);
                        i += 3;
                    }
                    None => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parseur de query string — équivalent de `parse_qs` de Python : paires
/// `clef=valeur` séparées par `&`, `+` et `%XX` décodés.
///
/// Déviation documentée : Python jette les valeurs vides par défaut
/// (`keep_blank_values=False`) ; ici `a=` donne `("a", "")`, ce qui rend
/// `(q.get(name) or [""])[0]` identique côté appelant.
pub fn parse_query(qs: &str) -> Vec<(String, String)> {
    qs.split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}
/// Résultat de la lecture d'une requête depuis le socket.
#[derive(Debug)]
enum RequestRead {
    Ok(HttpRequest),
    /// Corps au-delà du plafond : l'appelant doit répondre 413.
    TooLarge,
    /// Requête incomplète ou invalide (timeout, EOF, première ligne).
    Malformed,
}

/// Lecture des en-têtes jusqu'à `\r\n\r\n`, puis du body selon
/// `Content-Length`, avec les plafonds par défaut.
fn read_http_request(stream: &mut TcpStream) -> RequestRead {
    read_http_request_with(stream, MAX_HEADERS, MAX_BODY)
}

/// Cœur de [`read_http_request`] avec plafonds explicites (tests : on
/// abaisse `max_body` plutôt que d'envoyer 1 Mio sur le socket).
///
/// Le body peut arriver fragmenté sur plusieurs segments TCP : on lit en
/// boucle jusqu'à la longueur attendue, au timeout ou à la fermeture du
/// client (Python : `self.rfile.read(length)` fait pareil).
fn read_http_request_with(
    stream: &mut TcpStream,
    max_headers: usize,
    max_body: usize,
) -> RequestRead {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];

    // 1. En-têtes : accumuler jusqu'à `\r\n\r\n` ou plafond atteint.
    let head_end = loop {
        if let Some(idx) = split_head(&buf) {
            break idx;
        }
        if buf.len() >= max_headers {
            return RequestRead::Malformed;
        }
        match stream.read(&mut chunk) {
            Ok(0) => return RequestRead::Malformed, // EOF avant fin d'en-têtes
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => return RequestRead::Malformed, // timeout ou erreur
        };
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut body: Vec<u8> = buf[head_end..].to_vec();

    let Some((method, target)) = head.lines().next().and_then(parse_request_line) else {
        return RequestRead::Malformed;
    };

    // 2. Body : `Content-Length` pilote la lecture complémentaire.
    let length: usize = header_value(&head, "Content-Length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if length > max_body {
        return RequestRead::TooLarge;
    }
    while body.len() < length {
        // Lecture au plus ce qu'il manque : le corps ne déborde jamais la
        // longueur annoncée (un `read` plein pourrait dépasser).
        let want = (length - body.len()).min(chunk.len());
        match stream.read(&mut chunk[..want]) {
            Ok(0) => break, // client parti tôt : on garde ce qu'on a
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }

    // 3. Chemin + query (Python : `split("?")[0]` puis `parse_qs`).
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), parse_query(q)),
        None => (target.clone(), Vec::new()),
    };

    RequestRead::Ok(HttpRequest { method, path, query, body })
}

/// Serveur HTTP local : dashboard + API JSON, un thread par connexion.
///
/// `updater` est la machine à états partagée avec le tray (Python : le
/// singleton `UPDATER` de `mad68/updater.py`, commun au HUD et au tray).
///
/// Miroir de `ThreadingHTTPServer` : les threads de connexion sont détachés
/// (Python : `daemon_threads = True`) — un client lent ou un job long
/// (diagnostic : 120 s) ne bloque pas le reste de l'API.
pub fn serve_http(
    sampler: Arc<Sampler>,
    host: &str,
    port: u16,
    stop: Arc<AtomicBool>,
    updater: Arc<Updater>,
) -> Result<(), std::io::Error> {
    let addr = format!("{host}:{port}");
    let listener = TcpListener::bind(&addr)?;
    listener.set_nonblocking(true)?;

    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
                let _ = stream.set_write_timeout(Some(READ_TIMEOUT));
                let sampler = sampler.clone();
                let stop = stop.clone();
                let updater = updater.clone();
                std::thread::spawn(move || {
                    handle_http_client(&mut stream, &sampler, &stop, &updater);
                });
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Réponse HTTP générique (statut + corps).
///
/// `Connection: close` + fermeture après une requête : Python sert en
/// HTTP/1.0 (une connexion par requête) ; les navigateurs se reconnectent
/// sans le remarquer.
fn respond(stream: &mut TcpStream, status: &str, content_type: &str, body: &str) {
    respond_bytes(stream, status, content_type, body.as_bytes());
}

/// Variante binaire : les assets PNG/ICO ne sont pas de l'UTF-8 valide
/// (Python : `self._send(200, asset.read_bytes(), kind)`).
fn respond_bytes(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn respond_json(stream: &mut TcpStream, status: &str, value: &Value) {
    respond(stream, status, "application/json", &value.to_string());
}

/// Erreur applicative au format Python : `{"error": msg}` + statut HTTP.
fn respond_error(stream: &mut TcpStream, status: &str, message: &str) {
    respond_json(stream, status, &json!({ "error": message }));
}

// ---------------------------------------------------------------------------
// Helpers partagés des modules `api_*` (lot 2b-2)
// ---------------------------------------------------------------------------

use std::path::Path;

/// Chaîne hexadécimale minuscule d'un flux d'octets (Python : `bytes.hex()`).
pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Lit un fichier JSON en tolérant le BOM UTF-8 (Python :
/// `read_text(encoding="utf-8-sig")`).
pub(crate) fn read_json_file(path: &Path) -> Result<Value, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let slice = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        &bytes[3..]
    } else {
        &bytes[..]
    };
    let text = std::str::from_utf8(slice).map_err(|e| e.to_string())?;
    serde_json::from_str(text).map_err(|e| e.to_string())
}

/// Écrit du JSON indenté sur deux espaces (Python :
/// `write_text(json.dumps(doc, indent=2), encoding="utf-8")`).
pub(crate) fn write_json_file(path: &Path, value: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    std::fs::write(path, text).map_err(|e| e.to_string())
}

/// Vérité de Python (`bool(v)`) : `None`/`0`/`""`/`[]`/`{}`/`False` sont
/// faux, tout le reste est vrai — y compris les chaînes non vides (Python :
/// `bool("0") == True`).
pub(crate) fn py_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|x| x != 0.0).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// Conversion d'une valeur JSON en `float` à la Python : nombre, booléen
/// (`float(True) == 1.0`) ou chaîne numérique (espaces tolérés). Clé absente →
/// `KeyError` (404) ; type invalide → `ValueError` (400).
pub(crate) fn py_float(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// Conversion d'une valeur JSON en `int` à la Python : entier, flottant
/// (tronqué, `int(2.7) == 2`), booléen ou chaîne numérique entière
/// (`int("2.5")` échoue en Python, donc ici aussi). Clé absente → 404 ;
/// type invalide → 400.
pub(crate) fn py_int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// `float(d[key])` : clé absente → [`HttpError::NotFound`], type invalide →
/// [`HttpError::BadRequest`].
pub(crate) fn req_num(d: &Value, key: &str) -> Result<f64, HttpError> {
    match d.get(key) {
        None => Err(HttpError::NotFound),
        Some(v) => py_float(v)
            .ok_or_else(|| HttpError::BadRequest(format!("could not convert '{key}' to float"))),
    }
}

/// `int(d[key])`, mêmes sémantiques que [`req_num`].
pub(crate) fn req_int(d: &Value, key: &str) -> Result<i64, HttpError> {
    match d.get(key) {
        None => Err(HttpError::NotFound),
        Some(v) => py_int(v)
            .ok_or_else(|| HttpError::BadRequest(format!("could not convert '{key}' to int"))),
    }
}

/// `bool(d[key])` : clé absente → [`HttpError::NotFound`], sinon vérité Python.
pub(crate) fn req_bool(d: &Value, key: &str) -> Result<bool, HttpError> {
    d.get(key)
        .map(|v| py_truthy(Some(v)))
        .ok_or(HttpError::NotFound)
}

/// `bool(d.get(key, default))` : clé absente → défaut, présente → vérité
/// Python (utilisée par `include_keymap`, `apply`, `default`, `enabled`).
pub(crate) fn opt_py_bool(d: &Value, key: &str, default: bool) -> bool {
    match d.get(key) {
        None => default,
        Some(v) => py_truthy(Some(v)),
    }
}

/// `float(d.get(key, default))` : clé absente → valeur par défaut, présente et
/// invalide → 400.
pub(crate) fn opt_num(d: &Value, key: &str, default: f64) -> Result<f64, HttpError> {
    match d.get(key) {
        None => Ok(default),
        Some(v) => py_float(v)
            .ok_or_else(|| HttpError::BadRequest(format!("could not convert '{key}' to float"))),
    }
}

/// `int(d.get(key, default))`, mêmes sémantiques que [`opt_num`].
pub(crate) fn opt_int(d: &Value, key: &str, default: i64) -> Result<i64, HttpError> {
    match d.get(key) {
        None => Ok(default),
        Some(v) => py_int(v)
            .ok_or_else(|| HttpError::BadRequest(format!("could not convert '{key}' to int"))),
    }
}

/// `d.get(key)` si c'est une chaîne non vide, sinon `None` (miroir des
/// `d.get("profile")` / `d.get("name")` followed by membership tests).
pub(crate) fn opt_str(d: &Value, key: &str) -> Option<String> {
    d.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
}

/// Version taguée sans le préfixe `v` (Python : `tag.lstrip("v")`).
fn strip_v(tag: &str) -> &str {
    tag.trim_start_matches('v')
}

/// Corps de `/api/update-check`, miroir du dict renvoyé par
/// `check_for_update()` de Python (`hud.py:635`) : vérification best-effort,
/// jamais d'exception — un échec réseau renvoie `checked: false`.
fn update_check_value() -> Value {
    let current = app_version();
    match check_for_update(github_repo(), current) {
        Ok(res) => {
            let (supported, why) = frozen_install_supported();
            // Une release sans installeur attaché reste reportable : on renvoie
            // l'utilisateur vers la page des releases plutôt qu'un bouton
            // qui ne peut rien faire.
            let can_install = res.has_update && res.asset.is_some() && supported;
            let install_note = if !supported {
                why
            } else if res.asset.is_none() {
                "This release has no installer attached, so it has to be \
                 downloaded from the releases page."
                    .to_string()
            } else {
                String::new()
            };
            let url = if res.release_url.is_empty() {
                format!("https://github.com/{}/releases", github_repo())
            } else {
                res.release_url.clone()
            };
            json!({
                "checked": true,
                "update": res.has_update,
                "current": res.current_version,
                "latest": strip_v(&res.latest_version),
                "url": url,
                "asset": res.asset,
                "can_install": can_install,
                "install_note": install_note,
            })
        }
        Err(e) => json!({
            "checked": false,
            "update": false,
            "error": e.to_string(),
            "current": current,
        }),
    }
}

/// Erreur de dispatch POST/GET — les statuts que produisent `do_POST` et
/// `do_GET` de Python : `KeyError` (chemin inconnu ou champ manquant) → 404,
/// toute autre exception → 400 avec son message ; les GET ajoutent 503
/// (`/api/keymap-status`, `/api/config`) et 500 (`/api/rules`).
#[derive(Debug)]
pub(crate) enum HttpError {
    /// Python : `raise KeyError(path)` → `{"error": "not found"}` + 404.
    NotFound,
    /// Python : n'importe quelle autre exception → `{"error": str(exc)}` + 400.
    BadRequest(String),
    /// Routes GET seulement : `self._json({"error": str(exc)}, 500)`
    /// (`/api/rules`, `/api/settings`). Les 503 (`/api/keymap-status`,
    /// `/api/config`) sont produits en ligne par les bras GET.
    Internal(String),
}

/// Une connexion : lire la requête, router, répondre, fermer.
fn handle_http_client(
    stream: &mut TcpStream,
    sampler: &Sampler,
    stop: &Arc<AtomicBool>,
    updater: &Arc<Updater>,
) {
    let req = match read_http_request(stream) {
        RequestRead::Ok(r) => r,
        RequestRead::TooLarge => {
            respond_error(stream, "413 Payload Too Large", "body too large");
            return;
        }
        RequestRead::Malformed => {
            respond_error(stream, "400 Bad Request", "bad request");
            return;
        }
    };

    match req.method.as_str() {
        "GET" => handle_get(stream, &req, sampler, updater),
        "POST" => handle_post(stream, &req, sampler, stop, updater),
        // Python : `BaseHTTPRequestHandler` sans `do_<METHOD>` → 501.
        _ => respond_error(stream, "501 Not Implemented", "unsupported method"),
    }
}

/// Routes GET — réponses JSON brutes (Python : `do_GET`, sans enveloppe).
fn handle_get(
    stream: &mut TcpStream,
    req: &HttpRequest,
    sampler: &Sampler,
    updater: &Arc<Updater>,
) {
    match req.path.as_str() {
        "/" | "/index.html" => {
            // Page d'accueil embarquée (Python : `PAGE_HOME`, composition
            // statique de CSS + BOARD_CSS + BOARD_JS — extraite verbatim
            // dans assets/home.html par le portage du lot 2b-2b).
            let html = include_str!("../../assets/home.html");
            respond(stream, "200 OK", "text/html; charset=utf-8", html);
        }
        "/hud" => {
            // Dashboard complet (Python : `PAGE_HUD` → assets/hud.html).
            let html = include_str!("../../assets/hud.html");
            respond(stream, "200 OK", "text/html; charset=utf-8", html);
        }
        "/logo.png" | "/icon.png" | "/icon.ico" => {
            // Branding lu à l'exécution depuis assets_dir() (bundle pour le
            // versionné, repo en dev). Fichier absent → 404 corps vide, la
            // page gère elle-même (Python : identique).
            let name = req.path.trim_start_matches('/');
            let asset = paths::assets_dir().join(name);
            let kind = if name.ends_with(".png") {
                "image/png"
            } else {
                "image/x-icon"
            };
            match std::fs::read(&asset) {
                Ok(bytes) => respond_bytes(stream, "200 OK", kind, &bytes),
                Err(_) => respond_bytes(stream, "404 Not Found", "image/png", b""),
            }
        }
        // Alias Rust conservés du lot 2a. Python sert la même donnée via
        // `/api/state` (+ `onboard`, lot 2b-2).
        "/api/snapshot" | "/api/telemetry" => {
            let snap = sampler.snapshot();
            let v = serde_json::to_value(&snap).unwrap_or_else(|_| json!({}));
            respond_json(stream, "200 OK", &v);
        }
        "/api/version" => {
            // Permet à un lanceur de distinguer « notre serveur, code à jour »
            // de « autre chose sur ce port » ou « serveur d'une run précédente »
            // (Python : `build_stamp()` — `pid` ajouté, `build` = version du
            // binaire car tray et HUD partagent le même exécutable).
            let v = json!({
                "app": "openmad-hud",
                "pid": std::process::id(),
                "version": app_version(),
                "build": format!("openmad-rs-{}", app_version()),
            });
            respond_json(stream, "200 OK", &v);
        }
        "/api/update-check" => {
            let v = update_check_value();
            respond_json(stream, "200 OK", &v);
        }
        "/api/update/status" => {
            // Photographie de la machine à états (Python : `UPDATER.snapshot()`).
            let snap = updater.snapshot();
            let v = serde_json::to_value(&snap).unwrap_or_else(|_| json!({}));
            respond_json(stream, "200 OK", &v);
        }
        // --- lot 2b-2 : état, configuration, profils, système ----------------
        "/api/state" => {
            // Snapshot + état onboard (Python : `body["onboard"] =
            // read_onboard(sampler.profile_dir)`).
            let snap = sampler.snapshot();
            let mut v = serde_json::to_value(&snap).unwrap_or_else(|_| json!({}));
            v["onboard"] = api_config::read_onboard(&sampler.profile_dir);
            respond_json(stream, "200 OK", &v);
        }
        "/api/device" => {
            respond_json(stream, "200 OK", &api_config::device_identity());
        }
        "/api/led-gain" => {
            respond_json(stream, "200 OK", &api_device::led_gain_get());
        }
        "/api/settings" => match api_system::settings_get(sampler) {
            Ok(v) => respond_json(stream, "200 OK", &v),
            Err(HttpError::Internal(msg)) => {
                respond_error(stream, "500 Internal Server Error", &msg)
            }
            Err(_) => respond_error(stream, "500 Internal Server Error", "internal error"),
        },
        "/api/keymap-status" => {
            // Lecture seule : elle alimente la bannière de Change Key Setting,
            // aucun comportement automatique (Python).
            let want = req.query_first("name").unwrap_or("").to_string();
            let dir = sampler.profile_dir.clone();
            match sampler.submit_timeout(
                move |kb| api_config::keymap_overview(&dir, kb, &want),
                Duration::from_secs(40),
            ) {
                Ok(v) => respond_json(stream, "200 OK", &v),
                Err(e) => respond_error(stream, "503 Service Unavailable", &e),
            }
        }
        "/api/profile" => {
            // Le nom arrive par la query ; validé comme un nom de profil pour
            // ne pas laisser la query sortir du dossier (le Python ne le fait
            // pas — durcissement assumé, même réponse 404 sinon).
            let name = req.query_first("name").unwrap_or("");
            let f = match api_profiles::safe_profile_name(name) {
                Ok(safe) => sampler.profile_dir.join(format!("{safe}.json")),
                Err(_) => sampler.profile_dir.join("\u{0}invalid"),
            };
            if !f.exists() {
                respond_error(stream, "404 Not Found", "no such profile");
            } else {
                // Déviation assumée : un document illisible renvoie 500 ici ;
                // Python laisse l'exception casser la connexion.
                match read_json_file(&f) {
                    Ok(v) => respond_json(stream, "200 OK", &v),
                    Err(e) => respond_error(stream, "500 Internal Server Error", &e),
                }
            }
        }
        "/api/profiles" => {
            respond_json(stream, "200 OK", &api_profiles::list(sampler));
        }
        "/api/processes" => {
            respond_json(stream, "200 OK", &api_system::processes_value());
        }
        "/api/rules" => match api_system::rules_value(sampler) {
            Ok(v) => respond_json(stream, "200 OK", &v),
            Err(HttpError::Internal(msg)) => {
                respond_error(stream, "500 Internal Server Error", &msg)
            }
            Err(_) => respond_error(stream, "500 Internal Server Error", "internal error"),
        },
        "/api/browse-exe" => {
            // Le dialogue est modal : le thread HTTP est bloqué jusqu'au
            // choix, comme en Python.
            respond_json(stream, "200 OK", &api_system::browse_exe());
        }
        "/api/config" => {
            match sampler.submit_timeout(api_config::read_full_config, Duration::from_secs(30)) {
                Ok(v) => respond_json(stream, "200 OK", &v),
                Err(e) => respond_error(stream, "503 Service Unavailable", &e),
            }
        }
        // Python : `self._send(404, b"not found", "text/plain")`.
        _ => respond(stream, "404 Not Found", "text/plain", "not found"),
    }
}

/// Routes POST — toute réponse successful est enveloppée
/// `{"ok": true, "result": …}` (Python : `do_POST`).
fn handle_post(
    stream: &mut TcpStream,
    req: &HttpRequest,
    sampler: &Sampler,
    stop: &Arc<AtomicBool>,
    updater: &Arc<Updater>,
) {
    // Corps JSON invalide → 400 « bad json » avant tout dispatch (Python).
    let body = match req.json_body() {
        Ok(v) => v,
        Err(()) => {
            respond_error(stream, "400 Bad Request", "bad json");
            return;
        }
    };
    match dispatch_post(&req.path, &body, sampler, stop, updater) {
        Ok(result) => respond_json(stream, "200 OK", &json!({ "ok": true, "result": result })),
        Err(HttpError::NotFound) => respond_error(stream, "404 Not Found", "not found"),
        Err(HttpError::BadRequest(msg)) => respond_error(stream, "400 Bad Request", &msg),
        // Défensif : `do_POST` de Python ne produit pas de 500, mais les
        // routes partagent le même type d'erreur que les GET.
        Err(HttpError::Internal(msg)) => {
            respond_error(stream, "500 Internal Server Error", &msg)
        }
    }
}

/// Aiguillage des routes POST (Python : `_dispatch`).
fn dispatch_post(
    path: &str,
    d: &Value,
    sampler: &Sampler,
    stop: &Arc<AtomicBool>,
    updater: &Arc<Updater>,
) -> Result<Value, HttpError> {
    match path {
        "/api/shutdown" => {
            // Utilisé uniquement pour qu'un lanceur plus récent remplace un
            // serveur périmé qui tient le port. Localhost-only, comme tout ici.
            //
            // Différence assumée avec Python (`os._exit(0)` après 0.2 s) : le
            // drapeau d'arrêt ne tue que la boucle du serveur — dans le mode
            // in-process du tray, tuer le processus emporterait le tray.
            stop.store(true, Ordering::SeqCst);
            Ok(json!({ "stopping": true }))
        }
        "/api/reset-ranges" => {
            // Oublie baseline/plage observée ; le prochain balayage ré-apporte.
            sampler.reset_ranges();
            Ok(Value::Null) // Python : `return None`
        }
        "/api/focus" => {
            // Isoler une touche : le sampler la lit en salve entre les
            // balayages complets (jauge de travel fluide).
            let new_focus = if d.get("clear").and_then(|v| v.as_bool()) == Some(true) {
                sampler.set_focus(None)
            } else {
                // Python : `int(d["row"])` — champ absent → KeyError → 404.
                let row = d
                    .get("row")
                    .and_then(|v| v.as_u64())
                    .ok_or(HttpError::NotFound)? as u8;
                let col = d
                    .get("col")
                    .and_then(|v| v.as_u64())
                    .ok_or(HttpError::NotFound)? as u8;
                sampler.set_focus(Some((row, col)))
            };
            // Python renvoie le tuple (ou None) : JSON [row, col] ou null.
            Ok(json!({ "focus": new_focus.map(|(r, c)| json!([r, c])) }))
        }
        "/api/diagnostic-report" => diagnostic_report(sampler, d),
        "/api/update/download" => update_download(updater),
        "/api/update/install" => update_install(stop, updater),

        // --- lot 2b-2 : device & features --------------------------------
        "/api/led-gain" => api_device::led_gain_post(d, sampler),
        "/api/apply-profile" => api_device::apply_profile(d, sampler),
        "/api/actuation" => api_device::actuation(d, sampler),
        "/api/rapid-trigger" => api_device::rapid_trigger(d, sampler),
        "/api/light" => api_device::light(d, sampler),
        "/api/box-light" => api_device::box_light(d, sampler),
        "/api/key-colors" => api_device::key_colors(d, sampler),
        "/api/dead-band" => api_device::dead_band(d, sampler),
        "/api/feature" => api_device::feature(d, sampler),
        "/api/game-mode" => api_device::game_mode(d, sampler),
        "/api/bottom-optimize" => api_device::bottom_optimize(d, sampler),
        "/api/advanced-key" => api_device::advanced_key(d, sampler),
        "/api/keycode" => api_device::keycode(d, sampler),
        "/api/save-flash" => api_device::save_flash(d, sampler),
        "/api/calibrate" => api_device::calibrate(d, sampler),
        "/api/factory-reset" => api_device::factory_reset(d, sampler),
        "/api/macro/set" => api_device::macro_set(d, sampler),
        "/api/macro/clear" => api_device::macro_clear(d, sampler),
        "/api/board/unlock" => api_device::board_unlock(d, sampler),

        // --- lot 2b-2 : profils & règles ----------------------------------
        "/api/profile/keymap/apply" => api_profiles::keymap_apply(d, sampler),
        "/api/profile/keymap/capture" => api_profiles::keymap_capture(d, sampler),
        "/api/profile/create" => api_profiles::create(d, sampler),
        "/api/profile/create-blank" => api_profiles::create_blank(d, sampler),
        "/api/profile/edit" => api_profiles::edit(d, sampler),
        "/api/profile/duplicate" => api_profiles::duplicate(d, sampler),
        "/api/profile/delete" => api_profiles::delete(d, sampler),
        "/api/profile/rename" => api_profiles::rename(d, sampler),
        "/api/profile/set-onboard" => api_profiles::set_onboard(d, sampler),
        "/api/profile/export" => api_profiles::export(d, sampler),
        "/api/profile/import" => api_profiles::import(d, sampler),
        "/api/profile/default" => api_profiles::set_default(d, sampler),
        "/api/rules/save" => api_profiles::rules_save(d, sampler),

        // --- lot 2b-2 : système --------------------------------------------
        "/api/settings/save" => api_system::settings_save(d, sampler),

        // Python : `raise KeyError(path)` en fin de `_dispatch`.
        _ => Err(HttpError::NotFound),
    }
}

/// `POST /api/diagnostic-report` — miroir du handler Python (`hud.py:1749`).
///
/// Sauvé dans un fichier plutôt que posté quelque part : l'utilisateur voit
/// exactement ce qu'il y a dedans et choisit s'il le joint — la seule façon
/// honnête de collecter des données hors d'une machine. Timeout 120 s comme
/// Python (`s.submit(_run, timeout=120)`).
fn diagnostic_report(sampler: &Sampler, d: &Value) -> Result<Value, HttpError> {
    let probe = d.get("write_probe").and_then(|v| v.as_bool()).unwrap_or(false);
    let profile_dir = sampler.profile_dir.clone();
    let report = sampler
        .submit_timeout(
            move |kb| diagnostics::run_report_job(kb, probe),
            Duration::from_secs(120),
        )
        .map_err(HttpError::BadRequest)?;

    // Nom de fichier : product id du rapport (ou « unknown ») + horodatage.
    // Déviation assumée : Python horodate en heure locale, ici UTC
    // (`crate::timestamp::utc_file_stamp`) — cosmétique uniquement.
    let pid = report
        .get("device")
        .and_then(|dev| dev.get("product_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let stamp = crate::timestamp::utc_file_stamp();
    let dest = profile_dir
        .parent()
        .unwrap_or(&profile_dir)
        .join("reports")
        .join(format!("openmad-report-{pid}-{stamp}.json"));
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| HttpError::BadRequest(e.to_string()))?;
    }
    let pretty = serde_json::to_string_pretty(&report)
        .map_err(|e| HttpError::BadRequest(e.to_string()))?;
    std::fs::write(&dest, pretty).map_err(|e| HttpError::BadRequest(e.to_string()))?;

    Ok(json!({
        "path": dest.to_string_lossy(),
        "report": report,
        "issue_url": diagnostics::diagnostic_issue_url(&report),
    }))
}

/// `POST /api/update/download` — miroir du handler Python (`hud.py:1719`).
///
/// L'asset est re-récupéré depuis GitHub plutôt que pris dans le corps de la
/// requête : le navigateur ne doit pas pouvoir nommer l'URL ni le hash
/// attendu de ce que ce processus va exécuter.
fn update_download(updater: &Updater) -> Result<Value, HttpError> {
    let res = check_for_update(github_repo(), app_version())
        .map_err(|e| HttpError::BadRequest(e.to_string()))?;
    if !res.has_update {
        return Err(HttpError::BadRequest("already up to date".into()));
    }
    let Some(asset) = res.asset else {
        return Err(HttpError::BadRequest(
            "this release has no installer attached".into(),
        ));
    };
    let (supported, why) = frozen_install_supported();
    if !supported {
        return Err(HttpError::BadRequest(why));
    }
    let snap = updater
        .start(asset, &res.latest_version)
        .map_err(|e| HttpError::BadRequest(e.to_string()))?;
    serde_json::to_value(&snap).map_err(|e| HttpError::BadRequest(e.to_string()))
}

/// `POST /api/update/install` — miroir du handler Python (`hud.py:1779`).
///
/// Fermer l'app est ce qui permet à l'installeur de remplacer l'exécutable
/// en cours : la réponse est envoyée d'abord, puis `on_exit` (le drapeau
/// d'arrêt du serveur) bascule.
fn update_install(stop: &Arc<AtomicBool>, updater: &Updater) -> Result<Value, HttpError> {
    let stop_clone = stop.clone();
    updater
        .install(Some(Box::new(move || {
            stop_clone.store(true, Ordering::SeqCst);
        })))
        .map_err(|e| HttpError::BadRequest(e.to_string()))?;
    let snap = updater.snapshot();
    serde_json::to_value(&snap).map_err(|e| HttpError::BadRequest(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;

    use crate::updater::Updater;

    fn tmp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("openmad-server-{name}"));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    /// Couple de sockets connectés : `f(serveur, client)`.
    fn with_client_pair<F: FnOnce(TcpStream, TcpStream)>(f: F) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = std::thread::spawn(move || listener.incoming().next().unwrap().unwrap());
        let client = TcpStream::connect(addr).unwrap();
        let server = accept.join().unwrap();
        f(server, client);
    }

    #[test]
    fn split_head_finds_boundary() {
        // "GET / HTTP/1.1" (14) + \r\n + \r\n → frontière à l'index 18.
        assert_eq!(split_head(b"GET / HTTP/1.1\r\n\r\nbody"), Some(18));
        // Frontière pas encore complète : None (il faudra lire davantage).
        assert_eq!(split_head(b"GET / HTTP/1.1\r\nHo"), None);
        // Vrai front dans le corps : la première occurrence gagne.
        // "a\r\nb" puis \r\n\r\n à l'index 4 → 8.
        assert_eq!(split_head(b"a\r\nb\r\n\r\nc\r\n\r\n"), Some(8));
    }

    #[test]
    fn parse_request_line_variants() {
        assert_eq!(
            parse_request_line("POST /api/x?a=1 HTTP/1.1"),
            Some(("POST".into(), "/api/x?a=1".into()))
        );
        // Cibles sans version HTTP sont acceptées (tolérance).
        assert_eq!(parse_request_line("GET /"), Some(("GET".into(), "/".into())));
        // Cible manquante → requête invalide.
        assert_eq!(parse_request_line("GET"), None);
        assert_eq!(parse_request_line(""), None);
    }

    #[test]
    fn header_value_is_case_insensitive() {
        let head = "POST / HTTP/1.1\r\nHost: local\r\nContent-Length: 42\r\n";
        assert_eq!(header_value(head, "Content-Length").as_deref(), Some("42"));
        assert_eq!(header_value(head, "content-length").as_deref(), Some("42"));
        assert_eq!(header_value(head, "CONTENT-LENGTH").as_deref(), Some("42"));
        assert_eq!(header_value(head, "Host").as_deref(), Some("local"));
        assert_eq!(header_value(head, "Absent"), None);
    }

    #[test]
    fn percent_decode_covers_forms() {
        assert_eq!(percent_decode("a%20b"), "a b");
        assert_eq!(percent_decode("a+b"), "a b");
        assert_eq!(percent_decode("vid%C3%A9o"), "vidéo");
        // Séquences invalides : jamais de panic. « %C3 » est un pair hex
        // valide dont l'octet seul n'est pas de l'UTF-8 : lossy → U+FFFD
        // (comme `unquote(..., errors="replace")` de Python).
        assert_eq!(percent_decode("%zz"), "%zz");
        assert_eq!(percent_decode("%C3"), "\u{FFFD}");
        assert_eq!(percent_decode("100%"), "100%");
    }

    #[test]
    fn parse_query_pairs_and_repeats() {
        assert_eq!(
            parse_query("name=zed&tag=a%20b"),
            vec![("name".into(), "zed".into()), ("tag".into(), "a b".into())]
        );
        // Paire sans '=' : valeur vide. Segments vides filtrés.
        assert_eq!(
            parse_query("flag&&x="),
            vec![("flag".into(), String::new()), ("x".into(), String::new())]
        );
        // Clés répétées : toutes conservées (parse_qs les grouperait).
        assert_eq!(parse_query("a=1&a=2").len(), 2);
        assert!(parse_query("").is_empty());
    }

    #[test]
    fn http_request_body_fragmented_over_socket() {
        // Le body arrive en trois segments TCP séparés : la lecture doit
        // boucler jusqu'à Content-Length (miroir de `rfile.read(length)`).
        with_client_pair(|mut server, mut client| {
            client
                .write_all(b"POST /api/x?name=zed HTTP/1.1\r\nHost: h\r\nContent-Length: 8\r\n\r\n")
                .unwrap();
            client.flush().unwrap();
            std::thread::sleep(Duration::from_millis(30));
            client.write_all(b"{\"a\": ").unwrap(); // 1er fragment (6 o.)
            client.flush().unwrap();
            std::thread::sleep(Duration::from_millis(30));
            client.write_all(b"1}").unwrap(); // 2e fragment complète le body (8 o.)
            client.flush().unwrap();

            match read_http_request(&mut server) {
                RequestRead::Ok(r) => {
                    assert_eq!(r.method, "POST");
                    assert_eq!(r.path, "/api/x");
                    assert_eq!(r.query_first("name"), Some("zed"));
                    assert_eq!(r.json_body().unwrap(), json!({ "a": 1 }));
                }
                other => panic!("lecture inattendue : {other:?}"),
            }
        });
    }

    #[test]
    fn http_request_rejects_oversized_body() {
        // Content-Length au-delà du plafond : refusé AVANT lecture du corps.
        with_client_pair(|mut server, mut client| {
            client
                .write_all(b"POST / HTTP/1.1\r\nContent-Length: 100\r\n\r\n")
                .unwrap();
            client.flush().unwrap();
            match read_http_request_with(&mut server, MAX_HEADERS, 8) {
                RequestRead::TooLarge => {}
                other => panic!("attendu TooLarge, reçu {other:?}"),
            }
        });
    }

    #[test]
    fn http_request_malformed_on_early_eof() {
        // Connexion fermée avant la fin des en-têtes : requête invalide.
        with_client_pair(|mut server, client| {
            drop(client);
            match read_http_request(&mut server) {
                RequestRead::Malformed => {}
                other => panic!("attendu Malformed, reçu {other:?}"),
            }
        });
    }

    #[test]
    fn json_body_empty_defaults_to_object() {
        let req = HttpRequest {
            method: "POST".into(),
            path: "/api/x".into(),
            query: Vec::new(),
            body: Vec::new(),
        };
        assert_eq!(req.json_body().unwrap(), json!({}));
        // Corps invalide : erreur propre (le handler répond « bad json »).
        let mut bad = req;
        bad.body = b"{pas du json".to_vec();
        assert!(bad.json_body().is_err());
    }

    #[test]
    fn dispatch_envelope_semantics() {
        let sampler = Sampler::new(tmp_dir("dispatch"), 0.03);
        let stop = Arc::new(AtomicBool::new(false));
        let updater = Arc::new(Updater::new());

        // reset-ranges : résultat `null` (Python `return None`).
        let out =
            dispatch_post("/api/reset-ranges", &json!({}), &sampler, &stop, &updater).unwrap();
        assert_eq!(out, Value::Null);

        // focus : row/col manquants → 404 (KeyError de Python), sinon [row, col].
        assert!(matches!(
            dispatch_post("/api/focus", &json!({}), &sampler, &stop, &updater),
            Err(HttpError::NotFound)
        ));
        let out =
            dispatch_post("/api/focus", &json!({"row": 2, "col": 5}), &sampler, &stop, &updater)
                .unwrap();
        assert_eq!(out["focus"], json!([2, 5]));
        let out =
            dispatch_post("/api/focus", &json!({"clear": true}), &sampler, &stop, &updater)
                .unwrap();
        assert_eq!(out["focus"], Value::Null);

        // Chemin inconnu : `raise KeyError(path)` de Python → 404.
        assert!(matches!(
            dispatch_post("/api/rien", &json!({}), &sampler, &stop, &updater),
            Err(HttpError::NotFound)
        ));
    }

    #[test]
    fn dispatch_shutdown_sets_stop_flag() {
        let sampler = Sampler::new(tmp_dir("dispatch-stop"), 0.03);
        let stop = Arc::new(AtomicBool::new(false));
        let updater = Arc::new(Updater::new());
        let out =
            dispatch_post("/api/shutdown", &json!({}), &sampler, &stop, &updater).unwrap();
        assert_eq!(out, json!({ "stopping": true }));
        assert!(stop.load(Ordering::SeqCst), "le drapeau d'arrêt est posé");
    }
}
