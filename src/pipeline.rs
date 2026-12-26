//! Orchestration : résolution, récupération, taggage et rangement.
//!
//! Contraintes implémentées ici :
//! - **pool borné** : au plus `concurrency` pistes traitées simultanément
//!   ([`tokio::sync::Semaphore`]) ;
//! - **rate-limit** : espacement minimal des appels aux providers ;
//! - **retry** : backoff exponentiel plafonné + gigue, uniquement sur les
//!   erreurs transitoires ([`crate::error::Error::is_retryable`]) ;
//! - **annulation propre** : un [`CancellationToken`] interrompt les attentes,
//!   les nouvelles pistes et laisse les fichiers temporaires nettoyés.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::{mpsc, Mutex, Semaphore};
use tokio::task::JoinSet;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::config::{OutputFormat, PipelineConfig};
use crate::error::{Error, Result};
use crate::fs_organizer;
use crate::matcher;
use crate::models::{AudioCandidate, CoverArt, Playlist, Track};
use crate::provider::ProviderRegistry;
use crate::report::{FailureReason, Report, TrackReport, TrackStatus};
use crate::tagger;

/// Taille maximale acceptée pour une pochette téléchargée.
pub const MAX_COVER_BYTES: usize = 8 * 1024 * 1024;

/// Progression exposée à l'UI / au CLI (aucun texte localisé).
#[derive(Debug, Clone)]
pub enum PipelineEvent {
    /// Playlist analysée : nombre de pistes à traiter.
    PlaylistResolved { name: String, total: usize },
    /// Une piste entre dans le pool.
    TrackStarted { position: u32, title: String },
    /// Une source a été retenue pour une piste.
    TrackResolved {
        position: u32,
        provider: String,
        score: f32,
    },
    /// Le fichier d'une piste vient d'être téléchargé et publié : il est déjà
    /// **écoutable**, même si le taggage se poursuit (l'UI peut l'ouvrir sans
    /// attendre le statut final).
    TrackAvailable { position: u32, path: PathBuf },
    /// Une piste est terminée (statut final) ; `path` est renseigné si un
    /// fichier a été écrit (permet à l'UI d'ouvrir/écouter le résultat) et
    /// `source_url` donne le lien de la vidéo téléchargée.
    TrackFinished {
        position: u32,
        status: TrackStatus,
        path: Option<PathBuf>,
        source_url: Option<String>,
    },
    /// Le fichier de rapport a été écrit (à la racine du dossier de sortie).
    ReportWritten { path: PathBuf },
}

struct Inner {
    config: PipelineConfig,
    registry: Arc<ProviderRegistry>,
    events: Option<mpsc::UnboundedSender<PipelineEvent>>,
    cancel: CancellationToken,
    http: reqwest::Client,
    rate: RateLimiter,
}

/// Exécuteur du pipeline, réutilisable pour plusieurs playlists.
#[derive(Clone)]
pub struct Pipeline {
    inner: Arc<Inner>,
}

impl Pipeline {
    /// Construit le pipeline (client HTTP dédié aux pochettes).
    pub fn new(
        config: PipelineConfig,
        registry: Arc<ProviderRegistry>,
        events: Option<mpsc::UnboundedSender<PipelineEvent>>,
        cancel: CancellationToken,
    ) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent("playlist-to-mp3/0.1")
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        let rate = RateLimiter::new(config.rate_limit_per_sec);
        Ok(Self {
            inner: Arc::new(Inner {
                config,
                registry,
                events,
                cancel,
                http,
                rate,
            }),
        })
    }

    pub fn config(&self) -> &PipelineConfig {
        &self.inner.config
    }

    pub fn cancellation_token(&self) -> CancellationToken {
        self.inner.cancel.clone()
    }

    /// Traite une playlist complète et renvoie le rapport d'exécution.
    ///
    /// Prend une playlist déjà résolue (aucune dépendance réseau à Spotify ici) :
    /// la récupération des métadonnées reste à la charge de [`crate::spotify`].
    pub async fn run(&self, playlist: &Playlist) -> Result<Report> {
        self.inner.config.validate()?;
        if self.inner.registry.is_empty() {
            return Err(Error::Provider {
                provider: "pipeline".to_string(),
                detail: "aucun provider de source audio configuré".to_string(),
            });
        }
        if playlist.tracks.is_empty() {
            return Err(Error::EmptyPlaylist);
        }

        let root = self.inner.config.out_dir.clone();
        tokio::fs::create_dir_all(&root)
            .await
            .map_err(|error| Error::io(&root, error))?;

        let playlist_dir =
            fs_organizer::playlist_directory_name(&playlist.name, self.inner.config.ascii_filenames);
        let output_dir = root.join(&playlist_dir);
        tokio::fs::create_dir_all(&output_dir)
            .await
            .map_err(|error| Error::io(&output_dir, error))?;

        self.inner.emit(PipelineEvent::PlaylistResolved {
            name: playlist.name.clone(),
            total: playlist.tracks.len(),
        });

        // Pochette de playlist : utilisée seulement si la piste n'en fournit pas.
        let playlist_cover = self.inner.load_cover_url(playlist.cover_url.as_deref()).await;

        let semaphore = Arc::new(Semaphore::new(self.inner.config.normalized_concurrency()));
        let mut tasks: JoinSet<TrackReport> = JoinSet::new();
        let mut reports: Vec<TrackReport> = Vec::with_capacity(playlist.tracks.len());

        for track in &playlist.tracks {
            if self.inner.cancel.is_cancelled() {
                reports.push(cancelled_report(track));
                continue;
            }
            let Ok(permit) = semaphore.clone().acquire_owned().await else {
                break;
            };
            let inner = self.inner.clone();
            let output_dir = output_dir.clone();
            let track = track.clone();
            let fallback_cover = playlist_cover.clone();
            tasks.spawn(async move {
                let report =
                    process_track(inner, &output_dir, &track, fallback_cover.as_ref(), false).await;
                drop(permit);
                report
            });
        }

        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok(report) => {
                    self.inner.emit(PipelineEvent::TrackFinished {
                        position: report.position,
                        status: report.status,
                        path: report.output_path.as_deref().map(PathBuf::from),
                        source_url: report.source_url.clone(),
                    });
                    reports.push(report);
                }
                Err(join_error) => {
                    warn!(error = %join_error, "une tâche de piste a échoué brutalement");
                }
            }
        }

        let mut report = Report::new(playlist, &output_dir);
        report.tracks = reports;
        let report = report.finalize();

        // Le rapport est écrit à la racine du dossier de sortie (hors du dossier
        // de la playlist) sous un nom horodaté et qualifié par le format.
        let report_name = fs_organizer::report_file_name(
            &playlist.name,
            self.inner.config.format,
            self.inner.config.ascii_filenames,
        );
        let report_path = root.join(report_name);
        report.write_json(&report_path)?;
        self.inner.emit(PipelineEvent::ReportWritten {
            path: report_path,
        });

        info!(
            total = report.summary.total,
            success = report.summary.success,
            uncertain = report.summary.uncertain,
            failed = report.summary.failed,
            "pipeline terminé"
        );
        Ok(report)
    }

    /// Retraite une seule piste et **remplace** le fichier existant.
    ///
    /// Utilisé par l'UI pour re-télécharger une version jugée incorrecte sans
    /// relancer la playlist entière ni toucher au rapport global.
    pub async fn run_single(&self, playlist_name: &str, track: &Track) -> Result<TrackReport> {
        self.inner.config.validate()?;
        if self.inner.registry.is_empty() {
            return Err(Error::Provider {
                provider: "pipeline".to_string(),
                detail: "aucun provider de source audio configuré".to_string(),
            });
        }

        let root = self.inner.config.out_dir.clone();
        tokio::fs::create_dir_all(&root)
            .await
            .map_err(|error| Error::io(&root, error))?;

        let playlist_dir =
            fs_organizer::playlist_directory_name(playlist_name, self.inner.config.ascii_filenames);
        let output_dir = root.join(&playlist_dir);
        tokio::fs::create_dir_all(&output_dir)
            .await
            .map_err(|error| Error::io(&output_dir, error))?;

        let cover = self.inner.load_cover_url(track.cover_url.as_deref()).await;
        Ok(process_track(self.inner.clone(), &output_dir, track, cover.as_ref(), true).await)
    }
}

impl Inner {
    fn emit(&self, event: PipelineEvent) {
        if let Some(sender) = &self.events {
            let _ = sender.send(event);
        }
    }

    /// Télécharge une pochette (échec silencieux : la pochette est optionnelle).
    async fn load_cover_url(&self, url: Option<&str>) -> Option<CoverArt> {
        if !self.config.embed_cover {
            return None;
        }
        let url = url?;
        match self.http.get(url).send().await {
            Ok(response) if response.status().is_success() => {
                let declared = response
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string);
                match response.bytes().await {
                    Ok(bytes) if !bytes.is_empty() && bytes.len() <= MAX_COVER_BYTES => {
                        let fallback = declared.unwrap_or_else(|| "image/jpeg".to_string());
                        Some(CoverArt {
                            mime: CoverArt::sniff_mime(&bytes, &fallback),
                            data: bytes.to_vec(),
                        })
                    }
                    _ => None,
                }
            }
            _ => {
                debug!("pochette indisponible");
                None
            }
        }
    }
}

/// Traite une piste de bout en bout.
///
/// Les candidats sont essayés du meilleur au moins bon : un MP3 sous le débit
/// minimal exigé, ou dont la récupération échoue, est écarté au profit de la
/// source suivante (`force_overwrite` est réservé au ré-téléchargement).
async fn process_track(
    inner: Arc<Inner>,
    output_dir: &Path,
    track: &Track,
    fallback_cover: Option<&CoverArt>,
    force_overwrite: bool,
) -> TrackReport {
    let mut report = TrackReport {
        position: track.position,
        title: track.title.clone(),
        artists: track.artists.clone(),
        status: TrackStatus::Failed,
        provider: None,
        match_score: None,
        output_path: None,
        source_url: None,
        reason: None,
        diagnostic: None,
    };

    if inner.cancel.is_cancelled() {
        report.reason = Some(FailureReason::Cancelled);
        return report;
    }
    inner.emit(PipelineEvent::TrackStarted {
        position: track.position,
        title: track.title.clone(),
    });

    // 1. Résolution : tous les candidats, classés par score décroissant.
    if inner.rate.acquire(&inner.cancel).await.is_err() {
        report.reason = Some(FailureReason::Cancelled);
        return report;
    }
    let candidates = match inner.registry.resolve_ranked(track).await {
        Ok(candidates) => candidates,
        Err(error) if error.is_cancelled() => {
            report.reason = Some(FailureReason::Cancelled);
            return report;
        }
        Err(error) => {
            report.reason = Some(FailureReason::NoSource);
            report.diagnostic = Some(error.to_string());
            return report;
        }
    };
    // Le CSV fournit souvent la durée réelle : on privilégie les candidats dont
    // la chaîne se rattache à l'artiste et dont la durée concorde, et on relègue
    // les autres en dernier recours (récupérés faute de mieux, puis signalés
    // incertains).
    let candidates = prefer_reliable_sources(track, candidates);
    let Some(best) = candidates.first() else {
        report.reason = Some(FailureReason::NoSource);
        return report;
    };

    report.provider = Some(best.provider.clone());
    report.match_score = Some(best.score);
    inner.emit(PipelineEvent::TrackResolved {
        position: track.position,
        provider: best.provider.clone(),
        score: best.score,
    });

    // Une source non officielle (clip, live, reprise…) est signalée comme
    // incertaine ; elle peut être refusée si l'utilisateur l'exige.
    if !best.official && !inner.config.accept_uncertain {
        report.status = TrackStatus::Failed;
        report.reason = Some(FailureReason::BelowThreshold);
        return report;
    }

    let ascii = inner.config.ascii_filenames;
    let playlist_dir = fs_organizer::playlist_directory_name(
        output_dir
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default()
            .as_str(),
        ascii,
    );

    let mut low_bitrate_only = false;
    for candidate in &candidates {
        if inner.cancel.is_cancelled() {
            report.reason = Some(FailureReason::Cancelled);
            return report;
        }

        // 2. Destination (nommage normalisé, sous-dossiers éventuels).
        let extension = normalized_extension(&inner.config, candidate);
        let destination = fs_organizer::resolve_output_path(
            &inner.config.out_dir,
            &playlist_dir,
            track,
            &inner.config,
            &extension,
        );

        // Fichier déjà présent et écrasement désactivé : la piste est
        // considérée comme déjà récupérée (succès), sans nouveau téléchargement.
        if destination.exists() && !(inner.config.overwrite || force_overwrite) {
            report.status = TrackStatus::Success;
            report.reason = None;
            report.output_path = Some(destination.to_string_lossy().to_string());
            report.source_url = Some(candidate.locator.clone());
            return report;
        }
        if destination.exists() {
            let _ = tokio::fs::remove_file(&destination).await;
        }

        let Some(provider) = inner.registry.provider(&candidate.provider) else {
            continue;
        };

        // 3. Récupération vers un fichier temporaire (le taggage a besoin du conteneur).
        let temp_path = output_dir.join(format!(".p2m-{}.part.{}", track.position, extension));
        let fetched = retry_with_rate(
            inner.config.max_retries,
            &inner.rate,
            &inner.cancel,
            |_attempt| {
                let provider = provider.clone();
                let candidate = candidate.clone();
                let temp_path = temp_path.clone();
                async move { provider.fetch(&candidate, &temp_path).await }
            },
        )
        .await;

        if let Err(error) = fetched {
            let _ = tokio::fs::remove_file(&temp_path).await;
            if error.is_cancelled() {
                report.reason = Some(FailureReason::Cancelled);
                return report;
            }
            report.diagnostic = Some(error.to_string());
            // Source inexploitable : on essaie la suivante.
            continue;
        }

        // 4. Contrôle du débit : un MP3 sous le seuil impose une autre source.
        //    On s'appuie sur le conteneur **réellement obtenu** (l'extension
        //    annoncée peut mentir après un repli sans conversion ffmpeg).
        let actual = sniff_audio_container(&temp_path).unwrap_or_else(|| extension.clone());
        if !meets_bitrate_floor(&inner.config, &actual, &temp_path) {
            let _ = tokio::fs::remove_file(&temp_path).await;
            low_bitrate_only = true;
            continue;
        }
        // Le format visé est contractuel : un conteneur différent (ex. `webm`
        // issu d'un flux brut non converti) est refusé plutôt que renommé, afin
        // de ne jamais publier autre chose que le format demandé. `Original`
        // accepte, lui, n'importe quel conteneur.
        if !inner.config.format.accepts(Some(&actual)) {
            let _ = tokio::fs::remove_file(&temp_path).await;
            continue;
        }
        // L'extension finale suit le conteneur réel (ex. m4a si ffmpeg a été
        // contourné) afin que le taggage choisisse le bon type de tags.
        let destination = if actual == extension {
            destination
        } else {
            destination.with_extension(&actual)
        };

        // 5. Publication immédiate : le fichier devient écoutable dès que le
        //    téléchargement est terminé, sans attendre le taggage.
        if let Err(error) = publish(&temp_path, &destination).await {
            let _ = tokio::fs::remove_file(&temp_path).await;
            report.status = TrackStatus::Failed;
            report.reason = Some(FailureReason::FetchFailed);
            report.diagnostic = Some(error.to_string());
            return report;
        }

        report.provider = Some(candidate.provider.clone());
        report.match_score = Some(candidate.score);
        report.output_path = Some(destination.to_string_lossy().to_string());
        report.source_url = Some(candidate.locator.clone());
        // Statut provisoire : « réussi » seulement pour une source officielle
        // dont la durée concorde avec le CSV ; sinon incertain (clip, live…).
        report.status = if candidate.official && matcher::duration_consistent(track, candidate) {
            TrackStatus::Success
        } else {
            TrackStatus::Uncertain
        };
        report.reason = None;
        report.diagnostic = None;
        inner.emit(PipelineEvent::TrackAvailable {
            position: track.position,
            path: destination.clone(),
        });

        // 6. Tags + pochette intégrée, appliqués sur le fichier **publié** :
        //    aucun renommage ensuite, la lecture reste possible pendant
        //    l'écriture des tags (et le chemin exposé à l'UI ne change plus).
        let cover = inner
            .load_cover_url(track.cover_url.as_deref())
            .await
            .or_else(|| fallback_cover.cloned());
        let tagged = {
            let destination = destination.clone();
            let track = track.clone();
            tokio::task::spawn_blocking(move || {
                tagger::write_tags(&destination, &track, cover.as_ref())
            })
            .await
        };

        match tagged {
            Ok(Ok(())) => {
                report.diagnostic = None;
            }
            Ok(Err(error)) => {
                // Le son est récupéré et lisible ; seuls les tags manquent.
                report.status = TrackStatus::Uncertain;
                report.reason = Some(FailureReason::TaggingFailed);
                report.diagnostic = Some(error.to_string());
            }
            Err(join_error) => {
                report.status = TrackStatus::Uncertain;
                report.reason = Some(FailureReason::TaggingFailed);
                report.diagnostic = Some(join_error.to_string());
            }
        }
        return report;
    }

    // Aucun candidat exploitable.
    report.status = TrackStatus::Failed;
    report.reason = Some(if low_bitrate_only {
        FailureReason::LowBitrate
    } else {
        FailureReason::FetchFailed
    });
    report
}

/// Réordonne les candidats du plus fiable au moins fiable, le tri par score
/// étant préservé à fiabilité égale.
///
/// Deux critères comptent, par ordre d'importance :
/// 1. la **chaîne** du candidat se rattache à l'artiste (écarte les publicités
///    et vidéos de tiers, même quand leur titre reprend les mots recherchés) ;
/// 2. la **durée** concorde avec celle du CSV.
///
/// Les candidats faibles ne sont pas supprimés : ils restent en fin de liste et
/// ne sont récupérés qu'en dernier recours (puis signalés incertains).
fn prefer_reliable_sources(track: &Track, mut candidates: Vec<AudioCandidate>) -> Vec<AudioCandidate> {
    let rank = |candidate: &AudioCandidate| -> u8 {
        let channel = u8::from(matcher::uploader_matches_artist(track, candidate));
        let duration = u8::from(matcher::duration_consistent(track, candidate));
        channel * 2 + duration
    };
    candidates.sort_by(|a, b| rank(b).cmp(&rank(a)));
    candidates
}

/// `true` si le fichier atteint le débit minimal exigé pour le format visé.
///
/// Seul le MP3 est contraint (320 kbit/s par défaut). Les formats sans perte,
/// les fichiers dont le débit est indéterminable et les conteneurs autres que
/// le MP3 (issus d'un repli sans conversion) sont acceptés.
fn meets_bitrate_floor(config: &PipelineConfig, container: &str, path: &Path) -> bool {
    if config.format != OutputFormat::Mp3 || !container.eq_ignore_ascii_case("mp3") {
        return true;
    }
    match tagger::audio_bitrate_kbps(path) {
        Some(kbps) => kbps >= config.min_mp3_bitrate_kbps,
        None => true,
    }
}

/// Conteneur audio déduit des premiers octets du fichier (« header sniffing »).
///
/// Le provider peut livrer un conteneur différent du format demandé (repli
/// « sans conversion ffmpeg ») : le contenu réel prime pour choisir l'extension
/// finale et le type de tags. `None` si le format n'est pas reconnu.
fn sniff_audio_container(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut head = [0u8; 12];
    let read = std::fs::File::open(path).and_then(|mut file| file.read(&mut head)).ok()?;
    let head = &head[..read];
    let container = if head.starts_with(b"ID3") {
        "mp3"
    } else if head.starts_with(b"fLaC") {
        "flac"
    } else if head.starts_with(b"OggS") {
        "ogg"
    } else if head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WAVE" {
        "wav"
    } else if head.len() >= 8 && &head[4..8] == b"ftyp" {
        "m4a"
    } else if head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        "webm"
    } else if head.starts_with(&[0xFF, 0xF1]) || head.starts_with(&[0xFF, 0xF9]) {
        "aac"
    } else if head.len() >= 2 && head[0] == 0xFF && (head[1] & 0xE0) == 0xE0 {
        "mp3"
    } else {
        return None;
    };
    Some(container.to_string())
}

/// Déplace le fichier temporaire à sa place définitive (avec repli copie).
async fn publish(temp_path: &Path, destination: &Path) -> Result<()> {
    if let Some(parent) = destination.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| Error::io(parent, error))?;
    }
    match tokio::fs::rename(temp_path, destination).await {
        Ok(()) => Ok(()),
        Err(_) => {
            // Systèmes de fichiers différents : copie puis suppression.
            tokio::fs::copy(temp_path, destination)
                .await
                .map_err(|error| Error::io(destination, error))?;
            let _ = tokio::fs::remove_file(temp_path).await;
            Ok(())
        }
    }
}

fn cancelled_report(track: &Track) -> TrackReport {
    TrackReport {
        position: track.position,
        title: track.title.clone(),
        artists: track.artists.clone(),
        status: TrackStatus::Failed,
        provider: None,
        match_score: None,
        output_path: None,
        source_url: None,
        reason: Some(FailureReason::Cancelled),
        diagnostic: None,
    }
}

/// Extension retenue : le conteneur réel primant sur le format demandé
/// (aucun transcodage n'est réalisé).
fn normalized_extension(config: &PipelineConfig, candidate: &AudioCandidate) -> String {
    match candidate
        .container
        .as_deref()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("mp4") | Some("m4a") => "m4a".to_string(),
        Some("oga") | Some("ogv") => "ogg".to_string(),
        Some(container) if !container.is_empty() => container.to_string(),
        _ => match config.format {
            OutputFormat::Mp3 => "mp3".to_string(),
            OutputFormat::Flac => "flac".to_string(),
            OutputFormat::Wav => "wav".to_string(),
            OutputFormat::Original => "mp3".to_string(),
        },
    }
}

/// Espacement minimal entre deux appels providers.
struct RateLimiter {
    min_interval: Duration,
    next_slot: Mutex<Instant>,
}

impl RateLimiter {
    fn new(per_second: f32) -> Self {
        let min_interval = if per_second > 0.0 {
            Duration::from_secs_f32((1.0 / per_second).min(60.0))
        } else {
            Duration::ZERO
        };
        Self {
            min_interval,
            next_slot: Mutex::new(Instant::now()),
        }
    }

    /// Attend le prochain créneau disponible, ou s'interrompt sur annulation.
    async fn acquire(&self, cancel: &CancellationToken) -> Result<()> {
        if self.min_interval.is_zero() {
            return Ok(());
        }
        let wait = {
            let mut next_slot = self.next_slot.lock().await;
            let now = Instant::now();
            let wait = next_slot.saturating_duration_since(now);
            // Réserve immédiatement le créneau suivant pour les autres tâches.
            *next_slot = now.max(*next_slot) + self.min_interval;
            wait
        };
        if wait.is_zero() {
            return Ok(());
        }
        tokio::select! {
            _ = sleep(wait) => Ok(()),
            _ = cancel.cancelled() => Err(Error::Cancelled),
        }
    }
}

/// Exécute `operation` avec rate-limit et réessais à backoff exponentiel.
async fn retry_with_rate<T, F, Fut>(
    max_retries: u32,
    rate: &RateLimiter,
    cancel: &CancellationToken,
    mut operation: F,
) -> Result<T>
where
    F: FnMut(u32) -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut attempt = 0u32;
    loop {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        rate.acquire(cancel).await?;

        match operation(attempt).await {
            Ok(value) => return Ok(value),
            Err(error) => {
                if error.is_cancelled() {
                    return Err(error);
                }
                if attempt >= max_retries || !error.is_retryable() {
                    return Err(error);
                }
                let delay = backoff_delay(attempt);
                debug!(
                    attempt,
                    delay_ms = delay.as_millis() as u64,
                    "nouvel essai après échec transitoire"
                );
                tokio::select! {
                    _ = sleep(delay) => {}
                    _ = cancel.cancelled() => return Err(Error::Cancelled),
                }
                attempt += 1;
            }
        }
    }
}

/// Backoff exponentiel plafonné à 15 s, avec gigue pour éviter la synchronisation.
fn backoff_delay(attempt: u32) -> Duration {
    const BASE_MS: u64 = 400;
    const MAX_MS: u64 = 15_000;
    let exponential = BASE_MS.saturating_mul(1u64 << attempt.min(6));
    let jitter = u64::from(unix_subsec_nanos() % 250);
    Duration::from_millis(exponential.min(MAX_MS) + jitter)
}

fn unix_subsec_nanos() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.subsec_nanos())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{FolderLayout, NamingScheme};
    use crate::provider::AudioSourceProvider;

    /// Provider déterministe : produit un MP3 de silence, sans aucun réseau.
    struct FixedProvider {
        name: &'static str,
        title_suffix: &'static str,
        fail_fetch: bool,
        /// Simule une source YouTube Music (officielle) plutôt qu'un clip/live.
        official: bool,
        /// Force la durée annoncée du candidat (sinon celle de la piste).
        duration_override_ms: Option<u64>,
    }

    #[async_trait::async_trait]
    impl AudioSourceProvider for FixedProvider {
        fn name(&self) -> &'static str {
            self.name
        }

        async fn resolve(&self, track: &Track) -> Result<Vec<AudioCandidate>> {
            Ok(vec![AudioCandidate {
                provider: self.name.to_string(),
                locator: "memory://fixture".to_string(),
                container: Some("mp3".to_string()),
                duration_ms: self.duration_override_ms.or(track.duration_ms),
                title: Some(format!("{}{}", track.title, self.title_suffix)),
                artists: track.artists.clone(),
                album: track.album.clone(),
                score: 0.0,
                bitrate_kbps: None,
                official: self.official,
            }])
        }

        async fn fetch(&self, _candidate: &AudioCandidate, destination: &Path) -> Result<()> {
            if self.fail_fetch {
                return Err(Error::Provider {
                    provider: self.name.to_string(),
                    detail: "échec simulé".to_string(),
                });
            }
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent).map_err(|error| Error::io(parent, error))?;
            }
            let mut data = Vec::new();
            for _ in 0..8 {
                data.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
                data.extend(std::iter::repeat(0u8).take(413));
            }
            std::fs::write(destination, data).map_err(|error| Error::io(destination, error))
        }
    }

    fn playlist() -> Playlist {
        Playlist {
            id: "37i9dQZF1DXcBWIGoYBM5M".to_string(),
            name: "Ma Playlist".to_string(),
            tracks: vec![
                Track {
                    position: 1,
                    title: "Imagine".to_string(),
                    artists: vec!["John Lennon".to_string()],
                    album: Some("Imagine".to_string()),
                    duration_ms: Some(183_000),
                    ..Default::default()
                },
                Track {
                    position: 2,
                    title: "Yellow".to_string(),
                    artists: vec!["Coldplay".to_string()],
                    album: Some("Parachutes".to_string()),
                    duration_ms: Some(300_000),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    fn base_config(out_dir: PathBuf) -> PipelineConfig {
        PipelineConfig {
            out_dir,
            format: OutputFormat::Mp3,
            naming: NamingScheme::IndexArtistTitle,
            layout: FolderLayout::Flat,
            concurrency: 2,
            max_retries: 2,
            rate_limit_per_sec: 0.0,
            ascii_filenames: false,
            embed_cover: false,
            overwrite: false,
            min_match_score: 0.75,
            accept_uncertain: true,
            copy_instead_of_move: true,
            // Les fixtures produisent un MP3 128 kbit/s : le seuil est neutralisé
            // pour les tests génériques (un test dédié vérifie le contrôle).
            min_mp3_bitrate_kbps: 0,
        }
    }

    fn pipeline(
        config: PipelineConfig,
        provider: FixedProvider,
    ) -> (Pipeline, tempfile::TempDir) {
        let registry = Arc::new(ProviderRegistry::new().register(Arc::new(provider)));
        let pipeline = Pipeline::new(config, registry, None, CancellationToken::new()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        (pipeline, dir)
    }

    #[tokio::test]
    async fn writes_tagged_files_and_report() {
        let dir = tempfile::tempdir().unwrap();
        let config = base_config(dir.path().to_path_buf());
        let (pipeline, _guard) = pipeline(
            config,
            FixedProvider {
                name: "fixed",
                title_suffix: "",
                fail_fetch: false,
                official: true,
                duration_override_ms: None,
            },
        );

        let report = pipeline.run(&playlist()).await.expect("exécution du pipeline");

        assert_eq!(report.summary.total, 2);
        assert_eq!(report.summary.success, 2);
        assert_eq!(report.summary.failed, 0);

        let playlist_dir = dir.path().join("Ma Playlist");
        assert!(playlist_dir.join("01 - John Lennon - Imagine.mp3").exists());
        assert!(playlist_dir.join("02 - Coldplay - Yellow.mp3").exists());

        // Le rapport vit à la racine du dossier de sortie, hors du dossier de la
        // playlist, sous un nom horodaté et qualifié par le format.
        assert!(!playlist_dir.join("report.json").exists());
        let reports: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("report_Ma Playlist_")
            })
            .collect();
        assert_eq!(reports.len(), 1);

        // Les pistes sont triées par position et les tags ont été écrits.
        assert_eq!(report.tracks[0].position, 1);
        let info = tagger::read_tags(&playlist_dir.join("01 - John Lennon - Imagine.mp3")).unwrap();
        assert_eq!(info.title.as_deref(), Some("Imagine"));
        assert_eq!(info.artists, vec!["John Lennon".to_string()]);
    }

    #[tokio::test]
    async fn uncertain_matches_are_flagged_not_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = base_config(dir.path().to_path_buf());
        config.accept_uncertain = true;
        let (pipeline, _guard) = pipeline(
            config,
            FixedProvider {
                name: "fixed",
                title_suffix: " (Remix)",
                fail_fetch: false,
                official: false,
                duration_override_ms: None,
            },
        );

        let report = pipeline.run(&playlist()).await.unwrap();
        assert_eq!(report.summary.uncertain, 2);
        assert_eq!(report.summary.success, 0);
        // La source non officielle est écrite et signalée incertaine, pas rejetée.
        assert!(report.tracks.iter().all(|track| track.reason.is_none()));
        assert!(report.tracks.iter().all(|track| track.output_path.is_some()));
    }

    #[tokio::test]
    async fn rejects_uncertain_matches_when_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = base_config(dir.path().to_path_buf());
        config.accept_uncertain = false;
        let (pipeline, _guard) = pipeline(
            config,
            FixedProvider {
                name: "fixed",
                title_suffix: " (Live)",
                fail_fetch: false,
                official: false,
                duration_override_ms: None,
            },
        );

        let report = pipeline.run(&playlist()).await.unwrap();
        assert_eq!(report.summary.failed, 2);
        assert!(report
            .tracks
            .iter()
            .all(|track| track.reason == Some(FailureReason::BelowThreshold)));
        assert!(!dir.path().join("Ma Playlist").join("01 - John Lennon - Imagine.mp3").exists());
    }

    #[test]
    fn reliable_sources_are_preferred_over_foreign_channels() {
        let track = Track {
            position: 1,
            title: "Nightcall".to_string(),
            artists: vec!["Kavinsky".to_string()],
            duration_ms: Some(255_000),
            ..Default::default()
        };
        let make = |title: &str, channel: &str, duration_ms: u64| AudioCandidate {
            provider: "p".to_string(),
            locator: title.to_string(),
            title: Some(title.to_string()),
            artists: vec![channel.to_string()],
            duration_ms: Some(duration_ms),
            ..Default::default()
        };
        // Ordre initial (par score) : la publicité d'abord, la bonne source après.
        let candidates = vec![
            make("Kavinsky Nightcall", "Jumba Bet", 255_000),
            make("Kavinsky - Nightcall", "Record Makers and KAVINSKY", 257_000),
        ];
        let ordered = prefer_reliable_sources(&track, candidates);
        assert_eq!(ordered[0].artists, vec!["Record Makers and KAVINSKY".to_string()]);
        assert_eq!(ordered[1].artists, vec!["Jumba Bet".to_string()]);
    }

    #[tokio::test]
    async fn official_but_wrong_duration_is_uncertain() {
        let dir = tempfile::tempdir().unwrap();
        let config = base_config(dir.path().to_path_buf());
        let (pipeline, _guard) = pipeline(
            config,
            FixedProvider {
                name: "fixed",
                title_suffix: "",
                fail_fetch: false,
                official: true,
                // 15 min d'écart avec le CSV : rien à voir, même si officiel.
                duration_override_ms: Some(900_000),
            },
        );

        let report = pipeline.run(&playlist()).await.unwrap();
        assert_eq!(report.summary.success, 0);
        assert_eq!(report.summary.uncertain, 2);
        // Le fichier est tout de même écrit (dernier recours), pas rejeté.
        assert!(report.tracks.iter().all(|track| track.output_path.is_some()));
    }

    #[tokio::test]
    async fn fetch_failures_are_reported_and_temp_files_cleaned() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = base_config(dir.path().to_path_buf());
        let (pipeline, _guard) = pipeline(
            cfg,
            FixedProvider {
                name: "fixed",
                title_suffix: "",
                fail_fetch: true,
                official: true,
                duration_override_ms: None,
            },
        );

        let report = pipeline.run(&playlist()).await.unwrap();
        assert_eq!(report.summary.failed, 2);
        assert!(report
            .tracks
            .iter()
            .all(|track| track.reason == Some(FailureReason::FetchFailed)));

        let leftovers: Vec<_> = std::fs::read_dir(dir.path().join("Ma Playlist"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains(".part."))
            .collect();
        assert!(leftovers.is_empty(), "fichiers temporaires restants: {leftovers:?}");
    }

    #[tokio::test]
    async fn existing_files_are_kept_as_success() {
        let dir = tempfile::tempdir().unwrap();
        let config = base_config(dir.path().to_path_buf());
        let (pipeline, _guard) = pipeline(
            config,
            FixedProvider {
                name: "fixed",
                title_suffix: "",
                fail_fetch: false,
                official: true,
                duration_override_ms: None,
            },
        );

        let first = pipeline.run(&playlist()).await.unwrap();
        assert_eq!(first.summary.success, 2);

        // Sans écrasement, un fichier déjà présent est compté comme réussi
        // (déjà récupéré), sans nouveau téléchargement ni statut « ignoré ».
        let second = pipeline.run(&playlist()).await.unwrap();
        assert_eq!(second.summary.success, 2);
        assert!(second.tracks.iter().all(|track| track.reason.is_none()));
        assert!(second.tracks.iter().all(|track| track.output_path.is_some()));
    }

    #[tokio::test]
    async fn cancelled_pipeline_produces_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let config = base_config(dir.path().to_path_buf());
        let registry = Arc::new(ProviderRegistry::new().register(Arc::new(FixedProvider {
            name: "fixed",
            title_suffix: "",
            fail_fetch: false,
            official: true,
            duration_override_ms: None,
        })));
        let cancel = CancellationToken::new();
        cancel.cancel();
        let pipeline = Pipeline::new(config, registry, None, cancel).unwrap();

        let report = pipeline.run(&playlist()).await.unwrap();
        assert_eq!(report.summary.failed, 2);
        assert!(report
            .tracks
            .iter()
            .all(|track| track.reason == Some(FailureReason::Cancelled)));
    }

    #[tokio::test]
    async fn empty_registry_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let config = base_config(dir.path().to_path_buf());
        let pipeline = Pipeline::new(
            config,
            Arc::new(ProviderRegistry::new()),
            None,
            CancellationToken::new(),
        )
        .unwrap();
        assert!(pipeline.run(&playlist()).await.is_err());
    }

    #[tokio::test]
    async fn events_are_emitted_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let config = base_config(dir.path().to_path_buf());
        let registry = Arc::new(ProviderRegistry::new().register(Arc::new(FixedProvider {
            name: "fixed",
            title_suffix: "",
            fail_fetch: false,
            official: true,
            duration_override_ms: None,
        })));
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let pipeline =
            Pipeline::new(config, registry, Some(sender), CancellationToken::new()).unwrap();
        pipeline.run(&playlist()).await.unwrap();

        let mut events = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            events.push(event);
        }
        assert!(matches!(events[0], PipelineEvent::PlaylistResolved { total: 2, .. }));
        assert!(matches!(events.last(), Some(PipelineEvent::ReportWritten { .. })));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, PipelineEvent::TrackFinished { .. }))
                .count(),
            2
        );
    }

    #[test]
    fn backoff_grows_then_caps() {
        let first = backoff_delay(0).as_millis();
        let third = backoff_delay(3).as_millis();
        assert!(first < third);
        assert!(backoff_delay(20).as_millis() <= 15_250);
    }

    #[tokio::test]
    async fn mp3_below_bitrate_floor_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = base_config(dir.path().to_path_buf());
        // La fixture produit un MP3 128 kbit/s, sous le seuil exigé.
        config.min_mp3_bitrate_kbps = 320;
        let (pipeline, _guard) = pipeline(
            config,
            FixedProvider {
                name: "fixed",
                title_suffix: "",
                fail_fetch: false,
                official: true,
                duration_override_ms: None,
            },
        );

        let report = pipeline.run(&playlist()).await.unwrap();
        assert_eq!(report.summary.success, 0);
        assert_eq!(report.summary.failed, 2);
        assert!(report
            .tracks
            .iter()
            .all(|track| track.reason == Some(FailureReason::LowBitrate)));
        assert!(!dir
            .path()
            .join("Ma Playlist")
            .join("01 - John Lennon - Imagine.mp3")
            .exists());
    }

    #[test]
    fn extension_follows_container_then_format() {
        let config = base_config(PathBuf::from("out"));
        let candidate = |container: Option<&str>| AudioCandidate {
            container: container.map(str::to_string),
            ..Default::default()
        };
        assert_eq!(normalized_extension(&config, &candidate(Some("mp3"))), "mp3");
        assert_eq!(normalized_extension(&config, &candidate(Some("MP4"))), "m4a");
        assert_eq!(normalized_extension(&config, &candidate(Some("flac"))), "flac");
        assert_eq!(normalized_extension(&config, &candidate(None)), "mp3");
    }
}
