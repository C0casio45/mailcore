//! Où chaque ligne de la liste se trouve.
//!
//! Toutes ont la même hauteur, mais pas le même écart : un blanc sépare deux jours, et un groupe
//! de résultats porte un titre. La liste reste virtualisée — vingt mille lignes, quarante
//! dessinées —, donc la place d'une ligne se calcule sans parcourir les autres : on ne garde que
//! les écarts, et on les cherche par dichotomie.

use std::ops::Range;

use mailapi::dto;

/// Hauteur d'une ligne.
pub const ROW: f32 = 28.0;

/// Le blanc entre deux jours.
pub const DAY: f32 = 8.0;

/// La hauteur du titre d'un groupe de résultats.
pub const GROUP: f32 = 32.0;

/// Les écarts d'une liste.
#[derive(Debug, Default)]
pub struct Spans {
    /// La ligne avant laquelle il y a un écart, et la somme de tous les écarts jusque-là compris.
    gaps: Vec<(usize, f32)>,
    /// Combien de lignes ont été lues, la première et la dernière : de quoi savoir si la liste a
    /// seulement grandi.
    read: usize,
    ends: Option<(i64, i64)>,
    day: Option<i64>,
}

impl Spans {
    fn gap(&mut self, before: usize, height: f32) {
        let so_far = self.gaps.last().map_or(0.0, |it| it.1);
        self.gaps.push((before, so_far + height));
    }

    /// La liste a pu changer en son milieu : tout relire.
    pub fn forget(&mut self) {
        *self = Self::default();
    }

    /// Suit une liste triée par date. Seules les lignes nouvelles sont lues, d'où le coût nul
    /// d'une image où rien n'a bougé ; `day_of` range une date dans son jour.
    pub fn follow(&mut self, rows: &[dto::Row], day_of: impl Fn(i64) -> i64) {
        let grown = match (self.read.checked_sub(1), self.ends) {
            (Some(last), Some(ends)) => {
                rows.first().map(|it| it.id) == Some(ends.0)
                    && rows.get(last).map(|it| it.id) == Some(ends.1)
            }
            _ => false,
        };
        if !grown {
            self.forget();
        }
        for (rank, row) in rows.iter().enumerate().skip(self.read) {
            let day = day_of(row.date);
            if self.day.is_some_and(|it| it != day) {
                self.gap(rank, DAY);
            }
            self.day = Some(day);
        }
        self.read = rows.len();
        self.ends = rows.first().zip(rows.last()).map(|(a, b)| (a.id, b.id));
    }

    /// Une place pour un titre avant chacune de ces lignes.
    pub fn titled(before: &[usize]) -> Self {
        let mut out = Self::default();
        for at in before {
            out.gap(*at, GROUP);
        }
        out
    }

    /// Le haut de la ligne `rank`.
    #[allow(clippy::cast_precision_loss)]
    pub fn top(&self, rank: usize) -> f32 {
        let gaps = self.gaps.partition_point(|it| it.0 <= rank);
        let extra = gaps.checked_sub(1).map_or(0.0, |it| self.gaps[it].1);
        rank as f32 * ROW + extra
    }

    /// La hauteur de `total` lignes. Celles qui ne sont pas chargées comptent sans écart.
    #[allow(clippy::cast_precision_loss)]
    pub fn height(&self, total: usize) -> f32 {
        total as f32 * ROW + self.gaps.last().map_or(0.0, |it| it.1)
    }

    /// Les lignes visibles entre ces deux hauteurs.
    pub fn visible(&self, from: f32, to: f32, total: usize) -> Range<usize> {
        // La première dont le bas dépasse `from`, la première dont le haut atteint `to`.
        let first = first_where(total, |it| self.top(it) + ROW > from);
        let last = first_where(total, |it| self.top(it) >= to);
        first..last.max(first)
    }
}

/// Le plus petit rang où `test`, faux puis vrai, devient vrai ; `total` s'il ne le devient pas.
fn first_where(total: usize, test: impl Fn(usize) -> bool) -> usize {
    let (mut low, mut high) = (0, total);
    while low < high {
        let middle = low + (high - low) / 2;
        if test(middle) {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    low
}

/// Les résultats qui contiennent les mots cherchés, puis ceux qui parlent du même sujet. L'ordre
/// du service est gardé dans chacun des deux.
pub fn words_first(rows: &mut [dto::Row]) {
    rows.sort_by_key(|it| it.found_by == Some(dto::FoundBy::Meaning));
}

/// Les titres des groupes, et la ligne que chacun précède.
///
/// `cut` : le service a rempli la limite, et il y en a sans doute d'autres. Aucun titre ne donne alors
/// ce nombre pour celui des messages trouvés, dans un groupe comme dans l'autre.
///
/// `newest` : le service les a rangés par date, et ne rend alors que ceux qui portent les mots.
pub fn groups(rows: &[dto::Row], query: &str, cut: bool, newest: bool) -> Vec<(usize, String)> {
    let near = |it: &&dto::Row| it.found_by == Some(dto::FoundBy::Meaning);
    let nearby = rows.iter().filter(near).count();
    let exact = rows.len() - nearby;
    let mut out = Vec::new();
    if cut && !rows.is_empty() {
        let all = rows.len();
        let what = match (all, newest) {
            (1, false) => "Le message le plus proche de".to_owned(),
            (1, true) => "Le message le plus récent avec".to_owned(),
            (_, false) => format!("Les {all} messages les plus proches de"),
            (_, true) => format!("Les {all} messages les plus récents avec"),
        };
        let more = "Ajoutez un mot pour en voir moins.";
        out.push((0, format!("{what} « {query} ». {more}")));
    } else if exact > 0 {
        let verb = if exact == 1 {
            "message contient"
        } else {
            "messages contiennent"
        };
        let order = if newest && exact > 1 {
            ", du plus récent au plus ancien"
        } else {
            ""
        };
        out.push((0, format!("{exact} {verb} « {query} »{order}")));
    }
    if nearby > 0 {
        let noun = if nearby == 1 { "message" } else { "messages" };
        let without = if query.split_whitespace().count() > 1 {
            "sans ces mots"
        } else {
            "sans ce mot"
        };
        if !cut {
            out.push((
                exact,
                format!("{nearby} {noun} sur le même sujet, {without}"),
            ));
        } else if exact > 0 {
            out.push((exact, format!("Sur le même sujet, {without}")));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: i64, date: i64) -> dto::Row {
        dto::Row {
            id,
            date,
            from: "a@exemple.fr".to_owned(),
            from_name: None,
            subject: String::new(),
            unread: false,
            flagged: false,
            folder: None,
            score: None,
            found_by: None,
            has_attachments: false,
        }
    }

    fn day(date: i64) -> i64 {
        date.div_euclid(10)
    }

    #[test]
    fn a_blank_separates_two_days_and_never_moves_the_first_row() {
        // Jours 9, 9, 8, 6, 6.
        let rows: Vec<dto::Row> = [95, 90, 85, 62, 61]
            .into_iter()
            .zip(1..)
            .map(|(date, id)| row(id, date))
            .collect();
        let mut spans = Spans::default();
        spans.follow(&rows, day);
        let tops: Vec<f32> = (0..5).map(|it| spans.top(it)).collect();
        assert_eq!(tops, [0.0, 28.0, 64.0, 100.0, 128.0]);
        assert_eq!(spans.height(5), 156.0);
        // Lues page par page, les places sont les mêmes.
        let mut paged = Spans::default();
        for loaded in [1, 2, 4, 5] {
            paged.follow(&rows[..loaded], day);
        }
        assert_eq!(paged.gaps, spans.gaps);
        // Une autre liste repart de zéro ; une vide aussi.
        paged.follow(&[row(8, 95), row(9, 94)], day);
        assert!(paged.gaps.is_empty());
        paged.follow(&[], day);
        assert_eq!(paged.height(0), 0.0);
    }

    /// Le calcul par dichotomie rend ce qu'un parcours complet rendrait, à toute hauteur.
    #[test]
    fn the_visible_rows_are_those_a_full_walk_would_find() {
        let rows: Vec<dto::Row> = (0..200).map(|it| row(it, 2_000 - it * 3)).collect();
        let mut spans = Spans::default();
        spans.follow(&rows, day);
        // Cent lignes de plus ne sont pas chargées.
        let total = 300;
        let mut from = -50.0;
        while from < spans.height(total) + 50.0 {
            let to = from + 437.0;
            let walked: Vec<usize> = (0..total)
                .filter(|it| spans.top(*it) + ROW > from && spans.top(*it) < to)
                .collect();
            let found: Vec<usize> = spans.visible(from, to, total).collect();
            assert_eq!(found, walked, "à {from}");
            from += 13.0;
        }
    }

    #[test]
    fn results_are_grouped_and_every_title_counts_its_own() {
        let found = |id, by| dto::Row {
            found_by: Some(by),
            ..row(id, 0)
        };
        let mut rows = vec![
            found(1, dto::FoundBy::Meaning),
            found(2, dto::FoundBy::Words),
            found(3, dto::FoundBy::Both),
            found(4, dto::FoundBy::Meaning),
        ];
        words_first(&mut rows);
        let ids: Vec<i64> = rows.iter().map(|it| it.id).collect();
        assert_eq!(ids, [2, 3, 1, 4]);
        assert_eq!(
            groups(&rows, "facture", false, false),
            [
                (0, "2 messages contiennent « facture »".to_owned()),
                (2, "2 messages sur le même sujet, sans ce mot".to_owned()),
            ]
        );
        assert_eq!(
            groups(&rows[..1], "x", false, false),
            [(0, "1 message contient « x »".to_owned())]
        );
        // Que du sens : pas de titre qui annonce zéro message.
        assert_eq!(groups(&rows[2..], "x", false, false).len(), 1);
        assert!(
            groups(&[], "x", false, false).is_empty() && groups(&[], "x", true, true).is_empty()
        );
        // Coupée : un seul titre par ligne, et le nombre n'est plus un compte.
        assert_eq!(
            groups(&rows, "x", true, false),
            [
                (
                    0,
                    "Les 4 messages les plus proches de « x ». Ajoutez un mot pour en voir moins."
                        .to_owned()
                ),
                (2, "Sur le même sujet, sans ce mot".to_owned()),
            ]
        );
        assert_eq!(groups(&rows[2..], "x", true, false).len(), 1);
        // Par date, le titre dit l'ordre ; seul, un message n'en a pas.
        let title = |rows: &[dto::Row], cut| groups(rows, "x", cut, true).swap_remove(0).1;
        let plain = |id| dto::Row {
            found_by: None,
            ..row(id, 0)
        };
        assert_eq!(
            title(&[plain(1), plain(2)], false),
            "2 messages contiennent « x », du plus récent au plus ancien"
        );
        assert_eq!(title(&[plain(1)], false), "1 message contient « x »");
        assert_eq!(
            title(&[plain(1), plain(2)], true),
            "Les 2 messages les plus récents avec « x ». Ajoutez un mot pour en voir moins."
        );
        let spans = Spans::titled(&[0, 2]);
        assert_eq!((spans.top(0), spans.top(2)), (32.0, 120.0));
        assert_eq!(spans.height(4), 176.0);
    }
}
