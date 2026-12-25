//! Backend de `playlist-to-mp3`.
//!
//! Ce crate ne produit volontairement **aucune chaîne destinée à l'affichage** :
//! la résolution, le matching, le taggage et l'organisation sur disque renvoient
//! des structures typées ([`error::Error`], [`report::TrackStatus`],
//! [`report::FailureReason`]). La localisation est centralisée dans `src/ui.rs`
//! et `src/cli.rs`.
//!
//! Rappel de conception : Spotify protège ses flux par DRM. Ce crate ne
//! contient **aucun** mécanisme de contournement ; la résolution audio passe
//! uniquement par des [`provider::AudioSourceProvider`] configurables
//! (index local, outil externe, etc.).

pub mod config;
pub mod csv_source;
pub mod error;
pub mod fs_organizer;
pub mod matcher;
pub mod models;
pub mod pipeline;
pub mod provider;
pub mod query;
pub mod report;
pub mod spotify;
pub mod tagger;

pub use error::{Error, Result};
