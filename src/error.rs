use std::path::PathBuf;

/// Erreur structurée du backend.
///
/// Les variantes portent des données exploitables (statut HTTP, chemin, code)
/// plutôt qu'un message destiné à l'utilisateur : la couche de présentation
/// décide de la traduction.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("spotify credentials are absent")]
    MissingCredentials,

    #[error("spotify reference is not a playlist: {0}")]
    InvalidPlaylistReference(String),

    #[error("csv input is invalid: {0}")]
    InvalidCsv(String),

    #[error("spotify api responded with status {status}")]
    SpotifyApi { status: u16 },

    #[error("spotify token request failed with status {status}")]
    TokenEndpoint { status: u16 },

    #[error("playlist contains no resolvable track")]
    EmptyPlaylist,

    #[error("public metadata for playlist {0} is unavailable")]
    PublicMetadataUnavailable(String),

    #[error(transparent)]
    Http(#[from] reqwest::Error),

    #[error(transparent)]
    Json(#[from] serde_json::Error),

    #[error("i/o error on {path}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("tag operation failed")]
    Tagging(#[from] lofty::error::LoftyError),

    #[error("provider `{0}` is not configured")]
    ProviderUnavailable(String),

    #[error("provider `{provider}` failed: {detail}")]
    Provider {
        provider: String,
        detail: String,
    },

    #[error("no provider yielded a usable source for track #{position} `{title}`")]
    NoSource { position: u32, title: String },

    #[error("external command `{command}` exited with code {code}")]
    ExternalCommand { command: String, code: i32 },

    #[error("`{0}` cannot be used as a file name component")]
    InvalidPathComponent(String),

    #[error("operation cancelled")]
    Cancelled,
}

/// Alias de résultat utilisé dans tout le crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    /// Construit une erreur d'entrée/sortie en conservant le chemin fautif.
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Error::Io {
            path: path.into(),
            source,
        }
    }

    /// `true` si l'erreur provient d'une annulation volontaire.
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Error::Cancelled)
    }

    /// `true` si un nouvel essai a une chance d'aboutir (erreur transitoire).
    pub fn is_retryable(&self) -> bool {
        match self {
            Error::Http(e) => e.is_timeout() || e.is_connect() || e.is_request(),
            Error::SpotifyApi { status } | Error::TokenEndpoint { status } => *status >= 500,
            Error::Provider { .. } => true,
            _ => false,
        }
    }
}
