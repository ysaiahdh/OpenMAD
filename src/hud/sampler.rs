//! Échantillonneur de télémétrie : possession du handle USB, balayage des
//! touches ~33 Hz, file de jobs device, salve « focus » sur une touche isolée
//! et suivi du baseline / de la plage observée par touche.
//!
//! Miroir strict de la classe `Sampler` de `src/mad68/hud.py`
//! (`_run` / `_sample_loop` / `_init_static` / `reset_ranges` / `submit`).

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::device::{DeviceError, Mad68};
use crate::keycodes::label;

/// Durée d'attente par défaut d'un job device (Python : `timeout=20.0`).
pub const DEFAULT_JOB_TIMEOUT: Duration = Duration::from_secs(20);

// Constantes de télémétrie — miroir de `src/mad68/hud.py`.
/// Amplitude sous laquelle un écart ADC est du bruit, pas une pression.
pub const NOISE_FLOOR: i32 = 25;
/// Plage ADC supposée au premier balayage, avant toute observation.
pub const ASSUMED_RANGE: i32 = 500;
/// Course complète en unités brutes du capteur de trip (3.50 mm).
pub const FULL_TRAVEL_RAW: f64 = 350.0;
/// Lectures « trip » par salve quand une touche est isolée (Python :
/// `FOCUS_BURST = 12` — un paquet au lieu de quatorze, la jauge suit le
/// doigt au lieu de marcher).
pub const FOCUS_BURST: usize = 12;
/// Longueur conservée de la trace de focus (Python : `FOCUS_TRACE_LEN`).
pub const FOCUS_TRACE_LEN: usize = 160;

/// Une touche pour la télémétrie et l'affichage.
///
/// Schéma identique au dict produit par la boucle « for i in range(total) »
/// de `_sample_loop` (Python) : `i, row, col, name, adc, rest, delta, trip,
/// travel, mm, src, cal` — l'ordre de déclaration est l'ordre de sérialisation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyTelemetry {
    pub i: usize,
    pub row: u8,
    pub col: u8,
    pub name: String,
    /// Lecture ADC brute (u16 comme le transport).
    pub adc: u16,
    /// Valeur de repos (baseline) apprise au premier balayage.
    pub rest: i32,
    /// Écart signé à la baseline.
    pub delta: i32,
    /// Trip brut (unités = 1/100 mm quand il est positif).
    pub trip: u16,
    /// Course normalisée 0..1 (3 décimales comme Python).
    pub travel: f64,
    /// Course en millimètres (2 décimales comme Python).
    pub mm: f64,
    /// Source de la mesure : `"trip"`, `"sensor"` ou `"rest"`.
    pub src: String,
    /// La touche est-elle calibrée ?
    pub cal: bool,
}

/// Focus d'une touche isolée pour la jauge de travel (Python : le dict
/// `{"row", "col", "mm", "trace"}` écrit dans le snapshot à chaque lecture).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FocusInfo {
    pub row: u8,
    pub col: u8,
    pub mm: f64,
    pub trace: Vec<f64>,
}

/// Instantané d'état de la télémétrie (snapshot).
///
/// Miroir de `Snapshot.to_json()` de Python : mêmes clés, `sample_hz` et
/// `sweep_ms` arrondis à une décimale.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub keys: Vec<KeyTelemetry>,
    pub calibrated: usize,
    pub total: usize,
    pub sample_hz: f64,
    pub samples: usize,
    pub active_profile: Option<String>,
    pub profiles: Vec<String>,
    pub error: Option<String>,
    pub sweep_ms: f64,
    pub connected: bool,
    pub focus: Option<FocusInfo>,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            keys: Vec::new(),
            calibrated: 0,
            // Le défaut Python est `TOTAL_KEYS` (75), pas la taille du board
            // de développement : la valeur réelle arrive à la connexion.
            total: crate::protocol::TOTAL_KEYS,
            sample_hz: 0.0,
            samples: 0,
            active_profile: None,
            profiles: Vec::new(),
            error: None,
            sweep_ms: 0.0,
            connected: false,
            focus: None,
        }
    }
}

/// Fonction exécutée sur le thread device par [`Sampler::submit`].
///
/// Le résultat est un `serde_json::Value` : les endpoints HTTP le sérialisent
/// tels quels pour le client. En cas d'échec, la chaîne d'erreur est renvoyée
/// au caller (Python : `job.error`).
pub type DeviceJob =
    Arc<dyn Fn(&mut Mad68) -> Result<serde_json::Value, String> + Send + Sync>;

/// Unité de travail : la fonction + le canal one-shot de son résultat.
struct QueuedJob {
    func: DeviceJob,
    tx: mpsc::Sender<Result<serde_json::Value, String>>,
}

/// État du focus (partagé entre le thread device et les handlers HTTP).
#[derive(Debug, Default)]
struct FocusState {
    /// Touche isolée à échantillonner en priorité, ou `None`.
    current: Option<(u8, u8)>,
    /// Historique glissant des courses `mm` de la touche isolée.
    trace: Vec<f64>,
}

/// Baseline et plage observée par touche (partagées comme en Python :
/// écrites par le thread device, remises à zéro par `reset_ranges`).
#[derive(Debug, Default)]
struct Ranges {
    baseline: Vec<i32>,
    observed: Vec<i32>,
}

/// Géométrie, libellés et calibration figés à la connexion.
///
/// Miroir des attributs posés par `_init_static` de Python (`rows`, `cols`,
/// `total_keys`, `names`, `calibration`).
#[derive(Debug, Clone)]
pub struct StaticInfo {
    /// Lignes de la matrice : rejoué dans les atomics [`Sampler::rows`] à la
    /// connexion (Python : `_init_static` pose `self.rows`).
    pub rows: usize,
    pub cols: usize,
    pub total: usize,
    pub names: Vec<String>,
    pub calibration: Vec<bool>,
}

/// Échantillonneur de télémétrie en arrière-plan.
#[derive(Clone)]
pub struct Sampler {
    pub profile_dir: PathBuf,
    pub interval: Duration,
    snapshot: Arc<RwLock<Snapshot>>,
    stop: Arc<AtomicBool>,
    /// File de jobs device (FIFO), partagée avec [`Sampler::submit`].
    jobs: Arc<Mutex<VecDeque<QueuedJob>>>,
    focus: Arc<Mutex<FocusState>>,
    ranges: Arc<Mutex<Ranges>>,
    /// Géométrie du board connecté, posée à chaque `_init_static` (Python :
    /// `sampler.rows` / `sampler.cols` / `sampler.total_keys`, lus par les
    /// handlers HTTP — `_fit_colors`, `key_colors_all`…). Valeurs par défaut :
    /// constantes du protocole, comme les attributs de classe de Python.
    rows: Arc<AtomicUsize>,
    cols: Arc<AtomicUsize>,
    total_keys: Arc<AtomicUsize>,
    /// Profil actif (Python : `sampler.active_profile`, assigné par la détection
    /// à la connexion et par les handlers `/api/apply-profile`, `/api/profile/*`).
    active: Arc<Mutex<Option<String>>>,
}

impl Sampler {
    pub fn new(profile_dir: PathBuf, interval_secs: f64) -> Self {
        Self {
            profile_dir,
            interval: Duration::from_secs_f64(interval_secs.max(0.01)),
            snapshot: Arc::new(RwLock::new(Snapshot::default())),
            stop: Arc::new(AtomicBool::new(false)),
            jobs: Arc::new(Mutex::new(VecDeque::new())),
            focus: Arc::new(Mutex::new(FocusState::default())),
            ranges: Arc::new(Mutex::new(Ranges::default())),
            rows: Arc::new(AtomicUsize::new(crate::protocol::MATRIX_ROWS)),
            cols: Arc::new(AtomicUsize::new(crate::protocol::MATRIX_COLS)),
            total_keys: Arc::new(AtomicUsize::new(crate::protocol::TOTAL_KEYS)),
            active: Arc::new(Mutex::new(None)),
        }
    }

    /// Lignes de la matrice du board connecté (Python : `sampler.rows`).
    pub fn rows(&self) -> usize {
        self.rows.load(Ordering::SeqCst)
    }

    /// Colonnes de la matrice du board connecté (Python : `sampler.cols`).
    pub fn cols(&self) -> usize {
        self.cols.load(Ordering::SeqCst)
    }

    /// Nombre total de touches du board connecté (Python : `sampler.total_keys`).
    pub fn total_keys(&self) -> usize {
        self.total_keys.load(Ordering::SeqCst)
    }

    /// Liste triée des profils disponibles (Python : `s.available_profiles()`).
    pub fn available_profiles(&self) -> Vec<String> {
        available_profiles(&self.profile_dir)
    }

    /// Fixe le profil actif (Python : `s.active_profile = name`).
    pub fn set_active_profile(&self, name: Option<String>) {
        if let Ok(mut g) = self.active.lock() {
            *g = name;
        }
    }

    /// Profil actif courant (Python : `s.active_profile`).
    pub fn active_profile(&self) -> Option<String> {
        self.active.lock().map(|g| g.clone()).unwrap_or(None)
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snapshot.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// Oublie le baseline et la plage observée : le prochain balayage
    /// ré-apporte les valeurs (Python : `reset_ranges`, exposé par
    /// `POST /api/reset-ranges`).
    pub fn reset_ranges(&self) {
        let mut r = self.ranges.lock().unwrap_or_else(|e| e.into_inner());
        r.baseline.clear();
        r.observed.clear();
    }

    /// Fixe (ou efface avec `None`) la touche isolée échantillonnée en
    /// priorité ; la trace de focus est vidée comme dans le handler Python
    /// `/api/focus`. Renvoie le focus résultat — c'est ce que l'endpoint
    /// renvoie au client (`{"focus": s.focus}`).
    pub fn set_focus(&self, target: Option<(u8, u8)>) -> Option<(u8, u8)> {
        let mut f = self.focus.lock().unwrap_or_else(|e| e.into_inner());
        f.current = target;
        f.trace.clear();
        f.current
    }

    /// Focus couramment échantillonné (None si aucune touche isolée).
    pub fn focus(&self) -> Option<(u8, u8)> {
        self.focus
            .lock()
            .map(|f| f.current)
            .unwrap_or(None)
    }

    /// Exécute `func` sur le thread device et renvoie son résultat.
    ///
    /// Miroir de `Sampler.submit` de Python : la fonction tourne sur le thread
    /// qui possède le handle USB exclusif (les handlers HTTP ne peuvent donc
    /// pas toucher le clavier directement), et le caller attend au plus
    /// [`DEFAULT_JOB_TIMEOUT`]. Timeout → `"device thread did not respond"` ;
    /// échec de la fonction → son message d'erreur tel quel.
    pub fn submit(
        &self,
        func: impl Fn(&mut Mad68) -> Result<serde_json::Value, String> + Send + Sync + 'static,
    ) -> Result<serde_json::Value, String> {
        self.submit_timeout(func, DEFAULT_JOB_TIMEOUT)
    }

    /// Variante de [`Sampler::submit`] avec un timeout explicite (Python :
    /// `submit(fn, timeout=…)` — 120 s pour le rapport de diagnostic).
    pub fn submit_timeout(
        &self,
        func: impl Fn(&mut Mad68) -> Result<serde_json::Value, String> + Send + Sync + 'static,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        let (tx, rx) = mpsc::channel();
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(QueuedJob {
                func: Arc::new(func),
                tx,
            });
        // Le canal porte le résultat du job : timeout du canal = le thread
        // device n'a pas répondu, erreur du job = son message tel quel.
        match rx.recv_timeout(timeout) {
            Ok(outcome) => outcome,
            Err(_) => Err("device thread did not respond".to_string()),
        }
    }

    /// Démarre la boucle d'échantillonnage dans un thread détaché.
    ///
    /// Miroir de `_run` + `_sample_loop` de Python : reconnexion avec backoff
    /// exponentiel (1 s → 10 s), `_init_static` à chaque (re)connexion, jobs
    /// servis en tête de chaque boucle, salve de focus entre les balayages.
    pub fn start(&self) {
        let profile_dir = self.profile_dir.clone();
        let interval = self.interval;
        let snap_arc = self.snapshot.clone();
        let stop_arc = self.stop.clone();
        let jobs_arc = self.jobs.clone();
        let focus_arc = self.focus.clone();
        let ranges_arc = self.ranges.clone();
        let active_arc = self.active.clone();
        let rows_arc = self.rows.clone();
        let cols_arc = self.cols.clone();
        let total_arc = self.total_keys.clone();

        std::thread::spawn(move || {
            let mut kb_opt: Option<Mad68> = None;
            let mut statics: Option<StaticInfo> = None;
            let mut sample_count = 0usize;
            let mut window_start = Instant::now();
            let mut window_count = 0usize;
            let mut current_hz = 0.0f64;
            // Taille du board connu : un changement à la reconnexion invalide
            // le baseline indexé par touche (Python `_init_static`).
            let mut known_total = crate::protocol::TOTAL_KEYS;
            // Backoff exponentiel sur échec (Python `_run` : ×2, plafonné à
            // 10 s, remis à 1 s à chaque connexion réussie).
            let mut backoff = 1.0f64;

            while !stop_arc.load(Ordering::SeqCst) {
                // --- (Re)connexion + `_init_static` -------------------------
                if kb_opt.is_none() {
                    // `writes=True` comme le sampler Python : les jobs
                    // (application de profil…) doivent pouvoir écrire. Le sas
                    // d'écriture bloque toujours les boards non vérifiés.
                    let mut kb = Mad68::new(true, false, 1000, None, false);
                    match kb.open().and_then(|_| init_static(&mut kb)) {
                        Ok(st) => {
                            if st.total != known_total {
                                let mut r =
                                    ranges_arc.lock().unwrap_or_else(|e| e.into_inner());
                                r.baseline.clear();
                                r.observed.clear();
                            }
                            known_total = st.total;
                            // Géométrie du board connecté, lisible par les
                            // handlers HTTP (Python : `self.rows/cols/total_keys`
                            // posés dans `_init_static`).
                            rows_arc.store(st.rows, Ordering::SeqCst);
                            cols_arc.store(st.cols, Ordering::SeqCst);
                            total_arc.store(st.total, Ordering::SeqCst);
                            // Détection du profil déjà appliqué : une fois par
                            // connexion, sur le handle qu'on vient d'ouvrir
                            // (Python : `self._detect_active_profile(kb)`,
                            // assignation inconditionnelle).
                            *active_arc.lock().unwrap_or_else(|e| e.into_inner()) =
                                detect_active_profile(&profile_dir, &mut kb);
                            statics = Some(st);
                            kb_opt = Some(kb);
                            backoff = 1.0;
                        }
                        Err(e) => {
                            let active = active_arc
                                .lock()
                                .map(|g| g.clone())
                                .unwrap_or(None);
                            publish_error(
                                &snap_arc,
                                &e.to_string(),
                                &profile_dir,
                                &active,
                            );
                            fail_jobs(&jobs_arc, &e.to_string());
                            interruptible_sleep(&stop_arc, Duration::from_secs_f64(backoff));
                            backoff = (backoff * 2.0).min(10.0);
                            continue;
                        }
                    }
                }

                let Some(kb) = kb_opt.as_mut() else { continue };
                let Some(st) = statics.clone() else { continue };

                // --- salve de focus (touche isolée) --------------------------
                let focus_now = focus_arc
                    .lock()
                    .map(|f| f.current)
                    .unwrap_or(None);
                if let Some((row, col)) = focus_now {
                    for _ in 0..FOCUS_BURST {
                        if stop_arc.load(Ordering::SeqCst) {
                            break;
                        }
                        match kb.read_trip_mm(row, col) {
                            Ok(mm) => {
                                let focus_json = {
                                    let mut f = focus_arc.lock().unwrap_or_else(|e| e.into_inner());
                                    f.trace.push(mm);
                                    // `del trace[:-FOCUS_TRACE_LEN]` de Python.
                                    let over = f.trace.len().saturating_sub(FOCUS_TRACE_LEN);
                                    if over > 0 {
                                        f.trace.drain(..over);
                                    }
                                    FocusInfo { row, col, mm, trace: f.trace.clone() }
                                };
                                if let Ok(mut g) = snap_arc.write() {
                                    g.focus = Some(focus_json);
                                }
                            }
                            // Lecture en échec : on sort de la salve et le
                            // balayage complet reprend la main (Python).
                            Err(_) => break,
                        }
                        // Comme Python : les jobs sont servis entre chaque
                        // lecture de la salve.
                        drain_jobs(&jobs_arc, kb);
                    }
                }

                // --- balayage complet ----------------------------------------
                let t0 = Instant::now();
                let sweep = (|| -> Result<(Vec<u16>, Vec<u16>), DeviceError> {
                    let adc = kb.read_adc_raw(None)?;
                    let trip = kb.read_trip_raw(None)?;
                    Ok((adc, trip))
                })();
                let sweep_ms = t0.elapsed().as_secs_f64() * 1000.0;
                let (adc, trip) = match sweep {
                    Ok(v) => v,
                    Err(e) => {
                        // Handle suspect : on le referme, les jobs attendent
                        // échouent et le backoff reprend la main (Python :
                        // l'exception remonte jusqu'à `_run`).
                        fail_jobs(&jobs_arc, &e.to_string());
                        kb_opt = None;
                        statics = None;
                        let active = active_arc
                            .lock()
                            .map(|g| g.clone())
                            .unwrap_or(None);
                        publish_error(
                            &snap_arc,
                            &e.to_string(),
                            &profile_dir,
                            &active,
                        );
                        interruptible_sleep(&stop_arc, Duration::from_secs_f64(backoff));
                        backoff = (backoff * 2.0).min(10.0);
                        continue;
                    }
                };

                let keys = {
                    let mut r = ranges_arc.lock().unwrap_or_else(|e| e.into_inner());
                    compute_sweep(&adc, &trip, &st, &mut r)
                };

                // --- comptage Hz sur fenêtre d'une seconde --------------------
                sample_count += 1;
                window_count += 1;
                let now = Instant::now();
                let window = now.duration_since(window_start).as_secs_f64();
                if window >= 1.0 {
                    current_hz = window_count as f64 / window;
                    window_start = now;
                    window_count = 0;
                }

                if let Ok(mut g) = snap_arc.write() {
                    g.keys = keys;
                    g.calibrated = st.calibration.iter().filter(|&&v| v).count();
                    g.total = st.total;
                    g.sample_hz = round_prec(current_hz, 1);
                    g.samples = sample_count;
                    g.active_profile = active_arc
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or(None);
                    g.profiles = available_profiles(&profile_dir);
                    g.sweep_ms = round_prec(sweep_ms, 1);
                    g.connected = true;
                    g.error = None;
                    // `focus` est conservé tel quel (Python recopie
                    // `self._snapshot.focus` dans le nouveau snapshot).
                }

                // Le mode focus tourne expressément plus vite (Python : 5 ms
                // au lieu de l'intervalle) sans saturer USB/CPU.
                let nap = if focus_now.is_some() {
                    Duration::from_millis(5)
                } else {
                    interval
                };
                interruptible_sleep(&stop_arc, nap);
            }
        });
    }
}

/// Liste triée des profils disponibles (Python : `available_profiles`).
///
/// Fonction libre pour être appelable depuis la boucle détachée sans emprunt
/// à `&self`, et testable sans device.
fn available_profiles(profile_dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    if let Ok(entries) = fs::read_dir(profile_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    names.push(stem.to_string());
                }
            }
        }
    }
    names.sort();
    names
}

/// Publie le snapshot d'erreur Python : remplacement complet
/// (`Snapshot(error, connected=False, profiles, active_profile conservé)`).
fn publish_error(
    snap_arc: &Arc<RwLock<Snapshot>>,
    error: &str,
    profile_dir: &Path,
    active_profile: &Option<String>,
) {
    if let Ok(mut g) = snap_arc.write() {
        *g = Snapshot {
            error: Some(error.to_string()),
            connected: false,
            profiles: available_profiles(profile_dir),
            active_profile: active_profile.clone(),
            ..Default::default()
        };
    }
}

/// Sommeil interruptible par le drapeau d'arrêt (Python : `self._stop.wait`).
fn interruptible_sleep(stop: &AtomicBool, dur: Duration) {
    let mut remaining = dur;
    while remaining > Duration::ZERO && !stop.load(Ordering::SeqCst) {
        let chunk = remaining.min(Duration::from_millis(25));
        std::thread::sleep(chunk);
        remaining = remaining.saturating_sub(chunk);
    }
}

/// `_init_static` de Python : géométrie du board branché, libellés des
/// touches (keymap) et statut de calibration, figés à la connexion.
fn init_static(kb: &mut Mad68) -> Result<StaticInfo, DeviceError> {
    let rows = kb.matrix_rows();
    let cols = kb.matrix_cols();
    let total = kb.total_keys();
    let keymap = kb.read_keymap()?;
    let mut names = Vec::with_capacity(total);
    for r in 0..rows {
        for c in 0..cols {
            let off = (r * cols + c) * 2;
            let kc = if off + 1 < keymap.len() {
                u16::from_be_bytes([keymap[off], keymap[off + 1]])
            } else {
                0
            };
            names.push(label(kc));
        }
    }
    let calibration = kb
        .read_calibration_status(None)?
        .into_iter()
        .map(|v| v != 0)
        .collect();
    Ok(StaticInfo { rows, cols, total, names, calibration })
}

/// Un balayage complet : ADC + trip bruts → télémétrie par touche, en
/// maintenant le baseline et la plage observée.
///
/// Miroir de la boucle « for i in range(total) » de `_sample_loop` (Python).
/// Fonction pure (aucun handle USB) pour être testable sans device.
fn compute_sweep(adc: &[u16], trip: &[u16], st: &StaticInfo, ranges: &mut Ranges) -> Vec<KeyTelemetry> {
    let total = st.total.min(adc.len());
    // Premier balayage : le repos courant devient le baseline, la plage
    // observée démarre à la valeur supposée (Python : `if not self.baseline`).
    if ranges.baseline.is_empty() {
        ranges.baseline = adc.iter().map(|&v| v as i32).collect();
        ranges.observed = vec![ASSUMED_RANGE; total];
    }
    let mut keys = Vec::with_capacity(total);
    for (i, &sample) in adc.iter().enumerate().take(total) {
        let base = *ranges.baseline.get(i).unwrap_or(&0);
        let delta = sample as i32 - base;
        let mag = delta.abs();
        // La plage observée ne décroît jamais pendant la session (Python).
        let observed = {
            let slot = ranges.observed.get_mut(i);
            match slot {
                Some(o) => {
                    *o = (*o).max(mag);
                    *o
                }
                None => mag,
            }
        };
        let span = observed.max(ASSUMED_RANGE) as f64;
        let raw_trip = *trip.get(i).unwrap_or(&0);

        let (travel, travel_mm, src) = if raw_trip > 0 {
            // Le trip brut est en 1/100 mm : la source la plus fiable.
            (
                (raw_trip as f64 / FULL_TRAVEL_RAW).min(1.0),
                raw_trip as f64 / 100.0,
                "trip",
            )
        } else if mag > NOISE_FLOOR {
            let t = (mag as f64 / span).min(1.0);
            (t, t * FULL_TRAVEL_RAW / 100.0, "sensor")
        } else {
            (0.0, 0.0, "rest")
        };

        let row = (i / st.cols.max(1)) as u8;
        let col = (i % st.cols.max(1)) as u8;
        keys.push(KeyTelemetry {
            i,
            row,
            col,
            name: st.names.get(i).cloned().unwrap_or_else(|| "?".to_string()),
            adc: sample,
            rest: base,
            delta,
            trip: raw_trip,
            travel: round_prec(travel, 3),
            mm: round_prec(travel_mm, 2),
            src: src.to_string(),
            cal: st.calibration.get(i).copied().unwrap_or(false),
        });
    }
    keys
}

/// Arrondi décimal à `decimals` chiffres — même comportement que le `round()`
/// de Python sur la valeur binaire exacte (demi-sur-paire), via le formatage
/// exact de Rust suivi d'un parse.
pub fn round_prec(x: f64, decimals: usize) -> f64 {
    if !x.is_finite() {
        return x;
    }
    format!("{x:.decimals$}")
        .parse::<f64>()
        .unwrap_or(x)
}

/// Exécute tous les jobs en attente sur le handle device courant.
///
/// Miroir de `_drain_jobs` de Python : fonction libre (et non méthode) pour
/// que la boucle détachée de [`Sampler::start`] n'emprunte pas `&self`.
/// Une fonction qui échoue renvoie son erreur au caller au lieu de faire
/// tomber le sampler.
fn drain_jobs(jobs: &Arc<Mutex<VecDeque<QueuedJob>>>, kb: &mut Mad68) {
    loop {
        let job = jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front();
        match job {
            Some(j) => {
                let outcome = (j.func)(kb);
                let _ = j.tx.send(outcome);
            }
            None => break,
        }
    }
}

/// Échoue tous les jobs en attente : les callers reçoivent
/// `"device unavailable: <raison>"` au lieu de hang jusqu'au timeout
/// (miroir de la branche `except` de `_run` de Python).
fn fail_jobs(jobs: &Arc<Mutex<VecDeque<QueuedJob>>>, reason: &str) {
    let mut q = jobs.lock().unwrap_or_else(|e| e.into_inner());
    while let Some(job) = q.pop_front() {
        let _ = job.tx.send(Err(format!("device unavailable: {reason}")));
    }
}

/// Détecte le profil actuellement appliqué sur le clavier (Python
/// `_detect_active_profile`) : le profil dont le plan d'application est vide
/// est celui déjà en place sur le board.
///
/// Coûteux (lectures bulk par profil candidat) : appelé uniquement à la
/// (re)connexion. Les profils illisibles sont ignorés (miroir du
/// `except: continue` de Python).
fn detect_active_profile(profile_dir: &Path, kb: &mut Mad68) -> Option<String> {
    for name in available_profiles(profile_dir) {
        let path = profile_dir.join(format!("{name}.json"));
        if let Ok(prof) = crate::profile::Profile::load(&path) {
            // `include_keymap: false` comme le défaut Python : les key
            // bindings ne s'appliquent jamais en bascule automatique.
            if let Ok(plan) = prof.plan(kb, false) {
                if plan.is_empty() {
                    return Some(name);
                }
            }
        }
    }
    None
}
#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("openmad-hud-{name}"));
        let _ = fs::create_dir_all(&dir);
        // Purge des *.json hérités d'une exécution précédente.
        if let Ok(entries) = fs::read_dir(&dir) {
            for e in entries.flatten() {
                if e.path().extension().and_then(|x| x.to_str()) == Some("json") {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
        dir
    }

    /// StaticInfo de test : 2 rangées × 3 colonnes, 6 touches.
    fn test_static() -> StaticInfo {
        StaticInfo {
            rows: 2,
            cols: 3,
            total: 6,
            names: (0..6).map(|i| format!("K{i}")).collect(),
            calibration: vec![true, false, true, false, false, true],
        }
    }

    #[test]
    fn snapshot_default_matches_python_totals() {
        // Python : `total: int = TOTAL_KEYS` (75), pas la taille du board.
        let snap = Snapshot::default();
        assert_eq!(snap.total, crate::protocol::TOTAL_KEYS);
        assert!(!snap.connected);
        assert!(snap.focus.is_none());
    }

    #[test]
    fn compute_sweep_first_pass_is_baseline_rest() {
        // Premier balayage : baseline = adc, écart nul → source "rest".
        let st = test_static();
        let mut ranges = Ranges::default();
        let adc = vec![100u16; 6];
        let trip = vec![0u16; 6];
        let keys = compute_sweep(&adc, &trip, &st, &mut ranges);
        assert_eq!(keys.len(), 6);
        assert_eq!(ranges.baseline, vec![100; 6]);
        assert_eq!(ranges.observed, vec![ASSUMED_RANGE; 6]);
        for k in &keys {
            assert_eq!(k.src, "rest");
            assert_eq!(k.rest, 100);
            assert_eq!(k.delta, 0);
            assert_eq!(k.mm, 0.0);
            assert_eq!(k.travel, 0.0);
        }
        // Libellés et calibration indexés par touche.
        assert_eq!(keys[0].name, "K0");
        assert!(keys[0].cal);
        assert!(!keys[1].cal);
        // row/col : i / cols, i % cols (Python `key_rowcol`).
        assert_eq!((keys[4].row, keys[4].col), (1, 1));
    }

    #[test]
    fn compute_sweep_trip_source_wins() {
        // Trip brut positif : source "trip", mm = raw / 100 (2 décimales).
        let st = test_static();
        let mut ranges = Ranges::default();
        let adc = vec![100u16; 6];
        let mut trip = vec![0u16; 6];
        trip[2] = 123;
        let keys = compute_sweep(&adc, &trip, &st, &mut ranges);
        assert_eq!(keys[2].src, "trip");
        assert_eq!(keys[2].trip, 123);
        assert_eq!(keys[2].mm, 1.23);
        // travel est arrondi à 3 décimales comme Python : round(123/350, 3).
        assert_eq!(keys[2].travel, 0.351);
        // Les autres touches restent au repos.
        assert_eq!(keys[0].src, "rest");
    }

    #[test]
    fn compute_sweep_sensor_range_grows_and_never_shrinks() {
        // Plage observée : monte avec le plus grand écart vu, ne redescend
        // jamais (Python : `if mag > self.observed_range[i]`).
        let st = test_static();
        let mut ranges = Ranges::default();
        let trip = vec![0u16; 6];

        // Balayage 1 : repos → baseline.
        compute_sweep(&vec![100u16; 6], &trip, &st, &mut ranges);

        // Balayage 2 : écart 300 < ASSUMED_RANGE → span plafonné à 500,
        // travel = 300/500 = 0.6, mm = 0.6 × 3.5 = 2.1.
        let adc2 = vec![400u16, 100, 100, 100, 100, 100];
        let keys = compute_sweep(&adc2, &trip, &st, &mut ranges);
        assert_eq!(keys[0].src, "sensor");
        assert_eq!(keys[0].delta, 300);
        assert_eq!(keys[0].mm, 2.1);
        assert_eq!(ranges.observed[0], ASSUMED_RANGE);

        // Balayage 3 : écart 600 → la plage monte à 600, travel = 1.0.
        let adc3 = vec![700u16, 100, 100, 100, 100, 100];
        let keys = compute_sweep(&adc3, &trip, &st, &mut ranges);
        assert_eq!(ranges.observed[0], 600);
        assert_eq!(keys[0].mm, 3.5);
        assert_eq!(keys[0].travel, 1.0);

        // Balayage 4 : écart 100 → la plage reste à 600 (ne shrinks pas),
        // travel = 100/600 ≈ 0.167, mm = round(0.1667 × 3.5, 2) = 0.58.
        let adc4 = vec![200u16, 100, 100, 100, 100, 100];
        let keys = compute_sweep(&adc4, &trip, &st, &mut ranges);
        assert_eq!(ranges.observed[0], 600);
        assert_eq!(keys[0].mm, 0.58);

        // Sous le plancher de bruit : retour au repos.
        let adc5 = vec![110u16, 100, 100, 100, 100, 100];
        let keys = compute_sweep(&adc5, &trip, &st, &mut ranges);
        assert_eq!(keys[0].src, "rest");
        assert_eq!(keys[0].delta, 10);
    }

    #[test]
    fn round_prec_matches_python_half_even() {
        // Python round() : demi-sur-paire sur la valeur binaire exacte.
        assert_eq!(round_prec(0.125, 2), 0.12);
        assert_eq!(round_prec(2.675, 2), 2.67); // 2.675 en binaire < 2.675
        assert_eq!(round_prec(1.005, 2), 1.0); // 1.005 en binaire < 1.005
        assert_eq!(round_prec(3.14159, 3), 3.142);
        assert_eq!(round_prec(f64::NAN, 2).is_nan(), true);
        assert_eq!(round_prec(f64::INFINITY, 2), f64::INFINITY);
    }

    #[test]
    fn focus_set_and_clear() {
        let sampler = Sampler::new(tmp_dir("focus"), 0.03);
        assert_eq!(sampler.focus(), None);
        assert_eq!(sampler.set_focus(Some((2, 3))), Some((2, 3)));
        assert_eq!(sampler.focus(), Some((2, 3)));
        // Effacement : la trace est vidée et le focus redevient None.
        assert_eq!(sampler.set_focus(None), None);
        assert_eq!(sampler.focus(), None);
    }

    #[test]
    fn reset_ranges_learns_again() {
        let sampler = Sampler::new(tmp_dir("ranges"), 0.03);
        {
            let mut r = sampler.ranges.lock().unwrap();
            r.baseline = vec![1; 4];
            r.observed = vec![2; 4];
        }
        sampler.reset_ranges();
        let r = sampler.ranges.lock().unwrap();
        assert!(r.baseline.is_empty());
        assert!(r.observed.is_empty());
    }

    #[test]
    fn available_profiles_sorted_json_only() {
        let dir = tmp_dir("profiles");
        let _ = fs::write(dir.join("zeek.json"), "{}");
        let _ = fs::write(dir.join("alpha.json"), "{}");
        let _ = fs::write(dir.join("notes.txt"), "ignore-moi");
        assert_eq!(available_profiles(&dir), vec!["alpha", "zeek"]);
    }

    #[test]
    fn init_static_requires_open_device() {
        // Handle jamais ouvert : read_keymap échoue (NotOpen), comme Python
        // où `_init_static` ne tourne que dans le `with Mad68(...)`.
        let mut kb = Mad68::new(false, false, 100, None, false);
        assert!(init_static(&mut kb).is_err());
    }

    #[test]
    fn publish_error_replaces_snapshot() {
        let dir = tmp_dir("publish");
        let _ = fs::write(dir.join("b.json"), "{}");
        let _ = fs::write(dir.join("a.json"), "{}");
        let sampler = Sampler::new(dir.clone(), 0.03);
        // État « connecté » simulé, puis erreur.
        {
            let mut g = sampler.snapshot.write().unwrap();
            g.connected = true;
            g.keys.push(KeyTelemetry {
                i: 0, row: 0, col: 0, name: "X".into(), adc: 0, rest: 0,
                delta: 0, trip: 0, travel: 0.0, mm: 0.0, src: "rest".into(),
                cal: false,
            });
        }
        publish_error(
            &sampler.snapshot,
            "panne USB",
            &dir,
            &Some("alpha".to_string()),
        );
        let snap = sampler.snapshot();
        assert_eq!(snap.error.as_deref(), Some("panne USB"));
        assert!(!snap.connected);
        assert!(snap.keys.is_empty());
        assert_eq!(snap.profiles, vec!["a", "b"]);
        // Le profil actif est conservé (Python passe `active_profile` tel quel).
        assert_eq!(snap.active_profile.as_deref(), Some("alpha"));
    }

    #[test]
    fn submit_timeout_without_device_thread() {
        // Pas de `start()` : personne ne draine la file → timeout, comme
        // Python (`TimeoutError("device thread did not respond")`).
        let sampler = Sampler::new(tmp_dir("submit"), 0.03);
        let err = sampler
            .submit_timeout(|_kb| Ok(serde_json::json!({})), Duration::from_millis(50))
            .unwrap_err();
        assert!(err.contains("device thread did not respond"));
    }

    #[test]
    fn drain_jobs_runs_pending_job() {
        let sampler = Sampler::new(tmp_dir("drain"), 0.03);
        let (tx, rx) = mpsc::channel();
        sampler.jobs.lock().unwrap().push_back(QueuedJob {
            func: Arc::new(|_kb: &mut Mad68| Ok(serde_json::json!({"ok": true}))),
            tx,
        });
        // Mad68 non ouvert : la fonction du job ignore le handle.
        let mut kb = Mad68::new(false, false, 500, None, false);
        drain_jobs(&sampler.jobs, &mut kb);
        let outcome = rx.recv_timeout(Duration::from_millis(200)).expect("job reply");
        assert_eq!(outcome.unwrap()["ok"], true);
        assert!(sampler.jobs.lock().unwrap().is_empty(), "file vidée");
    }

    #[test]
    fn drain_jobs_propagates_job_error() {
        let sampler = Sampler::new(tmp_dir("drain-err"), 0.03);
        let (tx, rx) = mpsc::channel();
        sampler.jobs.lock().unwrap().push_back(QueuedJob {
            func: Arc::new(|_kb: &mut Mad68| Err("boom".to_string())),
            tx,
        });
        let mut kb = Mad68::new(false, false, 500, None, false);
        drain_jobs(&sampler.jobs, &mut kb);
        let err = rx.recv_timeout(Duration::from_millis(200)).unwrap().unwrap_err();
        assert_eq!(err, "boom");
    }

    #[test]
    fn fail_jobs_reports_device_unavailable() {
        let sampler = Sampler::new(tmp_dir("fail"), 0.03);
        let (tx, rx) = mpsc::channel();
        sampler.jobs.lock().unwrap().push_back(QueuedJob {
            func: Arc::new(|_kb: &mut Mad68| Ok(serde_json::json!({}))),
            tx,
        });
        fail_jobs(&sampler.jobs, "panne USB");
        let err = rx.recv_timeout(Duration::from_millis(200)).unwrap().unwrap_err();
        assert_eq!(err, "device unavailable: panne USB");
        assert!(sampler.jobs.lock().unwrap().is_empty());
    }

    #[test]
    fn detect_active_profile_without_profiles() {
        let dir = tmp_dir("detect");
        let mut kb = Mad68::new(false, false, 500, None, false);
        // Dossier vide → aucun profil ne peut matcher.
        assert_eq!(detect_active_profile(&dir, &mut kb), None);
    }

    #[test]
    fn detect_active_profile_skips_unreadable() {
        let dir = tmp_dir("detect-bad");
        // JSON invalide : ignoré sans interrompre le balayage (Python :
        // `except Exception: continue`).
        let _ = fs::write(dir.join("casse.json"), "{ pas du JSON");
        let mut kb = Mad68::new(false, false, 500, None, false);
        assert_eq!(detect_active_profile(&dir, &mut kb), None);
    }
}
