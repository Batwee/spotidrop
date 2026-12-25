//! Écriture des tags audio et de la pochette intégrée.
//!
//! Un seul code chemin couvre MP3 (ID3v2) et FLAC/OGG (Vorbis comments) :
//! le type de tag principal est déduit du conteneur, puis `lofty` gère
//! l'encodage propre à chaque format.

use std::path::Path;

use lofty::config::WriteOptions;
use lofty::file::{AudioFile, TaggedFile, TaggedFileExt};
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey, Tag, TagType};

use crate::error::Result;
use crate::models::{CoverArt, Track};

/// Vue normalisée des tags lus depuis un fichier audio.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TagInfo {
    pub title: Option<String>,
    pub artists: Vec<String>,
    pub album: Option<String>,
    pub duration_ms: Option<u64>,
    pub container: Option<String>,
}

/// Conteneur déduit de l'extension du fichier.
pub fn container_from_path(path: &Path) -> Option<String> {
    path.extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
}

/// Type de tag principal attendu pour un conteneur donné.
pub fn primary_tag_type(container: Option<&str>) -> TagType {
    match container.map(str::to_ascii_lowercase).as_deref() {
        Some("mp3") | Some("wav") | Some("aiff") | Some("aif") | Some("aifc") => TagType::Id3v2,
        Some("m4a") | Some("mp4") | Some("m4b") => TagType::Mp4Ilst,
        // FLAC, OGG, Opus, WavPack…
        _ => TagType::VorbisComments,
    }
}

/// Écrit les tags ID3v2 / Vorbis et la pochette dans `path`.
///
/// Le fichier doit déjà exister et être un conteneur audio reconnu ; aucun
/// transcodage n'est réalisé ici.
pub fn write_tags(path: &Path, track: &Track, cover: Option<&CoverArt>) -> Result<()> {
    let container = container_from_path(path);
    let tag_type = primary_tag_type(container.as_deref());

    let mut tagged = Probe::open(path)?.read()?;
    apply_tags(&mut tagged, tag_type, track, cover);
    tagged.save_to_path(path, WriteOptions::default())?;
    Ok(())
}

/// Remplit (ou crée) le tag principal de `tagged` à partir de `track`.
fn apply_tags(
    tagged: &mut TaggedFile,
    tag_type: TagType,
    track: &Track,
    cover: Option<&CoverArt>,
) {
    if !tagged.supports_tag_type(tag_type) {
        return;
    }
    if tagged.tag(tag_type).is_none() {
        tagged.insert_tag(Tag::new(tag_type));
    }
    let Some(tag) = tagged.tag_mut(tag_type) else {
        return;
    };

    tag.set_title(track.title.clone());
    if !track.artists.is_empty() {
        tag.set_artist(track.artist_line());
        // `AlbumArtist` sert de clé de regroupement aux lecteurs (et à l'index local).
        tag.insert_text(ItemKey::AlbumArtist, track.artists[0].clone());
    }
    if let Some(album) = &track.album {
        tag.set_album(album.clone());
    }
    tag.set_track(track.track_number.unwrap_or(track.position));
    if let Some(disc) = track.disc_number {
        tag.set_disk(disc);
    }
    if let Some(year) = track.release_date.as_deref().and_then(parse_year) {
        tag.set_year(year);
    }
    if let Some(isrc) = &track.isrc {
        // `ItemKey::Unknown` produit un cadre TXXX:ISRC en ID3v2 et un champ
        // ISRC en Vorbis comments — suffisant pour la traçabilité.
        tag.insert_text(ItemKey::Unknown("ISRC".to_string()), isrc.clone());
    }
    if let Some(cover) = cover {
        insert_cover(tag, cover);
    }
}

fn insert_cover(tag: &mut Tag, cover: &CoverArt) {
    if cover.data.is_empty() {
        return;
    }
    let mime = match cover.mime.to_ascii_lowercase().as_str() {
        "image/png" => MimeType::Png,
        "image/gif" => MimeType::Gif,
        "image/bmp" => MimeType::Bmp,
        "image/tiff" => MimeType::Tiff,
        _ => MimeType::Jpeg,
    };
    let picture = Picture::new_unchecked(
        PictureType::CoverFront,
        Some(mime),
        None,
        cover.data.clone(),
    );
    // Remplace la pochette existante pour éviter les doublons sur retraitement.
    tag.set_picture(0, picture);
}

/// Lit les tags d'un fichier audio (utilisé par l'index local et les tests).
pub fn read_tags(path: &Path) -> Result<TagInfo> {
    let tagged = Probe::open(path)?.read()?;

    let duration = tagged.properties().duration().as_millis() as u64;
    let container = container_from_path(path);

    let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) else {
        return Ok(TagInfo {
            duration_ms: (duration > 0).then_some(duration),
            container,
            ..Default::default()
        });
    };

    let mut artists: Vec<String> = tag
        .get_strings(&ItemKey::TrackArtist)
        .map(str::to_string)
        .filter(|s| !s.trim().is_empty())
        .collect();
    if artists.is_empty() {
        if let Some(artist) = tag.artist() {
            // Séparateurs fréquents des lignes d'artistes multi-valeurs.
            let normalized = artist
                .replace(" feat. ", "\u{1f}")
                .replace(" / ", "\u{1f}")
                .replace(';', "\u{1f}");
            artists = normalized
                .split(['\u{1f}', ','])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
        }
    }

    Ok(TagInfo {
        title: tag.title().map(|t| t.to_string()),
        artists,
        album: tag.album().map(|a| a.to_string()),
        duration_ms: (duration > 0).then_some(duration),
        container,
    })
}

/// Débit audio réel d'un fichier, en kbit/s, si les propriétés le permettent.
///
/// Sert au pipeline à vérifier qu'un MP3 atteint bien le débit minimal exigé.
pub fn audio_bitrate_kbps(path: &Path) -> Option<u32> {
    let tagged = Probe::open(path).ok()?.read().ok()?;
    tagged.properties().audio_bitrate()
}

/// Extrait l'année d'une date Spotify (`2024`, `2024-05`, `2024-05-13`).
fn parse_year(release_date: &str) -> Option<u32> {
    let digits: String = release_date
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.len() < 4 {
        return None;
    }
    digits[..4].parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Construit un MP3 minimal mais valide : N trames MPEG-1 Layer III
    /// 128 kbit/s 44,1 kHz de silence.
    fn write_synthetic_mp3(path: &PathBuf, frames: usize) {
        const FRAME_SIZE: usize = 417;
        let mut data = Vec::with_capacity(FRAME_SIZE * frames);
        for _ in 0..frames {
            data.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
            data.extend(std::iter::repeat(0u8).take(FRAME_SIZE - 4));
        }
        std::fs::write(path, data).expect("écriture du mp3 synthétique");
    }

    fn sample_track() -> Track {
        Track {
            position: 4,
            title: "Éléphant".to_string(),
            artists: vec!["Étienne Daho".to_string()],
            album: Some("Pop Satori".to_string()),
            duration_ms: Some(210_000),
            isrc: Some("FRZ019500123".to_string()),
            track_number: Some(3),
            disc_number: Some(1),
            release_date: Some("1986-04-01".to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn container_is_derived_from_extension() {
        assert_eq!(
            container_from_path(Path::new("a/b/track.MP3")),
            Some("mp3".to_string())
        );
        assert_eq!(container_from_path(Path::new("noext")), None);
    }

    #[test]
    fn id3v2_is_the_primary_tag_for_mp3() {
        assert_eq!(primary_tag_type(Some("mp3")), TagType::Id3v2);
        assert_eq!(primary_tag_type(Some("FLAC")), TagType::VorbisComments);
        assert_eq!(primary_tag_type(Some("m4a")), TagType::Mp4Ilst);
        assert_eq!(primary_tag_type(None), TagType::VorbisComments);
    }

    #[test]
    fn parse_year_handles_spotify_precision() {
        assert_eq!(parse_year("2024"), Some(2024));
        assert_eq!(parse_year("2024-05"), Some(2024));
        assert_eq!(parse_year("2024-05-13"), Some(2024));
        assert_eq!(parse_year("24"), None);
        assert_eq!(parse_year(""), None);
    }

    #[test]
    fn write_then_read_roundtrip_with_cover() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("01 - Test - Titre.mp3");
        write_synthetic_mp3(&path, 8);

        let cover = CoverArt {
            mime: "image/png".to_string(),
            data: b"\x89PNG\r\n\x1a\nfake-cover".to_vec(),
        };
        write_tags(&path, &sample_track(), Some(&cover)).expect("écriture des tags");

        let info = read_tags(&path).expect("lecture des tags");
        assert_eq!(info.title.as_deref(), Some("Éléphant"));
        assert_eq!(info.artists, vec!["Étienne Daho".to_string()]);
        assert_eq!(info.album.as_deref(), Some("Pop Satori"));
        assert_eq!(info.container.as_deref(), Some("mp3"));
        assert!(info.duration_ms.is_some(), "durée non nulle attendue");

        // La pochette doit être relue depuis le tag ID3v2.
        let tagged = Probe::open(&path).unwrap().read().unwrap();
        let tag = tagged.primary_tag().expect("tag ID3v2 présent");
        assert_eq!(tag.pictures().len(), 1);
        assert_eq!(tag.pictures()[0].pic_type(), PictureType::CoverFront);
        assert_eq!(tag.pictures()[0].mime_type(), Some(&MimeType::Png));
        assert_eq!(tag.track(), Some(3));
        assert_eq!(tag.year(), Some(1986));
    }

    #[test]
    fn writing_without_cover_keeps_file_readable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sans-pochette.mp3");
        write_synthetic_mp3(&path, 4);

        let mut track = sample_track();
        track.isrc = None;
        track.release_date = None;
        write_tags(&path, &track, None).expect("écriture des tags");

        let info = read_tags(&path).expect("lecture des tags");
        assert_eq!(info.title.as_deref(), Some("Éléphant"));

        let tagged = Probe::open(&path).unwrap().read().unwrap();
        assert!(tagged.primary_tag().unwrap().pictures().is_empty());
    }

    #[test]
    fn rewriting_tags_does_not_duplicate_cover() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dup.mp3");
        write_synthetic_mp3(&path, 4);
        let cover = CoverArt {
            mime: "image/jpeg".to_string(),
            data: vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10],
        };
        write_tags(&path, &sample_track(), Some(&cover)).unwrap();
        write_tags(&path, &sample_track(), Some(&cover)).unwrap();

        let tagged = Probe::open(&path).unwrap().read().unwrap();
        assert_eq!(tagged.primary_tag().unwrap().pictures().len(), 1);
    }
}
