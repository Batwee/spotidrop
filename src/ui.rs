//! Interface graphique (eframe/egui) au style « SpotiDrop ».
//!
//! Tout le travail lourd s'exécute sur un [`Runtime`] Tokio interne : la boucle
//! de rendu ne fait que dépiler les messages du worker et redessiner. Les
//! chaînes affichées sont localisées ici ; le reste du programme ne manipule
//! que des structures typées.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use directories::UserDirs;
use eframe::egui;
use egui::{Color32, RichText, Rounding, Stroke};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use playlist_to_mp3::config::{
    absolutize, Credentials, FolderLayout, NamingScheme, OutputFormat, PipelineConfig,
    ProviderConfig,
};
use playlist_to_mp3::csv_source;
use playlist_to_mp3::models::{Playlist, Track};
use playlist_to_mp3::pipeline::{Pipeline, PipelineEvent};
use playlist_to_mp3::provider::registry_from_config;
use playlist_to_mp3::report::{ReportSummary, TrackStatus};
use playlist_to_mp3::spotify::SpotifyClient;

use crate::cli::{describe_error, Cli, NO_PROVIDER_HELP};

// ---------------------------------------------------------------------------
// Palette (identique à la maquette HTML)
// ---------------------------------------------------------------------------

/// Vert de marque Spotify.
const GREEN: Color32 = Color32::from_rgb(0x1d, 0xb9, 0x54);
/// Vert de survol.
const GREEN_HOVER: Color32 = Color32::from_rgb(0x1e, 0xd7, 0x60);
/// Vert lisible sur fond sombre.
const GREEN_TEXT: Color32 = Color32::from_rgb(0x1f, 0xdf, 0x64);
const BLACK: Color32 = Color32::from_rgb(0x00, 0x00, 0x00);
/// Couleur **unique** de l'application : fond de la fenêtre, de la barre de
/// titre, des barres latérale/du bas et des écartements entre les sections.
/// Quasi noire, comme la maquette de référence.
const BASE: Color32 = Color32::from_rgb(0x0a, 0x0a, 0x0a);
/// Couleur des sections : légèrement plus claire que le fond, elles s'en
/// détachent par simple nuance de noir (aucune bordure).
const ELEVATED: Color32 = Color32::from_rgb(0x1a, 0x1a, 0x1a);
const HIGHLIGHT: Color32 = Color32::from_rgb(0x24, 0x24, 0x24);
const MUTED: Color32 = Color32::from_rgb(0xa7, 0xa7, 0xa7);
const WHITE: Color32 = Color32::from_rgb(0xff, 0xff, 0xff);
const AMBER: Color32 = Color32::from_rgb(0xf5, 0xc0, 0x42);
const SKY: Color32 = Color32::from_rgb(0x6c, 0xc7, 0xf5);
const RED: Color32 = Color32::from_rgb(0xe8, 0x70, 0x64);

/// Écart **uniforme** entre toutes les sections, ainsi qu'avec les bords de la
/// fenêtre. La même valeur est employée partout : entre les blocs d'un panneau
/// comme entre les panneaux eux-mêmes.
const SECTION_GAP: f32 = 10.0;

/// Décalage vertical réservé à la barre de titre macOS.
///
/// Sur macOS la vue épouse toute la fenêtre (voir `configure_macos_window`) afin
/// que la barre de titre affiche les pixels de l'interface : on réserve donc la
/// hauteur des « feux tricolores » pour que le contenu ne passe pas dessous.
/// Nul ailleurs, où la barre maison occupe déjà cette place.
const TITLEBAR_INSET: f32 = if cfg!(target_os = "macos") { 28.0 } else { 0.0 };

/// Marge supérieure supplémentaire du contenu des panneaux, appliquée sur
/// toutes les plateformes pour que les premiers blocs (« SpotiDrop », « Pas
/// encore de fichier CSV ? »…) ne collent pas à la barre de titre.
const CONTENT_TOP_GAP: f32 = 3.0;

/// Écartement des « feux tricolores » macOS depuis le coin supérieur gauche.
///
/// Par défaut, la barre de titre native les colle au coin (≈ 9 pt à gauche, ≈ 5 pt
/// en haut), ce qui paraît trop serré. On les décale donc légèrement vers la
/// droite ([`TRAFFIC_LIGHT_DX`]) et vers le bas ([`TRAFFIC_LIGHT_DY`]).
///
/// L'origine AppKit est en bas à gauche : « descendre » un contrôle signifie
/// **diminuer** son `y`, d'où la valeur négative. Sans objet hors macOS.
#[cfg(target_os = "macos")]
const TRAFFIC_LIGHT_DX: f64 = 6.0;
#[cfg(target_os = "macos")]
const TRAFFIC_LIGHT_DY: f64 = -6.0;

/// Point en coordonnées AppKit (`NSPoint`/`CGPoint`), pour `setFrameOrigin:`.
#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy)]
struct NSPoint {
    x: f64,
    y: f64,
}

#[cfg(target_os = "macos")]
// SAFETY: disposition mémoire identique à `CGPoint` (deux `double`).
unsafe impl objc2::encode::Encode for NSPoint {
    const ENCODING: objc2::encode::Encoding = objc2::encode::Encoding::Struct(
        "CGPoint",
        &[
            <f64 as objc2::encode::Encode>::ENCODING,
            <f64 as objc2::encode::Encode>::ENCODING,
        ],
    );
}

/// Rectangle en coordonnées AppKit (`NSRect`/`CGRect`), pour `frame`.
#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy)]
struct NSRect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[cfg(target_os = "macos")]
// SAFETY: disposition mémoire identique à `CGRect` (quatre `double`).
unsafe impl objc2::encode::Encode for NSRect {
    const ENCODING: objc2::encode::Encoding = objc2::encode::Encoding::Struct(
        "CGRect",
        &[
            <f64 as objc2::encode::Encode>::ENCODING,
            <f64 as objc2::encode::Encode>::ENCODING,
            <f64 as objc2::encode::Encode>::ENCODING,
            <f64 as objc2::encode::Encode>::ENCODING,
        ],
    );
}

/// Étapes affichées à côté de chaque piste.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrackStage {
    Waiting,
    Searching,
    Downloading,
    Done,
    Uncertain,
    Failed,
}

impl TrackStage {
    fn label(self) -> &'static str {
        match self {
            TrackStage::Waiting => "En attente",
            TrackStage::Searching => "Recherche yt-dlp",
            TrackStage::Downloading => "Téléchargement",
            // U+2714 « HEAVY CHECK MARK » : présent dans les polices embarquées
            // d'egui, contrairement à U+2713 « ✓ » qui ne s'affiche pas sur
            // macOS (glyphe absent → carré vide). Rendu identique partout.
            TrackStage::Done => "✔ Terminé",
            TrackStage::Uncertain => "Incertain",
            TrackStage::Failed => "Échec",
        }
    }

    fn color(self) -> Color32 {
        match self {
            TrackStage::Waiting => MUTED,
            TrackStage::Searching | TrackStage::Uncertain => AMBER,
            TrackStage::Downloading => SKY,
            TrackStage::Done => GREEN_TEXT,
            TrackStage::Failed => RED,
        }
    }

    /// Étapes en cours : affichent une animation.
    fn is_active(self) -> bool {
        matches!(self, TrackStage::Searching | TrackStage::Downloading)
    }

    fn from_status(status: TrackStatus) -> Self {
        match status {
            TrackStatus::Success => TrackStage::Done,
            TrackStatus::Uncertain => TrackStage::Uncertain,
            TrackStatus::Failed => TrackStage::Failed,
        }
    }
}

/// Une ligne du tableau : la piste plus l'état d'affichage local.
struct TrackRow {
    track: Track,
    selected: bool,
    stage: TrackStage,
    /// Chemin du fichier écrit (permet de l'ouvrir/écouter depuis l'app).
    output_path: Option<String>,
    /// Lien vers la vidéo source (permet de vérifier ce qui a été téléchargé).
    source_url: Option<String>,
    /// Re-téléchargement en cours pour cette ligne.
    busy: bool,
}

impl TrackRow {
    fn from_track(track: &Track) -> Self {
        Self {
            track: track.clone(),
            selected: true,
            stage: TrackStage::Waiting,
            output_path: None,
            source_url: None,
            busy: false,
        }
    }

    /// `true` si un fichier exploitable existe pour cette piste.
    fn has_file(&self) -> bool {
        self.output_path
            .as_deref()
            .is_some_and(|path| Path::new(path).is_file())
    }
}

/// Action différée déclenchée depuis une cellule du tableau.
enum RowAction {
    /// Ouvre/écoute le fichier avec l'application système par défaut.
    Open(String),
    /// Re-télécharge et remplace le fichier de la ligne.
    Redownload(usize),
}

/// Demande de miniature YouTube à charger en tâche de fond.
struct ThumbnailRequest {
    id: String,
    url: String,
}

/// Source des métadonnées de la playlist.
enum PlaylistSource {
    /// URL, URI ou identifiant Spotify (API publique).
    Spotify(String),
    /// Playlist déjà résolue (CSV Exportify ou jeu de démonstration).
    Memory(Playlist),
}

/// Messages remontés par le worker vers l'interface.
enum WorkerMessage {
    /// Événement de progression du pipeline.
    Event(PipelineEvent),
    /// Résultat d'un re-téléchargement ciblé (remplacement d'une piste).
    TrackReplaced {
        position: u32,
        status: TrackStatus,
        path: Option<String>,
        source_url: Option<String>,
        diagnostic: Option<String>,
    },
    /// Miniature YouTube chargée (pixels RGBA prêts pour une texture egui).
    Thumbnail {
        id: String,
        size: [usize; 2],
        pixels: Vec<u8>,
    },
    /// Fin nominale : dossier de sortie et compteurs.
    Finished {
        report_dir: String,
        summary: ReportSummary,
    },
    /// Échec bloquant (métadonnées, providers, configuration…).
    Failed(String),
}

/// État de l'application.
struct App {
    runtime: Runtime,

    url: String,
    csv_path: String,
    playlist: Option<Playlist>,
    demo: bool,

    rows: Vec<TrackRow>,
    /// Indices de lignes effectivement lancés, dans l'ordre du pipeline.
    started: Vec<usize>,

    out_dir: String,
    format: OutputFormat,
    /// Option « sans perte » (décochée par défaut : MP3 320 kbit/s).
    lossless: bool,
    concurrency: u32,
    embed_cover: bool,
    min_score: f32,
    accept_uncertain: bool,

    /// Miniatures YouTube chargées, indexées par identifiant de vidéo.
    thumbnails: HashMap<String, egui::TextureHandle>,
    /// Identifiants de vidéos dont la miniature est déjà demandée.
    thumbnail_requests: HashSet<String>,
    dropzone_hovered: bool,
    /// Hauteur réellement mesurée du bloc « SpotiDrop » de la barre latérale.
    /// Elle sert à donner exactement la même hauteur à la section « Pas encore
    /// de fichier CSV ? » pour que les deux colonnes s'alignent au pixel près.
    brand_height: f32,
    /// Demande de confirmation d'arrêt du téléchargement en cours.
    confirm_stop: bool,

    running: bool,
    playlist_label: String,
    total: usize,
    done: usize,
    summary: Option<ReportSummary>,
    report_dir: Option<String>,
    error: Option<String>,
    toast: Option<String>,
    toast_until: f64,

    sender: mpsc::UnboundedSender<WorkerMessage>,
    receiver: mpsc::UnboundedReceiver<WorkerMessage>,
    cancel: CancellationToken,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, runtime: Runtime, initial: Cli) -> Self {
        configure_style(&cc.egui_ctx);
        install_symbol_font(&cc.egui_ctx);
        let config = initial.to_config();
        // Sans dossier imposé en ligne de commande, la playlist est produite sur
        // le Bureau (dans un sous-dossier portant le nom de la playlist).
        let out_dir = if initial.out.is_none() {
            default_output_dir()
        } else {
            config.out_dir.clone()
        };
        let (sender, receiver) = mpsc::unbounded_channel();

        let mut app = Self {
            runtime,
            url: initial.url.clone().unwrap_or_default(),
            csv_path: String::new(),
            playlist: None,
            demo: false,
            rows: Vec::new(),
            started: Vec::new(),
            out_dir: out_dir.to_string_lossy().to_string(),
            format: config.format,
            lossless: config.format != OutputFormat::Mp3,
            concurrency: config.normalized_concurrency() as u32,
            embed_cover: config.embed_cover,
            min_score: config.min_match_score,
            accept_uncertain: config.accept_uncertain,
            thumbnails: HashMap::new(),
            thumbnail_requests: HashSet::new(),
            dropzone_hovered: false,
            brand_height: 0.0,
            confirm_stop: false,
            running: false,
            playlist_label: String::new(),
            total: 0,
            done: 0,
            summary: None,
            report_dir: None,
            error: None,
            toast: None,
            toast_until: 0.0,
            sender,
            receiver,
            cancel: CancellationToken::new(),
        };

        // Un CSV fourni au lancement (`--csv`) est chargé immédiatement.
        if let Some(path) = initial.csv.clone() {
            if let Err(message) = app.load_csv(&path) {
                app.error = Some(message);
            }
        }
        // macOS : la fenêtre native existe déjà (créée par winit avant ce
        // rappel) ; on aligne sa barre de titre sur le fond de l'application.
        #[cfg(target_os = "macos")]
        configure_macos_window();
        app
    }

    /// Traduit le formulaire en configuration de pipeline.
    fn build_config(&self) -> PipelineConfig {
        // Nommage et rangement figés : une seule convention « Artiste - Titre »
        // et tous les fichiers à plat dans le dossier de sortie.
        PipelineConfig {
            out_dir: absolutize(&self.out_dir),
            format: self.format,
            naming: NamingScheme::ArtistTitle,
            layout: FolderLayout::Flat,
            concurrency: self.concurrency as usize,
            embed_cover: self.embed_cover,
            min_match_score: self.min_score,
            accept_uncertain: self.accept_uncertain,
            ..Default::default()
        }
    }

    /// Chargé un CSV Exportify et met à jour l'aperçu du tableau.
    fn load_csv(&mut self, path: &Path) -> Result<String, String> {
        let playlist = csv_source::read_file(path).map_err(|error| describe_error(&error))?;
        let message = format!("{} piste(s) chargée(s).", playlist.tracks.len());
        self.rows = playlist.tracks.iter().map(TrackRow::from_track).collect();
        self.playlist_label = playlist.name.clone();
        self.total = self.rows.len();
        self.done = 0;
        self.csv_path = path.to_string_lossy().to_string();
        self.playlist = Some(playlist);
        self.demo = false;
        self.summary = None;
        self.report_dir = None;
        self.error = None;
        Ok(message)
    }

    /// Charge la playlist de démonstration (aucun fichier requis).
    fn load_demo(&mut self) {
        let playlist = demo_playlist();
        self.rows = playlist.tracks.iter().map(TrackRow::from_track).collect();
        self.playlist_label = playlist.name.clone();
        self.total = self.rows.len();
        self.done = 0;
        self.csv_path.clear();
        self.playlist = Some(playlist);
        self.demo = true;
        self.summary = None;
        self.report_dir = None;
        self.error = None;
    }

    /// Vide l'état de chargement (bouton « Tout effacer »).
    fn clear(&mut self) {
        self.playlist = None;
        self.demo = false;
        self.rows.clear();
        self.started.clear();
        self.csv_path.clear();
        self.playlist_label.clear();
        self.total = 0;
        self.done = 0;
        self.summary = None;
        self.report_dir = None;
        self.error = None;
        self.thumbnails.clear();
        self.thumbnail_requests.clear();
    }

    /// Valide la sélection puis lance le traitement en tâche de fond.
    fn start(&mut self, ctx: &egui::Context) {
        self.error = None;
        if self.running {
            return;
        }

        // Priorité au CSV (ou démo) chargé ; sinon l'API Spotify publique.
        let source = if let Some(playlist) = self.playlist.clone() {
            let indices: Vec<usize> = self
                .rows
                .iter()
                .enumerate()
                .filter(|(_, row)| row.selected)
                .map(|(index, _)| index)
                .collect();
            if indices.is_empty() {
                let message = "Sélectionnez au moins un titre à convertir.".to_string();
                self.error = Some(message.clone());
                self.set_toast(ctx, message);
                return;
            }

            // La playlist transmise est renumérotée : le numéro de piste interne
            // (tag) reste séquentiel même si des titres sont décochés.
            let mut filtered = playlist.clone();
            filtered.tracks = indices
                .iter()
                .enumerate()
                .map(|(offset, index)| {
                    let mut track = playlist.tracks[*index].clone();
                    track.position = offset as u32 + 1;
                    track
                })
                .collect();
            self.started = indices;
            PlaylistSource::Memory(filtered)
        } else if !self.url.trim().is_empty() {
            self.started.clear();
            PlaylistSource::Spotify(self.url.trim().to_string())
        } else {
            let message = "Déposez un fichier CSV Exportify ou renseignez une URL Spotify.";
            self.error = Some(message.to_string());
            self.set_toast(ctx, message);
            return;
        };

        let config = self.build_config();
        if let Err(error) = config.validate() {
            let message = describe_error(&error);
            self.error = Some(message.clone());
            self.set_toast(ctx, message);
            return;
        }

        for row in &mut self.rows {
            row.stage = TrackStage::Waiting;
        }
        self.done = 0;
        self.summary = None;
        self.report_dir = None;
        self.running = true;
        self.cancel = CancellationToken::new();

        let sender = self.sender.clone();
        let cancel = self.cancel.clone();
        let ctx = ctx.clone();
        self.runtime.spawn(async move {
            let outcome = run_job(source, config, cancel, sender.clone()).await;
            let _ = sender.send(outcome);
            ctx.request_repaint();
        });
    }

    /// Dépile les messages du worker.
    fn drain(&mut self, ctx: &egui::Context) {
        while let Ok(message) = self.receiver.try_recv() {
            match message {
                WorkerMessage::Event(event) => self.apply_event(event),
                WorkerMessage::TrackReplaced {
                    position,
                    status,
                    path,
                    source_url,
                    diagnostic,
                } => {
                    if let Some(index) = self.row_index_by_position(position) {
                        let row = &mut self.rows[index];
                        row.busy = false;
                        row.stage = TrackStage::from_status(status);
                        if path.is_some() {
                            row.output_path = path;
                        }
                        if source_url.is_some() {
                            row.source_url = source_url;
                        }
                        let message = match status {
                            TrackStatus::Success => "Piste remplacée.".to_string(),
                            TrackStatus::Uncertain => {
                                "Piste remplacée (source non officielle).".to_string()
                            }
                            TrackStatus::Failed => diagnostic
                                .unwrap_or_else(|| "Le remplacement a échoué.".to_string()),
                        };
                        self.set_toast(ctx, message);
                    }
                }
                WorkerMessage::Thumbnail { id, size, pixels } => {
                    let image = egui::ColorImage::from_rgba_unmultiplied(size, &pixels);
                    let texture = ctx.load_texture(
                        format!("thumb-{id}"),
                        image,
                        egui::TextureOptions {
                            magnification: egui::TextureFilter::Linear,
                            minification: egui::TextureFilter::Linear,
                            wrap_mode: egui::TextureWrapMode::ClampToEdge,
                            mipmap_mode: None,
                        },
                    );
                    self.thumbnails.insert(id, texture);
                }
                WorkerMessage::Finished {
                    report_dir,
                    summary,
                } => {
                    self.running = false;
                    self.report_dir = Some(report_dir);
                    self.summary = Some(summary);
                    self.set_toast(
                        ctx,
                        format!(
                            "Terminé : {} réussi(s), {} incertain(s), {} échec(s).",
                            summary.success, summary.uncertain, summary.failed
                        ),
                    );
                }
                WorkerMessage::Failed(message) => {
                    self.running = false;
                    for row in &mut self.rows {
                        if row.stage.is_active() {
                            row.stage = TrackStage::Waiting;
                        }
                    }
                    self.error = Some(message.clone());
                    self.set_toast(ctx, message);
                }
            }
        }
    }

    fn apply_event(&mut self, event: PipelineEvent) {
        match event {
            PipelineEvent::PlaylistResolved { name, total } => {
                self.playlist_label = name;
                self.total = total;
                self.ensure_rows(total);
            }
            PipelineEvent::TrackStarted { position, title } => {
                if let Some(index) = self.row_slot(position) {
                    let row = &mut self.rows[index];
                    if row.track.title.is_empty() {
                        row.track.title = title;
                    }
                    row.stage = TrackStage::Searching;
                }
            }
            PipelineEvent::TrackResolved { position, .. } => {
                if let Some(index) = self.row_slot(position) {
                    self.rows[index].stage = TrackStage::Downloading;
                }
            }
            PipelineEvent::TrackAvailable { position, path } => {
                // Fichier téléchargé et publié : il est déjà écoutable. On
                // l'expose tout de suite (bouton « ▶ Écouter ») sans attendre
                // la fin du taggage signalée par `TrackFinished`.
                if let Some(index) = self.row_slot(position) {
                    let row = &mut self.rows[index];
                    row.stage = TrackStage::Done;
                    row.output_path = Some(path.to_string_lossy().to_string());
                }
            }
            PipelineEvent::TrackFinished {
                position,
                status,
                path,
                source_url,
            } => {
                self.done += 1;
                if let Some(index) = self.row_slot(position) {
                    let row = &mut self.rows[index];
                    row.stage = TrackStage::from_status(status);
                    if path.is_some() {
                        row.output_path = path.map(|path| path.to_string_lossy().to_string());
                    }
                    if source_url.is_some() {
                        row.source_url = source_url;
                    }
                }
            }
            PipelineEvent::ReportWritten { .. } => {}
        }
    }

    /// Traduit une position du pipeline en indice de ligne affichée.
    fn row_slot(&self, position: u32) -> Option<usize> {
        let offset = (position as usize).checked_sub(1)?;
        if self.started.is_empty() {
            (offset < self.rows.len()).then_some(offset)
        } else {
            self.started.get(offset).copied()
        }
    }

    /// Complète le tableau lorsque le nombre de pistes est connu tardivement.
    fn ensure_rows(&mut self, total: usize) {
        while self.rows.len() < total {
            let position = self.rows.len() as u32 + 1;
            let track = Track {
                position,
                ..Default::default()
            };
            self.rows.push(TrackRow::from_track(&track));
        }
    }

    /// Indice de la ligne correspondant à une position de piste d'origine.
    fn row_index_by_position(&self, position: u32) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| row.track.position == position)
    }

    fn set_toast(&mut self, ctx: &egui::Context, message: impl Into<String>) {
        self.toast = Some(message.into());
        self.toast_until = ctx.input(|input| input.time) + 5.0;
    }

    fn selected_rows(&self) -> impl Iterator<Item = &TrackRow> {
        self.rows.iter().filter(|row| row.selected)
    }

    // ----- Barre de titre personnalisée (Windows/Linux) -------------------

    /// Barre de titre dessinée par l'application.
    ///
    /// Employée uniquement là où la fenêtre est **sans** décorations natives
    /// (Windows, Linux) : sur macOS, le système fournit sa propre barre de titre
    /// (voir [`run`]). Gère le déplacement (glisser), l'agrandissement
    /// (double-clic) et les trois boutons système réduire / agrandir / fermer.
    fn title_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let bar = ui.max_rect();
        let painter = ui.painter().clone();

        // Boutons alignés à droite, dans l'ordre Windows : réduire, agrandir,
        // puis **fermer tout à droite**. Chaque bouton occupe une cellule de
        // largeur fixe, qui seule définit la zone cliquable.
        let cell = 46.0;
        let order = [
            WindowAction::Minimize,
            WindowAction::Maximize,
            WindowAction::Close,
        ];
        let left = bar.right() - cell * order.len() as f32;
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));

        for (index, action) in order.iter().enumerate() {
            let rect = egui::Rect::from_min_max(
                egui::pos2(left + cell * index as f32, bar.top()),
                egui::pos2(left + cell * (index + 1) as f32, bar.bottom()),
            );
            let response =
                ui.interact(rect, ui.id().with(("window_button", index)), egui::Sense::click());
            let hovered = response.hovered();

            if hovered {
                let fill = if *action == WindowAction::Close {
                    Color32::from_rgb(0xc4, 0x2b, 0x1c)
                } else {
                    HIGHLIGHT
                };
                painter.rect_filled(rect, 0.0, fill);
            }
            paint_window_glyph(
                &painter,
                rect,
                *action,
                if hovered { WHITE } else { MUTED },
                maximized,
            );

            if hovered {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Default);
            }
            if response.clicked() {
                match action {
                    WindowAction::Minimize => {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                    }
                    WindowAction::Maximize => toggle_maximized(ctx),
                    WindowAction::Close => {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
        }

        // Titre + zone de déplacement, à gauche des boutons.
        let title_rect = egui::Rect::from_min_max(
            egui::pos2(bar.left(), bar.top()),
            egui::pos2(left, bar.bottom()),
        );
        painter.text(
            egui::pos2(title_rect.left() + 12.0, title_rect.center().y),
            egui::Align2::LEFT_CENTER,
            "SpotiDrop",
            egui::FontId::proportional(12.5),
            MUTED,
        );

        let drag = ui.interact(
            title_rect,
            ui.id().with("title_drag"),
            egui::Sense::click_and_drag(),
        );
        if drag.drag_started() {
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        if drag.double_clicked() {
            toggle_maximized(ctx);
        }
    }

    // ----- Barre latérale -------------------------------------------------

    fn sidebar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                uniform_section_spacing(ui);
                self.brand_card(ui);
                self.settings_card(ui, ctx);
            });
    }

    fn brand_card(&mut self, ui: &mut egui::Ui) {
        let frame = section_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new("SpotiDrop").size(21.0).strong().color(WHITE));
                    ui.label(
                        RichText::new("Exportify CSV • Audio • Rust")
                            .size(11.0)
                            .color(MUTED),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    badge(ui, concat!("v", env!("CARGO_PKG_VERSION")), GREEN);
                });
            });
        });
        // La barre latérale est dessinée avant le panneau central : la hauteur
        // mesurée ici est donc déjà disponible pour la section « Pas encore de
        // fichier CSV ? », qui s'aligne ainsi exactement sur ce bloc.
        self.brand_height = frame.response.rect.height();
    }

    fn settings_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        card(ui, |ui| {
            ui.label(
                RichText::new("Paramètres d'export")
                    .size(14.0)
                    .strong()
                    .color(WHITE),
            );
            ui.add_space(8.0);

            ui.label(RichText::new("Dossier de sortie").size(11.0).color(MUTED));
            ui.horizontal(|ui| {
                // Le bouton est posé **en premier**, depuis la droite : le champ
                // ne prend ensuite que la place restante. La rangée ne peut donc
                // jamais déborder de la section — un débordement rognerait les
                // congés droits du cadre (qui paraîtraient alors carrés).
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if styled_button(ui, "Changer", GHOST_BUTTON, !self.running).clicked() {
                        if let Some(dir) = rfd::FileDialog::new()
                            .set_directory(&self.out_dir)
                            .pick_folder()
                        {
                            self.out_dir = dir.to_string_lossy().to_string();
                        }
                    }
                    ui.add_enabled(
                        !self.running,
                        egui::TextEdit::singleline(&mut self.out_dir)
                            .desired_width(ui.available_width())
                            .font(egui::TextStyle::Small),
                    );
                });
            });

            ui.add_space(10.0);
            ui.label(RichText::new("Format de fichier").size(11.0).color(MUTED));
            ui.label(
                RichText::new("MP3 • 320 kbit/s")
                    .size(12.0)
                    .strong()
                    .color(WHITE),
            );
            ui.add_space(4.0);
            if ui
                .add_enabled(
                    !self.running,
                    egui::Checkbox::new(
                        &mut self.lossless,
                        "Variante sans perte (WAV / FLAC)",
                    ),
                )
                .changed()
            {
                self.format = if self.lossless {
                    OutputFormat::Flac
                } else {
                    OutputFormat::Mp3
                };
            }
            if self.lossless {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.add_enabled_ui(!self.running, |ui| {
                        ui.selectable_value(&mut self.format, OutputFormat::Flac, "FLAC");
                        ui.selectable_value(&mut self.format, OutputFormat::Wav, "WAV");
                    });
                });
            }

            ui.add_space(8.0);
            egui::Frame::none()
                .fill(BLACK.gamma_multiply(0.45))
                .rounding(Rounding::same(6.0))
                .inner_margin(egui::Margin::symmetric(8.0, 6.0))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(format!("Artiste - Titre.{}", self.format.external_audio_format()))
                            .size(11.0)
                            .monospace()
                            .color(MUTED),
                    );
                });

            ui.add_space(6.0);
            ui.collapsing("Options avancées", |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Workers").size(11.0).color(MUTED));
                    ui.add_enabled(
                        !self.running,
                        egui::Slider::new(&mut self.concurrency, 1..=8).show_value(true),
                    );
                });
                ui.add_space(4.0);
                ui.add_enabled_ui(!self.running, |ui| {
                    ui.checkbox(&mut self.embed_cover, "Pochette intégrée");
                    ui.checkbox(&mut self.accept_uncertain, "Accepter les incertains");
                });
            });

            let _ = ctx;
        });
    }

    // ----- Zone principale ------------------------------------------------

    fn main_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        // Aucun défilement à ce niveau : les sections s'empilent de façon
        // statique. Seule la section du tableau (rendue plus bas) défile, et
        // elle occupe toute la hauteur restante.
        uniform_section_spacing(ui);
        self.exportify_step(ui);

        // La bannière d'erreur est placée **avant** le tableau : celui-ci
        // absorbant toute la hauteur restante, elle serait sinon repoussée
        // sous le bord de la fenêtre.
        if let Some(error) = self.error.clone() {
            egui::Frame::none()
                .fill(RED.gamma_multiply(0.12))
                .rounding(Rounding::same(8.0))
                .inner_margin(egui::Margin::same(12.0))
                .show(ui, |ui| {
                    ui.label(RichText::new(error).size(12.0).color(RED));
                });
        }

        if self.rows.is_empty() {
            // Aucune playlist : les boutons de chargement sont placés
            // juste au-dessus de la zone de dépôt.
            self.csv_actions(ui, ctx);
            self.dropzone(ui);
        } else {
            // Playlist chargée : la zone de dépôt laisse place à la liste
            // des fichiers téléchargés et à leurs actions.
            self.playlist_card(ui);
            self.progress(ui);
            self.track_table(ui, ctx);
        }
    }

    fn exportify_step(&mut self, ui: &mut egui::Ui) {
        section_frame()
            .inner_margin(egui::Margin::same(16.0))
            .show(ui, |ui| {
                // Même hauteur que le bloc « SpotiDrop » de la barre latérale :
                // les deux colonnes démarrent au même niveau, leurs bords
                // inférieurs s'alignent donc aussi. La marge interne (16 px de
                // chaque côté) est retirée de la hauteur totale mesurée.
                ui.set_min_height((self.brand_height - 32.0).max(0.0));
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("Pas encore de fichier CSV ?")
                                .size(14.0)
                                .strong()
                                .color(WHITE),
                        );
                        ui.label(
                            RichText::new("1. Connectez-vous sur Exportify  •  2. Exportez la playlist  •  3. Déposez le CSV ici")
                                .size(12.0)
                                .color(MUTED),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if styled_button(ui, "Ouvrir Exportify", PRIMARY_BUTTON, true).clicked() {
                            open_url("https://exportify.net/");
                        }
                    });
                });
            });
    }

    /// Boutons de chargement, placés juste au-dessus de la zone de dépôt.
    fn csv_actions(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            // Léger retrait pour que le bouton tombe exactement sur l'axe des
            // autres éléments de la colonne.
            ui.add_space(3.0);
            if styled_button(ui, "Parcourir un CSV", LIGHT_BUTTON, !self.running).clicked() {
                if let Some(file) = rfd::FileDialog::new()
                    .add_filter("CSV Exportify", &["csv"])
                    .pick_file()
                {
                    match self.load_csv(&file) {
                        Ok(message) => self.set_toast(ctx, message),
                        Err(message) => {
                            self.error = Some(message.clone());
                            self.set_toast(ctx, message);
                        }
                    }
                }
            }
            if styled_button(ui, "Charger une playlist démo", GHOST_BUTTON, !self.running).clicked() {
                self.load_demo();
            }
        });
    }

    fn dropzone(&mut self, ui: &mut egui::Ui) {
        // Aucune bordure : la zone se distingue uniquement par sa nuance de noir,
        // légèrement éclaircie au survol.
        let fill = if self.dropzone_hovered { HIGHLIGHT } else { ELEVATED };
        let response = egui::Frame::none()
            .fill(fill)
            .rounding(Rounding::same(12.0))
            .inner_margin(egui::Margin::same(28.0))
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    upload_icon(ui, self.dropzone_hovered);
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("Déposez votre fichier .csv Exportify ici")
                            .size(16.0)
                            .strong()
                            .color(WHITE),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Track Name • Artist Name(s) • Album Name • Duration (ms) — colonnes détectées automatiquement")
                            .size(11.0)
                            .color(MUTED),
                    );
                });
            })
            .response;
        self.dropzone_hovered = response.hovered();
    }

    /// Carte de la playlist chargée : compteurs et retour au chargement.
    fn playlist_card(&mut self, ui: &mut egui::Ui) {
        let selected = self.selected_rows().count();
        let total = self.rows.len();
        let duration: u64 = self
            .selected_rows()
            .filter_map(|row| row.track.duration_ms)
            .sum();
        let label = self.playlist_label.clone();
        let out_dir = self.out_dir.clone();
        let running = self.running;
        let summary = self.summary;

        section_frame()
            .inner_margin(egui::Margin::same(16.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    album_tile(ui);
                    ui.add_space(6.0);
                    ui.vertical(|ui| {
                        ui.label(RichText::new(&label).size(18.0).strong().color(WHITE));
                        ui.label(
                            RichText::new(format!(
                                "{selected} / {total} titres sélectionnés  •  {}  •  {out_dir}",
                                format_total_duration(duration)
                            ))
                            .size(11.0)
                            .color(MUTED),
                        );
                        if let Some(summary) = summary {
                            ui.label(
                                RichText::new(format!(
                                    "{} réussi(s)  •  {} incertain(s)  •  {} échec(s)",
                                    summary.success, summary.uncertain, summary.failed
                                ))
                                .size(11.0)
                                .color(GREEN_TEXT),
                            );
                        }
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // Efface la playlist et réaffiche la zone de dépôt.
                        if styled_button(ui, "Charger une autre", GHOST_BUTTON, !running).clicked() {
                            self.clear();
                        }
                    });
                });
            });
    }

    /// Barre inférieure pleine largeur : statut à gauche, actions à droite.
    fn action_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let selected = self.selected_rows().count();
        let running = self.running;
        let has_report = self.report_dir.clone();
        ui.horizontal(|ui| {
            // Statut, précédé d'une pastille colorée.
            let dot = if running { SKY } else { GREEN };
            let (rect, _) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
            ui.painter().circle_filled(rect.center(), 4.5, dot);
            let status = if running {
                "Téléchargement en cours…"
            } else {
                "Prêt — Aucun téléchargement en cours"
            };
            ui.label(RichText::new(status).size(12.0).color(WHITE));

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if running {
                    if styled_button(ui, "Arrêter le téléchargement", danger_button(), true)
                        .clicked()
                    {
                        self.confirm_stop = true;
                    }
                } else if styled_button(ui, "Lancer le téléchargement", PRIMARY_BUTTON, selected > 0)
                    .clicked()
                {
                    self.start(ctx);
                }
                if styled_button(ui, "Ouvrir le dossier", GHOST_BUTTON, has_report.is_some())
                    .clicked()
                {
                    if let Some(dir) = &has_report {
                        open_in_file_manager(dir);
                    }
                }
            });
        });
    }

    /// Pop-up de confirmation avant d'interrompre le téléchargement en cours.
    fn confirm_stop_modal(&mut self, ctx: &egui::Context) {
        if !self.confirm_stop {
            return;
        }
        egui::Window::new("Arrêter le téléchargement")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("Êtes-vous sûr de vouloir arrêter le téléchargement ?")
                        .size(13.0)
                        .color(WHITE),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Les pistes déjà terminées sont conservées.")
                        .size(11.0)
                        .color(MUTED),
                );
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if styled_button(ui, "Oui, arrêter", danger_button(), true).clicked() {
                        self.cancel.cancel();
                        self.confirm_stop = false;
                        self.set_toast(ctx, "Arrêt demandé : les pistes en cours se terminent.");
                    }
                    if styled_button(ui, "Annuler", GHOST_BUTTON, true).clicked() {
                        self.confirm_stop = false;
                    }
                });
            });
    }

    fn progress(&mut self, ui: &mut egui::Ui) {
        let total = self.total.max(self.rows.len());
        let done = self.done;
        let fraction = if total == 0 {
            0.0
        } else {
            (done as f32 / total as f32).clamp(0.0, 1.0)
        };
        let percent = (fraction * 100.0).round() as u32;
        let status = if self.running {
            "Téléchargement en cours…"
        } else if self.summary.is_some() {
            "Export terminé"
        } else {
            "Prêt"
        };

        section_frame()
            .inner_margin(egui::Margin::same(16.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(status).size(12.0).color(WHITE));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("{done} / {total} terminés ({percent}%)"))
                                .size(11.0)
                                .color(MUTED),
                        );
                    });
                });
                ui.add_space(6.0);
                ui.add(
                    egui::ProgressBar::new(fraction)
                        .fill(GREEN)
                        .rounding(Rounding::same(4.0))
                        .desired_height(6.0)
                        .animate(self.running),
                );
            });
    }

    fn track_table(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let running = self.running;
        let total = self.rows.len();
        let selected = self.rows.iter().filter(|row| row.selected).count();
        let mut all_selected = total > 0 && selected == total;
        let mut toggle_all = false;
        // Les cellules ne peuvent pas modifier `self.rows` pendant l'itération :
        // les actions sont différées puis appliquées après le rendu.
        let mut actions: Vec<RowAction> = Vec::new();
        // Emprunts disjoints le temps du rendu : les lignes (mutables) et le
        // cache de miniatures (lecture seule).
        let rows = &mut self.rows;
        let thumbnail_cache = &self.thumbnails;
        let mut thumbnail_requests: Vec<ThumbnailRequest> = Vec::new();

        section_frame()
            .inner_margin(egui::Margin::same(16.0))
            .show(ui, |ui| {
                // C'est la **seule** section défilante : elle prend toute la
                // hauteur restante de la fenêtre et son contenu défile en
                // interne, sans déplacer les sections du dessus.
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::Grid::new("tracks")
                            .num_columns(9)
                            .striped(true)
                            .min_col_width(24.0)
                            .spacing([8.0, 8.0])
                            .show(ui, |ui| {
                                if ui
                                    .add_enabled(!running, egui::Checkbox::new(&mut all_selected, ""))
                                    .changed()
                                {
                                    toggle_all = true;
                                }
                                header_label(ui, "SOURCE");
                                header_label(ui, "#");
                                header_label(ui, "TITRE / ARTISTE");
                                header_label(ui, "ALBUM");
                                header_label(ui, "DURÉE");
                                header_label(ui, "STATUT");
                                header_label(ui, "FICHIER");
                                elastic_column(ui);
                                ui.end_row();

                                for (index, row) in rows.iter_mut().enumerate() {
                                    ui.add_enabled(!running, egui::Checkbox::new(&mut row.selected, ""));
                                    // Colonne dédiée à la miniature : l'espace est réservé
                                    // dès le départ, son arrivée ne décale donc aucune
                                    // colonne vers la droite.
                                    if let Some(request) = thumbnail_cell(ui, row, thumbnail_cache) {
                                        thumbnail_requests.push(request);
                                    }
                                    ui.label(
                                        RichText::new(format!("{:02}", row.track.position))
                                            .size(11.0)
                                            .color(MUTED),
                                    );
                                    ui.vertical(|ui| {
                                        let title = if row.track.title.is_empty() {
                                            "—"
                                        } else {
                                            row.track.title.as_str()
                                        };
                                        ui.add_sized(
                                            [200.0, 18.0],
                                            egui::Label::new(
                                                RichText::new(title).color(WHITE).size(13.0),
                                            )
                                            .truncate(),
                                        );
                                        let artists = row.track.artist_line();
                                        if !artists.is_empty() {
                                            ui.add_sized(
                                                [200.0, 15.0],
                                                egui::Label::new(
                                                    RichText::new(artists).size(11.0).color(MUTED),
                                                )
                                                .truncate(),
                                            );
                                        }
                                    });
                                    let album = match row.track.album.as_deref() {
                                        Some(album) if !album.is_empty() => album,
                                        _ => "—",
                                    };
                                    ui.add_sized(
                                        [110.0, 18.0],
                                        egui::Label::new(
                                            RichText::new(album).size(12.0).color(MUTED),
                                        )
                                        .truncate(),
                                    );
                                    ui.label(
                                        RichText::new(format_duration(row.track.duration_ms))
                                            .size(12.0)
                                            .color(MUTED),
                                    );
                                    status_cell(ui, row.stage);
                                    row_actions(ui, row, index, running, &mut actions);
                                    elastic_column(ui);
                                    ui.end_row();
                                }
                            });
                    });
            });

        if toggle_all {
            for row in &mut self.rows {
                row.selected = all_selected;
            }
        }

        for action in actions {
            match action {
                RowAction::Open(path) => open_path(&path),
                RowAction::Redownload(index) => self.spawn_redownload(ctx, index),
            }
        }

        for request in thumbnail_requests {
            if self.thumbnail_requests.insert(request.id.clone()) {
                self.spawn_thumbnail(ctx, request.id, request.url);
            }
        }
    }

    /// Re-télécharge une piste unique et remplace son fichier.
    fn spawn_redownload(&mut self, ctx: &egui::Context, index: usize) {
        if self.running {
            return;
        }
        let Some(row) = self.rows.get(index) else {
            return;
        };
        if row.busy {
            return;
        }
        let track = row.track.clone();
        let position = track.position;
        let playlist_name = self.playlist_label.clone();
        let config = self.build_config();
        let sender = self.sender.clone();
        let cancel = self.cancel.clone();
        let ctx = ctx.clone();

        let row = &mut self.rows[index];
        row.busy = true;
        row.stage = TrackStage::Searching;

        self.runtime.spawn(async move {
            let message = run_single_job(playlist_name, track, config, cancel, position).await;
            let _ = sender.send(message);
            ctx.request_repaint();
        });
    }

    /// Télécharge puis décode la miniature d'une vidéo en tâche de fond.
    ///
    /// Le décodage (JPEG → RGBA) ne peut pas s'exécuter sur le fil d'interface :
    /// il est fait hors ligne de rendu puis transmis comme message.
    fn spawn_thumbnail(&mut self, ctx: &egui::Context, id: String, url: String) {
        let sender = self.sender.clone();
        let ctx = ctx.clone();
        self.runtime.spawn(async move {
            let client = match reqwest::Client::builder()
                .user_agent("playlist-to-mp3/0.1")
                .timeout(Duration::from_secs(15))
                .build()
            {
                Ok(client) => client,
                Err(_) => return,
            };
            let bytes = match client.get(&url).send().await {
                Ok(response) if response.status().is_success() => match response.bytes().await {
                    Ok(bytes) => bytes,
                    Err(_) => return,
                },
                _ => return,
            };
            let Ok(decoded) = image::load_from_memory(&bytes) else {
                return;
            };
            let rgba = decoded.to_rgba8();
            let (width, height) = rgba.dimensions();
            let _ = sender.send(WorkerMessage::Thumbnail {
                id,
                size: [width as usize, height as usize],
                pixels: rgba.into_raw(),
            });
            ctx.request_repaint();
        });
    }

    fn show_toast(&mut self, ctx: &egui::Context) {
        let Some(message) = self.toast.clone() else {
            return;
        };
        let now = ctx.input(|input| input.time);
        if now > self.toast_until {
            self.toast = None;
            return;
        }
        egui::Area::new(egui::Id::new("toast"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-18.0, -18.0))
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(HIGHLIGHT)
                    .rounding(Rounding::same(8.0))
                    .inner_margin(egui::Margin::symmetric(14.0, 10.0))
                    .show(ui, |ui| {
                        ui.label(RichText::new(&message).size(12.0).color(WHITE));
                    });
            });
        ctx.request_repaint_after(Duration::from_millis(250));
    }

    /// Récupère le premier fichier déposé sur la fenêtre.
    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped = ctx.input(|input| {
            input
                .raw
                .dropped_files
                .iter()
                .find_map(|file| file.path.clone())
        });
        let Some(path) = dropped else {
            return;
        };
        if is_csv(&path) {
            match self.load_csv(&path) {
                Ok(message) => self.set_toast(ctx, message),
                Err(message) => {
                    self.error = Some(message.clone());
                    self.set_toast(ctx, message);
                }
            }
        } else {
            self.set_toast(ctx, "Seuls les fichiers .csv Exportify sont acceptés.");
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_dropped_files(ctx);
        self.drain(ctx);

        // macOS : la barre de titre native réinitialise sa géométrie à chaque
        // remise en page (redimensionnement…). On rapplique donc le léger écart
        // des boutons et l'alignement du titre ; l'opération est idempotente
        // (voir `sync_macos_titlebar`).
        #[cfg(target_os = "macos")]
        sync_macos_titlebar();

        // macOS : le système fournit la barre de titre et les « feux tricolores »
        // (voir `run`). La barre maison ne sert que là où la fenêtre est sans
        // décorations natives (Windows/Linux).
        if !cfg!(target_os = "macos") {
            egui::TopBottomPanel::top("title_bar")
                .exact_height(34.0)
                .frame(egui::Frame::none().fill(BASE))
                .show(ctx, |ui| self.title_bar(ui, ctx));
        }

        // Barre inférieure pleine largeur : statut à gauche, action à droite.
        // Déclarée avant la barre latérale pour couvrir toute la largeur.
        egui::TopBottomPanel::bottom("status_bar")
            .frame(
                egui::Frame::none()
                    .fill(BASE)
                    .inner_margin(egui::Margin::symmetric(12.0, 8.0)),
            )
            .show(ctx, |ui| self.action_bar(ui, ctx));

        // Barre latérale : marge égale à l'écart uniforme sur les bords, et un
        // demi-écart à droite (complété par le panneau central) pour que la
        // distance entre les deux panneaux vaille elle aussi [`SECTION_GAP`].
        egui::SidePanel::left("sidebar")
            .exact_width(310.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                egui::Frame::none()
                    .fill(BASE)
                    .inner_margin(egui::Margin {
                        left: SECTION_GAP,
                        right: SECTION_GAP / 2.0,
                        top: SECTION_GAP + TITLEBAR_INSET + CONTENT_TOP_GAP,
                        bottom: SECTION_GAP,
                    }),
            )
            .show(ctx, |ui| self.sidebar(ui, ctx));

        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(BASE)
                    .inner_margin(egui::Margin {
                        left: SECTION_GAP / 2.0,
                        right: SECTION_GAP,
                        top: SECTION_GAP + TITLEBAR_INSET + CONTENT_TOP_GAP,
                        bottom: SECTION_GAP,
                    }),
            )
            .show(ctx, |ui| self.main_panel(ui, ctx));

        // Sans décorations natives, le redimensionnement du système disparaît :
        // ces zones invisibles sur les bords le rétablissent (Windows/Linux).
        if !cfg!(target_os = "macos") {
            resize_handles(ctx);
        }

        self.show_toast(ctx);
        self.confirm_stop_modal(ctx);

        if self.running {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
    }
}

/// Boucle de traitement exécutée hors du fil d'interface.
async fn run_job(
    source: PlaylistSource,
    config: PipelineConfig,
    cancel: CancellationToken,
    sender: mpsc::UnboundedSender<WorkerMessage>,
) -> WorkerMessage {
    let provider_config = ProviderConfig::from_env();
    let registry = match registry_from_config(&provider_config, config.format).await {
        Ok(registry) => Arc::new(registry),
        Err(error) => return WorkerMessage::Failed(describe_error(&error)),
    };
    if registry.is_empty() {
        return WorkerMessage::Failed(NO_PROVIDER_HELP.to_string());
    }

    let playlist = match source {
        PlaylistSource::Memory(playlist) => playlist,
        PlaylistSource::Spotify(url) => {
            let client = match SpotifyClient::new(Credentials::from_env().ok()) {
                Ok(client) => client,
                Err(error) => return WorkerMessage::Failed(describe_error(&error)),
            };
            match client.fetch_playlist(&url).await {
                Ok(playlist) => playlist,
                Err(error) => return WorkerMessage::Failed(describe_error(&error)),
            }
        }
    };

    // Relaie les événements du pipeline vers l'interface.
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<PipelineEvent>();
    let forward_sender = sender.clone();
    let forwarder = tokio::spawn(async move {
        while let Some(event) = event_rx.recv().await {
            let _ = forward_sender.send(WorkerMessage::Event(event));
        }
    });

    let pipeline = match Pipeline::new(config, registry, Some(event_tx), cancel) {
        Ok(pipeline) => pipeline,
        Err(error) => return WorkerMessage::Failed(describe_error(&error)),
    };

    let result = pipeline.run(&playlist).await;
    drop(pipeline);
    let _ = forwarder.await;

    match result {
        Ok(report) => WorkerMessage::Finished {
            report_dir: report.output_dir,
            summary: report.summary,
        },
        Err(error) => WorkerMessage::Failed(describe_error(&error)),
    }
}

/// Re-télécharge une piste unique et signale le remplacement à l'interface.
///
/// Toute erreur bloquante est transformée en `TrackReplaced` en échec afin que
/// la ligne concernée soit systématiquement remise à l'état repos.
async fn run_single_job(
    playlist_name: String,
    track: Track,
    config: PipelineConfig,
    cancel: CancellationToken,
    position: u32,
) -> WorkerMessage {
    let failure = |detail: String| WorkerMessage::TrackReplaced {
        position,
        status: TrackStatus::Failed,
        path: None,
        source_url: None,
        diagnostic: Some(detail),
    };

    let provider_config = ProviderConfig::from_env();
    let registry = match registry_from_config(&provider_config, config.format).await {
        Ok(registry) => Arc::new(registry),
        Err(error) => return failure(describe_error(&error)),
    };
    if registry.is_empty() {
        return failure(NO_PROVIDER_HELP.to_string());
    }

    let pipeline = match Pipeline::new(config, registry, None, cancel) {
        Ok(pipeline) => pipeline,
        Err(error) => return failure(describe_error(&error)),
    };

    match pipeline.run_single(&playlist_name, &track).await {
        Ok(report) => WorkerMessage::TrackReplaced {
            position,
            status: report.status,
            path: report.output_path,
            source_url: report.source_url,
            diagnostic: report.diagnostic,
        },
        Err(error) => failure(describe_error(&error)),
    }
}

/// Point d'entrée du mode graphique.
pub fn run(initial: Cli) -> ExitCode {
    let runtime = match Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("Impossible de démarrer le runtime asynchrone : {error}");
            return ExitCode::FAILURE;
        }
    };

    // macOS : winit/eframe gèrent **nativement** les décorations de fenêtre —
    // barre de titre, « feux tricolores », coins arrondis, ombre et survol
    // conformes aux Human Interface Guidelines. On s'appuie donc sur le système
    // et on ne dessine plus de barre de titre maison. Sur Windows/Linux, la
    // fenêtre reste sans décorations natives et conserve la barre maison (rendu
    // inchangé).
    let native_decorations = cfg!(target_os = "macos");
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("SpotiDrop")
        .with_decorations(native_decorations)
        .with_inner_size([1180.0, 780.0])
        .with_min_inner_size([920.0, 620.0]);
    if let Some(icon) = load_app_icon() {
        viewport = viewport.with_icon(icon);
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    let result = eframe::run_native(
        "SpotiDrop",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, runtime, initial)))),
    );

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Erreur d'interface : {error}");
            ExitCode::FAILURE
        }
    }
}

/// Récupère la fenêtre principale de l'application.
///
/// Sans effet hors macOS (cf. `cfg`).
#[cfg(target_os = "macos")]
unsafe fn macos_main_window() -> Option<*mut objc2::runtime::AnyObject> {
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject};

    let app_class = AnyClass::get(c"NSApplication")?;
    let app: *mut AnyObject = msg_send![app_class, sharedApplication];
    if app.is_null() {
        return None;
    }
    let windows: *mut AnyObject = msg_send![app, windows];
    if windows.is_null() {
        return None;
    }
    let count: usize = msg_send![windows, count];
    if count == 0 {
        return None;
    }
    let window: *mut AnyObject = msg_send![windows, objectAtIndex: 0_usize];
    if window.is_null() {
        return None;
    }
    Some(window)
}

/// Ajuste la barre de titre macOS : écarte les « feux tricolores » du coin
/// supérieur gauche **et** aligne le titre sur eux.
///
/// Deux écueils symétriques : les boutons de contrôle collent au coin (≈ 9 pt à
/// gauche, ≈ 5 pt en haut), et le titre reste, lui, centré sur la barre. Si l'on
/// ne descend que les boutons, le titre paraît alors trop haut ; on applique donc
/// le **même** décalage aux deux.
///
/// La géométrie d'origine est mémorisée une seule fois (premier appel, fenêtre
/// déjà créée) ; on y ajoute ensuite toujours le même delta. Réappliquer des
/// positions **absolues** — et non relatives — rend l'opération idempotente : on
/// peut la rappeler à chaque image sans queue de dérive, y compris après une
/// remise en page d'AppKit (redimensionnement, plein écran…) qui réinitialise la
/// barre. Rien n'est modifié tant que l'écart reste sous un demi-point, ce qui
/// évite tout redessin inutile.
///
/// Sans effet hors macOS (cf. `cfg`).
#[cfg(target_os = "macos")]
fn sync_macos_titlebar() {
    use objc2::msg_send;
    use std::sync::OnceLock;

    /// Géométrie d'origine relevée une seule fois.
    struct Base {
        /// Origine de chaque bouton de contrôle (fermer, réduire, agrandir).
        buttons: [(f64, f64); 3],
        /// Ordonnée d'origine du titre, si le champ de texte a été trouvé.
        title_y: Option<f64>,
    }

    static BASE: OnceLock<Base> = OnceLock::new();

    // SAFETY: appels AppKit exécutés sur le fil principal (boucle d'événements
    // de winit) où la fenêtre existe déjà ; chaque pointeur est vérifié.
    unsafe {
        let Some(window) = macos_main_window() else {
            return;
        };
        let base = BASE.get_or_init(|| Base {
            buttons: button_origins(window),
            title_y: title_view(window).map(|view| {
                let frame: NSRect = msg_send![view, frame];
                frame.y
            }),
        });

        // Boutons de contrôle : légèrement écartés du coin supérieur gauche.
        for (index, (x, y)) in base.buttons.iter().copied().enumerate() {
            let Some(button) = window_button(window, index) else {
                continue;
            };
            move_view(
                button,
                NSPoint {
                    x: x + TRAFFIC_LIGHT_DX,
                    y: y + TRAFFIC_LIGHT_DY,
                },
            );
        }

        // Titre : même décalage vertical, pour rester centré sur les boutons.
        if let (Some(title_y), Some(view)) = (base.title_y, title_view(window)) {
            let frame: NSRect = msg_send![view, frame];
            move_view(
                view,
                NSPoint {
                    x: frame.x,
                    y: title_y + TRAFFIC_LIGHT_DY,
                },
            );
        }
    }
}

/// Bouton standard de la fenêtre (`0` fermer, `1` réduire, `2` agrandir).
#[cfg(target_os = "macos")]
unsafe fn window_button(
    window: *mut objc2::runtime::AnyObject,
    index: usize,
) -> Option<*mut objc2::runtime::AnyObject> {
    use objc2::msg_send;
    use objc2::runtime::AnyObject;

    let button: *mut AnyObject = msg_send![window, standardWindowButton: index];
    (!button.is_null()).then_some(button)
}

/// Origines d'origine des trois boutons de contrôle de la fenêtre.
#[cfg(target_os = "macos")]
unsafe fn button_origins(window: *mut objc2::runtime::AnyObject) -> [(f64, f64); 3] {
    use objc2::msg_send;

    let mut origins = [(0.0_f64, 0.0_f64); 3];
    for (index, origin) in origins.iter_mut().enumerate() {
        if let Some(button) = window_button(window, index) {
            let frame: NSRect = msg_send![button, frame];
            *origin = (frame.x, frame.y);
        }
    }
    origins
}

/// Applique `origin` à la vue, sauf si elle y est déjà (à un demi-point près).
#[cfg(target_os = "macos")]
unsafe fn move_view(view: *mut objc2::runtime::AnyObject, origin: NSPoint) {
    use objc2::msg_send;

    let frame: NSRect = msg_send![view, frame];
    if (frame.x - origin.x).abs() > 0.5 || (frame.y - origin.y).abs() > 0.5 {
        let _: () = msg_send![view, setFrameOrigin: origin];
    }
}

/// Retrouve le champ de texte affichant le titre dans la barre de titre native.
///
/// AppKit n'expose pas ce champ : on le cherche en parcourant la hiérarchie de
/// vues depuis le cadre de thème, en comparant la valeur des champs de texte au
/// titre de la fenêtre.
#[cfg(target_os = "macos")]
unsafe fn title_view(
    window: *mut objc2::runtime::AnyObject,
) -> Option<*mut objc2::runtime::AnyObject> {
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject};

    let content: *mut AnyObject = msg_send![window, contentView];
    if content.is_null() {
        return None;
    }
    let theme: *mut AnyObject = msg_send![content, superview];
    if theme.is_null() {
        return None;
    }
    let title: *mut AnyObject = msg_send![window, title];
    if title.is_null() {
        return None;
    }
    let field_class = AnyClass::get(c"NSTextField")? as *const AnyClass;
    find_title_view(theme, title, field_class, 0)
}

/// Parcours récursif de la hiérarchie à la recherche du champ du titre.
#[cfg(target_os = "macos")]
unsafe fn find_title_view(
    node: *mut objc2::runtime::AnyObject,
    title: *mut objc2::runtime::AnyObject,
    field_class: *const objc2::runtime::AnyClass,
    depth: u32,
) -> Option<*mut objc2::runtime::AnyObject> {
    use objc2::msg_send;
    use objc2::runtime::AnyObject;

    if node.is_null() || depth > 16 {
        return None;
    }
    let is_field: bool = msg_send![node, isKindOfClass: field_class];
    if is_field {
        let value: *mut AnyObject = msg_send![node, stringValue];
        if !value.is_null() {
            let equal: bool = msg_send![value, isEqualToString: title];
            if equal {
                return Some(node);
            }
        }
    }
    let subviews: *mut AnyObject = msg_send![node, subviews];
    if subviews.is_null() {
        return None;
    }
    let count: usize = msg_send![subviews, count];
    for index in 0..count {
        let child: *mut AnyObject = msg_send![subviews, objectAtIndex: index];
        if let Some(found) = find_title_view(child, title, field_class, depth + 1) {
            return Some(found);
        }
    }
    None
}

/// Fond et barre de titre natifs de la fenêtre macOS.
///
/// eframe/winit fournissent les décorations natives, mais la barre de titre
/// dessine sa propre teinte, qui se détache du fond `BASE` (#0a0a0a) de
/// l'application. On la rend donc transparente, on supprime son séparateur et on
/// fait **épouser toute la fenêtre à la vue** : la barre affiche alors exactement
/// les mêmes pixels que le reste de l'interface, sans aucune délimitation.
/// L'apparence est forcée en sombre pour garder titre et « feux tricolores »
/// lisibles. Le fond de fenêtre est réglé sur `BASE` par sécurité.
///
/// Sans effet sur Windows/Linux (cf. `cfg`).
#[cfg(target_os = "macos")]
fn configure_macos_window() {
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject};

    // BASE (#0a0a0a) exprimé en composantes sRGB normalisées.
    const BASE_SRGB: f64 = 0x0a as f64 / 255.0;
    // NSWindowStyleMaskFullSizeContentView : la vue couvre aussi la barre de titre.
    const FULL_SIZE_CONTENT_VIEW: usize = 1 << 15;
    // NSTitlebarSeparatorStyleNone : supprime le liseré sous la barre de titre.
    const SEPARATOR_NONE: isize = 1;

    // SAFETY: appels AppKit classiques, exécutés sur le fil principal (boucle
    // d'événements de winit) où la fenêtre existe déjà. Chaque résultat est
    // vérifié avant usage ; en cas d'absence on ne fait rien.
    unsafe {
        let Some(window) = macos_main_window() else {
            return;
        };

        // La vue épouse toute la fenêtre : la barre de titre transparente laisse
        // alors voir les pixels de l'interface, donc une teinte rigoureusement
        // identique au fond.
        let mask: usize = msg_send![window, styleMask];
        let _: () = msg_send![window, setStyleMask: mask | FULL_SIZE_CONTENT_VIEW];
        let _: () = msg_send![window, setTitlebarAppearsTransparent: true];
        let _: () = msg_send![window, setTitlebarSeparatorStyle: SEPARATOR_NONE];

        // Fond de fenêtre = couleur unique de l'application (visible si une zone
        // échappait au rendu, entre autres sous les « feux tricolores »).
        if let Some(color_class) = AnyClass::get(c"NSColor") {
            let color: *mut AnyObject = msg_send![
                color_class,
                colorWithSRGBRed: BASE_SRGB,
                green: BASE_SRGB,
                blue: BASE_SRGB,
                alpha: 1.0_f64
            ];
            if !color.is_null() {
                let _: () = msg_send![window, setBackgroundColor: color];
            }
        }

        // Apparence sombre : texte du titre et « feux tricolores » clairs, même
        // si le thème du système est clair.
        let (Some(appearance_class), Some(string_class)) = (
            AnyClass::get(c"NSAppearance"),
            AnyClass::get(c"NSString"),
        ) else {
            return;
        };
        let name: *mut AnyObject =
            msg_send![string_class, stringWithUTF8String: c"NSAppearanceNameDarkAqua".as_ptr()];
        if name.is_null() {
            return;
        }
        let appearance: *mut AnyObject = msg_send![appearance_class, appearanceNamed: name];
        if !appearance.is_null() {
            let _: () = msg_send![window, setAppearance: appearance];
        }

        // Les « feux tricolores » natifs collent au coin supérieur gauche et le
        // titre reste centré sur la barre : on écarte les uns et on aligne
        // l'autre. La géométrie est réappliquée à chaque image (voir `update`)
        // car AppKit la réinitialise lors des remises en page.
        sync_macos_titlebar();
    }
}

/// Décode l'icône embarquée en RGBA non prémultiplié `(largeur, hauteur, pixels)`.
fn icon_rgba() -> Option<(usize, usize, Vec<u8>)> {
    const PNG: &[u8] = include_bytes!("../assets/icon.png");
    let mut reader = png::Decoder::new(PNG).read_info().ok()?;
    let mut buffer = vec![0_u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buffer).ok()?;
    let data = &buffer[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => data.to_vec(),
        png::ColorType::Rgb => data
            .chunks_exact(3)
            .flat_map(|pixel| [pixel[0], pixel[1], pixel[2], 255])
            .collect(),
        png::ColorType::Grayscale => data
            .iter()
            .flat_map(|&grey| [grey, grey, grey, 255])
            .collect(),
        _ => return None,
    };
    Some((info.width as usize, info.height as usize, rgba))
}

/// Icône de barre des tâches / en-tête de fenêtre.
fn load_app_icon() -> Option<egui::IconData> {
    let (width, height, rgba) = icon_rgba()?;
    Some(egui::IconData {
        rgba,
        width: width as u32,
        height: height as u32,
    })
}

/// Ajoute une police système contenant les symboles de l'interface (`✔ ▶ ↻`)
/// absents de la police par défaut d'egui — sans elle, ces glyphes s'affichent
/// en carré.
///
/// Aucune police n'est embarquée dans le binaire : celle fournie par le système
/// est lue au démarrage et n'est utilisée qu'en **dernier recours** (repli), donc
/// jamais pour les caractères déjà couverts. En l'absence de police compatible,
/// on ne fait rien (dégradation silencieuse).
///
/// Une seconde police système fournit les glyphes de fenêtre réduire / agrandir
/// / fermer, de sorte que les boutons de la barre de titre soient ceux de la
/// plateforme (voir [`paint_window_glyph`]).
fn install_symbol_font(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();

    // 1. Symboles généraux de l'interface (`✔ ▶ ↻`…), ajoutés **en repli** pour
    //    les caractères que la police d'egui ne couvre pas.
    const SYMBOL_CANDIDATES: &[&str] = &[
        "C:/Windows/Fonts/seguisym.ttf",
        "C:/Windows/Fonts/SEGUISYM.TTF",
    ];
    if let Some(data) = SYMBOL_CANDIDATES.iter().find_map(|path| std::fs::read(path).ok()) {
        fonts
            .font_data
            .insert("p2m-symbols".to_owned(), egui::FontData::from_owned(data));
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts
                .families
                .entry(family)
                .or_default()
                .push("p2m-symbols".to_owned());
        }
    }

    // 2. Glyphes réduire / agrandir / fermer, tels que les dessine le système
    //    (Segoe Fluent Icons sur Windows 11, Segoe MDL2 Assets sur Windows 10).
    //    Ils sont enregistrés sous une famille dédiée, employée uniquement par
    //    les boutons de la barre de titre : le reste du texte n'est pas touché.
    const ICON_CANDIDATES: &[&str] = &[
        "C:/Windows/Fonts/segoeicons.ttf",
        "C:/Windows/Fonts/SegoeIcons.ttf",
        "C:/Windows/Fonts/segmdl2.ttf",
        "C:/Windows/Fonts/SEGMDL2.TTF",
    ];
    if let Some(data) = ICON_CANDIDATES.iter().find_map(|path| std::fs::read(path).ok()) {
        fonts
            .font_data
            .insert(WINDOW_ICON_FAMILY.to_owned(), egui::FontData::from_owned(data));
        fonts.families.insert(
            egui::FontFamily::Name(WINDOW_ICON_FAMILY.into()),
            vec![WINDOW_ICON_FAMILY.to_owned()],
        );
        WINDOW_ICONS_READY.store(true, Ordering::Relaxed);
    }

    ctx.set_fonts(fonts);
}

/// Applique la palette sombre de la maquette au style egui.
fn configure_style(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();

    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BASE;
    visuals.window_fill = BASE;
    visuals.extreme_bg_color = HIGHLIGHT;
    visuals.faint_bg_color = ELEVATED;
    visuals.override_text_color = Some(WHITE);
    visuals.hyperlink_color = GREEN_TEXT;
    visuals.selection.bg_fill = GREEN.gamma_multiply(0.35);
    visuals.selection.stroke = Stroke::new(1.0_f32, GREEN);
    // Aucune bordure nulle part : ni contour de fenêtre, ni trait de séparation
    // des panneaux (egui dessine ce dernier avec `noninteractive.bg_stroke`).
    visuals.window_stroke = Stroke::NONE;
    visuals.widgets.noninteractive.bg_stroke = Stroke::NONE;
    visuals.widgets.inactive.weak_bg_fill = HIGHLIGHT;
    visuals.widgets.inactive.bg_stroke = Stroke::NONE;
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(0x30, 0x30, 0x30);
    visuals.widgets.active.weak_bg_fill = Color32::from_rgb(0x38, 0x38, 0x38);
    for widget in [
        &mut visuals.widgets.noninteractive,
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        widget.rounding = Rounding::same(8.0);
        widget.fg_stroke = Stroke::new(1.0_f32, WHITE);
    }
    style.visuals = visuals;

    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    // Barres de défilement « flottantes » : elles ne réservent aucun espace de
    // mise en page. Indispensable ici, sinon la bande réservée par la barre du
    // panneau latéral s'ajoute à l'écart [`SECTION_GAP`] entre les colonnes et
    // le rend bien plus large que l'écart vertical.
    style.spacing.scroll = egui::style::ScrollStyle::floating();
    style.spacing.button_padding = egui::vec2(12.0, 6.0);
    style.text_styles = [
        (egui::TextStyle::Heading, egui::FontId::new(21.0, egui::FontFamily::Proportional)),
        (egui::TextStyle::Body, egui::FontId::new(14.0, egui::FontFamily::Proportional)),
        (egui::TextStyle::Button, egui::FontId::new(14.0, egui::FontFamily::Proportional)),
        (egui::TextStyle::Small, egui::FontId::new(11.0, egui::FontFamily::Proportional)),
        (egui::TextStyle::Monospace, egui::FontId::new(12.0, egui::FontFamily::Monospace)),
    ]
    .into();

    ctx.set_style(style);
}

// ---------------------------------------------------------------------------
// Aides de dessin
// ---------------------------------------------------------------------------

/// Cadre commun à **toutes** les sections : coins arrondis et **sans bordure**.
/// La séparation d'avec le fond se fait uniquement par la nuance de noir (les
/// sections sont légèrement plus claires que le fond).
fn section_frame() -> egui::Frame {
    egui::Frame::none()
        .fill(ELEVATED)
        .rounding(Rounding::same(12.0))
        .inner_margin(egui::Margin::same(16.0))
}

/// Section arrondie de la barre latérale.
fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    section_frame().show(ui, add).inner
}

/// Fixe l'écart vertical d'un conteneur de sections à [`SECTION_GAP`].
///
/// On passe par `item_spacing` (l'espacement qu'egui insère lui-même entre deux
/// widgets) plutôt que par des marges ajoutées à la main : egui garantit alors
/// un écart **strictement identique** entre toutes les sections qui se suivent,
/// quelle que soit leur nature (cadre, rangée de boutons, bannière…).
fn uniform_section_spacing(ui: &mut egui::Ui) {
    ui.spacing_mut().item_spacing.y = SECTION_GAP;
}

/// Famille de police interne réservée aux glyphes de fenêtre natifs (voir
/// [`install_symbol_font`]). Elle n'est employée que par les boutons réduire /
/// agrandir / fermer.
const WINDOW_ICON_FAMILY: &str = "spotidrop-window-icons";

/// Vrai lorsque les glyphes de fenêtre du système ont pu être chargés au
/// démarrage : les boutons sont alors rendus avec la police native, sinon avec
/// un tracé vectoriel de repli.
static WINDOW_ICONS_READY: AtomicBool = AtomicBool::new(false);

/// Codes des glyphes de fenêtre de la police d'icônes Windows, identiques à
/// ceux de la barre de titre du système.
const GLYPH_MINIMIZE: &str = "\u{E921}";
const GLYPH_MAXIMIZE: &str = "\u{E922}";
const GLYPH_RESTORE: &str = "\u{E923}";
const GLYPH_CLOSE: &str = "\u{E8BB}";

/// Action d'un bouton de la barre de titre personnalisée.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowAction {
    Minimize,
    Maximize,
    Close,
}

/// Bascule entre fenêtre agrandie et taille normale.
fn toggle_maximized(ctx: &egui::Context) {
    let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
}

/// Dessine le glyphe d'un bouton système (réduire, agrandir, fermer).
///
/// Le tracé est celui de la police d'icônes de la plateforme lorsqu'elle a pu
/// être chargée : les boutons sont alors **identiques à ceux du système**. À
/// défaut (autres systèmes, police absente), un tracé vectoriel équivalent est
/// employé pour que le bouton reste lisible.
fn paint_window_glyph(
    painter: &egui::Painter,
    rect: egui::Rect,
    action: WindowAction,
    color: Color32,
    maximized: bool,
) {
    if WINDOW_ICONS_READY.load(Ordering::Relaxed) {
        let glyph = match action {
            WindowAction::Minimize => GLYPH_MINIMIZE,
            WindowAction::Maximize if maximized => GLYPH_RESTORE,
            WindowAction::Maximize => GLYPH_MAXIMIZE,
            WindowAction::Close => GLYPH_CLOSE,
        };
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            glyph,
            egui::FontId::new(10.0, egui::FontFamily::Name(WINDOW_ICON_FAMILY.into())),
            color,
        );
        return;
    }

    let center = rect.center();
    let half = 5.0;
    let stroke = Stroke::new(1.1_f32, color);
    match action {
        WindowAction::Minimize => {
            painter.line_segment(
                [
                    egui::pos2(center.x - half, center.y + 3.0),
                    egui::pos2(center.x + half, center.y + 3.0),
                ],
                stroke,
            );
        }
        WindowAction::Maximize => {
            let square = egui::Rect::from_center_size(center, egui::vec2(9.0, 9.0));
            painter.rect_stroke(square, 0.0, stroke);
        }
        WindowAction::Close => {
            painter.line_segment(
                [
                    egui::pos2(center.x - half, center.y - half),
                    egui::pos2(center.x + half, center.y + half),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(center.x - half, center.y + half),
                    egui::pos2(center.x + half, center.y - half),
                ],
                stroke,
            );
        }
    }
}

/// Zones invisibles le long des bords de la fenêtre : elles rétablissent le
/// redimensionnement natif, perdu lorsque les décorations sont désactivées.
fn resize_handles(ctx: &egui::Context) {
    // Fenêtre agrandie : aucun bord à étirer.
    if ctx.input(|i| i.viewport().maximized.unwrap_or(false)) {
        return;
    }

    let screen = ctx.screen_rect();
    let t = 5.0;
    let zones: [(egui::Rect, egui::ResizeDirection, egui::CursorIcon); 8] = [
        (
            egui::Rect::from_min_max(
                egui::pos2(screen.left() + t, screen.top()),
                egui::pos2(screen.right() - t, screen.top() + t),
            ),
            egui::ResizeDirection::North,
            egui::CursorIcon::ResizeNorth,
        ),
        (
            egui::Rect::from_min_max(
                egui::pos2(screen.left() + t, screen.bottom() - t),
                egui::pos2(screen.right() - t, screen.bottom()),
            ),
            egui::ResizeDirection::South,
            egui::CursorIcon::ResizeSouth,
        ),
        (
            egui::Rect::from_min_max(
                egui::pos2(screen.left(), screen.top() + t),
                egui::pos2(screen.left() + t, screen.bottom() - t),
            ),
            egui::ResizeDirection::West,
            egui::CursorIcon::ResizeWest,
        ),
        (
            egui::Rect::from_min_max(
                egui::pos2(screen.right() - t, screen.top() + t),
                egui::pos2(screen.right(), screen.bottom() - t),
            ),
            egui::ResizeDirection::East,
            egui::CursorIcon::ResizeEast,
        ),
        (
            egui::Rect::from_min_max(screen.min, egui::pos2(screen.left() + t, screen.top() + t)),
            egui::ResizeDirection::NorthWest,
            egui::CursorIcon::ResizeNorthWest,
        ),
        (
            egui::Rect::from_min_max(
                egui::pos2(screen.right() - t, screen.top()),
                egui::pos2(screen.right(), screen.top() + t),
            ),
            egui::ResizeDirection::NorthEast,
            egui::CursorIcon::ResizeNorthEast,
        ),
        (
            egui::Rect::from_min_max(
                egui::pos2(screen.left(), screen.bottom() - t),
                egui::pos2(screen.left() + t, screen.bottom()),
            ),
            egui::ResizeDirection::SouthWest,
            egui::CursorIcon::ResizeSouthWest,
        ),
        (
            egui::Rect::from_min_max(
                egui::pos2(screen.right() - t, screen.bottom() - t),
                screen.max,
            ),
            egui::ResizeDirection::SouthEast,
            egui::CursorIcon::ResizeSouthEast,
        ),
    ];

    for (index, (rect, direction, cursor)) in zones.into_iter().enumerate() {
        egui::Area::new(egui::Id::new(("resize_zone", index)))
            .fixed_pos(rect.min)
            .movable(false)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                let (_, response) = ui.allocate_exact_size(rect.size(), egui::Sense::drag());
                if response.hovered() || response.dragged() {
                    ui.ctx().set_cursor_icon(cursor);
                }
                if response.drag_started() {
                    ui.ctx()
                        .send_viewport_cmd(egui::ViewportCommand::BeginResize(direction));
                }
            });
    }
}

/// Jeu de couleurs d'un bouton.
#[derive(Clone, Copy)]
struct ButtonStyle {
    base: Color32,
    hover: Color32,
    text: Color32,
}

const PRIMARY_BUTTON: ButtonStyle = ButtonStyle {
    base: GREEN,
    hover: GREEN_HOVER,
    text: BLACK,
};
const LIGHT_BUTTON: ButtonStyle = ButtonStyle {
    base: WHITE,
    hover: Color32::from_rgb(0xf2, 0xf2, 0xf2),
    text: BLACK,
};
const GHOST_BUTTON: ButtonStyle = ButtonStyle {
    base: HIGHLIGHT,
    hover: Color32::from_rgb(0x2f, 0x2f, 0x2f),
    text: WHITE,
};
/// Style du bouton d'arrêt (teinte d'alerte, calculée à l'exécution).
fn danger_button() -> ButtonStyle {
    ButtonStyle {
        base: RED.gamma_multiply(0.25),
        hover: RED.gamma_multiply(0.4),
        text: RED,
    }
}

/// Bouton en pastille respectant la palette de la maquette.
fn styled_button(
    ui: &mut egui::Ui,
    label: &str,
    style: ButtonStyle,
    enabled: bool,
) -> egui::Response {
    let mut scoped = (**ui.style()).clone();
    let widgets = &mut scoped.visuals.widgets;
    widgets.inactive.weak_bg_fill = style.base;
    widgets.inactive.bg_stroke = Stroke::NONE;
    widgets.inactive.fg_stroke = Stroke::new(1.0_f32, style.text);
    widgets.hovered.weak_bg_fill = style.hover;
    widgets.hovered.bg_stroke = Stroke::NONE;
    widgets.hovered.fg_stroke = Stroke::new(1.0_f32, style.text);
    widgets.active.weak_bg_fill = style.hover;
    widgets.active.bg_stroke = Stroke::NONE;
    widgets.active.fg_stroke = Stroke::new(1.0_f32, style.text);
    widgets.noninteractive.weak_bg_fill = style.base.gamma_multiply(0.35);
    widgets.noninteractive.bg_stroke = Stroke::NONE;
    widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, MUTED);
    scoped.spacing.button_padding = egui::vec2(14.0, 7.0);

    let text = RichText::new(label).color(style.text).size(13.0).strong();
    ui.scope(|ui| {
        ui.set_style(scoped);
        ui.add_enabled(
            enabled,
            egui::Button::new(text).rounding(Rounding::same(20.0)),
        )
    })
    .inner
}

/// Pastille de texte colorée.
fn badge(ui: &mut egui::Ui, text: &str, color: Color32) {
    egui::Frame::none()
        .fill(color.gamma_multiply(0.16))
        .rounding(Rounding::same(10.0))
        .inner_margin(egui::Margin::symmetric(9.0, 3.0))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.0).strong().color(color));
        });
}

/// En-tête de colonne du tableau.
fn header_label(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(10.0).color(MUTED));
}

/// Dernière colonne du tableau : elle absorbe toute la largeur encore libre.
///
/// Sans elle, la grille s'arrête à la fin de la colonne « FICHIER » et le
/// tableau (zébrage compris) n'atteint pas le bord droit de la section. Comme
/// egui donne à la dernière colonne la largeur restante avant le bord, cette
/// cellule vide étire toujours la ligne jusqu'au bord, miniatures chargées ou
/// non, et se réduit à zéro si le contenu occupe déjà toute la place.
fn elastic_column(ui: &mut egui::Ui) {
    let remaining = ui.available_width().max(0.0);
    let _ = ui.allocate_space(egui::vec2(remaining, 0.0));
}

/// Cellule de statut : animation pendant le travail, pastille sinon.
fn status_cell(ui: &mut egui::Ui, stage: TrackStage) {
    ui.horizontal(|ui| {
        if stage.is_active() {
            ui.add(egui::Spinner::new().size(12.0).color(stage.color()));
        }
        badge(ui, stage.label(), stage.color());
    });
}

/// Miniature **cliquable** de la vidéo source d'une piste.
///
/// Un clic ouvre le lien YouTube correspondant. L'espace (64×36) est **toujours**
/// réservé, même sans miniature : la colonne garde donc une largeur fixe et son
/// apparition ne décale aucune colonne voisine. Renvoie une demande de
/// chargement tant que l'image n'est pas en cache.
fn thumbnail_cell(
    ui: &mut egui::Ui,
    row: &TrackRow,
    thumbnails: &HashMap<String, egui::TextureHandle>,
) -> Option<ThumbnailRequest> {
    let size = egui::vec2(64.0, 36.0);
    // Sans lien exploitable, on réserve tout de même la place de la colonne.
    let Some(url) = row.source_url.as_deref() else {
        ui.allocate_exact_size(size, egui::Sense::hover());
        return None;
    };
    let Some(id) = youtube_video_id(url) else {
        ui.allocate_exact_size(size, egui::Sense::hover());
        return None;
    };
    match thumbnails.get(&id) {
        Some(texture) => {
            let response = ui
                .add(
                    egui::Image::new(egui::load::SizedTexture::new(texture.id(), size))
                        .sense(egui::Sense::click()),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("Ouvrir la vidéo source");
            if response.clicked() {
                ui.ctx().open_url(egui::OpenUrl::new_tab(url.to_owned()));
            }
            None
        }
        None => {
            // Réserve la place de la miniature, cliquable dès maintenant, et
            // demande son chargement en tâche de fond.
            let (_rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
            let response = response
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("Ouvrir la vidéo source");
            if response.clicked() {
                ui.ctx().open_url(egui::OpenUrl::new_tab(url.to_owned()));
            }
            let thumbnail = thumbnail_url(&id);
            Some(ThumbnailRequest {
                id,
                url: thumbnail,
            })
        }
    }
}

/// Extrait l'identifiant de vidéo YouTube d'un lien (`…watch?v=ID`).
fn youtube_video_id(url: &str) -> Option<String> {
    let start = url.find("v=")? + 2;
    let rest = &url[start..];
    let end = rest.find(['&', '#']).unwrap_or(rest.len());
    let id = &rest[..end];
    (!id.is_empty()).then(|| id.to_string())
}

/// URL de la miniature d'une vidéo YouTube.
fn thumbnail_url(video_id: &str) -> String {
    format!("https://i.ytimg.com/vi/{video_id}/mqdefault.jpg")
}

/// Cellule d'actions d'une piste : écouter, valider, re-télécharger.
///
/// Les actions sont poussées dans `actions` (appliquées après le rendu) car
/// l'itération du tableau emprunte déjà la liste des lignes.
fn row_actions(
    ui: &mut egui::Ui,
    row: &TrackRow,
    index: usize,
    running: bool,
    actions: &mut Vec<RowAction>,
) {
    ui.horizontal(|ui| {
        if row.busy {
            ui.add(egui::Spinner::new().size(12.0).color(SKY));
            ui.label(RichText::new("Remplacement…").size(11.0).color(SKY));
            return;
        }
        if row.has_file() {
            if styled_button(ui, "▶ Écouter", GHOST_BUTTON, true).clicked() {
                if let Some(path) = &row.output_path {
                    actions.push(RowAction::Open(path.clone()));
                }
            }
            if styled_button(ui, "↻ Remplacer", GHOST_BUTTON, !running).clicked() {
                actions.push(RowAction::Redownload(index));
            }
        } else if row.stage == TrackStage::Failed {
            if styled_button(ui, "↻ Réessayer", GHOST_BUTTON, !running).clicked() {
                actions.push(RowAction::Redownload(index));
            }
        } else {
            ui.label(RichText::new("—").size(11.0).color(MUTED));
        }
    });
}

/// Vignette d'album dégradée avec une note de musique.
///
/// La note est dessinée au trait plutôt que rendue par une police : cela évite
/// tout glyphe manquant (carré) selon les polices disponibles.
fn album_tile(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(56.0, 56.0), egui::Sense::hover());
    let painter = ui.painter().clone();
    painter.rect_filled(rect, Rounding::same(8.0), GREEN.gamma_multiply(0.20));
    let center = rect.center();
    let head = egui::pos2(center.x - 4.0, center.y + 7.0);
    painter.circle_filled(head, 4.5, GREEN_TEXT);
    let stroke = Stroke::new(2.2_f32, GREEN_TEXT);
    painter.line_segment(
        [
            egui::pos2(head.x + 4.5, head.y),
            egui::pos2(head.x + 4.5, center.y - 10.0),
        ],
        stroke,
    );
    painter.line_segment(
        [
            egui::pos2(head.x + 4.5, center.y - 10.0),
            egui::pos2(head.x + 12.0, center.y - 4.0),
        ],
        stroke,
    );
}

/// Icône de dépôt de fichier (flèche vers le bas + ondes).
fn upload_icon(ui: &mut egui::Ui, hovered: bool) {
    let color = if hovered { GREEN_HOVER } else { GREEN };
    let (rect, _) = ui.allocate_exact_size(egui::vec2(46.0, 46.0), egui::Sense::hover());
    let painter = ui.painter().clone();
    let center = rect.center();
    let stroke = Stroke::new(2.5_f32, color);
    painter.line_segment(
        [
            egui::pos2(center.x, center.y - 18.0),
            egui::pos2(center.x, center.y + 2.0),
        ],
        stroke,
    );
    painter.line_segment(
        [
            egui::pos2(center.x, center.y + 2.0),
            egui::pos2(center.x - 8.0, center.y - 6.0),
        ],
        stroke,
    );
    painter.line_segment(
        [
            egui::pos2(center.x, center.y + 2.0),
            egui::pos2(center.x + 8.0, center.y - 6.0),
        ],
        stroke,
    );
    for (radius, width) in [(16.0_f32, 1.5_f32), (11.0_f32, 1.5_f32)] {
        painter.add(egui::Shape::line(
            (0..=24)
                .map(|step| {
                    let t = step as f32 / 24.0;
                    let angle = std::f32::consts::PI * (0.25 + 0.5 * t);
                    egui::pos2(
                        center.x - radius * angle.cos(),
                        center.y + 8.0 + radius * angle.sin() * 0.55,
                    )
                })
                .collect(),
            Stroke::new(width, color.gamma_multiply(0.7)),
        ));
    }
}

// ---------------------------------------------------------------------------
// Utilitaires
// ---------------------------------------------------------------------------

fn is_csv(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("csv"))
}

fn format_duration(ms: Option<u64>) -> String {
    match ms {
        Some(ms) => {
            let seconds = ms / 1000;
            format!("{}:{:02}", seconds / 60, seconds % 60)
        }
        None => "—".to_string(),
    }
}

fn format_total_duration(ms: u64) -> String {
    let minutes = ms / 60_000;
    if minutes >= 60 {
        format!("{} h {:02}", minutes / 60, minutes % 60)
    } else {
        format!("{minutes} min")
    }
}

fn open_url(url: &str) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

fn open_in_file_manager(path: &str) {
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("explorer").arg(path).spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(path).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(path).spawn();
}

/// Ouvre un fichier avec l'application système par défaut (lecture audio).
fn open_path(path: &str) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", path])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(path).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(path).spawn();
}

/// Dossier de sortie par défaut : le Bureau de l'utilisateur.
///
/// La playlist y est ensuite placée dans un sous-dossier portant son nom.
fn default_output_dir() -> PathBuf {
    UserDirs::new()
        .and_then(|dirs| dirs.desktop_dir().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("out"))
}

/// Playlist de démonstration (mêmes pistes que la maquette HTML).
fn demo_playlist() -> Playlist {
    let entries: [(&str, &str, &str, u64); 8] = [
        ("Midnight City", "M83", "Hurry Up, We're Dreaming", 4 * 60 + 3),
        ("Nightcall", "Kavinsky", "OutRun", 4 * 60 + 18),
        (
            "Instant Crush (feat. Julian Casablancas)",
            "Daft Punk",
            "Random Access Memories",
            5 * 60 + 37,
        ),
        ("Resonance", "HOME", "Odyssey", 3 * 60 + 32),
        (
            "The Less I Know The Better",
            "Tame Impala",
            "Currents",
            3 * 60 + 36,
        ),
        ("Sunset", "The Midnight", "Endless Summer", 4 * 60 + 22),
        ("Intro", "The xx", "xx", 2 * 60 + 8),
        ("Veridis Quo", "Daft Punk", "Discovery", 5 * 60 + 45),
    ];

    let tracks = entries
        .iter()
        .enumerate()
        .map(|(index, (title, artist, album, seconds))| {
            playlist_to_mp3::models::Track {
                position: index as u32 + 1,
                title: (*title).to_string(),
                artists: vec![(*artist).to_string()],
                album: Some((*album).to_string()),
                duration_ms: Some(seconds * 1000),
                ..Default::default()
            }
        })
        .collect::<Vec<_>>();

    Playlist {
        id: "demo".to_string(),
        name: "Night Drive • Sélection 2026".to_string(),
        declared_track_count: Some(tracks.len() as u32),
        tracks,
        ..Default::default()
    }
}
