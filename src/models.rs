use serde::{Deserialize, Serialize};

/// Piste normalisée, indépendante du fournisseur de métadonnées.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Track {
    /// Position dans la playlist (1-indexée) : sert aussi au nommage `01 - ...`.
    pub position: u32,
    pub title: String,
    pub artists: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Code ISRC : identifiant le plus fiable pour lever les ambiguïtés de version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_number: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_number: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_url: Option<String>,
    /// Native identifier of the track in its source (Spotify track id or
    /// CSV track URI). Populated by the metadata readers and kept for
    /// traceability/debugging; the download pipeline does not consume it yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
}

impl Track {
    /// Ligne d'artistes prête à être affichée ou écrite dans un tag.
    pub fn artist_line(&self) -> String {
        self.artists.join(", ")
    }

    /// Requête textuelle minimale pour un moteur de recherche externe.
    pub fn search_query(&self) -> String {
        match self.artists.first() {
            Some(artist) => format!("{} {}", artist, self.title),
            None => self.title.clone(),
        }
    }
}

/// Métadonnées d'une playlist.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_url: Option<String>,
    pub tracks: Vec<Track>,
    /// Renseigné lorsque le nombre réel de pistes est inconnu (fallback HTML).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_track_count: Option<u32>,
}

/// Source audio candidate renvoyée par un [`crate::provider::AudioSourceProvider`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AudioCandidate {
    /// Nom du provider émetteur (diagnostic + rapport).
    pub provider: String,
    /// Localisateur opaque pour le provider : chemin local, URL, identifiant…
    pub locator: String,
    /// Conteneur déclaré (`mp3`, `flac`, …) si connu.
    pub container: Option<String>,
    pub duration_ms: Option<u64>,
    pub title: Option<String>,
    pub artists: Vec<String>,
    pub album: Option<String>,
    /// Score brut calculé par [`crate::matcher`], dans `0.0..=1.0`.
    pub score: f32,
    /// Source officielle (piste issue de YouTube Music) : distingue un résultat
    /// « réussi » d'une correspondance incertaine (clip, live, reprise…).
    pub official: bool,
}

/// Pochette prête à être intégrée dans le fichier audio.
#[derive(Debug, Clone, PartialEq)]
pub struct CoverArt {
    pub mime: String,
    pub data: Vec<u8>,
}

impl CoverArt {
    /// Devine le type MIME à partir de la signature binaire.
    pub fn sniff_mime(data: &[u8], fallback: &str) -> String {
        if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
            "image/jpeg".to_string()
        } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
            "image/png".to_string()
        } else {
            fallback.to_string()
        }
    }
}
