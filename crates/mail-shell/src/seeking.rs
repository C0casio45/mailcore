//! Ce qu'on demande à la recherche, et ce que sa réponse dit de la liste.
//!
//! ## Un service ancien garde la recherche d'avant
//!
//! Il ignore ce qu'il ne connaît pas, sans le dire : il rendrait toute la boîte sous l'étiquette
//! « 2023 ». Rien de neuf ne part donc sans que `server.hello` l'ait annoncé, et l'écran ne tient
//! pour fait que ce que la réponse redit.
//!
//! ## Une liste est la réponse à **toute** la demande
//!
//! Le texte seul ne la désigne pas : les mêmes mots, triés autrement ou précisés d'une année, font
//! une autre liste. Une réponse en retard, une ligne remise par « Annuler » et une reprise se
//! comparent donc à la demande entière.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::time::Instant;

use mailapi::dispatch::Sort;
use mailapi::dto;
use mailapi::souvenir::{
    FEATURES, FoundRow, Interpretation, LONGEST, Match, Params, Place, Recollected, Source,
};

use super::{Phase, SEMANTIC_RETRY, Shell, View};

/// Combien de messages une réponse rend.
pub(super) const RESULTS: usize = 200;

/// Les messages de la corbeille et des indésirables se montrent, avec le nom de leur dossier.
/// `false` les écarterait.
pub(super) const SHOW_BIN: bool = true;

/// Ce que le service a dit de la liste affichée. Gardé quand une ligne part ou revient.
#[derive(Debug, Default)]
pub(super) struct Said {
    /// La demande dont c'est la réponse.
    pub(super) asked: Params,
    /// Où chaque message est rangé, le dossier le plus parlant d'abord. Vide d'un service ancien.
    pub(super) places: HashMap<i64, Vec<Place>>,
    /// Ce qui a été compris et choisi. `None` : la recherche d'avant.
    pub(super) understood: Option<Interpretation>,
    /// Ce que chaque message a de la demande. Gardé pour une ligne retirée, qui peut revenir.
    matched: HashMap<i64, Match>,
    /// Combien ont tout, et combien n'en ont qu'une partie, dans la liste entière.
    answered: [u64; 2],
    /// Les mêmes, parmi ceux qui sont arrivés.
    loaded: [u64; 2],
    /// Faux : « au moins ».
    exact: bool,
    /// De quoi demander la suite.
    next: Option<String>,
    /// La page qu'on attend.
    more: Option<Params>,
    pages: usize,
    /// Le service a refusé la suite : la liste se redemande du début, une fois.
    renewing: bool,
    /// C'est fait. Seul un geste permet de recommencer : entre deux refus, une page peut arriver, et
    /// la liste se redemanderait sans fin.
    renewed: bool,
    /// Pourquoi la suite manque, quand la redemander n'a pas suffi.
    lost: Option<String>,
    /// Trouvés par le sens, en attendant que tous ceux qui ont tout soient arrivés.
    meaning: Vec<dto::Row>,
}

/// L'ordre des groupes. Le sens passe avant ceux à qui il manque quelque chose : ils peuvent être des
/// milliers, et personne n'irait le chercher derrière.
const fn rank(it: Match) -> u8 {
    match it {
        Match::All => 0,
        Match::Meaning => 1,
        Match::Some => 2,
    }
}

impl Said {
    /// Ce que cette ligne a de la demande.
    fn match_of(&self, id: i64) -> Match {
        self.matched.get(&id).copied().unwrap_or(Match::All)
    }

    /// Range une page, et rend ses lignes sans celles qu'on a déjà.
    fn take(&mut self, found: Vec<FoundRow>) -> Vec<dto::Row> {
        let mut rows = Vec::with_capacity(found.len());
        for it in found {
            let id = it.row.id;
            if !it.places.is_empty() {
                self.places.insert(id, it.places);
            }
            if let Some(matched) = it.matched {
                if self.matched.contains_key(&id) {
                    continue;
                }
                self.matched.insert(id, matched);
                match matched {
                    Match::All => self.loaded[0] += 1,
                    Match::Some => self.loaded[1] += 1,
                    Match::Meaning => {}
                }
            }
            rows.push(it.row);
        }
        rows
    }

    /// Ce que le sens a trouvé, une fois arrivés tous ceux qui ont tout. Jamais deux fois la même ligne.
    fn let_the_meaning_in(&mut self, rows: &mut Vec<dto::Row>) {
        if self.next.is_some() && self.loaded[1] == 0 {
            return;
        }
        for row in std::mem::take(&mut self.meaning) {
            if let Entry::Vacant(free) = self.matched.entry(row.id) {
                free.insert(Match::Meaning);
                rows.push(row);
            }
        }
    }

    /// Les lignes, groupe par groupe, dans l'ordre du service.
    pub(super) fn arrange(&self, rows: &mut [dto::Row]) {
        rows.sort_by_key(|it| rank(self.match_of(it.id)));
    }

    /// Les mots cherchés à la lettre. `None` : une demande à guillemets ou à champs, qui se cherche
    /// telle qu'elle est écrite.
    fn words(&self) -> Option<&[String]> {
        let it = self.understood.as_ref()?;
        let from_the_text = it.applied.iter().any(|it| it.source == Source::Query);
        (from_the_text || !it.words.is_empty()).then_some(it.words.as_slice())
    }

    /// Les mots à montrer dans l'objet, s'ils diffèrent de ce qui est tapé.
    pub(super) fn shown_words(&self) -> Option<String> {
        self.words().map(|it| it.join(" "))
    }

    /// Les titres des groupes, et la ligne que chacun précède. Un nombre est toujours celui de la liste
    /// entière, pas celui des lignes arrivées.
    pub(super) fn titles(&self, rows: &[dto::Row], newest: bool) -> Vec<(usize, String)> {
        let of = |wanted: Match| {
            let mine = |it: &dto::Row| self.match_of(it.id) == wanted;
            let count = rows.iter().filter(|it| mine(it)).count();
            (rows.iter().position(mine), count as u64)
        };
        // Une ligne archivée d'ici n'est plus dans la liste.
        let whole = |rank: usize, here: u64| {
            let gone = self.loaded[rank].saturating_sub(here);
            self.answered[rank].saturating_sub(gone).max(here)
        };
        let ((all_at, all), (near_at, near), (some_at, some)) =
            (of(Match::All), of(Match::Meaning), of(Match::Some));
        let (all, some) = (whole(0, all), whole(1, some));
        let read = |it: &Interpretation| it.applied.iter().any(|it| it.source == Source::Query);
        let read = self.understood.as_ref().is_some_and(read);
        let typed = self
            .words()
            .map_or_else(|| self.asked.query.clone(), |it| it.join(" "));
        let many = |n: u64| {
            let noun = if n == 1 { "message" } else { "messages" };
            if self.exact {
                format!("{} {noun}", grouped(n))
            } else {
                format!("Au moins {} {noun}", grouped(n))
            }
        };
        let mut out = Vec::new();
        if let Some(at) = all_at {
            let what = if read {
                " où tout y est".to_owned()
            } else if typed.is_empty() {
                String::new()
            } else if all == 1 {
                format!(" contient « {typed} »")
            } else {
                format!(" contiennent « {typed} »")
            };
            let order = if newest && all > 1 {
                ", du plus récent au plus ancien"
            } else {
                ""
            };
            out.push((at, format!("{}{what}{order}", many(all))));
        }
        if let Some(at) = near_at {
            let noun = if near == 1 { "message" } else { "messages" };
            out.push((at, format!("{near} {noun} sur le même sujet")));
        }
        if let Some(at) = some_at {
            let what = if read {
                "où il manque quelque chose"
            } else {
                "avec une partie des mots"
            };
            let none = if all_at.is_none() {
                "Aucun message n'a tout. "
            } else {
                ""
            };
            out.push((at, format!("{none}{} {what}", many(some))));
        }
        // Au-delà, le service compte sans garder : la fin de la liste n'en est pas la fin.
        let kept = LONGEST as u64;
        if self.answered.iter().sum::<u64>() > kept
            && let Some(last) = out.last_mut()
        {
            last.1 += &format!(". La liste s'arrête à {} messages", grouped(kept));
        }
        out
    }

    /// La liste continue, et rien n'empêche de la demander.
    pub(super) fn continues(&self) -> bool {
        self.next.is_some() && self.more.is_none() && self.lost.is_none()
    }

    /// La suite par un curseur que le service n'a pas donné.
    #[cfg(test)]
    pub(super) fn forge(&mut self, cursor: &str) {
        self.next = Some(cursor.to_owned());
    }

    #[cfg(test)]
    pub(super) fn lose(&mut self, why: &str) {
        self.lost = Some(why.to_owned());
    }

    /// Une demande sans mots ne se trie que par date.
    pub(super) fn can_be_sorted(&self) -> bool {
        self.understood.is_none() || !self.asked.query.is_empty()
    }

    /// Des messages ne sont pas encore indexés : ce qui manque y est peut-être.
    pub(super) fn is_partial(&self) -> bool {
        self.understood.is_some() && !self.exact
    }
}

/// « 12 340 », par milliers.
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push('\u{202f}');
        }
        out.push(digit);
    }
    out
}

impl Shell {
    /// Le service sait-il le faire ? Demandé à chaque recherche : il a pu changer.
    pub(super) fn can(&self, feature: &str) -> bool {
        debug_assert!(FEATURES.contains(&feature));
        let announced = self.hello.as_ref().map(|it| &it.search_features);
        announced.is_some_and(|it| it.iter().any(|it| it == feature))
    }

    /// La demande de ces mots, avec ce que ce service sait en faire.
    pub(super) fn wanted(&self, query: String) -> Params {
        let mut asked = Params {
            query,
            limit: Some(RESULTS),
            sort: if self.newest {
                Sort::Date
            } else {
                Sort::Relevance
            },
            places: self.can("places"),
            ..Params::default()
        };
        self.refine(&mut asked);
        asked
    }

    /// Lance la recherche saisie.
    pub(super) fn run_search(&mut self) {
        if self.query.trim() != self.found.said.asked.query {
            self.refining.other_text();
        }
        // Le plus pertinent d'abord : par date, un message auquel il manque un mot n'y est pas.
        self.run_search_as(false);
    }

    /// La même, dans cet ordre.
    pub(super) fn run_search_as(&mut self, newest: bool) {
        let query = self.query.trim().to_owned();
        if !self.understands() {
            self.give_up_choices();
        }
        if query.is_empty() && !self.has_choices() {
            self.results = None;
            self.searching = None;
            return;
        }
        // Une recherche se lit dans la liste : depuis la file ou l'activité, elle y ramène.
        self.view = View::Messages;
        self.reader_front = false;
        self.fresh_search = true;
        self.newest = newest;
        self.ask_search(self.wanted(query));
    }

    /// Demande une recherche, sans rien changer à ce qu'on regarde.
    pub(super) fn ask_search(&mut self, asked: Params) {
        self.searching = Some(asked.clone());
        self.worker
            .ask(crate::worker::Request::Search(Box::new(asked)));
    }

    /// La réponse à une recherche.
    pub(super) fn searched_for(&mut self, asked: Params, answer: Recollected) {
        if asked.after.is_some() {
            self.more_arrived(&asked, answer);
            return;
        }
        // On est passé à autre chose : un dossier, une autre recherche, ou un autre ordre.
        if self.searching.take_if(|it| *it == asked).is_none() {
            return;
        }
        // Il l'annonçait et ne l'a pas fait : la liste n'est pas filtrée, et ne se donne pas pour telle.
        if asked.is_asked() && answer.search_available && answer.interpretation.is_none() {
            if let Some(hello) = &mut self.hello {
                hello.search_features.clear();
            }
            self.give_up_choices();
            if asked.query.is_empty() {
                self.clear_search();
                return;
            }
        }
        if self.bench_state.phase == Phase::Probing {
            self.probe.search = Some("servi");
        }
        self.wait_for_the_meaning(&asked, answer.semantic.as_ref());
        // Demandée d'un geste, la même recherche se montre comme une autre : il y a peut-être du neuf.
        let by_hand = std::mem::take(&mut self.fresh_search);
        let again = !by_hand && self.results.is_some() && self.found.said.asked == asked;
        if again && self.found.said.pages > 1 && !self.found.said.renewing {
            // La reprise du sens : la suite déjà lue reste, seul ce qu'il a trouvé s'y ajoute.
            self.semantic = answer.semantic;
            let hidden = |it: &FoundRow| self.moving.hides(None, it.row.id);
            let near = answer.by_meaning.into_iter().filter(|it| !hidden(it));
            let mut rows = self.results.take().unwrap_or_default();
            let said = &mut self.found.said;
            for it in near {
                said.places.insert(it.row.id, it.places);
                said.meaning.push(it.row);
            }
            said.let_the_meaning_in(&mut rows);
            self.show_results(rows);
            return;
        }
        self.to_top |= by_hand;
        self.searched.clone_from(&asked.query);
        self.semantic = answer.semantic;
        self.found.cut = answer.truncated;
        let complete = answer.complete.unwrap_or_default();
        let mut said = Said {
            understood: answer.interpretation,
            answered: [
                complete,
                answer.total.unwrap_or_default().saturating_sub(complete),
            ],
            exact: answer.total_exact,
            next: answer.next,
            pages: 1,
            renewed: again && (self.found.said.renewing || self.found.said.renewed),
            asked,
            ..Said::default()
        };
        let mut rows = said.take(answer.rows);
        for it in answer.by_meaning {
            said.places.insert(it.row.id, it.places);
            said.meaning.push(it.row);
        }
        said.let_the_meaning_in(&mut rows);
        rows.retain(|it| !self.moving.hides(None, it.id));
        self.learn_the_order(said.asked.sort == Sort::Date, &rows);
        self.found.said = said;
        // Sans index, rien n'a été cherché : la liste le dit, avec le geste.
        self.show_results(if answer.search_available {
            rows
        } else {
            Vec::new()
        });
        self.search_broken = !answer.search_available;
        if !self.search_broken {
            self.remember_search();
        }
    }

    /// Demande la suite des résultats.
    pub(super) fn ask_for_more(&mut self) {
        if self.searching.is_some() || self.offline.is_some() || !self.found.said.continues() {
            return;
        }
        let said = &mut self.found.said;
        let asked = Params {
            after: said.next.clone(),
            ..said.asked.clone()
        };
        said.more = Some(asked.clone());
        self.worker
            .ask(crate::worker::Request::Search(Box::new(asked)));
    }

    /// La suite est arrivée, pour la liste affichée ou pour une autre.
    fn more_arrived(&mut self, asked: &Params, answer: Recollected) {
        let said = &mut self.found.said;
        if said.more.take_if(|it| it == asked).is_none() {
            return;
        }
        let Some(mut rows) = self.results.take() else {
            return;
        };
        said.next = answer.next;
        said.pages += 1;
        let moving = &self.moving;
        let page = said.take(answer.rows).into_iter();
        rows.extend(page.filter(|it| !moving.hides(None, it.id)));
        said.let_the_meaning_in(&mut rows);
        self.found.cut = answer.truncated;
        self.show_results(rows);
    }

    /// La suite n'est pas venue. Refusée, c'est que le service ne garde plus cette liste : elle se
    /// redemande du début, une fois. Coupée, elle se redemandera quand il sera revenu.
    pub(super) fn more_lost(&mut self, asked: &Params, message: String, transport: bool) {
        if transport {
            self.offline = Some(message.clone());
        }
        let said = &mut self.found.said;
        if said.more.take_if(|it| it == asked).is_none() || transport {
            return;
        }
        if said.renewed {
            said.lost = Some(message);
            return;
        }
        // Une autre recherche est déjà partie, ou celle-ci n'est plus à l'écran : rien à refaire.
        if self.searching.is_some() || self.results.is_none() {
            return;
        }
        said.renewing = true;
        let first = said.asked.clone();
        self.ask_search(first);
    }

    /// Une recherche n'a pas abouti. Si c'était la liste redemandée du début, sa suite manque pour de
    /// bon : la redemander encore serait une boucle. Coupée, elle reprend quand le service revient.
    pub(super) fn search_failed(&mut self, message: &str, transport: bool) {
        let said = &mut self.found.said;
        if std::mem::take(&mut said.renewing) && !transport {
            said.lost = Some(message.to_owned());
        }
        self.choices_refused();
    }

    /// Pourquoi la suite manque, et de quoi la redemander.
    pub(super) fn lost_line(&mut self, ui: &mut egui::Ui) {
        let Some(why) = self
            .found
            .said
            .lost
            .as_ref()
            .filter(|_| self.results.is_some())
        else {
            return;
        };
        let text = format!("⚠ La suite de la liste n'a pas pu être lue : {why}");
        if super::list::trouble(ui, text) {
            self.found.said.lost = None;
            self.found.said.renewed = false;
            self.ask_for_more();
        }
    }

    /// Le sens démarrait : la même recherche est refaite dans une seconde, tant que la saisie n'a pas
    /// changé — trente fois au plus, le temps d'un chargement lent.
    fn wait_for_the_meaning(&mut self, asked: &Params, semantic: Option<&dto::Semantic>) {
        let starting = semantic.is_some_and(|it| it.state == dto::SemanticState::Starting);
        self.semantic_retry = match self.semantic_retry.take() {
            _ if !starting => None,
            Some((_, again, left)) if again == *asked => {
                (left > 0).then(|| (Instant::now() + SEMANTIC_RETRY, again, left))
            }
            _ => Some((Instant::now() + SEMANTIC_RETRY, asked.clone(), 30)),
        };
    }

    /// Où ce résultat est rangé, tel que sa ligne le dit : « Atelier, Corbeille ». `tight` : la liste a
    /// un message à côté d'elle, et le dossier passe avant le compte.
    ///
    /// La boîte de réception ne se dit pas : c'est là qu'on s'attend à le trouver.
    pub(super) fn place_of(&self, id: i64, tight: bool) -> Option<String> {
        let place = self.found.said.places.get(&id)?.first()?;
        let folder = if place.kind == "inbox" {
            String::new()
        } else {
            let known = self.folders.iter().find(|it| it.id == place.folder);
            known.map_or_else(
                || crate::side::leaf(&place.path).to_owned(),
                |it| crate::side::label(it, &self.folders),
            )
        };
        if !self.names.several() || (tight && !folder.is_empty()) {
            return Some(folder);
        }
        let account = self.names.short(Some(place.account_id), &place.account);
        Some(match folder.is_empty() {
            true => account.to_owned(),
            false => format!("{account}, {folder}"),
        })
    }
}

/// Ce que les essais disent à la place du service.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(super) mod tests {
    use super::*;
    use crate::worker::Reply;

    /// La demande d'un service qui n'annonce rien.
    pub fn plain(query: &str, newest: bool) -> Params {
        Params {
            query: query.to_owned(),
            limit: Some(RESULTS),
            sort: if newest { Sort::Date } else { Sort::Relevance },
            ..Params::default()
        }
    }

    /// La réponse d'un service ancien, telle qu'elle arrive : la forme d'avant, lue par le contrat
    /// d'aujourd'hui.
    pub fn old_answer(query: &str, newest: bool, results: &dto::Results) -> Reply {
        let results = serde_json::from_value(serde_json::to_value(results).unwrap()).unwrap();
        Reply::Search {
            asked: Box::new(plain(query, newest)),
            results: Box::new(results),
        }
    }
}
