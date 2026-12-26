//! Provider **yt-dlp** : recherche et récupération audio sur les plateformes
//! prises en charge par [yt-dlp](https://github.com/yt-dlp/yt-dlp).
//!
//! Ce provider pilote un outil externe installé par l'utilisateur ; il ne
//! contient aucun mécanisme de téléchargement propre, ne contourne aucun DRM et
//! ne fait qu'extraire la piste audio d'une source publique non protégée.
//! C'est à l'utilisateur de vérifier que l'usage qu'il en fait respecte les
//! conditions d'utilisation des plateformes interrogées et le droit d'auteur.
//!
//! Stratégie de recherche : la **recherche YouTube classique** est le moteur
//! principal ; ses étapes de repli (voir [`crate::query`]) vont du titre le plus
//! précis au plus large. **YouTube Music** n'est sollicité qu'en alternative
//! finale, lorsque le classique n'a rien donné de convaincant.
//!
//! Chaque candidat est d'abord filtré sur sa plausibilité (titre et artiste
//! concordants, cf. [`crate::matcher::is_plausible`]) afin d'écarter les
//! résultats qui relèvent d'un autre artiste.
//!
//! Prérequis : `yt-dlp` — résolu depuis le `PATH` **complété** des dossiers
//! d'installation usuels (`~/.local/bin`, Homebrew, Winget…), ou chemin explicite
//! via `P2M_YTDLP` — et `ffmpeg` pour le ré-encodage (`--audio-format`).
//! Désactivable en définissant `P2M_YTDLP` sur une chaîne vide.

use std::collections::HashSet;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use tokio::process::Command;

use crate::config::OutputFormat;
use crate::error::{Error, Result};
use crate::matcher;
use crate::models::{AudioCandidate, Track};
use crate::provider::AudioSourceProvider;
use crate::query;

/// Nom du provider (rapport, journalisation).
pub const PROVIDER_NAME: &str = "yt-dlp";

/// Délai maximal accordé à une recherche.
pub const SEARCH_TIMEOUT: Duration = Duration::from_secs(60);

/// Délai maximal accordé à la récupération d'un fichier.
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(900);

/// Délai maximal accordé à la vérification du binaire.
pub const VERSION_TIMEOUT: Duration = Duration::from_secs(15);

/// Nombre de résultats demandés par recherche.
pub const DEFAULT_SEARCH_RESULTS: usize = 5;

/// Score à partir duquel le repli de requête s'arrête.
const SUFFICIENT_SCORE: f32 = 0.72;

/// Provider piloté par le binaire `yt-dlp`.
#[derive(Debug, Clone)]
pub struct YtDlpProvider {
    binary: String,
    /// Chemin absolu de `ffmpeg`, résolu une fois pour toutes.
    ///
    /// Il est transmis à `yt-dlp` via `--ffmpeg-location` afin que le
    /// ré-encodage ne dépende pas du `PATH` hérité par le processus enfant :
    /// une application graphique lancée hors shell (Finder sur macOS) ne voit
    /// pas les dossiers d'installation habituels, et `yt-dlp` échouerait alors
    /// à convertir le flux brut en MP3.
    ffmpeg: Option<String>,
    format: OutputFormat,
    search_results: usize,
}

impl YtDlpProvider {
    /// Construit le provider après avoir vérifié que le binaire répond.
    ///
    /// Le nom configuré est d'abord résolu en chemin (voir
    /// [`crate::provider::resolve_program`]) : une application lancée hors
    /// shell ne voit pas les dossiers d'installation habituels.
    pub async fn new(binary: impl Into<String>, format: OutputFormat) -> Result<Self> {
        let requested = binary.into();
        let provider = Self {
            binary: crate::provider::resolve_program(&requested)
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or(requested),
            ffmpeg: crate::provider::resolve_program("ffmpeg")
                .map(|path| path.to_string_lossy().into_owned()),
            format,
            search_results: DEFAULT_SEARCH_RESULTS,
        };
        provider.ensure_available().await?;
        Ok(provider)
    }

    pub fn binary(&self) -> &str {
        &self.binary
    }

    pub fn audio_format(&self) -> &'static str {
        self.format.external_audio_format()
    }

    /// Vérifie que le binaire existe et s'exécute (`--version`).
    async fn ensure_available(&self) -> Result<()> {
        let output = run(&self.binary, &["--version"], VERSION_TIMEOUT)
            .await
            .map_err(|_| Error::ProviderUnavailable(PROVIDER_NAME.to_string()))?;
        if !output.status.success() {
            return Err(Error::ProviderUnavailable(PROVIDER_NAME.to_string()));
        }
        Ok(())
    }

    /// Lance une recherche textuelle générique et renvoie les candidats parsés.
    ///
    /// `flat` choisit le mode d'extraction :
    /// - `true` (YouTube classique) : `--flat-playlist`, léger et suffisant —
    ///   la recherche classique expose déjà titre, chaîne et durée ;
    /// - `false` (YouTube Music) : extraction **complète** bornée par
    ///   `--playlist-end`, car une recherche Music « à plat » renvoie des
    ///   entrées **dépourvues de métadonnées** (ni chaîne, ni durée, ni
    ///   artiste). Ces entrées neutralisaient tous les garde-fous et laissaient
    ///   passer n'importe quel résultat (publicités incluses) pour une piste
    ///   officielle.
    async fn search_query(
        &self,
        target: &str,
        label: &str,
        flat: bool,
    ) -> Result<Vec<AudioCandidate>> {
        let mut args: Vec<String> = vec![
            "--dump-json".to_string(),
            "--no-warnings".to_string(),
            "--ignore-errors".to_string(),
            "--skip-download".to_string(),
            "--no-playlist".to_string(),
        ];
        if flat {
            args.push("--flat-playlist".to_string());
        } else {
            args.push("--playlist-end".to_string());
            args.push(self.search_results.max(1).to_string());
        }
        args.push(target.to_string());
        let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();

        let output = run(&self.binary, &borrowed, SEARCH_TIMEOUT).await?;
        if !output.status.success() {
            return Err(Error::ExternalCommand {
                command: format!("{} {label} {target}", self.binary),
                code: output.status.code().unwrap_or(-1),
            });
        }
        Ok(parse_search_json(
            &String::from_utf8_lossy(&output.stdout),
            self.format,
            !flat,
        ))
    }

    /// Recherche **YouTube Music** : alternative finale, utilisée seulement si
    /// la recherche classique n'a rien donné de convaincant. Renvoie les pistes
    /// officielles (statut « réussi »).
    async fn search_music(&self, text: &str) -> Result<Vec<AudioCandidate>> {
        let target = search_music_target(text);
        self.search_query(&target, "ytmusic", false).await
    }

    /// Recherche **YouTube classique** : moteur principal (clips, lives… →
    /// « incertain »).
    async fn search(&self, text: &str) -> Result<Vec<AudioCandidate>> {
        let target = search_target(text, self.search_results);
        self.search_query(&target, "ytsearch", true).await
    }

    /// Déroule les étapes de repli de requête pour un moteur donné, en ne
    /// conservant que les candidats **crédibles** (titre et artiste
    /// concordants). Renvoie le meilleur score observé, pour décider d'un
    /// éventuel repli vers YouTube Music.
    async fn collect_candidates(
        &self,
        track: &Track,
        collected: &mut Vec<AudioCandidate>,
        seen: &mut HashSet<String>,
        backend: SearchBackend,
    ) -> Result<f32> {
        let mut best = 0.0f32;
        for search in query::expand(track) {
            let candidates = match backend {
                SearchBackend::Classic => self.search(&search.text).await?,
                SearchBackend::Music => self.search_music(&search.text).await.unwrap_or_default(),
            };
            // Écarte d'emblée les résultats manifestement étrangers (autre
            // artiste ou autre titre) : ils conservent souvent un score élevé.
            let candidates: Vec<AudioCandidate> = candidates
                .into_iter()
                .filter(|candidate| matcher::is_plausible(track, candidate))
                .collect();

            for candidate in &candidates {
                best = best.max(matcher::score(track, candidate));
            }
            for candidate in candidates {
                if seen.insert(candidate.locator.clone()) {
                    collected.push(candidate);
                }
            }

            // Un candidat déjà convaincant évite les recherches de repli.
            if best >= SUFFICIENT_SCORE {
                break;
            }
        }
        Ok(best)
    }
}

/// Moteur de recherche interrogé par le provider.
#[derive(Debug, Clone, Copy)]
enum SearchBackend {
    /// YouTube classique : clips, lives, versions non officielles.
    Classic,
    /// YouTube Music : pistes officielles, en alternative finale.
    Music,
}

#[async_trait]
impl AudioSourceProvider for YtDlpProvider {
    fn name(&self) -> &'static str {
        PROVIDER_NAME
    }

    async fn resolve(&self, track: &Track) -> Result<Vec<AudioCandidate>> {
        let mut collected: Vec<AudioCandidate> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        // 1. Recherche YouTube classique : moteur principal (comportement
        //    historique, qui donnait les meilleurs résultats).
        let best_classic = self
            .collect_candidates(track, &mut collected, &mut seen, SearchBackend::Classic)
            .await?;

        // 2. Alternative finale : YouTube Music, uniquement si le classique n'a
        //    rien donné de convaincant (pistes officielles mieux référencées).
        if best_classic < SUFFICIENT_SCORE {
            self.collect_candidates(track, &mut collected, &mut seen, SearchBackend::Music)
                .await?;
        }

        Ok(collected)
    }

    async fn fetch(&self, candidate: &AudioCandidate, destination: &Path) -> Result<()> {
        if let Some(parent) = destination.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| Error::io(parent, error))?;
        }

        // Sans `ffmpeg`, la conversion vers le format visé est impossible : on
        // refuse explicitement plutôt que de publier un flux brut dont le
        // conteneur (webm/opus) ne correspond pas au MP3 attendu.
        let Some(ffmpeg) = self.ffmpeg.as_deref() else {
            return Err(Error::Provider {
                provider: PROVIDER_NAME.to_string(),
                detail: "ffmpeg est introuvable : le ré-encodage audio est requis".to_string(),
            });
        };

        let destination = destination.to_string_lossy().to_string();
        let format = self.audio_format();
        // Le MP3 est forcé à 320 kbit/s (débit cible de l'application) ; les
        // formats sans perte utilisent la meilleure qualité ffmpeg disponible.
        let quality = if matches!(self.format, OutputFormat::Mp3) {
            "320K"
        } else {
            "0"
        };
        let args = [
            "--no-playlist",
            "--no-warnings",
            "--force-overwrites",
            "--extract-audio",
            "--audio-format",
            format,
            "--audio-quality",
            quality,
            // `ffmpeg` est désigné explicitement : la conversion ne doit pas
            // dépendre de la résolution `PATH` du processus enfant.
            "--ffmpeg-location",
            ffmpeg,
            "--output",
            destination.as_str(),
            candidate.locator.as_str(),
        ];

        let output = match run(&self.binary, &args, FETCH_TIMEOUT).await {
            Ok(output) => output,
            Err(error) => {
                remove_outputs(Path::new(&destination)).await;
                return Err(error);
            }
        };

        // Succès seulement si l'extraction a produit **le fichier au format
        // demandé** au chemin attendu. Tout autre cas (ffmpeg absent, format
        // refusé, post-traitement en échec) renvoie une erreur : le pipeline
        // essaiera la source suivante au lieu de conserver le flux brut.
        if !(output.status.success() && Path::new(&destination).exists()) {
            remove_outputs(Path::new(&destination)).await;
            return Err(Error::ExternalCommand {
                command: format!("{} (extraction {format}) {}", self.binary, candidate.locator),
                code: output.status.code().unwrap_or(-1),
            });
        }
        Ok(())
    }
}

/// Supprime la sortie attendue **et** les résidus produits sous le même
/// préfixe par `yt-dlp`.
///
/// Pendant une conversion, `yt-dlp` écrit d'abord le flux téléchargé avec son
/// conteneur d'origine (`<stem>.webm`) avant de le ré-encoder en
/// `<stem>.mp3` : en cas d'échec, ce fichier intermédiaire doit être nettoyé
/// pour ne jamais laisser un `.webm` à côté du résultat final.
async fn remove_outputs(destination: &Path) {
    let _ = tokio::fs::remove_file(destination).await;
    let Some(parent) = destination.parent() else {
        return;
    };
    let Some(stem) = destination.file_stem().map(|stem| stem.to_string_lossy().to_string()) else {
        return;
    };
    let prefix = format!("{stem}.");
    let Ok(mut entries) = tokio::fs::read_dir(parent).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

/// Cible `yt-dlp` d'une recherche textuelle sur YouTube classique.
pub fn search_target(query: &str, results: usize) -> String {
    format!("ytsearch{}:{}", results.max(1), query)
}

/// Cible `yt-dlp` d'une recherche textuelle sur **YouTube Music**.
///
/// YouTube Music renvoie les pistes officielles (statut « réussi »), là où la
/// recherche YouTube classique privilégie clips, paroles et versions live.
pub fn search_music_target(query: &str) -> String {
    format!("https://music.youtube.com/search?q={}", encode_query(query))
}

/// Encode une requête pour un paramètre d'URL (`+` pour les espaces).
pub fn encode_query(query: &str) -> String {
    let mut encoded = String::with_capacity(query.len());
    for byte in query.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            b' ' => encoded.push('+'),
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// `true` si le candidat provient d'une source officielle.
///
/// Une entrée n'est **jamais** réputée officielle sans métadonnées réelles :
/// une recherche dont les résultats n'exposent ni artiste ni chaîne (cas d'une
/// recherche YouTube Music non développée) est traitée comme non officielle.
/// `from_music` indique que la recherche vient du moteur YouTube Music — dont
/// les pistes sont, elles, considérées comme officielles.
fn is_official_source(value: &serde_json::Value, from_music: bool) -> bool {
    if !has_real_metadata(value) {
        return false;
    }
    if from_music {
        return true;
    }
    ["channel", "uploader"].iter().any(|key| {
        value
            .get(key)
            .and_then(|v| v.as_str())
            .map(|name| name.trim().to_ascii_lowercase().ends_with("- topic"))
            .unwrap_or(false)
    })
}

/// `true` si l'entrée JSON expose un artiste ou une chaîne exploitable.
fn has_real_metadata(value: &serde_json::Value) -> bool {
    let has_artists = value
        .get("artists")
        .and_then(|v| v.as_array())
        .map(|array| {
            array
                .iter()
                .any(|v| v.as_str().is_some_and(|name| !name.trim().is_empty()))
        })
        .unwrap_or(false);
    has_artists
        || ["uploader", "channel"].iter().any(|key| {
            value
                .get(key)
                .and_then(|v| v.as_str())
                .is_some_and(|name| !name.trim().is_empty())
        })
}

/// Parse la sortie `--dump-json` (un objet JSON par ligne).
///
/// `from_music` : `true` lorsque la sortie provient d'une recherche YouTube
/// Music (les pistes officielles y sont attendues).
pub fn parse_search_json(
    stdout: &str,
    format: OutputFormat,
    from_music: bool,
) -> Vec<AudioCandidate> {
    let container = format.external_audio_format();
    stdout
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            let value: serde_json::Value = serde_json::from_str(line).ok()?;
            candidate_from_json(&value, container, from_music)
        })
        .collect()
}

fn candidate_from_json(
    value: &serde_json::Value,
    container: &str,
    from_music: bool,
) -> Option<AudioCandidate> {
    let title = value.get("title").and_then(|v| v.as_str())?.trim();
    if title.is_empty() {
        return None;
    }

    let locator = value
        .get("webpage_url")
        .and_then(|v| v.as_str())
        .or_else(|| value.get("url").and_then(|v| v.as_str()))
        .map(str::to_string)
        .or_else(|| {
            value
                .get("id")
                .and_then(|v| v.as_str())
                .map(|id| format!("https://www.youtube.com/watch?v={id}"))
        })?;

    let duration_ms = value
        .get("duration")
        .and_then(|v| v.as_f64())
        .map(|seconds| (seconds.max(0.0) * 1000.0).round() as u64);

    Some(AudioCandidate {
        provider: PROVIDER_NAME.to_string(),
        locator: locator.clone(),
        container: Some(container.to_string()),
        bitrate_kbps: None,
        duration_ms,
        title: Some(title.to_string()),
        artists: extract_artists(value),
        album: None,
        score: 0.0,
        official: is_official_source(value, from_music),
    })
}

fn extract_artists(value: &serde_json::Value) -> Vec<String> {
    if let Some(array) = value.get("artists").and_then(|v| v.as_array()) {
        let artists: Vec<String> = array
            .iter()
            .filter_map(|v| v.as_str())
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect();
        if !artists.is_empty() {
            return artists;
        }
    }
    for key in ["uploader", "channel"] {
        if let Some(name) = value.get(key).and_then(|v| v.as_str()) {
            let name = name.trim();
            if !name.is_empty() {
                return vec![name.to_string()];
            }
        }
    }
    Vec::new()
}

/// Exécute le binaire directement (sans shell) avec un délai maximal.
///
/// L'enfant est tué si le délai expire ou si l'avenir est abandonné
/// (`kill_on_drop`), ce qui évite de laisser un processus orphelin.
async fn run(binary: &str, args: &[&str], timeout: Duration) -> Result<std::process::Output> {
    let mut command = Command::new(binary);
    command
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    // `yt-dlp` cherche `ffmpeg` et son runtime JavaScript dans le `PATH` hérité :
    // on le lui transmet complété des dossiers d'installation usuels, sans quoi
    // une application lancée hors shell échouerait sur une machine pourtant
    // correctement équipée.
    if let Some(path) = crate::provider::augmented_path() {
        command.env("PATH", path);
    }

    // Aucune fenêtre de console ne doit s'afficher pour l'utilisateur : le
    // binaire est lancé en mode « sans fenêtre » (et ses enfants — ffmpeg —
    // héritent alors de l'absence de console).
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let output = tokio::time::timeout(timeout, command.output())
        .await
        .map_err(|_| Error::Provider {
            provider: PROVIDER_NAME.to_string(),
            detail: format!("délai dépassé après {} s", timeout.as_secs()),
        })?;

    output.map_err(|error| Error::Provider {
        provider: PROVIDER_NAME.to_string(),
        detail: error.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = concat!(
        r#"{"id":"abc123","title":"Lemonade (feat. NAV)","duration":195.4,"uploader":"Internet Money","webpage_url":"https://www.youtube.com/watch?v=abc123"}"#,
        "\n",
        r#"{"id":"def456","title":"Lemonade","duration":196,"channel":"Don Toliver - Topic","url":"https://www.youtube.com/watch?v=def456"}"#,
        "\n",
        "not json\n",
        "\n",
        r#"{"title":"   "}"#,
        "\n",
    );

    #[test]
    fn parses_json_lines_into_candidates() {
        let candidates = parse_search_json(SAMPLE, OutputFormat::Mp3, false);
        assert_eq!(candidates.len(), 2);

        let first = &candidates[0];
        assert_eq!(first.provider, PROVIDER_NAME);
        assert_eq!(first.title.as_deref(), Some("Lemonade (feat. NAV)"));
        assert_eq!(first.duration_ms, Some(195_400));
        assert_eq!(first.artists, vec!["Internet Money".to_string()]);
        assert_eq!(first.container.as_deref(), Some("mp3"));
        assert_eq!(first.locator, "https://www.youtube.com/watch?v=abc123");
        // Chaîne classique : source non officielle.
        assert!(!first.official);

        let second = &candidates[1];
        assert_eq!(second.duration_ms, Some(196_000));
        assert_eq!(second.artists, vec!["Don Toliver - Topic".to_string()]);
        // Chaîne « - Topic » : piste officielle.
        assert!(second.official);
    }

    #[test]
    fn music_results_with_metadata_are_official() {
        let json = r#"{"id":"abc","title":"Song","uploader":"Kavinsky","url":"https://music.youtube.com/watch?v=abc"}"#;
        let candidates = parse_search_json(json, OutputFormat::Mp3, true);
        assert!(candidates[0].official);
    }

    #[test]
    fn music_results_without_metadata_are_not_official() {
        // Recherche Music « à plat » : entrée sans chaîne ni artiste. Elle ne
        // doit jamais être considérée comme une piste officielle — c'est
        // précisément ce qui laissait passer les publicités pour de vrais sons.
        let json = r#"{"id":"abc","title":"Kavinsky - Nightcall","url":"https://music.youtube.com/watch?v=abc"}"#;
        let candidates = parse_search_json(json, OutputFormat::Mp3, true);
        assert_eq!(candidates.len(), 1);
        assert!(!candidates[0].official);
        assert!(candidates[0].artists.is_empty());
    }

    #[test]
    fn container_follows_requested_format() {
        let candidates = parse_search_json(SAMPLE, OutputFormat::Flac, false);
        assert!(candidates
            .iter()
            .all(|candidate| candidate.container.as_deref() == Some("flac")));
    }

    #[test]
    fn locator_falls_back_to_video_id() {
        let json = r#"{"id":"xyz789","title":"Song","duration":100}"#;
        let candidates = parse_search_json(json, OutputFormat::Mp3, false);
        assert_eq!(candidates.len(), 1);
        assert_eq!(
            candidates[0].locator,
            "https://www.youtube.com/watch?v=xyz789"
        );
        assert!(candidates[0].artists.is_empty());
    }

    #[test]
    fn artists_array_wins_over_uploader() {
        let json = r#"{"id":"abc123","title":"Song","artists":["A","B"],"uploader":"C"}"#;
        let candidates = parse_search_json(json, OutputFormat::Mp3, false);
        assert_eq!(candidates[0].artists, vec!["A".to_string(), "B".to_string()]);
    }

    #[test]
    fn search_target_uses_ytsearch() {
        assert_eq!(search_target("Booba Saga", 5), "ytsearch5:Booba Saga");
        assert_eq!(search_target("x", 0), "ytsearch1:x");
    }

    #[test]
    fn music_target_is_url_encoded() {
        assert_eq!(
            search_music_target("Don Toliver Lemonade"),
            "https://music.youtube.com/search?q=Don+Toliver+Lemonade"
        );
        assert_eq!(encode_query("AC/DC"), "AC%2FDC");
    }

    #[tokio::test]
    async fn missing_binary_reports_unavailable() {
        let result = YtDlpProvider::new("p2m-binaire-inexistant-xyz", OutputFormat::Mp3).await;
        assert!(matches!(result, Err(Error::ProviderUnavailable(_))));
    }
}
