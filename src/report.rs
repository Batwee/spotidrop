use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::models::Playlist;

/// Statut final d'une piste dans le rapport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrackStatus {
    /// Source officielle (YouTube Music) récupérée, taggée et écrite.
    Success,
    /// Fichier écrit mais source non officielle (clip, live, reprise…).
    Uncertain,
    /// Aucune source exploitable, ou échec de récupération/taggage.
    Failed,
}

/// Code machine expliquant un statut non nominal.
///
/// Volontairement sans texte : la couche de présentation choisit la formulation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureReason {
    /// Aucun provider n'a renvoyé de candidat.
    NoSource,
    /// Un candidat existe mais son score est inférieur au seuil.
    BelowThreshold,
    /// Le provider a échoué pendant la récupération du fichier.
    FetchFailed,
    /// L'écriture des tags a échoué.
    TaggingFailed,
    /// Aucune source n'atteint le débit minimal exigé (MP3 320 kbit/s).
    LowBitrate,
    /// Le conteneur renvoyé ne correspond pas au format demandé.
    UnsupportedFormat,
    /// Opération interrompue par l'utilisateur.
    Cancelled,
    /// Le provider est indisponible (dossier absent, binaire manquant…).
    ProviderUnavailable,
}

/// Résultat détaillé pour une piste.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackReport {
    pub position: u32,
    pub title: String,
    pub artists: Vec<String>,
    pub status: TrackStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(rename = "match_score", skip_serializing_if = "Option::is_none")]
    pub match_score: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_path: Option<String>,
    /// Lien vers la source téléchargée (vidéo YouTube dont provient le son).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<FailureReason>,
    /// Diagnostic technique (code de sortie, erreur système) — jamais localisé.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
}

impl TrackReport {
    pub fn failed(position: u32, title: &str, artists: &[String], reason: FailureReason) -> Self {
        Self {
            position,
            title: title.to_string(),
            artists: artists.to_vec(),
            status: TrackStatus::Failed,
            provider: None,
            match_score: None,
            output_path: None,
            source_url: None,
            reason: Some(reason),
            diagnostic: None,
        }
    }

    pub fn is_issue(&self) -> bool {
        !matches!(self.status, TrackStatus::Success)
    }
}

/// Compteurs agrégés du rapport.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportSummary {
    pub total: usize,
    pub success: usize,
    pub uncertain: usize,
    pub failed: usize,
}

impl ReportSummary {
    fn from_tracks(tracks: &[TrackReport]) -> Self {
        let mut summary = ReportSummary {
            total: tracks.len(),
            ..Default::default()
        };
        for track in tracks {
            match track.status {
                TrackStatus::Success => summary.success += 1,
                TrackStatus::Uncertain => summary.uncertain += 1,
                TrackStatus::Failed => summary.failed += 1,
            }
        }
        summary
    }
}

/// Rapport d'exécution, sérialisé à la racine du dossier de sortie sous
/// `report_<playlist>_<date>_<qualité>.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub generated_at: String,
    pub playlist_id: String,
    pub playlist_name: String,
    pub output_dir: String,
    pub tracks: Vec<TrackReport>,
    pub summary: ReportSummary,
}

impl Report {
    /// Construit un rapport vide, la date étant fixée à l'appel de [`Report::finalize`].
    pub fn new(playlist: &Playlist, output_dir: &Path) -> Self {
        Self {
            generated_at: String::new(),
            playlist_id: playlist.id.clone(),
            playlist_name: playlist.name.clone(),
            output_dir: output_dir.to_string_lossy().to_string(),
            tracks: Vec::new(),
            summary: ReportSummary::default(),
        }
    }

    /// Trie par position et calcule les compteurs + l'horodatage.
    pub fn finalize(mut self) -> Self {
        self.tracks.sort_by_key(|track| track.position);
        self.summary = ReportSummary::from_tracks(&self.tracks);
        self.generated_at = chrono::Local::now()
            .format("%Y-%m-%dT%H:%M:%S%:z")
            .to_string();
        self
    }

    pub fn to_json(&self) -> Result<String> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    /// Écrit `report.json` (écrasement systématique : c'est un artefact d'exécution).
    pub fn write_json(&self, path: &Path) -> Result<()> {
        let json = self.to_json()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
        std::fs::write(path, json).map_err(|e| Error::io(path, e))
    }

    /// Chemins des pistes réellement écrites sur le disque.
    pub fn written_files(&self) -> impl Iterator<Item = &str> {
        self.tracks
            .iter()
            .filter(|track| matches!(track.status, TrackStatus::Success | TrackStatus::Uncertain))
            .filter_map(|track| track.output_path.as_deref())
    }
}
