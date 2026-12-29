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
use std::time::Instant;

use mailapi::dispatch::Sort;
use mailapi::dto;
use mailapi::souvenir::{FEATURES, Params, Place, Recollected};

use super::{Phase, SEMANTIC_RETRY, Shell, View};

/// Combien de messages une réponse rend.
pub(super) const RESULTS: usize = 200;

/// Ce que le service a dit de la liste affichée. Gardé quand une ligne part ou revient.
#[derive(Debug, Default)]
pub(super) struct Said {
    /// La demande dont c'est la réponse.
    pub(super) asked: Params,
    /// Où chaque message est rangé, le dossier le plus parlant d'abord. Vide d'un service ancien.
    pub(super) places: HashMap<i64, Vec<Place>>,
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
        Params {
            query,
            limit: Some(RESULTS),
            sort: if self.newest {
                Sort::Date
            } else {
                Sort::Relevance
            },
            places: self.can("places"),
            ..Params::default()
        }
    }

    /// Lance la recherche saisie.
    pub(super) fn run_search(&mut self) {
        let query = self.query.trim().to_owned();
        if query.is_empty() {
            self.results = None;
            self.searching = None;
            return;
        }
        // Une recherche se lit dans la liste : depuis la file ou l'activité, elle y ramène.
        self.view = View::Messages;
        self.reader_front = false;
        self.fresh_search = true;
        // Le plus pertinent d'abord : par date, un message auquel il manque un mot n'y est pas.
        self.newest = false;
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
        // On est passé à autre chose : un dossier, une autre recherche, ou un autre ordre.
        if self.searching.take_if(|it| *it == asked).is_none() {
            return;
        }
        if self.bench_state.phase == Phase::Probing {
            self.probe.search = Some("servi");
        }
        self.wait_for_the_meaning(&asked, answer.semantic.as_ref());
        self.to_top |= std::mem::take(&mut self.fresh_search);
        self.searched.clone_from(&asked.query);
        self.semantic = answer.semantic;
        self.found.cut = answer.truncated;
        let mut places = HashMap::new();
        let mut rows = Vec::with_capacity(answer.rows.len());
        for it in answer.rows {
            if !it.places.is_empty() {
                places.insert(it.row.id, it.places);
            }
            rows.push(it.row);
        }
        rows.retain(|it| !self.moving.hides(None, it.id));
        self.learn_the_order(asked.sort == Sort::Date, &rows);
        self.found.said = Said { asked, places };
        // Sans index, rien n'a été cherché : la liste le dit, avec le geste.
        self.show_results(if answer.search_available {
            rows
        } else {
            Vec::new()
        });
        self.search_broken = !answer.search_available;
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
