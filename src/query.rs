//! Expansion des requêtes de recherche, avec repli progressif.
//!
//! Beaucoup de titres importés portent des précisions entre parenthèses
//! (`(feat. …)`, `(Remix)`, `(Live)`) que les moteurs de recherche externes
//! ne retrouvent pas tels quels. Plutôt que de lancer une seule requête, on en
//! construit plusieurs, du plus précis au plus large :
//!
//! 1. [`QueryStage::Full`] : `artiste + titre` **tels qu'écrits** ;
//! 2. [`QueryStage::Simplified`] : `artiste + titre` sans parenthèses/crochets ;
//! 3. [`QueryStage::TitleOnly`] : titre seul, les candidats étant ensuite
//!    filtrés sur les mots significatifs de l'artiste ([`matches_artist_word`]).
//!
//! L'appelant (le provider) décide de s'arrêter dès qu'une étape fournit un
//! candidat suffisamment bon : le repli n'est utilisé qu'en cas d'échec.

use crate::matcher;
use crate::models::Track;

/// Étape du repli de recherche.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryStage {
    /// `artiste + titre` tels quels.
    Full,
    /// `artiste + titre` sans parenthèses/crochets.
    Simplified,
    /// Titre seul ; candidats filtrés sur les mots de l'artiste.
    TitleOnly,
}

/// Requête de recherche et son étape d'origine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchQuery {
    pub stage: QueryStage,
    pub text: String,
}

/// Caractères de séparation résiduels nettoyés en bord de titre simplifié.
const EDGE_SEPARATORS: &[char] = &['-', '–', '—', '|', '/', '_', ':', ',', ';'];

/// Retire les groupes entre parenthèses `(…)` ou crochets `[…]`, compacte les
/// espaces et nettoie les séparateurs laissés en bord.
///
/// Exemples : `Lemonade (feat. NAV)` → `Lemonade` ;
/// `Song (Live) [Remastered]` → `Song` ; `Falling Down - Bonus Track` →
/// inchangé (aucune parenthèse).
pub fn strip_brackets(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut depth = 0u32;
    for c in title.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    let collapsed = out.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed
        .trim_matches(|c: char| c.is_whitespace() || EDGE_SEPARATORS.contains(&c))
        .to_string()
}

/// Mots significatifs des artistes (normalisés, au moins 3 caractères).
///
/// Sert au filtre de l'étape [`QueryStage::TitleOnly`] : un titre seul n'est
/// retenu que s'il peut être rattaché à l'un de ces mots.
pub fn artist_tokens(track: &Track) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    for artist in &track.artists {
        for token in matcher::normalize(artist).split(' ') {
            if token.chars().count() >= 3 && !tokens.iter().any(|existing| existing == token) {
                tokens.push(token.to_string());
            }
        }
    }
    tokens
}

/// `true` si `text` contient au moins un mot significatif de `tokens`.
///
/// Une liste de `tokens` vide ne rejette rien (aucun artiste connu).
pub fn matches_artist_word(text: &str, tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return true;
    }
    let haystack = matcher::normalize(text);
    let words: Vec<&str> = haystack.split(' ').collect();
    tokens.iter().any(|token| words.contains(&token.as_str()))
}

/// Construit la liste ordonnée des requêtes à essayer pour une piste.
pub fn expand(track: &Track) -> Vec<SearchQuery> {
    let artist = track.artists.first().map(String::as_str).unwrap_or("");
    let mut queries: Vec<SearchQuery> = Vec::new();

    let full = if artist.is_empty() {
        track.title.clone()
    } else {
        format!("{artist} {}", track.title)
    };
    push_unique(&mut queries, QueryStage::Full, full);

    let simplified_title = strip_brackets(&track.title);
    if !simplified_title.is_empty() && simplified_title != track.title {
        let simplified = if artist.is_empty() {
            simplified_title.clone()
        } else {
            format!("{artist} {simplified_title}")
        };
        push_unique(&mut queries, QueryStage::Simplified, simplified);
    }

    if !simplified_title.is_empty() {
        push_unique(&mut queries, QueryStage::TitleOnly, simplified_title);
    }

    queries
}

fn push_unique(queries: &mut Vec<SearchQuery>, stage: QueryStage, text: String) {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() || queries.iter().any(|query| query.text == text) {
        return;
    }
    queries.push(SearchQuery { stage, text });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(title: &str, artists: &[&str]) -> Track {
        Track {
            position: 1,
            title: title.to_string(),
            artists: artists.iter().map(|a| a.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn strip_brackets_removes_parentheses_and_brackets() {
        assert_eq!(strip_brackets("Lemonade (feat. NAV)"), "Lemonade");
        assert_eq!(strip_brackets("Song (Live) [Remastered]"), "Song");
        assert_eq!(strip_brackets("[Bonus] Song"), "Song");
        assert_eq!(strip_brackets("Song (feat. X) - Extra"), "Song - Extra");
    }

    #[test]
    fn strip_brackets_leaves_untouched_titles_alone() {
        assert_eq!(strip_brackets("Falling Down - Bonus Track"), "Falling Down - Bonus Track");
        assert_eq!(strip_brackets("Creep"), "Creep");
    }

    #[test]
    fn strip_brackets_trims_edge_separators() {
        assert_eq!(strip_brackets("Song (Live) -"), "Song");
        assert_eq!(strip_brackets("Song (Live) | "), "Song");
    }

    #[test]
    fn expand_produces_three_stages_when_brackets_present() {
        let queries = expand(&track("Lemonade (feat. NAV)", &["Internet Money", "Gunna"]));
        assert_eq!(queries.len(), 3);
        assert_eq!(queries[0].stage, QueryStage::Full);
        assert_eq!(queries[0].text, "Internet Money Lemonade (feat. NAV)");
        assert_eq!(queries[1].stage, QueryStage::Simplified);
        assert_eq!(queries[1].text, "Internet Money Lemonade");
        assert_eq!(queries[2].stage, QueryStage::TitleOnly);
        assert_eq!(queries[2].text, "Lemonade");
    }

    #[test]
    fn expand_skips_duplicate_simplified_stage() {
        let queries = expand(&track("Creep", &["Radiohead"]));
        let stages: Vec<_> = queries.iter().map(|q| q.stage).collect();
        assert_eq!(stages, vec![QueryStage::Full, QueryStage::TitleOnly]);
    }

    #[test]
    fn expand_without_artist_uses_title_only() {
        let queries = expand(&track("Imagine (Remastered)", &[]));
        assert_eq!(queries[0].stage, QueryStage::Full);
        assert_eq!(queries[0].text, "Imagine (Remastered)");
        assert!(queries.iter().all(|q| !q.text.starts_with(' ')));
    }

    #[test]
    fn artist_tokens_keep_significant_words() {
        let tokens = artist_tokens(&track("Song", &["Don Toliver"]));
        assert!(tokens.contains(&"don".to_string()));
        assert!(tokens.contains(&"toliver".to_string()));
        // Les mots trop courts sont ignorés.
        assert!(!tokens.contains(&"a".to_string()));
    }

    #[test]
    fn matches_artist_word_checks_whole_tokens() {
        let tokens = vec!["toliver".to_string(), "gunna".to_string()];
        assert!(matches_artist_word("Don Toliver - Topic", &tokens));
        assert!(matches_artist_word("Gunna - Lemonade (Audio)", &tokens));
        assert!(!matches_artist_word("Random Cover Band", &tokens));
        // Aucun mot : ne rejette pas.
        assert!(matches_artist_word("n'importe quoi", &[]));
    }
}
