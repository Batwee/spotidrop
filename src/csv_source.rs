//! Lecture d'une playlist depuis un export CSV **Exportify**.
//!
//! Exportify (exportify.net) produit un CSV dont l'en-tête contient notamment :
//! `Track URI`, `ISRC`, `Track Name`, `Album Name`, `Artist Name(s)`,
//! `Release Date`, `Duration (ms)`. Ce module n'attend pas une source audio :
//! il ne fait que reconstituer une [`Playlist`] à partir du fichier, ce qui
//! permet de tester tout le pipeline sans identifiants Spotify.
//!
//! Les colonnes sont repérées par leur nom (insensible à la casse), les champs
//! manquants sont simplement ignorés, et les artistes multiples séparés par `;`
//! sont éclatés en liste.

use std::path::Path;

use crate::error::{Error, Result};
use crate::models::{Playlist, Track};

/// Nom de la colonne portant le titre (obligatoire).
const COL_TITLE: &str = "track name";
const COL_TRACK_URI: &str = "track uri";
const COL_ALBUM: &str = "album name";
const COL_ARTISTS: &str = "artist name(s)";
const COL_RELEASE_DATE: &str = "release date";
const COL_DURATION_MS: &str = "duration (ms)";
const COL_ISRC: &str = "isrc";

/// Emplacements des colonnes utiles dans l'en-tête.
struct Columns {
    track_uri: Option<usize>,
    title: usize,
    album: Option<usize>,
    artists: Option<usize>,
    release_date: Option<usize>,
    duration_ms: Option<usize>,
    isrc: Option<usize>,
}

impl Columns {
    fn from_headers(headers: &csv::StringRecord) -> Result<Self> {
        let find = |candidates: &[&str]| -> Option<usize> {
            headers.iter().position(|header| {
                let normalized = header.trim().to_ascii_lowercase();
                candidates.contains(&normalized.as_str())
            })
        };

        let title = find(&[COL_TITLE]).ok_or_else(|| {
            Error::InvalidCsv(format!("colonne « {COL_TITLE} » absente de l'en-tête"))
        })?;

        Ok(Self {
            track_uri: find(&[COL_TRACK_URI]),
            title,
            album: find(&[COL_ALBUM]),
            artists: find(&[COL_ARTISTS]),
            release_date: find(&[COL_RELEASE_DATE]),
            duration_ms: find(&[COL_DURATION_MS]),
            isrc: find(&[COL_ISRC]),
        })
    }
}

/// Parse le contenu d'un CSV Exportify.
///
/// `playlist_name` alimente le nom du dossier de sortie (déduit du nom de
/// fichier par [`playlist_name_from_path`]).
pub fn parse(content: &str, playlist_name: &str) -> Result<Playlist> {
    // Exportify écrit un BOM UTF-8 : il collerait au premier nom de colonne.
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);

    let mut reader = csv::ReaderBuilder::new()
        .flexible(true)
        .from_reader(content.as_bytes());

    let headers = reader.headers().map_err(csv_error)?.clone();
    let columns = Columns::from_headers(&headers)?;

    let mut tracks = Vec::new();
    for record in reader.records() {
        let record = record.map_err(csv_error)?;
        let title = field(&record, Some(columns.title));
        if title.is_empty() {
            continue;
        }

        let position = tracks.len() as u32 + 1;
        let artists = field(&record, columns.artists)
            .split(';')
            .map(str::trim)
            .filter(|artist| !artist.is_empty())
            .map(str::to_string)
            .collect();

        tracks.push(Track {
            position,
            title: title.to_string(),
            artists,
            album: optional_field(&record, columns.album),
            duration_ms: optional_field(&record, columns.duration_ms)
                .and_then(|value| value.parse().ok()),
            isrc: optional_field(&record, columns.isrc),
            release_date: optional_field(&record, columns.release_date),
            source_id: optional_field(&record, columns.track_uri)
                .and_then(|uri| track_id_from_uri(&uri)),
            ..Default::default()
        });
    }

    if tracks.is_empty() {
        return Err(Error::EmptyPlaylist);
    }

    Ok(Playlist {
        id: playlist_name.to_string(),
        name: playlist_name.to_string(),
        declared_track_count: Some(tracks.len() as u32),
        tracks,
        ..Default::default()
    })
}

/// Lit et parse un fichier CSV Exportify.
pub fn read_file(path: &Path) -> Result<Playlist> {
    let content = std::fs::read_to_string(path).map_err(|error| Error::io(path, error))?;
    parse(&content, &playlist_name_from_path(path))
}

/// Déduit le nom de playlist du nom de fichier (sans extension).
pub fn playlist_name_from_path(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().trim().to_string())
        .filter(|stem| !stem.is_empty())
        .unwrap_or_else(|| "Playlist".to_string())
}

/// Extrait l'identifiant de piste d'une URI `spotify:track:<id>`.
pub fn track_id_from_uri(uri: &str) -> Option<String> {
    let id = uri.trim().rsplit(':').next()?.trim();
    (!id.is_empty() && id != uri.trim()).then(|| id.to_string())
}

fn field<'a>(record: &'a csv::StringRecord, index: Option<usize>) -> &'a str {
    index
        .and_then(|index| record.get(index))
        .unwrap_or("")
        .trim()
}

fn optional_field(record: &csv::StringRecord, index: Option<usize>) -> Option<String> {
    let value = field(record, index);
    (!value.is_empty()).then(|| value.to_string())
}

fn csv_error(error: csv::Error) -> Error {
    Error::InvalidCsv(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\u{feff}Track URI,ISRC,Track Name,Album Name,Artist Name(s),Release Date,Duration (ms),Popularity\n\
spotify:track:5aIVCx5tnk0ntmdiinnYvw,USSM12305126,Water,Water,Tyla,2023-07-28,200255,82\n\
spotify:track:1p0rEzrK7YtdRZVtiyV7RN,QZJ842000368,\"Lemonade (feat. NAV)\",B4 The Storm,Internet Money;Gunna;Don Toliver,2020-08-28,195428,77\n";

    #[test]
    fn parses_exportify_rows_in_order() {
        let playlist = parse(SAMPLE, "guitar_live").expect("CSV valide");
        assert_eq!(playlist.name, "guitar_live");
        assert_eq!(playlist.tracks.len(), 2);

        let first = &playlist.tracks[0];
        assert_eq!(first.position, 1);
        assert_eq!(first.title, "Water");
        assert_eq!(first.artists, vec!["Tyla".to_string()]);
        assert_eq!(first.album.as_deref(), Some("Water"));
        assert_eq!(first.duration_ms, Some(200_255));
        assert_eq!(first.isrc.as_deref(), Some("USSM12305126"));
        assert_eq!(first.release_date.as_deref(), Some("2023-07-28"));
        assert_eq!(first.source_id.as_deref(), Some("5aIVCx5tnk0ntmdiinnYvw"));
    }

    #[test]
    fn splits_multiple_artists_and_quoted_commas() {
        let playlist = parse(SAMPLE, "guitar_live").unwrap();
        let second = &playlist.tracks[1];
        assert_eq!(second.title, "Lemonade (feat. NAV)");
        assert_eq!(
            second.artists,
            vec![
                "Internet Money".to_string(),
                "Gunna".to_string(),
                "Don Toliver".to_string()
            ]
        );
        assert_eq!(second.position, 2);
    }

    #[test]
    fn embedded_commas_inside_quotes_are_preserved() {
        let csv = "Track Name,Artist Name(s),Record Label\n\
Song,\"A; B\",\"Label, with comma\"\n";
        let playlist = parse(csv, "x").unwrap();
        assert_eq!(playlist.tracks[0].artists, vec!["A".to_string(), "B".to_string()]);
    }

    #[test]
    fn missing_optional_columns_are_tolerated() {
        let csv = "Track Name,Artist Name(s)\nImagine,John Lennon\n";
        let playlist = parse(csv, "minimal").unwrap();
        let track = &playlist.tracks[0];
        assert_eq!(track.title, "Imagine");
        assert_eq!(track.album, None);
        assert_eq!(track.duration_ms, None);
        assert_eq!(track.isrc, None);
        assert_eq!(track.source_id, None);
    }

    #[test]
    fn empty_title_rows_are_skipped() {
        let csv = "Track Name,Artist Name(s)\n,Inconnu\nReal Song,Artist\n";
        let playlist = parse(csv, "x").unwrap();
        assert_eq!(playlist.tracks.len(), 1);
        assert_eq!(playlist.tracks[0].title, "Real Song");
        assert_eq!(playlist.tracks[0].position, 1);
    }

    #[test]
    fn missing_title_column_is_an_error() {
        let csv = "Artist Name(s),Duration (ms)\nTyla,200255\n";
        assert!(matches!(parse(csv, "x"), Err(Error::InvalidCsv(_))));
    }

    #[test]
    fn empty_playlist_is_an_error() {
        let csv = "Track Name,Artist Name(s)\n";
        assert!(matches!(parse(csv, "x"), Err(Error::EmptyPlaylist)));
    }

    #[test]
    fn playlist_name_comes_from_file_stem() {
        assert_eq!(
            playlist_name_from_path(Path::new("C:/Users/x/Desktop/guitar_live.csv")),
            "guitar_live"
        );
        assert_eq!(playlist_name_from_path(Path::new(".csv")), ".csv");
        assert_eq!(playlist_name_from_path(Path::new("")), "Playlist");
    }

    #[test]
    fn track_id_is_extracted_from_uri() {
        assert_eq!(
            track_id_from_uri("spotify:track:5aIVCx5tnk0ntmdiinnYvw").as_deref(),
            Some("5aIVCx5tnk0ntmdiinnYvw")
        );
        assert_eq!(track_id_from_uri("pas-une-uri"), None);
        assert_eq!(track_id_from_uri(""), None);
    }
}
