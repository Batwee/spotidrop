use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Conteneur audio visé.
///
/// Aucun transcodage n'est effectué : le format désigne l'extension et le
/// conteneur préférés lors du choix de la source. `Original` conserve le
/// conteneur fourni par le provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    Mp3,
    Flac,
    Wav,
    Original,
}

impl OutputFormat {
    /// Extension par défaut ; `None` pour `Original`.
    pub fn extension(self) -> Option<&'static str> {
        match self {
            OutputFormat::Mp3 => Some("mp3"),
            OutputFormat::Flac => Some("flac"),
            OutputFormat::Wav => Some("wav"),
            OutputFormat::Original => None,
        }
    }

    /// Indique si un conteneur donné correspond au format demandé.
    pub fn accepts(self, container: Option<&str>) -> bool {
        match (self, container) {
            (OutputFormat::Original, _) => true,
            (_, None) => true,
            (OutputFormat::Mp3, Some(c)) => c.eq_ignore_ascii_case("mp3"),
            (OutputFormat::Flac, Some(c)) => c.eq_ignore_ascii_case("flac"),
            (OutputFormat::Wav, Some(c)) => c.eq_ignore_ascii_case("wav"),
        }
    }

    /// Format cible des outils externes (yt-dlp) ; `Original` est ramené au MP3
    /// afin que l'extension du fichier reste prévisible.
    pub fn external_audio_format(self) -> &'static str {
        match self {
            OutputFormat::Mp3 | OutputFormat::Original => "mp3",
            OutputFormat::Flac => "flac",
            OutputFormat::Wav => "wav",
        }
    }
}

/// Schéma de nommage des fichiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NamingScheme {
    /// `Artiste - Titre.mp3` (sans numéro de piste).
    ArtistTitle,
    /// `01 - Artiste - Titre.mp3`
    IndexArtistTitle,
    /// `YYYYMMDD - Artiste - Titre.mp3` (date de sortie si disponible, sinon position).
    DateArtistTitle,
}

/// Rangement des fichiers dans le dossier de playlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FolderLayout {
    /// Liste plate.
    Flat,
    /// Un sous-dossier par artiste principal.
    ByArtist,
    /// Un sous-dossier par album.
    ByAlbum,
    /// Un sous-dossier `Artiste/Album`.
    ByArtistAlbum,
}

/// Paramètres d'exécution du pipeline (indépendants de l'UI).
#[derive(Debug, Clone)]
pub struct PipelineConfig {
    /// Dossier racine choisi par l'utilisateur ; le dossier de playlist y est créé.
    pub out_dir: PathBuf,
    pub format: OutputFormat,
    pub naming: NamingScheme,
    pub layout: FolderLayout,
    /// Nombre de pistes traitées simultanément (pool borné).
    pub concurrency: usize,
    pub max_retries: u32,
    /// Plafond d'appels provider par seconde (0 = illimité).
    pub rate_limit_per_sec: f32,
    /// Translittère les noms de fichiers en ASCII (portabilité).
    pub ascii_filenames: bool,
    pub embed_cover: bool,
    /// Écrase les fichiers déjà présents.
    pub overwrite: bool,
    /// Sous ce score, la correspondance est signalée comme incertaine.
    pub min_match_score: f32,
    /// Télécharge malgré un score incertain (la piste est alors marquée `uncertain`).
    pub accept_uncertain: bool,
    /// Copie locale (pas de déplacement) depuis les providers à base de fichiers.
    pub copy_instead_of_move: bool,
    /// Débit minimal exigé pour un MP3 (kbit/s). Une source en dessous est
    /// rejetée et le pipeline tente le candidat suivant (autre source).
    pub min_mp3_bitrate_kbps: u32,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            out_dir: PathBuf::from("out"),
            format: OutputFormat::Mp3,
            naming: NamingScheme::ArtistTitle,
            layout: FolderLayout::Flat,
            concurrency: 6,
            max_retries: 2,
            rate_limit_per_sec: 10.0,
            ascii_filenames: false,
            embed_cover: true,
            overwrite: false,
            min_match_score: 0.75,
            accept_uncertain: true,
            copy_instead_of_move: true,
            min_mp3_bitrate_kbps: 320,
        }
    }
}

impl PipelineConfig {
    /// Borne la concurrence dans l'intervalle raisonnable `1..=8`.
    pub fn normalized_concurrency(&self) -> usize {
        self.concurrency.clamp(1, 8)
    }

    /// Valide les paramètres issus du CLI avant exécution.
    pub fn validate(&self) -> Result<()> {
        if self.out_dir.as_os_str().is_empty() {
            return Err(Error::InvalidPathComponent("<vide>".to_string()));
        }
        if !(0.0..=1.0).contains(&self.min_match_score) {
            return Err(Error::Provider {
                provider: "config".to_string(),
                detail: format!("min_match_score hors bornes: {}", self.min_match_score),
            });
        }
        Ok(())
    }
}

/// Identifiants de l'application Spotify (Client Credentials).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credentials {
    pub client_id: String,
    pub client_secret: String,
}

impl Credentials {
    /// Lit `SPOTIFY_CLIENT_ID` / `SPOTIFY_CLIENT_SECRET`.
    pub fn from_env() -> Result<Self> {
        let client_id = std::env::var("SPOTIFY_CLIENT_ID").unwrap_or_default();
        let client_secret = std::env::var("SPOTIFY_CLIENT_SECRET").unwrap_or_default();
        if client_id.trim().is_empty() || client_secret.trim().is_empty() {
            return Err(Error::MissingCredentials);
        }
        Ok(Self {
            client_id: client_id.trim().to_string(),
            client_secret: client_secret.trim().to_string(),
        })
    }

    pub fn is_complete(&self) -> bool {
        !self.client_id.trim().is_empty() && !self.client_secret.trim().is_empty()
    }
}

/// Configuration des providers de source audio, lue depuis l'environnement.
#[derive(Debug, Clone, Default)]
pub struct ProviderConfig {
    /// `P2M_LOCAL_INDEX` : dossier indexé localement (bibliothèque existante).
    pub local_index_dir: Option<PathBuf>,
    /// `P2M_EXTERNAL_SEARCH_CMD` : commande imprimant `titre<TAB>artiste<TAB>durée_ms<TAB>locator`.
    pub external_search_cmd: Option<String>,
    /// `P2M_EXTERNAL_FETCH_CMD` : commande récupérant un `locator` vers `{out}`.
    pub external_fetch_cmd: Option<String>,
    /// `P2M_YTDLP` : binaire yt-dlp à utiliser (nom ou chemin). Par défaut
    /// `yt-dlp` ; renseigner une valeur vide désactive le provider.
    pub yt_dlp_binary: Option<String>,
}

/// Nom de binaire yt-dlp recherché lorsque `P2M_YTDLP` est absent.
pub const DEFAULT_YT_DLP_BINARY: &str = "yt-dlp";

impl ProviderConfig {
    pub fn from_env() -> Self {
        Self {
            local_index_dir: std::env::var("P2M_LOCAL_INDEX")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from),
            external_search_cmd: std::env::var("P2M_EXTERNAL_SEARCH_CMD")
                .ok()
                .filter(|v| !v.trim().is_empty()),
            external_fetch_cmd: std::env::var("P2M_EXTERNAL_FETCH_CMD")
                .ok()
                .filter(|v| !v.trim().is_empty()),
            yt_dlp_binary: match std::env::var("P2M_YTDLP") {
                // Variable absente : on tente le binaire par défaut.
                Err(_) => Some(DEFAULT_YT_DLP_BINARY.to_string()),
                // Variable présente mais vide : provider volontairement désactivé.
                Ok(value) if value.trim().is_empty() => None,
                Ok(value) => Some(value.trim().to_string()),
            },
        }
    }

    pub fn has_external(&self) -> bool {
        self.external_search_cmd.is_some() && self.external_fetch_cmd.is_some()
    }

    pub fn has_yt_dlp(&self) -> bool {
        self.yt_dlp_binary.is_some()
    }
}

/// Résout un chemin relatif fourni par l'utilisateur en chemin absolu.
pub fn absolutize(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}
