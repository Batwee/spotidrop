//! Provider « index local » : résout une piste dans une bibliothèque audio
//! déjà présente sur le disque (dossier indexé récursivement).
//!
//! Utile pour reconstruire une playlist à partir de sa propre collection ou
//! d'un disque externe monté. Le provider **copie** un fichier existant : il
//! n'accède à aucun service tiers.

use std::path::{Path, PathBuf};

use async_trait::async_trait;

use crate::error::{Error, Result};
use crate::matcher;
use crate::models::{AudioCandidate, Track};
use crate::provider::AudioSourceProvider;
use crate::tagger;

/// Extensions considérées comme audio.
pub const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "flac", "m4a", "mp4", "aac", "ogg", "oga", "opus", "wav", "aiff", "aif", "ape", "wv",
];

/// Profondeur maximale d'exploration (protège des arborescences profondes).
const MAX_DEPTH: usize = 8;

/// Score minimal pour qu'une entrée soit proposée comme candidat.
const MIN_CANDIDATE_SCORE: f32 = 0.45;

/// Nombre maximal de candidats renvoyés par piste.
const MAX_CANDIDATES: usize = 5;

/// Fichier indexé, avec ses métadonnées utiles au matching.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexEntry {
    pub path: PathBuf,
    pub title: String,
    pub artists: Vec<String>,
    pub album: Option<String>,
    pub duration_ms: Option<u64>,
    pub container: Option<String>,
}

/// Index en mémoire d'une bibliothèque locale.
#[derive(Debug)]
pub struct LocalIndexProvider {
    root: PathBuf,
    entries: Vec<IndexEntry>,
}

impl LocalIndexProvider {
    /// Indexe récursivement `root` (lecture des tags hors du runtime async).
    pub async fn scan(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        if !root.is_dir() {
            return Err(Error::ProviderUnavailable(format!(
                "local-index:{}",
                root.display()
            )));
        }
        let scan_root = root.clone();
        let entries = tokio::task::spawn_blocking(move || scan_directory(&scan_root))
            .await
            .map_err(|error| Error::Provider {
                provider: "local-index".to_string(),
                detail: error.to_string(),
            })?;

        tracing::debug!(root = %root.display(), files = entries.len(), "local index built");
        Ok(Self { root, entries })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn entries(&self) -> &[IndexEntry] {
        &self.entries
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[async_trait]
impl AudioSourceProvider for LocalIndexProvider {
    fn name(&self) -> &'static str {
        "local-index"
    }

    async fn is_available(&self) -> bool {
        !self.entries.is_empty()
    }

    async fn resolve(&self, track: &Track) -> Result<Vec<AudioCandidate>> {
        let mut candidates: Vec<AudioCandidate> = self
            .entries
            .iter()
            .filter_map(|entry| {
                let candidate = AudioCandidate {
                    provider: self.name().to_string(),
                    locator: entry.path.to_string_lossy().to_string(),
                    container: entry.container.clone(),
                    bitrate_kbps: None,
                    duration_ms: entry.duration_ms,
                    title: Some(entry.title.clone()),
                    artists: entry.artists.clone(),
                    album: entry.album.clone(),
                    score: 0.0,
                    official: false,
                };
                (matcher::score(track, &candidate) >= MIN_CANDIDATE_SCORE).then_some(candidate)
            })
            .collect();

        candidates.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        candidates.truncate(MAX_CANDIDATES);
        Ok(candidates)
    }

    async fn fetch(&self, candidate: &AudioCandidate, destination: &Path) -> Result<()> {
        let source = PathBuf::from(&candidate.locator);
        let destination = destination.to_path_buf();

        tokio::task::spawn_blocking(move || -> Result<()> {
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent).map_err(|error| Error::io(parent, error))?;
            }
            std::fs::copy(&source, &destination).map_err(|error| Error::io(&source, error))?;
            Ok(())
        })
        .await
        .map_err(|error| Error::Provider {
            provider: "local-index".to_string(),
            detail: error.to_string(),
        })?
    }
}

/// `true` si le chemin porte une extension audio connue.
pub fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .map(|ext| {
            let ext = ext.to_string_lossy().to_ascii_lowercase();
            AUDIO_EXTENSIONS.contains(&ext.as_str())
        })
        .unwrap_or(false)
}

fn scan_directory(root: &Path) -> Vec<IndexEntry> {
    let mut entries = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];

    while let Some((directory, depth)) = stack.pop() {
        if depth > MAX_DEPTH {
            continue;
        }
        let Ok(read_dir) = std::fs::read_dir(&directory) else {
            continue;
        };
        for item in read_dir.flatten() {
            let path = item.path();
            let Ok(file_type) = item.file_type() else {
                continue;
            };
            // Les liens symboliques sont ignorés : évite les boucles infinies.
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                stack.push((path, depth + 1));
                continue;
            }
            if !is_audio_file(&path) {
                continue;
            }
            if let Some(entry) = index_file(&path) {
                entries.push(entry);
            }
        }
    }
    entries
}

fn index_file(path: &Path) -> Option<IndexEntry> {
    let info = match tagger::read_tags(path) {
        Ok(info) => info,
        Err(error) => {
            tracing::debug!(path = %path.display(), error = %error, "unreadable audio file");
            return None;
        }
    };
    let title = info
        .title
        .filter(|title| !title.trim().is_empty())
        .or_else(|| {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().to_string())
        })?;
    if title.trim().is_empty() {
        return None;
    }
    Some(IndexEntry {
        path: path.to_path_buf(),
        title,
        artists: info.artists,
        album: info.album,
        duration_ms: info.duration_ms,
        container: info.container,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tagger::write_tags;

    /// MP3 minimal valide (trames MPEG-1 Layer III de silence).
    fn write_synthetic_mp3(path: &Path, frames: usize) {
        const FRAME_SIZE: usize = 417;
        let mut data = Vec::with_capacity(FRAME_SIZE * frames);
        for _ in 0..frames {
            data.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
            data.extend(std::iter::repeat(0u8).take(FRAME_SIZE - 4));
        }
        std::fs::write(path, data).expect("écriture du mp3 synthétique");
    }

    fn tagged_mp3(path: &Path, title: &str, artist: &str, duration_ms: u64) {
        write_synthetic_mp3(path, 8);
        let track = Track {
            position: 1,
            title: title.to_string(),
            artists: vec![artist.to_string()],
            album: Some("Album".to_string()),
            duration_ms: Some(duration_ms),
            ..Default::default()
        };
        write_tags(path, &track, None).expect("écriture des tags");
    }

    #[tokio::test]
    async fn scan_rejects_missing_directory() {
        let error = LocalIndexProvider::scan("chemin/inexistant/du/tout")
            .await
            .unwrap_err();
        assert!(matches!(error, Error::ProviderUnavailable(_)));
    }

    #[tokio::test]
    async fn resolve_and_fetch_from_local_library() {
        let library = tempfile::tempdir().unwrap();
        let nested = library.path().join("Artiste").join("Album");
        std::fs::create_dir_all(&nested).unwrap();
        tagged_mp3(&nested.join("imagine.mp3"), "Imagine", "John Lennon", 183_000);
        tagged_mp3(&nested.join("yellow.mp3"), "Yellow", "Coldplay", 300_000);
        std::fs::write(nested.join("notes.txt"), b"ignore").unwrap();

        let provider = LocalIndexProvider::scan(library.path()).await.unwrap();
        assert_eq!(provider.entries().len(), 2);
        assert!(provider.is_available().await);

        let track = Track {
            position: 1,
            title: "Imagine".to_string(),
            artists: vec!["John Lennon".to_string()],
            duration_ms: Some(183_000),
            ..Default::default()
        };
        let candidates = provider.resolve(&track).await.unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].container.as_deref(), Some("mp3"));
        assert!(candidates[0].locator.ends_with("imagine.mp3"));

        let destination = tempfile::tempdir().unwrap().path().join("out/imagine.mp3");
        provider
            .fetch(&candidates[0], &destination)
            .await
            .expect("copie du fichier");
        assert!(destination.exists());
    }

    #[tokio::test]
    async fn resolve_returns_nothing_for_unknown_track() {
        let library = tempfile::tempdir().unwrap();
        tagged_mp3(&library.path().join("yellow.mp3"), "Yellow", "Coldplay", 300_000);

        let provider = LocalIndexProvider::scan(library.path()).await.unwrap();
        let track = Track {
            position: 1,
            title: "Bohemian Rhapsody".to_string(),
            artists: vec!["Queen".to_string()],
            duration_ms: Some(355_000),
            ..Default::default()
        };
        assert!(provider.resolve(&track).await.unwrap().is_empty());
    }

    #[test]
    fn detects_audio_extensions_case_insensitively() {
        assert!(is_audio_file(Path::new("a/b.Track.MP3")));
        assert!(is_audio_file(Path::new("a/b.Track.flac")));
        assert!(!is_audio_file(Path::new("a/b.Track.txt")));
        assert!(!is_audio_file(Path::new("a/b/sansextension")));
    }
}
