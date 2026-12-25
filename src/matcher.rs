//! Scoring de correspondance entre une piste Spotify et un candidat audio.
//!
//! Objectif : éviter les faux positifs classiques (remix, version live,
//! réédition, reprise) en combinant similarité de titre, recouvrement
//! d'artistes et écart de durée, puis en appliquant une pénalité lorsque les
//! *qualificatifs de version* divergent.

use crate::models::{AudioCandidate, Track};

/// Détail du calcul, utile pour le diagnostic et les tests.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MatchBreakdown {
    /// Similarité de titre, `0.0..=1.0`.
    pub title: f32,
    /// Similarité d'artistes, `0.0..=1.0`.
    pub artist: f32,
    /// Similarité de durée, `0.0..=1.0`.
    pub duration: f32,
    /// Pénalité cumulée (`0.0..=0.6`).
    pub penalty: f32,
    /// Score final pondéré, borné à `0.0..=1.0`.
    pub total: f32,
}

/// Qualificatifs de version reconnus dans les titres.
///
/// Leur présence (ou leur absence) relative entre la piste cible et le
/// candidat conditionne la pénalité de version.
const VERSION_MARKERS: &[&str] = &[
    "live", "remix", "remaster", "remastered", "remasterise", "acoustic", "acoustique",
    "instrumental", "karaoke", "demo", "edit", "radio edit", "extended", "sped up",
    "slowed", "reverb", "cover", "reprise", "version", "mono", "stereo", "deluxe",
];

/// Caractères considérés comme séparateurs de mots après normalisation.
fn is_word_separator(c: char) -> bool {
    !c.is_alphanumeric()
}

/// Normalise un texte pour comparaison : minuscules, sans accents, sans
/// ponctuation, espaces compactés.
pub fn normalize(input: &str) -> String {
    let lowered: String = input.to_lowercase();
    let deaccented = strip_diacritics(&lowered);
    let mut out = String::with_capacity(deaccented.len());
    let mut previous_space = true;
    for c in deaccented.chars() {
        if is_word_separator(c) {
            if !previous_space {
                out.push(' ');
                previous_space = true;
            }
        } else {
            out.push(c);
            previous_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Retire les diacritiques latins les plus courants (é→e, ç→c, ø→o, …).
pub fn strip_diacritics(input: &str) -> String {
    input
        .chars()
        .map(|c| match c {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
            'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' | 'Ā' | 'Ă' | 'Ą' => 'A',
            'ç' | 'č' | 'ć' => 'c',
            'Ç' | 'Č' | 'Ć' => 'C',
            'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
            'È' | 'É' | 'Ê' | 'Ë' | 'Ē' | 'Ĕ' | 'Ė' | 'Ę' | 'Ě' => 'E',
            'ì' | 'í' | 'î' | 'ï' | 'ī' | 'į' => 'i',
            'Ì' | 'Í' | 'Î' | 'Ï' | 'Ī' | 'Į' => 'I',
            'ñ' | 'ń' | 'ň' => 'n',
            'Ñ' | 'Ń' | 'Ň' => 'N',
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ő' => 'o',
            'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' | 'Ō' | 'Ő' => 'O',
            'ù' | 'ú' | 'û' | 'ü' | 'ū' | 'ů' | 'ű' | 'ų' => 'u',
            'Ù' | 'Ú' | 'Û' | 'Ü' | 'Ū' | 'Ů' | 'Ű' | 'Ų' => 'U',
            'ý' | 'ÿ' => 'y',
            'Ý' | 'Ÿ' => 'Y',
            'ß' => 's', // simplifié volontairement (nommage de fichier)
            'æ' => 'a',
            'Æ' => 'A',
            'œ' => 'o',
            'Œ' => 'O',
            _ => c,
        })
        .collect()
}

/// Distance de Levenshtein (deux lignes de mémoire).
pub fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    let mut current = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        current[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            current[j + 1] = (previous[j] + cost)
                .min(previous[j + 1] + 1)
                .min(current[j] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[b.len()]
}

/// Similarité `0.0..=1.0` entre deux chaînes déjà normalisées.
///
/// Combine le ratio de Levenshtein (robuste aux fautes) et l'indice de
/// Jaccard sur les mots (robuste aux suffixes/featuring).
pub fn similarity(left: &str, right: &str) -> f32 {
    if left.is_empty() && right.is_empty() {
        return 1.0;
    }
    if left.is_empty() || right.is_empty() {
        return 0.0;
    }
    if left == right {
        return 1.0;
    }

    let distance = levenshtein(left, right);
    let longest = left.chars().count().max(right.chars().count());
    let levenshtein_ratio = if longest == 0 {
        1.0
    } else {
        1.0 - (distance as f32 / longest as f32)
    };

    let left_tokens: Vec<&str> = left.split(' ').filter(|t| !t.is_empty()).collect();
    let right_tokens: Vec<&str> = right.split(' ').filter(|t| !t.is_empty()).collect();
    let mut intersection = 0usize;
    let mut used = vec![false; right_tokens.len()];
    for token in &left_tokens {
        if let Some(index) = right_tokens
            .iter()
            .enumerate()
            .position(|(i, other)| !used[i] && other == token)
        {
            used[index] = true;
            intersection += 1;
        }
    }
    let union = left_tokens.len() + right_tokens.len() - intersection;
    let jaccard = if union == 0 {
        1.0
    } else {
        intersection as f32 / union as f32
    };

    // Contenance stricte : « song » dans « song radio edit » ne doit pas être
    // traité comme une correspondance parfaite, d'où la pondération modérée.
    let containment = if left.contains(right) || right.contains(left) {
        0.9
    } else {
        0.0
    };

    (levenshtein_ratio * 0.45 + jaccard * 0.40 + containment * 0.15).clamp(0.0, 1.0)
}

/// Qualificatifs de version présents dans un texte normalisé.
pub fn version_markers(normalized: &str) -> Vec<&'static str> {
    VERSION_MARKERS
        .iter()
        .copied()
        .filter(|marker| {
            let padded = format!(" {normalized} ");
            padded.contains(&format!(" {marker} "))
        })
        .collect()
}

/// Similarité de durée : tolérance de 3 s, décroissance linéaire jusqu'à 15 s.
pub fn duration_similarity(target_ms: Option<u64>, candidate_ms: Option<u64>) -> f32 {
    const EXACT_TOLERANCE_MS: u64 = 3_000;
    const MAX_DELTA_MS: u64 = 15_000;
    match (target_ms, candidate_ms) {
        (Some(t), Some(c)) => {
            let delta = t.abs_diff(c);
            if delta <= EXACT_TOLERANCE_MS {
                1.0
            } else if delta >= MAX_DELTA_MS {
                0.0
            } else {
                let span = (MAX_DELTA_MS - EXACT_TOLERANCE_MS) as f32;
                1.0 - ((delta - EXACT_TOLERANCE_MS) as f32 / span)
            }
        }
        // Durée inconnue d'un côté : neutre, pour ne pas pénaliser à tort.
        _ => 0.5,
    }
}

/// Similarité d'artistes : meilleur appariement moyen entre les deux listes.
pub fn artist_similarity(target: &[String], candidate: &[String]) -> f32 {
    if target.is_empty() || candidate.is_empty() {
        return 0.5;
    }
    let normalized_target: Vec<String> = target.iter().map(|a| normalize(a)).collect();
    let normalized_candidate: Vec<String> = candidate.iter().map(|a| normalize(a)).collect();

    let mut total = 0.0f32;
    for artist in &normalized_target {
        let best = normalized_candidate
            .iter()
            .map(|other| {
                // Un artiste cible peut être « feat. » côté candidat : on prend
                // la meilleure similarité plutôt qu'une correspondance stricte.
                similarity(artist, other)
            })
            .fold(0.0f32, f32::max);
        total += best;
    }
    (total / normalized_target.len() as f32).clamp(0.0, 1.0)
}

/// Calcule le détail du score pour une piste cible et un candidat.
pub fn breakdown(target: &Track, candidate: &AudioCandidate) -> MatchBreakdown {
    let normalized_title = normalize(&target.title);
    let candidate_title = normalize(candidate.title.as_deref().unwrap_or_default());

    let title = similarity(&normalized_title, &candidate_title);
    let artist = artist_similarity(&target.artists, &candidate.artists);
    let duration = duration_similarity(target.duration_ms, candidate.duration_ms);

    let target_markers = version_markers(&normalized_title);
    let candidate_markers = version_markers(&candidate_title);

    // Pénalité : un qualificatif présent d'un seul côté signale une version
    // différente (remix/edit/live) — c'est la principale source de faux positifs.
    let mut penalty = 0.0f32;
    for marker in &candidate_markers {
        if !target_markers.contains(marker) {
            penalty += 0.12;
        }
    }
    for marker in &target_markers {
        if !candidate_markers.contains(marker) {
            penalty += 0.12;
        }
    }
    penalty = penalty.min(0.60);

    let base = title * 0.55 + artist * 0.25 + duration * 0.20;
    let total = (base - penalty).clamp(0.0, 1.0);

    MatchBreakdown {
        title,
        artist,
        duration,
        penalty,
        total,
    }
}

/// Score final `0.0..=1.0` utilisé pour départager les candidats.
pub fn score(target: &Track, candidate: &AudioCandidate) -> f32 {
    breakdown(target, candidate).total
}

/// Sélectionne le meilleur candidat d'une liste, sans filtre de seuil.
pub fn rank<'a>(target: &Track, candidates: &'a [AudioCandidate]) -> Option<&'a AudioCandidate> {
    candidates
        .iter()
        .max_by(|a, b| {
            score(target, a)
                .partial_cmp(&score(target, b))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
}

/// Proportion minimale des mots du titre visé devant apparaître côté candidat.
const MIN_TITLE_WORD_COVERAGE: f32 = 0.6;

/// Mots significatifs d'un texte déjà normalisé (au moins deux caractères).
fn significant_words(normalized: &str) -> Vec<&str> {
    normalized
        .split(' ')
        .filter(|word| word.chars().count() >= 2)
        .collect()
}

/// `true` si le titre visé est repris dans le titre du candidat.
///
/// L'ordre et le contenu ajouté entre parenthèses importent peu : on exige
/// qu'une large majorité des mots du titre visé apparaisse dans le titre
/// candidat. Ainsi `Kavinsky - Nightcall (Drive …) (Official Audio)` reste une
/// correspondance valable pour la piste `Kavinsky - Nightcall`.
pub fn title_matches(target: &Track, candidate: &AudioCandidate) -> bool {
    let target_title = normalize(&target.title);
    let words = significant_words(&target_title);
    if words.is_empty() {
        return true;
    }
    let candidate_title = normalize(candidate.title.as_deref().unwrap_or_default());
    if candidate_title.is_empty() {
        return false;
    }
    let candidate_words = significant_words(&candidate_title);
    let found = words
        .iter()
        .filter(|word| candidate_words.contains(word))
        .count();
    found as f32 / words.len() as f32 >= MIN_TITLE_WORD_COVERAGE
}

/// `true` si l'un des artistes visés est mentionné par le candidat.
///
/// La mention est cherchée dans le titre du candidat (format courant
/// « Artiste - Titre ») comme dans ses métadonnées d'artistes — ce qui couvre
/// les cas où le nom de l'artiste figure dans le titre mais pas dans la chaîne.
pub fn artist_matches(target: &Track, candidate: &AudioCandidate) -> bool {
    let tokens = crate::query::artist_tokens(target);
    if tokens.is_empty() {
        return true;
    }
    let mut haystack = candidate.title.clone().unwrap_or_default();
    haystack.push(' ');
    haystack.push_str(&candidate.artists.join(" "));
    crate::query::matches_artist_word(&haystack, &tokens)
}

/// `true` si le candidat reprend de façon crédible la piste visée.
///
/// Sert de garde-fou : un résultat d'un autre artiste ou sur un autre titre est
/// écarté avant même le départage par score, car ces faux positifs conservent
/// souvent un score pondéré élevé.
pub fn is_plausible(target: &Track, candidate: &AudioCandidate) -> bool {
    title_matches(target, candidate) && artist_matches(target, candidate)
}

/// Écart de durée maximal (ms) toléré entre la piste visée et un candidat.
///
/// Aligné sur l'horizon de [`duration_similarity`] : au-delà, les deux durées
/// n'ont plus rien à voir et le candidat relève d'un autre enregistrement
/// (montage, medley, version longue, extrait).
pub const DURATION_TOLERANCE_MS: u64 = 15_000;

/// `true` si la durée du candidat concorde avec celle de la piste visée.
///
/// Sans durée connue d'un côté, on ne conclut pas à une incohérence (le CSV
/// n'expose pas toujours la durée) : le candidat est accepté.
pub fn duration_consistent(target: &Track, candidate: &AudioCandidate) -> bool {
    match (target.duration_ms, candidate.duration_ms) {
        (Some(target_ms), Some(candidate_ms)) => {
            target_ms.abs_diff(candidate_ms) <= DURATION_TOLERANCE_MS
        }
        _ => true,
    }
}

/// `true` si la chaîne/uploader du candidat se rattache à l'artiste visé.
///
/// C'est le signal le plus difficile à falsifier : un résultat frauduleux
/// (publicité, page de casino…) peut truffer son **titre** des mots recherchés,
/// mais il est diffusé par une chaîne sans rapport avec l'artiste. On accepte
/// donc le candidat si le nom de sa chaîne contient un mot significatif de
/// l'artiste, y compris suffixé par les marqueurs de chaînes officielles
/// (`VEVO`, `- Topic`).
///
/// Sans nom de chaîne connu, on ne conclut pas à une incohérence : le candidat
/// est accepté (le tri par score fera le reste).
pub fn uploader_matches_artist(target: &Track, candidate: &AudioCandidate) -> bool {
    let tokens = crate::query::artist_tokens(target);
    if tokens.is_empty() {
        return true;
    }
    let channel = candidate.artists.join(" ");
    if channel.trim().is_empty() {
        return true;
    }
    let normalized = normalize(&channel);
    // « KavinskyVEVO » → « kavinsky », « Kavinsky - Topic » → « kavinsky ».
    let stripped = normalized.replace("vevo", " ").replace("topic", " ");
    crate::query::matches_artist_word(&normalized, &tokens)
        || crate::query::matches_artist_word(&stripped, &tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(title: &str, artist: &str, duration_ms: u64) -> Track {
        Track {
            position: 1,
            title: title.to_string(),
            artists: vec![artist.to_string()],
            duration_ms: Some(duration_ms),
            ..Default::default()
        }
    }

    fn candidate(title: &str, artist: &str, duration_ms: u64) -> AudioCandidate {
        AudioCandidate {
            provider: "test".into(),
            locator: "test".into(),
            title: Some(title.to_string()),
            artists: vec![artist.to_string()],
            duration_ms: Some(duration_ms),
            ..Default::default()
        }
    }

    #[test]
    fn exact_match_scores_near_one() {
        let target = track("Bohemian Rhapsody", "Queen", 355_000);
        let cand = candidate("Bohemian Rhapsody", "Queen", 355_400);
        assert!(score(&target, &cand) > 0.95, "score = {}", score(&target, &cand));
    }

    #[test]
    fn accents_and_case_are_neutralized() {
        assert_eq!(normalize("Éléphant  À Çoté!"), "elephant a cote");
        let target = track("Éléphant", "Étienne Daho", 200_000);
        let cand = candidate("elephant", "etienne daho", 200_500);
        assert!(score(&target, &cand) > 0.9);
    }

    #[test]
    fn wrong_artist_is_penalized() {
        let good = candidate("Bohemian Rhapsody", "Queen", 355_000);
        let bad = candidate("Bohemian Rhapsody", "The Beatles", 355_000);
        let target = track("Bohemian Rhapsody", "Queen", 355_000);
        assert!(score(&target, &good) > score(&target, &bad) + 0.15);
    }

    #[test]
    fn remix_is_penalized_against_original() {
        let original = candidate("Imagine", "John Lennon", 183_000);
        let remix = candidate("Imagine (Remix)", "John Lennon", 183_000);
        let target = track("Imagine", "John Lennon", 183_000);
        assert!(score(&target, &original) > score(&target, &remix) + 0.1);
    }

    #[test]
    fn live_version_is_penalized_against_studio() {
        let studio = candidate("Wonderwall", "Oasis", 258_000);
        let live = candidate("Wonderwall (Live at Wembley)", "Oasis", 300_000);
        let target = track("Wonderwall", "Oasis", 258_000);
        assert!(score(&target, &studio) > score(&target, &live));
    }

    #[test]
    fn requested_live_version_matches_live_candidate() {
        let target = track("Hotel California (Live)", "Eagles", 400_000);
        let live = candidate("Hotel California (Live)", "Eagles", 402_000);
        assert!(breakdown(&target, &live).penalty == 0.0);
        assert!(score(&target, &live) > 0.9);
    }

    #[test]
    fn duration_mismatch_reduces_score() {
        let target = track("Creep", "Radiohead", 238_000);
        let close = candidate("Creep", "Radiohead", 239_000);
        let far = candidate("Creep", "Radiohead", 400_000);
        assert!(score(&target, &close) > score(&target, &far));
        assert_eq!(duration_similarity(Some(238_000), Some(400_000)), 0.0);
        assert_eq!(duration_similarity(Some(238_000), None), 0.5);
    }

    #[test]
    fn featuring_suffix_keeps_high_score() {
        let target = track("Uptown Funk", "Mark Ronson", 270_000);
        let cand = candidate("Uptown Funk (feat. Bruno Mars)", "Mark Ronson", 270_000);
        assert!(score(&target, &cand) > 0.6);
    }

    #[test]
    fn rank_picks_best_candidate() {
        let target = track("Yellow", "Coldplay", 300_000);
        let candidates = vec![
            candidate("Yellow (Karaoke Version)", "Various Artists", 300_000),
            candidate("Yellow", "Coldplay", 300_500),
        ];
        let best = rank(&target, &candidates).expect("candidat attendu");
        assert_eq!(best.artists, vec!["Coldplay".to_string()]);
    }

    #[test]
    fn levenshtein_basics() {
        assert_eq!(levenshtein("kitten", "sitting"), 3);
        assert_eq!(levenshtein("", "abc"), 3);
        assert_eq!(levenshtein("abc", "abc"), 0);
    }

    #[test]
    fn plausible_tolerates_bracketed_precisions() {
        // « Kavinsky - Nightcall (Drive …) (Official Audio) » : le titre visé est
        // bien repris, les précisions entre parenthèses ne gênent pas.
        let target = track("Nightcall", "Kavinsky", 255_000);
        let cand = candidate(
            "Kavinsky - Nightcall (Drive Original Movie Soundtrack) (Official Audio)",
            "Kavinsky",
            255_000,
        );
        assert!(title_matches(&target, &cand));
        assert!(is_plausible(&target, &cand));
    }

    #[test]
    fn plausible_rejects_foreign_title() {
        let target = track("Nightcall", "Kavinsky", 255_000);
        let cand = candidate("Kavinsky - Rampage", "Kavinsky", 200_000);
        assert!(!title_matches(&target, &cand));
        assert!(!is_plausible(&target, &cand));
    }

    #[test]
    fn plausible_rejects_foreign_artist() {
        let target = track("Nightcall", "Kavinsky", 255_000);
        let cand = candidate("Nightcall", "Some Other Band", 255_000);
        assert!(title_matches(&target, &cand));
        assert!(!artist_matches(&target, &cand));
        assert!(!is_plausible(&target, &cand));
    }

    #[test]
    fn duration_consistent_compares_when_both_known() {
        let target = track("Nightcall", "Kavinsky", 255_000);
        // Proche : accepté.
        assert!(duration_consistent(&target, &candidate("Nightcall", "Kavinsky", 258_000)));
        // Très éloigné : rejeté (autre enregistrement).
        assert!(!duration_consistent(&target, &candidate("Nightcall", "Kavinsky", 500_000)));
        // Durée inconnue d'un côté : on ne rejette pas.
        let mut unknown = candidate("Nightcall", "Kavinsky", 0);
        unknown.duration_ms = None;
        assert!(duration_consistent(&target, &unknown));
    }

    #[test]
    fn uploader_matches_artist_rejects_foreign_channels() {
        let target = track("Nightcall", "Kavinsky", 255_000);
        // Chaîne du label/artiste : acceptée.
        assert!(uploader_matches_artist(
            &target,
            &candidate("Nightcall", "Record Makers and KAVINSKY", 257_000)
        ));
        // Chaîne officielle auto-générée et VEVO : acceptées.
        assert!(uploader_matches_artist(&target, &candidate("Nightcall", "Kavinsky - Topic", 257_000)));
        assert!(uploader_matches_artist(&target, &candidate("Nightcall", "KavinskyVEVO", 257_000)));
        // Publicité hébergée par une chaîne sans rapport : rejetée.
        assert!(!uploader_matches_artist(
            &target,
            &candidate("Kavinsky Nightcall", "Jumba Bet", 255_000)
        ));
        // Chaîne inconnue : on ne rejette pas.
        let mut no_channel = candidate("Nightcall", "", 257_000);
        no_channel.artists.clear();
        assert!(uploader_matches_artist(&target, &no_channel));
    }
}
