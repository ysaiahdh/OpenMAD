# Instructions de développement : OpenMAD (Rust natif Windows)

## Contexte du projet

Ce dépôt contient **OpenMAD**, un pilote et utilitaire Windows natif en **Rust**
(crate/binaire `openmad-rs`) pour les claviers magnétiques MAD68 (série MAD68 HE),
communiquant via USB HID. La migration depuis l'implémentation Python d'origine
(`src/mad68/`, `tools/`) est terminée et ce code a été supprimé : l'application et
son build sont 100 % Rust. Seul subsiste `packaging/make_icon.py`, utilitaire de
développement autonome (régénération de `assets/icon.ico` depuis `assets/icon.png`)
qui n'intervient ni dans `cargo build` ni dans l'installeur.

## Règles pour le code Rust

1. **Commentaires obligatoires** : ajoute systématiquement des commentaires détaillés
   sur les parties complexes (construction des paquets HID, masques binaires, offsets
   dans `protocol.rs`, multi-threading du sampler et du serveur HUD).
2. **Gestion des erreurs** : jamais `.unwrap()` en production. `thiserror` pour les
   erreurs de la bibliothèque (`src/lib.rs` et modules : `DeviceError`, `ProfileError`,
   `UpdaterError`, …), `anyhow` pour le binaire et ses points d'entrée (`src/main.rs`,
   sous-commandes `backup`, `restore`, `hud`, `tray`).
3. **Architecture actuelle** :
   - `src/main.rs` : point d'entrée unique avec `clap` ; sans sous-commande, démarre
     le tray.
   - `src/lib.rs` : cœur bibliothèque et ré-exports publics.
   - `src/protocol.rs` : trames HID (vendor, lecture/écriture tampon), offsets,
     `flashOp`, versions de protocole.
   - `src/device.rs` & `src/devices.rs` : transport USB via la crate `hidapi` ;
     table des cartes (VID `0x373B`, PID → matrice et fonctionnalités).
   - `src/keycodes.rs` : voir la décision « table-based » (règle 4).
   - `src/profile.rs` & `src/settings.rs` : structures sérialisables `serde` /
     `serde_json` (profils JSON, `settings.json`).
   - `src/switcher.rs` : bascule automatique de profils selon l'application au
     premier plan (debounce, dwell minimum, reconnexion USB à chaud).
   - `src/hud/` : module découpé — `mod.rs` (API publique + `HudArgs`), `sampler.rs`
     (possession du handle USB, échantillonnage ~33 Hz), `server.rs` (serveur HTTP
     local 127.0.0.1 + aiguillage des routes), `api_device.rs`, `api_config.rs`,
     `api_profiles.rs`, `api_system.rs` (routes JSON), `rules.rs` (projection des
     profils vers `switcher.json`), `diagnostics.rs` (rapport des cartes inconnues),
     `overlay.rs` (overlay Win32).
   - `src/timestamp.rs` : horodatages UTC ISO 8601 sans dépendance externe.
   - `src/backup.rs` & `src/restore.rs` : snapshot et restauration de la mémoire
     onboard du clavier.
   - `src/tray.rs` : icône de barre des tâches (`tray-icon`) + boucle de bascule.
   - `src/updater.rs` : vérification et téléchargement des releases GitHub.
   - `src/version.rs` & `src/paths.rs` : lecture de `version.ini` ; chemins —
     ressources embarquées vs données utilisateur (`%APPDATA%`).
   - `assets/home.html` & `assets/hud.html` : dashboard embarqué dans le binaire via
     `include_str!` dans `src/hud/server.rs`.
   - `build.rs` : crate `winresource` — icône et métadonnées de version lues dans
     `version.ini`.
4. **Décision keycodes (`src/keycodes.rs`)** : design **table-based** — `match` sur
   les usages HID de base combiné à des tableaux de constantes (`LETTERS`, `DIGITS`,
   `FUNCTION_KEYS`, plages de couches QMK 16 bits), en parité avec l'ancien
   dictionnaire Python. Tout keycode non reconnu est rendu en **hexadécimal**
   (`0xNNNN`) plutôt que deviné, sans duplication de tables. Ne pas convertir en
   énumérations `#[repr(u8/u16)]` : la plage QMK 16 bits est vaste, l'exhaustivité
   typée imposerait de répertorier des usages inconnus au lieu de les rendre en hex.
5. **Validation** : `cargo check` puis `cargo test` avant de considérer une tâche
   terminée. Les trames de `protocol.rs` sont verrouillées par des tests unitaires
   de parité octet à octet hérités de la migration : toute modification du protocole
   doit les mettre à jour.

## Spécificités Windows (cible principale)

- **Compilateur** : cible `x86_64-pc-windows-msvc` ; profil release LTO, `strip`,
  `panic = "abort"` (voir `Cargo.toml`).
- **Switcher (`src/switcher.rs`)** : utilise la crate `windows`
  (`GetForegroundWindow`, `GetWindowTextW`, `GetWindowThreadProcessId`,
  `OpenProcess`, `QueryFullProcessImageNameW`) pour identifier le nom de
  l'exécutable actif au premier plan sans dépendance externe lourde.
- **HUD (`src/hud/overlay.rs`)** : overlay Win32 toujours au premier plan
  (`WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`) afin de
  ne jamais voler le focus clavier/souris pendant un jeu plein écran et de ne pas
  apparaître dans `Alt+Tab`.
- **Serveur HUD (`src/hud/server.rs`)** : écoute exclusivement sur `127.0.0.1`
  (port par défaut 8787) ; jamais d'exposition réseau.
- **Packaging** : conserve la compatibilité avec le script Inno Setup
  `packaging/mad68.iss` — il lit `version.ini` au compile-time, installe le binaire
  autonome `target/release/openmad-rs.exe` (renommé `OpenMAD.exe`), `version.ini`
  et les assets ; sortie `packaging/Output/OpenMAD-Setup-<version>.exe`,
  installation per-user sans élévation.
- **Release** : `.github/workflows/release.yml` — tout push sur `main` dont la
  version de `version.ini` n'est pas encore taguée déclenche le build du binaire +
  installeur, l'attestation de provenance, le tag `v<version>` et la publication
  GitHub. Ne pas créer le tag manuellement : il ferait sauter le build.