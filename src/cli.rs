//! Interface en ligne de commande.
//!
//! Toutes les chaînes destinées à l'utilisateur sont regroupées ici et dans
//! [`crate::ui`] : le crate `playlist_to_mp3` ne renvoie que des structures
//! typées ([`playlist_to_mp3::Error`], [`playlist_to_mp3::report`]).

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, ValueEnum};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use playlist_to_mp3::config::{
    absolutize, Credentials, FolderLayout, NamingScheme, OutputFormat, PipelineConfig,
    ProviderConfig,
};
use playlist_to_mp3::csv_source;
use playlist_to_mp3::pipeline::{Pipeline, PipelineEvent};
use playlist_to_mp3::provider::registry_from_config;
use playlist_to_mp3::report::ReportSummary;
use playlist_to_mp3::spotify::SpotifyClient;
use playlist_to_mp3::Error;

/// Message affiché lorsqu'aucune source audio n'est configurée.
pub const NO_PROVIDER_HELP: &str = "\
Aucune source audio n'est configurée.

Renseignez au moins une variable d'environnement :
  • yt-dlp                   installé sur le PATH (ou P2M_YTDLP=<chemin>), ffmpeg requis
  • P2M_LOCAL_INDEX          dossier d'une bibliothèque audio locale à indexer
  • P2M_EXTERNAL_SEARCH_CMD  commande imprimant « titre<TAB>artiste<TAB>durée_ms<TAB>locator »
  • P2M_EXTERNAL_FETCH_CMD   commande récupérant un locator vers {out} (placeholders : {locator}, {out}, {ext})

Le provider yt-dlp est activé par défaut : installez yt-dlp et ffmpeg pour
télécharger l'audio ; définissez P2M_YTDLP= (vide) pour le désactiver.";

/// Récupère les métadonnées d'une playlist Spotify et construit un dossier taggé.
#[derive(Debug, Parser)]
#[command(name = "playlist-to-mp3", version, about = "Récupère une playlist Spotify et produit un dossier audio taggé, sans contournement de DRM.")]
pub struct Cli {
    /// URL, URI ou identifiant de la playlist. Sans cette option, l'interface graphique s'ouvre.
    #[arg(long, short = 'u', value_name = "URL")]
    pub url: Option<String>,

    /// Fichier CSV Exportify fournissant les métadonnées (remplace --url).
    #[arg(long, value_name = "FILE")]
    pub csv: Option<PathBuf>,

    /// Dossier racine de sortie (le dossier de la playlist y est créé).
    #[arg(long, short = 'o', value_name = "DIR")]
    pub out: Option<PathBuf>,

    /// Conteneur visé (aucun transcodage : l'extension suit la source).
    #[arg(long, short = 'f', value_enum, value_name = "FORMAT")]
    pub format: Option<FormatArg>,

    /// Nombre de pistes traitées simultanément (1 à 8).
    #[arg(long, short = 'c', value_name = "N")]
    pub concurrency: Option<usize>,

    /// Schéma de nommage des fichiers.
    #[arg(long, value_enum, value_name = "SCHEME")]
    pub naming: Option<NamingArg>,

    /// Rangement en sous-dossiers.
    #[arg(long, value_enum, value_name = "LAYOUT")]
    pub layout: Option<LayoutArg>,

    /// Translittère les noms de fichiers en ASCII.
    #[arg(long)]
    pub ascii: bool,

    /// N'intègre pas la pochette dans les fichiers.
    #[arg(long)]
    pub no_cover: bool,

    /// Écrase les fichiers déjà présents.
    #[arg(long)]
    pub overwrite: bool,

    /// Score de correspondance minimal (0.0 à 1.0) avant signalement.
    #[arg(long, value_name = "SCORE")]
    pub min_score: Option<f32>,

    /// Rejette les correspondances incertaines au lieu de les télécharger.
    #[arg(long)]
    pub reject_uncertain: bool,
}

/// Conteneur visé, exposé au CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FormatArg {
    Mp3,
    Flac,
    Wav,
    Original,
}

impl From<FormatArg> for OutputFormat {
    fn from(value: FormatArg) -> Self {
        match value {
            FormatArg::Mp3 => OutputFormat::Mp3,
            FormatArg::Flac => OutputFormat::Flac,
            FormatArg::Wav => OutputFormat::Wav,
            FormatArg::Original => OutputFormat::Original,
        }
    }
}

/// Schéma de nommage, exposé au CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum NamingArg {
    /// `Artiste - Titre.mp3`
    #[value(name = "artist-title")]
    ArtistTitle,
    /// `01 - Artiste - Titre.mp3`
    #[value(name = "index")]
    Index,
    /// `YYYYMMDD - Artiste - Titre.mp3`
    #[value(name = "date")]
    Date,
}

impl From<NamingArg> for NamingScheme {
    fn from(value: NamingArg) -> Self {
        match value {
            NamingArg::ArtistTitle => NamingScheme::ArtistTitle,
            NamingArg::Index => NamingScheme::IndexArtistTitle,
            NamingArg::Date => NamingScheme::DateArtistTitle,
        }
    }
}

/// Rangement en sous-dossiers, exposé au CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LayoutArg {
    /// Liste plate.
    #[value(name = "flat")]
    Flat,
    /// Un sous-dossier par artiste.
    #[value(name = "artist")]
    Artist,
    /// Un sous-dossier par album.
    #[value(name = "album")]
    Album,
    /// Un sous-dossier `Artiste/Album`.
    #[value(name = "artist-album")]
    ArtistAlbum,
}

impl From<LayoutArg> for FolderLayout {
    fn from(value: LayoutArg) -> Self {
        match value {
            LayoutArg::Flat => FolderLayout::Flat,
            LayoutArg::Artist => FolderLayout::ByArtist,
            LayoutArg::Album => FolderLayout::ByAlbum,
            LayoutArg::ArtistAlbum => FolderLayout::ByArtistAlbum,
        }
    }
}

impl Cli {
    /// Traduit les options en configuration de pipeline (chemins absolus).
    pub fn to_config(&self) -> PipelineConfig {
        let mut config = PipelineConfig {
            out_dir: absolutize(self.out.clone().unwrap_or_else(|| PathBuf::from("out"))),
            ..Default::default()
        };
        if let Some(format) = self.format {
            config.format = format.into();
        }
        if let Some(naming) = self.naming {
            config.naming = naming.into();
        }
        if let Some(layout) = self.layout {
            config.layout = layout.into();
        }
        if let Some(concurrency) = self.concurrency {
            config.concurrency = concurrency;
        }
        if self.ascii {
            config.ascii_filenames = true;
        }
        if self.no_cover {
            config.embed_cover = false;
        }
        if self.overwrite {
            config.overwrite = true;
        }
        if let Some(score) = self.min_score {
            config.min_match_score = score;
        }
        if self.reject_uncertain {
            config.accept_uncertain = false;
        }
        config
    }
}

/// Point d'entrée du mode automatisé.
pub fn run(cli: Cli) -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("Impossible de démarrer le runtime asynchrone : {error}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(run_async(cli))
}

async fn run_async(cli: Cli) -> ExitCode {
    if cli.url.is_none() && cli.csv.is_none() {
        eprintln!("Aucune source fournie : passez --url ou --csv, ou lancez l'interface graphique.");
        return ExitCode::from(2);
    }

    let config = cli.to_config();
    if let Err(error) = config.validate() {
        eprintln!("Configuration invalide : {}", describe_error(&error));
        return ExitCode::FAILURE;
    }

    let provider_config = ProviderConfig::from_env();
    let registry = match registry_from_config(&provider_config, config.format).await {
        Ok(registry) => Arc::new(registry),
        Err(error) => {
            eprintln!("Chargement des providers impossible : {}", describe_error(&error));
            return ExitCode::FAILURE;
        }
    };
    if registry.is_empty() {
        eprintln!("{NO_PROVIDER_HELP}");
        return ExitCode::FAILURE;
    }
    println!("Providers actifs : {}", registry.names().join(", "));

    // Chemin d'entrée : CSV Exportify prioritaire (test sans identifiants),
    // sinon métadonnées Spotify via l'API publique.
    let playlist = if let Some(path) = cli.csv.clone() {
        match csv_source::read_file(&path) {
            Ok(playlist) => playlist,
            Err(error) => {
                eprintln!("Lecture du CSV impossible : {}", describe_error(&error));
                return ExitCode::FAILURE;
            }
        }
    } else {
        let url = cli.url.clone().unwrap_or_default();
        let client = match SpotifyClient::new(Credentials::from_env().ok()) {
            Ok(client) => client,
            Err(error) => {
                eprintln!("Initialisation du client Spotify impossible : {}", describe_error(&error));
                return ExitCode::FAILURE;
            }
        };
        if !client.is_authenticated() {
            println!(
                "Avertissement : aucun identifiant Spotify (SPOTIFY_CLIENT_ID / SPOTIFY_CLIENT_SECRET) ; \
                 repli sur les métadonnées publiques (liste de pistes partielle possible)."
            );
        }
        match client.fetch_playlist(&url).await {
            Ok(playlist) => playlist,
            Err(error) => {
                eprintln!("Récupération de la playlist impossible : {}", describe_error(&error));
                return ExitCode::FAILURE;
            }
        }
    };
    println!("Playlist « {} » : {} piste(s).", playlist.name, playlist.tracks.len());

    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    // Ctrl+C : annulation propre (les fichiers temporaires sont nettoyés).
    {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                eprintln!("\nAnnulation demandée…");
                cancel.cancel();
            }
        });
    }

    let pipeline = match Pipeline::new(config, registry, Some(events_tx), cancel.clone()) {
        Ok(pipeline) => pipeline,
        Err(error) => {
            eprintln!("Initialisation du pipeline impossible : {}", describe_error(&error));
            return ExitCode::FAILURE;
        }
    };

    let printer = tokio::spawn(async move {
        while let Some(event) = events_rx.recv().await {
            print_event(&event);
        }
    });

    let result = pipeline.run(&playlist).await;
    drop(pipeline);
    let _ = printer.await;

    match result {
        Ok(report) => {
            println!();
            print_summary(&report.summary);
            println!("Dossier de sortie : {}", report.output_dir);
            if report.summary.failed > 0 {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(error) => {
            eprintln!("Échec du traitement : {}", describe_error(&error));
            ExitCode::FAILURE
        }
    }
}

fn print_event(event: &PipelineEvent) {
    match event {
        PipelineEvent::PlaylistResolved { name, total } => {
            println!("Playlist « {name} » : {total} piste(s).");
        }
        PipelineEvent::TrackStarted { position, title } => {
            println!("  [{position}] résolution de « {title} »…");
        }
        PipelineEvent::TrackResolved {
            position,
            provider,
            score,
        } => {
            println!("  [{position}] source retenue : {provider} (score {score:.2}).");
        }
        PipelineEvent::TrackAvailable { position, .. } => {
            println!("  [{position}] fichier téléchargé (écoutable).");
        }
        PipelineEvent::TrackFinished { position, status, .. } => {
            println!("  [{position}] {}.", status_label(*status));
        }
        PipelineEvent::ReportWritten { path } => {
            println!("Rapport écrit : {}", path.display());
        }
    }
}

fn print_summary(summary: &ReportSummary) {
    println!(
        "Terminé : {} réussi(s), {} incertain(s), {} échec(s) sur {}.",
        summary.success, summary.uncertain, summary.failed, summary.total
    );
}

/// Libellé localisé d'un statut de piste.
pub fn status_label(status: playlist_to_mp3::report::TrackStatus) -> &'static str {
    use playlist_to_mp3::report::TrackStatus;
    match status {
        TrackStatus::Success => "réussi",
        TrackStatus::Uncertain => "incertain (source non officielle)",
        TrackStatus::Failed => "échec",
    }
}

/// Traduit une erreur du backend en message lisible.
pub fn describe_error(error: &Error) -> String {
    match error {
        Error::MissingCredentials => {
            "Identifiants Spotify absents (SPOTIFY_CLIENT_ID / SPOTIFY_CLIENT_SECRET).".to_string()
        }
        Error::InvalidPlaylistReference(reference) => {
            format!("Référence de playlist invalide : {reference}")
        }
        Error::InvalidCsv(detail) => format!("Fichier CSV Exportify invalide : {detail}"),
        Error::SpotifyApi { status } => format!("L'API Spotify a répondu avec le statut {status}."),
        Error::TokenEndpoint { status } => {
            format!("Authentification Spotify refusée (statut {status}). Vérifiez vos identifiants.")
        }
        Error::EmptyPlaylist => "La playlist ne contient aucune piste exploitable.".to_string(),
        Error::PublicMetadataUnavailable(id) => format!(
            "Métadonnées publiques indisponibles pour {id} ; configurez des identifiants Spotify."
        ),
        Error::Http(inner) => format!("Erreur réseau : {inner}"),
        Error::Json(inner) => format!("Réponse illisible : {inner}"),
        Error::Io { path, source } => format!("Erreur d'E/S sur {} : {source}", path.display()),
        Error::Tagging(inner) => format!("Échec d'écriture des tags : {inner}"),
        Error::ProviderUnavailable(provider) => format!("Provider indisponible : {provider}"),
        Error::Provider { provider, detail } => {
            format!("Échec du provider {provider} : {detail}")
        }
        Error::NoSource { position, title } => {
            format!("Aucune source pour la piste {position} « {title} ».")
        }
        Error::ExternalCommand { command, code } => {
            format!("La commande `{command}` a échoué (code {code}).")
        }
        Error::InvalidPathComponent(component) => {
            format!("Composant de chemin invalide : {component}")
        }
        Error::Cancelled => "Opération annulée.".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_automation_arguments() {
        let cli = Cli::try_parse_from([
            "playlist-to-mp3",
            "--url",
            "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M",
            "--out",
            "sortie",
            "--format",
            "flac",
            "--concurrency",
            "6",
            "--layout",
            "artist-album",
            "--min-score",
            "0.8",
        ])
        .expect("options valides");

        assert!(cli.url.is_some());
        let config = cli.to_config();
        assert_eq!(config.format, OutputFormat::Flac);
        assert_eq!(config.concurrency, 6);
        assert_eq!(config.layout, FolderLayout::ByArtistAlbum);
        assert!((config.min_match_score - 0.8).abs() < f32::EPSILON);
        assert!(config.out_dir.is_absolute());
    }

    #[test]
    fn absent_url_selects_the_gui_path() {
        let cli = Cli::try_parse_from(["playlist-to-mp3"]).expect("aucune option");
        assert!(cli.url.is_none());
    }

    #[test]
    fn parses_csv_source_argument() {
        let cli = Cli::try_parse_from([
            "playlist-to-mp3",
            "--csv",
            "guitar_live.csv",
            "--format",
            "wav",
        ])
        .expect("options valides");
        assert!(cli.url.is_none());
        assert_eq!(cli.csv.as_deref(), Some(std::path::Path::new("guitar_live.csv")));
        let config = cli.to_config();
        assert_eq!(config.format, OutputFormat::Wav);
    }

    #[test]
    fn defaults_are_applied_when_options_are_missing() {
        let cli = Cli::try_parse_from(["playlist-to-mp3", "--url", "abc"]).expect("url seule");
        let config = cli.to_config();
        assert_eq!(config.format, OutputFormat::Mp3);
        assert_eq!(config.naming, NamingScheme::ArtistTitle);
        assert_eq!(config.layout, FolderLayout::Flat);
        assert!(config.embed_cover);
    }

    #[test]
    fn unknown_layout_is_rejected() {
        let result = Cli::try_parse_from(["playlist-to-mp3", "--layout", "bogus"]);
        assert!(result.is_err());
    }
}
