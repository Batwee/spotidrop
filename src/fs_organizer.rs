//! Sanitization des chemins, nommage des fichiers et rangement en sous-dossiers.
//!
//! Les règles couvrent simultanément les contraintes Windows (caractères
//! interdits, noms réservés, absence de point/espace final) et macOS/Linux
//! (longueur, séparateurs).

use std::path::{Path, PathBuf};

use crate::config::{FolderLayout, NamingScheme, OutputFormat, PipelineConfig};
use crate::matcher::strip_diacritics;
use crate::models::Track;

/// Longueur maximale d'un composant de chemin (avant extension), en caractères.
pub const MAX_COMPONENT_CHARS: usize = 120;

/// Longueur maximale du nom de fichier final, extension comprise.
pub const MAX_FILE_NAME_CHARS: usize = 160;

/// Composant utilisé lorsqu'un champ est vide après nettoyage.
const FALLBACK_COMPONENT: &str = "untitled";

/// Nom de dossier utilisé lorsqu'aucun artiste n'est disponible.
pub const UNKNOWN_ARTIST: &str = "Unknown Artist";

/// Nom de dossier utilisé lorsqu'aucun album n'est disponible.
pub const UNKNOWN_ALBUM: &str = "Unknown Album";

/// Caractères interdits par Windows (en plus de `/` et `\`).
const FORBIDDEN_CHARS: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

/// Noms de périphériques réservés par Windows.
const RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Ponctuation conservée dans les noms (lisible pour un non-technicien).
const ALLOWED_PUNCTUATION: &[char] = &[
    '-', '_', '.', '(', ')', '[', ']', '\'', '&', '+', '!', '#', '~', ',', '=', '@', ';',
];

fn is_forbidden(c: char) -> bool {
    FORBIDDEN_CHARS.contains(&c) || (c as u32) < 0x20 || c == '\u{7f}'
}

fn is_allowed(c: char) -> bool {
    c.is_alphanumeric() || c == ' ' || ALLOWED_PUNCTUATION.contains(&c)
}

/// Remplace les suites d'espaces par un espace unique.
fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut previous_space = false;
    for c in input.chars() {
        if c.is_whitespace() {
            if !previous_space {
                out.push(' ');
                previous_space = true;
            }
        } else {
            out.push(c);
            previous_space = false;
        }
    }
    out
}

/// Tronque une chaîne sur une frontière de caractère.
fn truncate_chars(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        return input.to_string();
    }
    input.chars().take(max_chars).collect()
}

/// `true` si le nom (extension exclue) est réservé par Windows.
pub fn is_reserved_name(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or(name).trim().to_ascii_uppercase();
    RESERVED_NAMES.contains(&base.as_str())
}

/// Nettoie un composant de chemin.
///
/// Renvoie `None` si le résultat est vide : l'appelant décide alors de la
/// valeur de repli (numéro de piste, dossier « inconnu », …).
pub fn sanitize_component(input: &str, ascii_only: bool) -> Option<String> {
    let source: String = if ascii_only {
        strip_diacritics(input)
    } else {
        input.to_string()
    };

    let mut out = String::with_capacity(source.len());
    let mut previous_dash = false;
    for c in source.chars() {
        // Tabulations et sauts de ligne sont traités comme de simples espaces.
        if c.is_whitespace() {
            out.push(' ');
            previous_dash = false;
            continue;
        }
        // En mode ASCII, tout caractère non-ASCII résiduel devient un tiret.
        let c = if ascii_only && !c.is_ascii() { '-' } else { c };

        if is_forbidden(c) || !is_allowed(c) {
            if !previous_dash && !out.is_empty() {
                out.push('-');
                previous_dash = true;
            }
            continue;
        }
        if c == '-' {
            if previous_dash || out.is_empty() {
                continue;
            }
            out.push('-');
            previous_dash = true;
            continue;
        }
        previous_dash = false;
        out.push(c);
    }

    let collapsed = collapse_whitespace(&out);
    // Windows refuse les points et espaces finaux.
    let cleaned = collapsed.trim().trim_end_matches(['.', ' ']).trim();
    let truncated = truncate_chars(cleaned, MAX_COMPONENT_CHARS);
    let final_component = truncated.trim_end_matches(['.', ' ']).trim().to_string();

    if final_component.is_empty() {
        return None;
    }
    if is_reserved_name(&final_component) {
        return Some(format!("{final_component}_"));
    }
    Some(final_component)
}

/// Variante de [`sanitize_component`] avec valeur de repli.
pub fn sanitize(input: &str, ascii_only: bool) -> String {
    sanitize_component(input, ascii_only).unwrap_or_else(|| FALLBACK_COMPONENT.to_string())
}

/// Nom du dossier racine de la playlist.
pub fn playlist_directory_name(playlist_name: &str, ascii_only: bool) -> String {
    sanitize(playlist_name, ascii_only)
}

/// Nom du fichier de rapport : `report_<playlist>_<date>_<qualité>.json`.
///
/// Le rapport est écrit à la racine du dossier de sortie (hors du dossier de la
/// playlist) et horodaté à la date d'export.
pub fn report_file_name(playlist_name: &str, format: OutputFormat, ascii_only: bool) -> String {
    let stem = sanitize(playlist_name, ascii_only);
    let date = chrono::Local::now().format("%Y-%m-%d");
    let quality = match format {
        OutputFormat::Mp3 | OutputFormat::Original => "MP3",
        OutputFormat::Flac => "FLAC",
        OutputFormat::Wav => "WAV",
    };
    format!("report_{stem}_{date}_{quality}.json")
}

/// Date compactée `AAAAMMJJ` à partir d'une date de sortie Spotify.
///
/// Accepte `2024`, `2024-05`, `2024-05-13` ou une date ISO complète.
pub fn compact_date(release_date: Option<&str>) -> Option<String> {
    let raw = release_date?;
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    match digits.len() {
        0 => None,
        1..=3 => None,
        4 => Some(format!("{digits}0101")),
        5..=7 => Some(format!("{digits}01")),
        _ => Some(digits[..8].to_string()),
    }
}

/// Préfixe numérique : position dans la playlist, sur deux chiffres minimum.
pub fn index_prefix(position: u32) -> String {
    format!("{:02}", position.max(1))
}

/// Nom de fichier final, extension comprise.
///
/// Le schéma [`NamingScheme::ArtistTitle`] (défaut) n'ajoute aucun préfixe
/// numérique : seul le numéro de piste interne au tag subsiste.
pub fn track_file_name(
    track: &Track,
    scheme: NamingScheme,
    extension: &str,
    ascii_only: bool,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    match scheme {
        NamingScheme::ArtistTitle => {}
        NamingScheme::IndexArtistTitle => parts.push(index_prefix(track.position)),
        NamingScheme::DateArtistTitle => parts.push(
            compact_date(track.release_date.as_deref())
                .unwrap_or_else(|| index_prefix(track.position)),
        ),
    }
    if let Some(artist) = sanitize_component(&track.artist_line(), ascii_only) {
        parts.push(artist);
    }
    parts.push(sanitize(&track.title, ascii_only));

    let stem = truncate_chars(&parts.join(" - "), MAX_FILE_NAME_CHARS - extension.len() - 1);
    let stem = stem.trim_end_matches([' ', '.', '-']).to_string();
    format!("{stem}.{extension}")
}

/// Sous-dossier relatif (vide pour une liste plate).
pub fn relative_directory(track: &Track, layout: FolderLayout, ascii_only: bool) -> PathBuf {
    let artist = sanitize_component(&track.artist_line(), ascii_only)
        .unwrap_or_else(|| UNKNOWN_ARTIST.to_string());
    let album = track
        .album
        .as_deref()
        .and_then(|a| sanitize_component(a, ascii_only))
        .unwrap_or_else(|| UNKNOWN_ALBUM.to_string());

    match layout {
        FolderLayout::Flat => PathBuf::new(),
        FolderLayout::ByArtist => PathBuf::from(artist),
        FolderLayout::ByAlbum => PathBuf::from(album),
        FolderLayout::ByArtistAlbum => PathBuf::from(artist).join(album),
    }
}

/// Chemin absolu de destination pour une piste.
pub fn resolve_output_path(
    root: &Path,
    playlist_dir: &str,
    track: &Track,
    config: &PipelineConfig,
    extension: &str,
) -> PathBuf {
    root.join(playlist_dir)
        .join(relative_directory(track, config.layout, config.ascii_filenames))
        .join(track_file_name(
            track,
            config.naming,
            extension,
            config.ascii_filenames,
        ))
}

/// Renvoie un chemin libre en suffixant ` (1)`, ` (2)`, … si nécessaire.
pub fn unique_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let parent = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "untitled".to_string());
    let extension = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();

    for suffix in 1..1000 {
        let candidate = parent.join(format!("{stem} ({suffix}){extension}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::OutputFormat;

    fn track(title: &str, artist: &str, position: u32) -> Track {
        Track {
            position,
            title: title.to_string(),
            artists: vec![artist.to_string()],
            album: Some("Album Test".to_string()),
            duration_ms: Some(180_000),
            track_number: Some(position),
            release_date: None,
            ..Default::default()
        }
    }

    #[test]
    fn replaces_windows_forbidden_characters() {
        let cleaned = sanitize_component("AC/DC: Back? <In> *Black*", false).unwrap();
        assert!(!cleaned.contains('/'));
        assert!(!cleaned.contains(':'));
        assert!(!cleaned.contains('?'));
        assert!(!cleaned.contains('<'));
        assert!(!cleaned.contains('>'));
        assert!(!cleaned.contains('*'));
        assert!(cleaned.contains("AC-DC"));
    }

    #[test]
    fn strips_trailing_dots_and_spaces() {
        let cleaned = sanitize_component("Album de ouf... ", false).unwrap();
        assert!(!cleaned.ends_with('.'));
        assert!(!cleaned.ends_with(' '));
        assert_eq!(cleaned, "Album de ouf");
    }

    #[test]
    fn empty_component_returns_none() {
        assert_eq!(sanitize_component("   ...  ", false), None);
        assert_eq!(sanitize_component("///", false), None);
        assert_eq!(sanitize("///", false), FALLBACK_COMPONENT);
    }

    #[test]
    fn reserved_windows_names_are_suffixed() {
        assert!(is_reserved_name("CON"));
        assert!(is_reserved_name("con.mp3"));
        assert!(is_reserved_name("LPT1"));
        assert!(!is_reserved_name("CONTROL"));
        let cleaned = sanitize_component("NUL", false).unwrap();
        assert_eq!(cleaned, "NUL_");
    }

    #[test]
    fn control_characters_and_tabs_are_removed() {
        let cleaned = sanitize_component("Titre\tavec\nsaut", false).unwrap();
        assert_eq!(cleaned, "Titre avec saut");
    }

    #[test]
    fn ascii_mode_transliterates_accents() {
        let cleaned = sanitize_component("Été à Saint-Étienne", true).unwrap();
        assert_eq!(cleaned, "Ete a Saint-Etienne");
        assert!(cleaned.is_ascii());
    }

    #[test]
    fn non_ascii_mode_keeps_accents() {
        let cleaned = sanitize_component("Été à Saint-Étienne", false).unwrap();
        assert_eq!(cleaned, "Été à Saint-Étienne");
    }

    #[test]
    fn long_components_are_truncated_on_char_boundary() {
        let long = "é".repeat(500);
        let cleaned = sanitize_component(&long, false).unwrap();
        assert_eq!(cleaned.chars().count(), MAX_COMPONENT_CHARS);
    }

    #[test]
    fn index_artist_title_naming() {
        let t = track("Bohemian Rhapsody", "Queen", 7);
        assert_eq!(
            track_file_name(&t, NamingScheme::IndexArtistTitle, "mp3", false),
            "07 - Queen - Bohemian Rhapsody.mp3"
        );
    }

    #[test]
    fn artist_title_naming_has_no_index() {
        let t = track("Bohemian Rhapsody", "Queen", 7);
        assert_eq!(
            track_file_name(&t, NamingScheme::ArtistTitle, "mp3", false),
            "Queen - Bohemian Rhapsody.mp3"
        );
    }

    #[test]
    fn date_artist_title_naming_uses_release_date() {
        let mut t = track("Imagine", "John Lennon", 1);
        t.release_date = Some("1971-09-09".to_string());
        assert_eq!(
            track_file_name(&t, NamingScheme::DateArtistTitle, "flac", false),
            "19710909 - John Lennon - Imagine.flac"
        );
    }

    #[test]
    fn date_artist_title_falls_back_to_index() {
        let t = track("Imagine", "John Lennon", 3);
        assert!(track_file_name(&t, NamingScheme::DateArtistTitle, "mp3", false)
            .starts_with("03 - "));
    }

    #[test]
    fn compact_date_variants() {
        assert_eq!(compact_date(Some("2024")), Some("20240101".to_string()));
        assert_eq!(compact_date(Some("2024-05")), Some("20240501".to_string()));
        assert_eq!(compact_date(Some("2024-05-13")), Some("20240513".to_string()));
        assert_eq!(compact_date(Some("2024-05-13T10:00:00Z")), Some("20240513".to_string()));
        assert_eq!(compact_date(None), None);
        assert_eq!(compact_date(Some("")), None);
    }

    #[test]
    fn forbidden_characters_in_file_names_are_removed() {
        let t = track("Rock?/Roll", "AC/DC", 1);
        let name = track_file_name(&t, NamingScheme::IndexArtistTitle, "mp3", false);
        assert_eq!(name, "01 - AC-DC - Rock-Roll.mp3");
    }

    #[test]
    fn file_name_respects_max_length() {
        let t = track(&"T".repeat(400), &"A".repeat(400), 1);
        let name = track_file_name(&t, NamingScheme::IndexArtistTitle, "mp3", false);
        assert!(name.chars().count() <= MAX_FILE_NAME_CHARS);
        assert!(name.ends_with(".mp3"));
    }

    #[test]
    fn layout_builds_expected_subdirectories() {
        let t = track("Song", "Daft Punk", 1);
        assert_eq!(relative_directory(&t, FolderLayout::Flat, false), PathBuf::new());
        assert_eq!(
            relative_directory(&t, FolderLayout::ByArtist, false),
            PathBuf::from("Daft Punk")
        );
        assert_eq!(
            relative_directory(&t, FolderLayout::ByAlbum, false),
            PathBuf::from("Album Test")
        );
        assert_eq!(
            relative_directory(&t, FolderLayout::ByArtistAlbum, false),
            PathBuf::from("Daft Punk").join("Album Test")
        );
    }

    #[test]
    fn layout_uses_fallback_for_missing_album() {
        let mut t = track("Song", "Daft Punk", 1);
        t.album = None;
        assert_eq!(
            relative_directory(&t, FolderLayout::ByAlbum, false),
            PathBuf::from(UNKNOWN_ALBUM)
        );
    }

    #[test]
    fn resolve_output_path_combines_every_level() {
        let dir = tempfile::tempdir().unwrap();
        let t = track("Song", "Daft Punk", 2);
        let config = PipelineConfig {
            layout: FolderLayout::ByArtistAlbum,
            naming: NamingScheme::IndexArtistTitle,
            ..Default::default()
        };
        let path = resolve_output_path(dir.path(), "Ma Playlist", &t, &config, "mp3");
        assert!(path.ends_with(Path::new("Ma Playlist").join("Daft Punk").join("Album Test").join("02 - Daft Punk - Song.mp3")));
    }

    #[test]
    fn unique_path_suffixes_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("01 - A - B.mp3");
        std::fs::write(&first, b"x").unwrap();
        let second = unique_path(&first);
        assert_eq!(second.file_name().unwrap(), "01 - A - B (1).mp3");
    }

    #[test]
    fn output_format_extensions() {
        assert_eq!(OutputFormat::Mp3.extension(), Some("mp3"));
        assert_eq!(OutputFormat::Flac.extension(), Some("flac"));
        assert_eq!(OutputFormat::Original.extension(), None);
        assert!(OutputFormat::Mp3.accepts(Some("MP3")));
        assert!(!OutputFormat::Mp3.accepts(Some("flac")));
        assert!(OutputFormat::Original.accepts(Some("ogg")));
    }
}
