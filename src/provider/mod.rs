//! Résolution de la source audio, interchangeable.
//!
//! Le pipeline ne connaît que le trait [`AudioSourceProvider`] : il ignore
//! totalement d'où vient le fichier. Chaque implémentation est responsable de
//! proposer des candidats *scorables* (titre, artistes, durée) puis de fournir
//! le fichier demandé vers une destination locale.
//!
//! **Important** : aucune implémentation ne doit contourner un système de
//! protection (DRM) ou extraire un flux protégé. Les providers fournis
//! s'appuient sur un index local ou sur un outil externe configuré par
//! l'utilisateur, et se contentent de *résoudre* et *copier* un fichier.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;

use crate::config::{OutputFormat, ProviderConfig};
use crate::error::Result;
use crate::matcher;
use crate::models::{AudioCandidate, Track};

pub mod external_cli;
pub mod local_index;
pub mod yt_dlp;

pub use external_cli::ExternalCliProvider;
pub use local_index::LocalIndexProvider;
pub use yt_dlp::YtDlpProvider;

/// Source audio potentiellement capable de fournir une piste.
#[async_trait]
pub trait AudioSourceProvider: Send + Sync {
    /// Identifiant court du provider (rapport, journalisation).
    fn name(&self) -> &'static str;

    /// Indique si le provider est opérationnel (dossier présent, binaire là…).
    async fn is_available(&self) -> bool {
        true
    }

    /// Propose zéro ou plusieurs candidats, sans seuil : le tri est fait par
    /// [`ProviderRegistry::resolve_best`] via [`crate::matcher`].
    async fn resolve(&self, track: &Track) -> Result<Vec<AudioCandidate>>;

    /// Matérialise `candidate` dans `destination` (chemin complet).
    async fn fetch(&self, candidate: &AudioCandidate, destination: &Path) -> Result<()>;
}

/// Ensemble ordonné de providers ; l'ordre définit la priorité à score égal.
#[derive(Default)]
pub struct ProviderRegistry {
    providers: Vec<Arc<dyn AudioSourceProvider>>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self {
            providers: Vec::new(),
        }
    }

    pub fn register(mut self, provider: Arc<dyn AudioSourceProvider>) -> Self {
        self.providers.push(provider);
        self
    }

    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    pub fn len(&self) -> usize {
        self.providers.len()
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.providers.iter().map(|p| p.name()).collect()
    }

    /// Interroge tous les providers et renvoie le meilleur candidat scoré.
    ///
    /// Une erreur d'un provider n'interrompt pas les autres : seul le résultat
    /// agrégé compte. Une annulation, elle, est propagée immédiatement.
    pub async fn resolve_best(&self, target: &Track) -> Result<Option<AudioCandidate>> {
        Ok(self.resolve_ranked(target).await?.into_iter().next())
    }

    /// Interroge tous les providers et renvoie **tous** les candidats scorés,
    /// triés par score décroissant.
    ///
    /// Ce classement permet au pipeline d'essayer la source suivante lorsqu'une
    /// candidat s'avère inexploitable (ex. MP3 sous le débit minimal exigé),
    /// sans relancer de recherche.
    pub async fn resolve_ranked(&self, target: &Track) -> Result<Vec<AudioCandidate>> {
        let mut ranked: Vec<AudioCandidate> = Vec::new();

        for provider in &self.providers {
            if !provider.is_available().await {
                tracing::debug!(provider = provider.name(), "provider unavailable, skipped");
                continue;
            }
            match provider.resolve(target).await {
                Ok(candidates) => {
                    for mut candidate in candidates {
                        candidate.score = matcher::score(target, &candidate);
                        ranked.push(candidate);
                    }
                }
                Err(error) if error.is_cancelled() => return Err(error),
                Err(error) => {
                    tracing::warn!(
                        provider = provider.name(),
                        position = target.position,
                        error = %error,
                        "provider resolution failed"
                    );
                }
            }
        }

        // Tri stable : à score égal, l'ordre d'enregistrement des providers prime.
        ranked.sort_by(|a, b| b.score.total_cmp(&a.score));
        Ok(ranked)
    }

    /// Retrouve un provider par son nom, pour l'étape de récupération.
    pub fn provider(&self, name: &str) -> Option<Arc<dyn AudioSourceProvider>> {
        self.providers
            .iter()
            .find(|provider| provider.name() == name)
            .cloned()
    }
}

// --- Résolution des outils externes ----------------------------------------

/// Dossiers conventionnels ajoutés à la recherche de binaires.
///
/// Une application graphique lancée par le Finder (macOS) ou un raccourci de
/// bureau (Linux, Windows) hérite d'un `PATH` minimal, très différent de celui
/// d'un shell : les outils installés par Homebrew, pipx, Winget ou dans
/// `~/.local/bin` deviennent alors introuvables. On complète donc la recherche
/// par ces emplacements, sans configuration propre à une machine.
pub fn fallback_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();

    // Un outil livré à côté de l'exécutable est trouvé même sans installation.
    if let Ok(executable) = std::env::current_exe() {
        if let Some(parent) = executable.parent() {
            dirs.push(parent.to_path_buf());
        }
    }

    if let Some(home) = user_home() {
        dirs.push(home.join(".local").join("bin"));
        dirs.push(home.join("bin"));
    }

    #[cfg(target_os = "macos")]
    dirs.extend([
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/opt/homebrew/sbin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/opt/local/bin"),
    ]);

    #[cfg(target_os = "linux")]
    dirs.extend([
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/snap/bin"),
        PathBuf::from("/var/lib/flatpak/exports/bin"),
    ]);

    #[cfg(windows)]
    {
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            dirs.push(
                PathBuf::from(local_app_data)
                    .join("Microsoft")
                    .join("WinGet")
                    .join("Links"),
            );
        }
        if let Some(home) = user_home() {
            dirs.push(home.join("scoop").join("shims"));
        }
    }

    dirs
}

/// Dossier personnel de l'utilisateur, toutes plateformes confondues.
fn user_home() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf())
}

/// Dossiers parcourus : `PATH` courant puis emplacements conventionnels.
fn search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> =
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect();
    for dir in fallback_dirs() {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// `PATH` transmis aux processus enfants.
///
/// `yt-dlp` s'en sert pour retrouver `ffmpeg` et son runtime JavaScript : sans
/// ce complément, une application lancée hors shell échouerait alors que les
/// outils sont bien installés sur la machine.
pub fn augmented_path() -> Option<OsString> {
    std::env::join_paths(search_dirs()).ok()
}

/// Résout un nom de programme en chemin utilisable directement.
///
/// Un nom absolu ou relatif (contenant un séparateur) est pris tel quel ;
/// sinon on parcourt le `PATH` complété. `None` signifie « introuvable » : à
/// l'appelant de décider si c'est bloquant, et de conserver le nom d'origine
/// pour laisser le système tenter sa propre résolution.
pub fn resolve_program(program: &str) -> Option<PathBuf> {
    let candidate = Path::new(program);
    if candidate.is_absolute() || candidate.components().count() > 1 {
        return candidate.is_file().then(|| candidate.to_path_buf());
    }

    // Sur Windows, un même outil peut être un `.exe`, un script `.cmd` ou `.bat`.
    let extensions: &[&str] = if cfg!(windows) {
        &["", ".exe", ".cmd", ".bat"]
    } else {
        &[""]
    };

    for dir in search_dirs() {
        for extension in extensions {
            let path = dir.join(format!("{program}{extension}"));
            if path.is_file() {
                return Some(path);
            }
        }
    }
    None
}

/// Construit la liste des providers activés par [`ProviderConfig`].
///
/// Ordre de priorité : index local (fichiers déjà présents), puis yt-dlp, puis
/// l'outil externe générique. `yt_dlp` est enregistré uniquement si le binaire
/// répond ; son absence n'est pas une erreur (le provider est simplement
/// ignoré). Un dossier d'index local invalide, à l'inverse, est signalé.
pub async fn registry_from_config(
    config: &ProviderConfig,
    format: OutputFormat,
) -> Result<ProviderRegistry> {
    let mut registry = ProviderRegistry::new();

    if let Some(dir) = &config.local_index_dir {
        registry = registry.register(Arc::new(LocalIndexProvider::scan(dir.clone()).await?));
    }

    if let Some(binary) = &config.yt_dlp_binary {
        match YtDlpProvider::new(binary.clone(), format).await {
            Ok(provider) => registry = registry.register(Arc::new(provider)),
            Err(error) if matches!(error, crate::error::Error::ProviderUnavailable(_)) => {
                tracing::debug!(
                    binary = binary.as_str(),
                    "yt-dlp introuvable, provider ignoré"
                );
            }
            Err(error) => return Err(error),
        }
    }

    if let (Some(search), Some(fetch)) = (
        config.external_search_cmd.as_ref(),
        config.external_fetch_cmd.as_ref(),
    ) {
        registry = registry.register(Arc::new(ExternalCliProvider::new(
            search.clone(),
            fetch.clone(),
        )));
    }

    Ok(registry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;

    struct StubProvider {
        name: &'static str,
        candidates: Vec<AudioCandidate>,
        available: bool,
    }

    #[async_trait]
    impl AudioSourceProvider for StubProvider {
        fn name(&self) -> &'static str {
            self.name
        }

        async fn is_available(&self) -> bool {
            self.available
        }

        async fn resolve(&self, _track: &Track) -> Result<Vec<AudioCandidate>> {
            Ok(self.candidates.clone())
        }

        async fn fetch(&self, _candidate: &AudioCandidate, _destination: &Path) -> Result<()> {
            Err(Error::ProviderUnavailable(self.name.to_string()))
        }
    }

    fn track() -> Track {
        Track {
            position: 1,
            title: "Imagine".to_string(),
            artists: vec!["John Lennon".to_string()],
            duration_ms: Some(183_000),
            ..Default::default()
        }
    }

    fn candidate(title: &str, artist: &str, duration_ms: u64) -> AudioCandidate {
        AudioCandidate {
            provider: "stub".to_string(),
            locator: "loc".to_string(),
            title: Some(title.to_string()),
            artists: vec![artist.to_string()],
            duration_ms: Some(duration_ms),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn picks_the_best_scoring_candidate_across_providers() {
        let registry = ProviderRegistry::new()
            .register(Arc::new(StubProvider {
                name: "weak",
                candidates: vec![candidate("Imagine (Live)", "John Lennon", 300_000)],
                available: true,
            }))
            .register(Arc::new(StubProvider {
                name: "strong",
                candidates: vec![candidate("Imagine", "John Lennon", 183_500)],
                available: true,
            }));

        let best = registry.resolve_best(&track()).await.unwrap().unwrap();
        assert_eq!(best.provider, "stub");
        assert!(best.score > 0.9, "score = {}", best.score);
        assert_eq!(best.title.as_deref(), Some("Imagine"));
    }

    #[tokio::test]
    async fn unavailable_providers_are_ignored() {
        let registry = ProviderRegistry::new().register(Arc::new(StubProvider {
            name: "offline",
            candidates: vec![candidate("Imagine", "John Lennon", 183_000)],
            available: false,
        }));
        assert!(registry.resolve_best(&track()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn provider_lookup_by_name() {
        let registry = ProviderRegistry::new().register(Arc::new(StubProvider {
            name: "local",
            candidates: Vec::new(),
            available: true,
        }));
        assert!(registry.provider("local").is_some());
        assert!(registry.provider("absent").is_none());
        assert_eq!(registry.names(), vec!["local"]);
    }

    #[test]
    fn resolves_program_from_explicit_path() {
        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("p2m-outil-test");
        std::fs::write(&tool, b"#!/bin/sh\n").unwrap();

        assert_eq!(resolve_program(&tool.to_string_lossy()), Some(tool));
    }

    #[test]
    fn unknown_program_is_not_resolved() {
        assert!(resolve_program("p2m-outil-inexistant-xyz").is_none());
    }

    #[test]
    fn augmented_path_covers_conventional_dirs() {
        let path = augmented_path().expect("PATH constructible");
        let entries: Vec<PathBuf> = std::env::split_paths(&path).collect();

        // `~/.local/bin` reçoit les outils installés sans gestionnaire de
        // paquets : il doit être proposé même absent du `PATH` du lanceur.
        let local_bin = user_home().unwrap().join(".local").join("bin");
        assert!(entries.contains(&local_bin), "entrées = {entries:?}");

        // Le dossier de l'exécutable autorise une installation portable.
        let executable_dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        assert!(entries.contains(&executable_dir), "entrées = {entries:?}");
    }
}
