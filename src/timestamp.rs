//! Horodatages UTC minimaux, sans dépendance externe.
//!
//! Miroir de `datetime.now(timezone.utc).isoformat()` de Python :
//! `YYYY-MM-DDTHH:MM:SS.ffffff+00:00`. Conversion jours-depuis-l'époque →
//! date civile : algorithme d'Howard Hinnant (domaine public).

use std::time::{SystemTime, UNIX_EPOCH};

/// Instant UTC courant au format ISO 8601 (microsecondes incluses).
pub fn utc_now_iso() -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    utc_iso(now.as_secs() as i64, now.subsec_micros())
}

/// Tampon de nom de fichier `YYYYMMDD-HHMMSS` (Python : `strftime("%Y%m%d-%H%M%S")`).
///
/// Déviation assumée : Python utilise l'heure *locale* pour le nom de fichier
/// du rapport ; ici UTC, pour rester sans dépendance ni appel plateforme.
/// Cosmétique uniquement — l'ordre alphabétique des horodatages est préservé.
pub fn utc_file_stamp() -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = now.as_secs() as i64;
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400);
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Instant UTC courant au format ISO 8601, **seconde près** (Python :
/// `datetime.now().astimezone().isoformat(timespec="seconds")` du bundle
/// d'export de profils — déviation assumée : UTC au lieu de l'heure locale,
/// même format sinon).
pub fn utc_now_iso_seconds() -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = now.as_secs() as i64;
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}+00:00",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Tampon de nom de fichier `YYYYMMDDTHHMMSSZ` (Python :
/// `strftime("%Y%m%dT%H%M%SZ")` de `_emergency_backup`, pris juste avant une
/// réinitialisation d'usine).
pub fn utc_backup_stamp() -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    backup_stamp(now.as_secs() as i64)
}

/// Cœur pur (testable) : secondes depuis l'époque → `YYYYMMDDTHHMMSSZ`.
pub fn backup_stamp(secs: i64) -> String {
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400);
    format!(
        "{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Cœur pur (testable) : secondes + microsecondes depuis l'époque → ISO 8601.
pub fn utc_iso(secs: i64, micros: u32) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{micros:06}+00:00",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Jours depuis l'époque (1970-01-01) → date civile (algorithme d'Howard
/// Hinnant). Gère les valeurs négatives (dates avant l'époque).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Jours depuis l'époque → date civile, version inverse (tests only).
#[cfg(test)]
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64; // [0, 399]
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64; // [0, 11]
    let doy = (153 * mp + 2) / 5 + d as u64 - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe as i64 - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_zero_formats() {
        assert_eq!(
            utc_iso(0, 0),
            "1970-01-01T00:00:00.000000+00:00"
        );
        assert_eq!(utc_iso(1, 5), "1970-01-01T00:00:01.000005+00:00");
        // Avant l'époque : rem_euclid/div_euclid gèrent le négatif.
        assert_eq!(utc_iso(-1, 0), "1969-12-31T23:59:59.000000+00:00");
    }

    #[test]
    fn civil_roundtrip_known_dates() {
        // Annes bissextiles, changements de siècle, dates avant l'époque.
        for &(y, m, d) in &[
            (1970, 1, 1),
            (2000, 2, 29),  // bissextile siècle
            (2024, 2, 29),  // bissextile
            (2023, 3, 1),   // après février non bissextile
            (1969, 12, 31), // avant l'époque
            (2100, 3, 1),   // 2100 n'est PAS bissextile
        ] {
            let days = days_from_civil(y, m, d);
            assert_eq!(civil_from_days(days), (y, m, d), "pour {y}-{m}-{d}");
        }
    }

    #[test]
    fn file_stamp_shape() {
        let stamp = utc_file_stamp();
        assert_eq!(stamp.len(), 15, "format YYYYMMDD-HHMMSS : {}", stamp);
        assert_eq!(&stamp[8..9], "-");
        assert!(stamp.bytes().all(|b| b.is_ascii_digit() || b == b'-'));
    }

    #[test]
    fn backup_stamp_shape() {
        // 2024-02-29 01:02:03 UTC = 1709168523 s depuis l'époque.
        assert_eq!(backup_stamp(1_709_168_523), "20240229T010203Z");
        let stamp = utc_backup_stamp();
        assert_eq!(stamp.len(), 16, "format YYYYMMDDTHHMMSSZ : {}", stamp);
        assert_eq!(&stamp[8..9], "T");
        assert!(stamp.ends_with('Z'));
    }

    #[test]
    fn now_iso_is_parseable_shape() {
        let s = utc_now_iso();
        assert!(s.ends_with("+00:00"));
        assert_eq!(s.len(), "2026-01-01T00:00:00.000000+00:00".len());
    }
}