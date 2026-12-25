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

use std::path::Path;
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
}
