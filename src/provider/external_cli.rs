//! Provider « outil externe » : délègue la recherche et la récupération à des
//! commandes configurées par l'utilisateur.
//!
//! Deux gabarits sont attendus (variables d'environnement `P2M_EXTERNAL_SEARCH_CMD`
//! et `P2M_EXTERNAL_FETCH_CMD`) :
//!
//! - **recherche** : doit imprimer une ligne par candidat, séparée par des
//!   tabulations : `titre<TAB>artiste<TAB>durée_en_secondes_ou_ms<TAB>locator`
//! - **récupération** : doit produire un fichier à l'emplacement `{out}` à
//!   partir du `{locator}`.
//!
//! Placeholders disponibles : `{title}`, `{artist}`, `{album}`, `{index}`,
//! `{query}`, `{isrc}`, plus `{locator}`, `{out}` et `{ext}` à la récupération.
//!
//! Les commandes sont exécutées par le shell du système (`cmd /C` sur Windows,
//! `sh -c` ailleurs) : l'utilisateur est responsable de ce qu'il configure.
//! Ce provider ne fait que piloter un outil tiers de son choix ; à lui de
//! respecter la légalité des sources qu'il interroge.

use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use tokio::process::Command;

use crate::error::{Error, Result};
use crate::models::{AudioCandidate, Track};
use crate::provider::AudioSourceProvider;

/// Délai maximal accordé à la commande de recherche.
pub const SEARCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Délai maximal accordé à la commande de récupération (gros fichiers).
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(900);

/// Provider piloté par deux gabarits de commandes shell.
#[derive(Debug, Clone)]
pub struct ExternalCliProvider {
    search_command: String,
    fetch_command: String,
}

impl ExternalCliProvider {
    pub fn new(search_command: impl Into<String>, fetch_command: impl Into<String>) -> Self {
        Self {
            search_command: search_command.into(),
            fetch_command: fetch_command.into(),
        }
    }

    pub fn search_command(&self) -> &str {
        &self.search_command
    }

    pub fn fetch_command(&self) -> &str {
        &self.fetch_command
    }
}

#[async_trait]
impl AudioSourceProvider for ExternalCliProvider {
    fn name(&self) -> &'static str {
        "external-cli"
    }

    async fn resolve(&self, track: &Track) -> Result<Vec<AudioCandidate>> {
        let command = expand(&self.search_command, track, &[]);
        let output = run_shell(&command, SEARCH_TIMEOUT).await?;

        if !output.status.success() {
            return Err(Error::ExternalCommand {
                command,
                code: output.status.code().unwrap_or(-1),
            });
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(parse_search_output(&stdout))
    }

    async fn fetch(&self, candidate: &AudioCandidate, destination: &Path) -> Result<()> {
        if let Some(parent) = destination.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| Error::io(parent, error))?;
        }

        let destination_str = destination.to_string_lossy().to_string();
        let extension = candidate.container.as_deref().unwrap_or("mp3");
        let command = expand(
            &self.fetch_command,
            &Track::default(),
            &[
                ("{locator}", candidate.locator.as_str()),
                ("{out}", destination_str.as_str()),
                ("{ext}", extension),
            ],
        );

        let output = run_shell(&command, FETCH_TIMEOUT).await?;
        if !output.status.success() {
            // Ne laisse pas de fichier partiel derrière soi.
            let _ = tokio::fs::remove_file(destination).await;
            return Err(Error::ExternalCommand {
                command,
                code: output.status.code().unwrap_or(-1),
            });
        }
        if !destination.exists() {
            return Err(Error::Provider {
                provider: "external-cli".to_string(),
                detail: format!("aucune sortie produite vers {}", destination.display()),
            });
        }
        Ok(())
    }
}

/// Remplace les placeholders `{clé}` par des valeurs protégées pour le shell.
pub fn expand(template: &str, track: &Track, extra: &[(&str, &str)]) -> String {
    let base = [
        ("{title}", quote(&track.title)),
        ("{artist}", quote(&track.artist_line())),
        ("{album}", quote(track.album.as_deref().unwrap_or(""))),
        ("{index}", track.position.to_string()),
        ("{query}", quote(&track.search_query())),
        ("{isrc}", quote(track.isrc.as_deref().unwrap_or(""))),
    ];
    let mut command = template.to_string();
    for (needle, value) in base {
        command = command.replace(needle, &value);
    }
    for (needle, value) in extra {
        command = command.replace(needle, &quote(value));
    }
    command
}

/// Analyse la sortie tabulée du gabarit de recherche.
pub fn parse_search_output(stdout: &str) -> Vec<AudioCandidate> {
    stdout
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let mut fields = line.split('\t').map(str::trim);
            let title = fields.next().unwrap_or_default();
            let artist = fields.next().unwrap_or_default();
            let duration = fields.next().unwrap_or_default();
            let locator = fields.next().unwrap_or_default();

            if title.is_empty() || locator.is_empty() {
                return None;
            }
            Some(AudioCandidate {
                provider: "external-cli".to_string(),
                locator: locator.to_string(),
                container: Path::new(locator)
                    .extension()
                    .map(|ext| ext.to_string_lossy().to_ascii_lowercase()),
                bitrate_kbps: None,
                duration_ms: parse_duration_ms(duration),
                title: Some(title.to_string()),
                artists: if artist.is_empty() {
                    Vec::new()
                } else {
                    vec![artist.to_string()]
                },
                album: None,
                score: 0.0,
                official: false,
            })
        })
        .collect()
}

/// Accepte une durée en millisecondes (`183000`) ou en secondes (`183.5`).
fn parse_duration_ms(raw: &str) -> Option<u64> {
    if raw.is_empty() {
        return None;
    }
    if let Ok(milliseconds) = raw.parse::<u64>() {
        // Heuristique : en dessous de 10 000, la valeur est lue comme des secondes.
        return Some(if milliseconds < 10_000 {
            milliseconds * 1000
        } else {
            milliseconds
        });
    }
    raw.parse::<f64>().ok().map(|seconds| (seconds * 1000.0) as u64)
}

async fn run_shell(command: &str, timeout: Duration) -> Result<std::process::Output> {
    let mut process = shell_command(command);
    process.stdout(std::process::Stdio::piped());
    process.stderr(std::process::Stdio::piped());

    // Les commandes de l'utilisateur profitent du `PATH` complété : une
    // application lancée hors shell hérite d'un environnement minimal.
    if let Some(path) = crate::provider::augmented_path() {
        process.env("PATH", path);
    }

    let output = tokio::time::timeout(timeout, process.output())
        .await
        .map_err(|_| Error::Provider {
            provider: "external-cli".to_string(),
            detail: format!("délai dépassé après {} s", timeout.as_secs()),
        })?;

    output.map_err(|error| Error::Provider {
        provider: "external-cli".to_string(),
        detail: error.to_string(),
    })
}

#[cfg(windows)]
fn shell_command(command: &str) -> Command {
    let mut process = Command::new("cmd");
    process.arg("/C").arg(command);
    // Aucune fenêtre de console ne doit apparaître pendant le téléchargement.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    process.creation_flags(CREATE_NO_WINDOW);
    process
}

#[cfg(not(windows))]
fn shell_command(command: &str) -> Command {
    let mut process = Command::new("sh");
    process.arg("-c").arg(command);
    process
}

#[cfg(windows)]
fn quote(value: &str) -> String {
    // `cmd` ne connaît pas l'échappement par antislash : on double les guillemets.
    format!("\"{}\"", value.replace('"', "\"\""))
}

#[cfg(not(windows))]
fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track() -> Track {
        Track {
            position: 7,
            title: "Éléphant".to_string(),
            artists: vec!["Étienne Daho".to_string()],
            album: Some("Pop Satori".to_string()),
            isrc: Some("FRZ019500123".to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn expands_every_placeholder() {
        let command = expand(
            "chercher --titre {title} --artiste {artist} --album {album} --piste {index} --isrc {isrc} --requete {query}",
            &track(),
            &[],
        );
        assert!(!command.contains('{'));
        assert!(command.contains("Éléphant"));
        assert!(command.contains("Étienne Daho"));
        assert!(command.contains("Pop Satori"));
        assert!(command.contains("--piste 7"));
        assert!(command.contains("FRZ019500123"));
        assert!(command.contains("Étienne Daho Éléphant"));
    }

    #[test]
    fn empty_album_and_isrc_do_not_panic() {
        let command = expand("{album}|{isrc}", &Track::default(), &[]);
        // Les valeurs absentes deviennent une chaîne vide protégée pour le shell.
        assert_eq!(command, format!("{}|{}", quote(""), quote("")));
        assert!(!command.contains('{'));
    }

    #[test]
    fn fetch_placeholders_are_replaced() {
        let command = expand(
            "outil --id {locator} --sortie {out} --format {ext}",
            &Track::default(),
            &[
                ("{locator}", "/tmp/source/37i9dQZF1DXcBWIGoYBM5M"),
                ("{out}", "C:\\out\\01 - A - B.mp3"),
                ("{ext}", "mp3"),
            ],
        );
        assert!(command.contains("37i9dQZF1DXcBWIGoYBM5M"));
        assert!(command.contains("01 - A - B.mp3"));
        assert!(command.ends_with("--format 'mp3'") || command.ends_with("--format \"mp3\""));
    }

    #[test]
    fn parses_tab_separated_candidates() {
        let stdout = "\
Imagine\tJohn Lennon\t183\tspotify:track:1\n\
# commentaire ignoré\n\
\n\
Bad line without tabs\n\
Yellow\tColdplay\t300.5\t/tmp/yellow.flac\n";
        let candidates = parse_search_output(stdout);
        assert_eq!(candidates.len(), 2);

        assert_eq!(candidates[0].title.as_deref(), Some("Imagine"));
        assert_eq!(candidates[0].duration_ms, Some(183_000));
        assert_eq!(candidates[0].container, None);

        assert_eq!(candidates[1].duration_ms, Some(300_500));
        assert_eq!(candidates[1].container.as_deref(), Some("flac"));
        assert_eq!(candidates[1].artists, vec!["Coldplay".to_string()]);
    }

    #[test]
    fn duration_heuristic_distinguishes_seconds_from_milliseconds() {
        assert_eq!(parse_duration_ms("183"), Some(183_000));
        assert_eq!(parse_duration_ms("183000"), Some(183_000));
        assert_eq!(parse_duration_ms("183.5"), Some(183_500));
        assert_eq!(parse_duration_ms(""), None);
        assert_eq!(parse_duration_ms("abc"), None);
    }

    #[test]
    fn provider_reports_its_identity() {
        let provider = ExternalCliProvider::new("search {}", "fetch {}");
        assert_eq!(provider.name(), "external-cli");
        assert_eq!(provider.search_command(), "search {}");
        assert_eq!(provider.fetch_command(), "fetch {}");
    }
}
