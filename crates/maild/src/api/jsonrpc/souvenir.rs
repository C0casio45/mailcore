//! `search.query` pour un client qui demande à être compris : voir `mailapi::souvenir`.
//!
//! La boîte n'est prise que le temps de copier une poignée sur l'index. Le carnet, les dossiers et
//! les lignes se lisent par une connexion SQLite à part, en lecture seule.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use mailapi::jsonrpc::{self, Error};
use mailapi::souvenir::{self, Excerpt, Excerpts, ExcerptsParams, List, Params, Recollected};
use mailcore::Store;
use serde_json::Value;

use super::{Api, encode, held};

/// Le temps donné aux extraits d'une demande. Ceux qui restent sont rendus à redemander.
const PATIENCE: Duration = Duration::from_millis(300);

/// Combien de listes attendent leur page suivante. Une liste pleine pèse moins de cent kilo-octets.
const KEPT: usize = 16;

/// Ce que ces recherches gardent d'une demande à l'autre.
#[derive(Default)]
pub(super) struct Shelf {
    /// La connexion à part, ouverte à la première demande.
    store: Mutex<Option<Store>>,
    lists: Mutex<Lists>,
    /// Celle des extraits, à eux : ils lisent des messages entiers, et une recherche n'attend pas
    /// derrière. Son verrou n'en laisse passer qu'une demande à la fois.
    messages: Arc<tokio::sync::Mutex<Option<Store>>>,
}

#[derive(Default)]
struct Lists {
    last: u64,
    kept: VecDeque<(u64, Arc<List>)>,
}

impl Shelf {
    /// Range une liste, et rend son numéro. La plus ancienne sort.
    fn keep(&self, list: &Arc<List>) -> u64 {
        let mut lists = lock(&self.lists);
        if lists.last == 0 {
            // Un curseur d'avant un redémarrage ne doit pas désigner une liste d'aujourd'hui.
            lists.last = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(1, |it| u64::try_from(it.as_micros()).unwrap_or(1));
        }
        lists.last += 1;
        let number = lists.last;
        lists.kept.push_back((number, Arc::clone(list)));
        while lists.kept.len() > KEPT {
            lists.kept.pop_front();
        }
        number
    }

    /// La liste d'un curseur, et où elle reprend. Une liste relue redevient la plus récente.
    fn find(&self, cursor: &str) -> Result<(u64, Arc<List>, usize), Error> {
        let (number, from) = cursor
            .split_once('-')
            .and_then(|(number, from)| Some((number.parse::<u64>().ok()?, from.parse().ok()?)))
            .ok_or_else(|| Error::invalid_params("curseur illisible"))?;
        let mut lists = lock(&self.lists);
        let at = lists.kept.iter().position(|(kept, _)| *kept == number);
        let Some(found) = at.and_then(|at| lists.kept.remove(at)) else {
            return Err(Error::new(
                souvenir::EXPIRED,
                "cette liste n'est plus gardée : refaire la recherche",
            ));
        };
        let list = Arc::clone(&found.1);
        lists.kept.push_back(found);
        Ok((number, list, from))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Api {
    /// Une page de `search.query`, comprise.
    pub(super) async fn recollect(&self, params: Value) -> Result<Value, Error> {
        let params: Params = serde_json::from_value(params).map_err(Error::invalid_params)?;
        if let Some(cursor) = params.after.clone() {
            let shelf = Arc::clone(&self.shelf);
            let page = self
                .apart(move |mailbox| {
                    let (number, list, from) = shelf.find(&cursor)?;
                    if !list.answers(&params) {
                        return Err(Error::invalid_params(
                            "ce curseur est d'une autre recherche",
                        ));
                    }
                    shelf.read(mailbox, |store| {
                        souvenir::page(store, &list, from, |to| format!("{number}-{to}"))
                    })
                })
                .await?;
            return encode(&page);
        }

        self.index_ready().await;
        let shelf = Arc::clone(&self.shelf);
        let asked = params.clone();
        let (mut page, found) = self
            .apart(move |mailbox| {
                let search = held(mailbox).search_handle();
                let Some(searcher) = search.searcher() else {
                    return Ok((nothing(), None));
                };
                let clock = souvenir::clock(asked.zone.as_deref(), asked.utc_offset)?;
                shelf.read(mailbox, |store| {
                    let (list, found) = souvenir::list(searcher, store, &clock, &asked)?;
                    let list = Arc::new(list);
                    let page = souvenir::page(store, &list, 0, |to| {
                        format!("{}-{to}", shelf.keep(&list))
                    })?;
                    let meaning = souvenir::meaning_of(&asked, &list);
                    Ok((page, Some((search.clone(), found, meaning))))
                })
            })
            .await?;

        // Le sens attend un autre processus : jamais sous un verrou — voir `hybrid_search`.
        let operators = mailvec::search::uses_operators(&params.query);
        let mut failure = None;
        if let (Some(engine), Some((search, found, Some(meaning)))) = (self.semantic.clone(), found)
        {
            let depth = mailvec::search::depth(mailvec::search::DEPTH, params.page());
            let ranked = tokio::task::spawn_blocking(move || engine.ranked(&meaning, depth)).await;
            match ranked.unwrap_or(Err(crate::semantic::Unavailable::Failed)) {
                Err(why) => failure = Some(why),
                Ok(near) => {
                    let shelf = Arc::clone(&self.shelf);
                    page.by_meaning = self
                        .apart(move |mailbox| {
                            let Some(searcher) = search.searcher() else {
                                return Ok(Vec::new());
                            };
                            shelf.read(mailbox, |store| {
                                souvenir::by_meaning(searcher, store, &found, &near)
                            })
                        })
                        .await?;
                }
            }
            page.semantic = self.describe_semantic(Some(failure), operators);
        } else {
            page.semantic = self.describe_semantic(None, operators);
        }
        encode(&page)
    }

    /// `search.excerpts` : le passage à montrer sous chaque résultat.
    ///
    /// La boîte n'est prise que pour une poignée sur l'index. Un message qui fait paniquer une
    /// bibliothèque ne montre rien, et les autres si ; le journal n'en garde que l'endroit du code.
    pub(super) async fn excerpts(&self, params: Value) -> Result<Value, Error> {
        let params: ExcerptsParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        if params.ids.len() > souvenir::EXCERPTS {
            return Err(Error::invalid_params(format!(
                "{} messages au plus",
                souvenir::EXCERPTS
            )));
        }
        self.index_ready().await;
        // Attendu ici, pas sur un fil : un client parti ne laisse personne derrière lui.
        let mut slot = Arc::clone(&self.shelf.messages).lock_owned().await;
        let said = self
            .apart(move |mailbox| {
                let search = held(mailbox).search_handle();
                let mut out = Excerpts::default();
                let Some(searcher) = search.searcher() else {
                    out.pending = params.ids;
                    return Ok(out);
                };
                let mut marker = searcher
                    .marker(&params.words)
                    .map_err(|_| Error::invalid_params("trop de mots"))?;
                if marker.is_empty() {
                    out.excerpts = params.ids.into_iter().map(nothing_in).collect();
                    return Ok(out);
                }
                if slot.is_none() {
                    let root = held(mailbox).store().root().to_owned();
                    *slot = Some(Store::open_reader(&root).map_err(mailapi::dispatch::opaque)?);
                }
                let Some(store) = slot.as_ref() else {
                    return Err(Error::new(jsonrpc::INTERNAL_ERROR, "store illisible"));
                };
                let started = Instant::now();
                for id in params.ids {
                    // Le premier est toujours regardé : redemander les autres avance à chaque fois.
                    if !out.excerpts.is_empty() && started.elapsed() > PATIENCE {
                        out.pending.push(id);
                        continue;
                    }
                    let look = || marker.look(store, mailcore::MessageId(id));
                    out.excerpts.push(
                        catch_unwind(AssertUnwindSafe(look))
                            .map_or_else(|_| nothing_in(id), |seen| Excerpt::new(id, seen)),
                    );
                }
                Ok(out)
            })
            .await?;
        encode(&said)
    }

    /// La réponse d'avant, et où chaque message est rangé : sans la boîte, une lecture par ligne.
    ///
    /// Des dossiers illisibles ne coûtent pas la recherche : les lignes n'en disent rien, comme celles
    /// d'un démon plus ancien.
    pub(super) async fn with_places(&self, mut found: Value) -> Value {
        let ids: Vec<Option<i64>> = found["rows"]
            .as_array()
            .map(|rows| rows.iter().map(|it| it["id"].as_i64()).collect())
            .unwrap_or_default();
        let shelf = Arc::clone(&self.shelf);
        let read = self
            .apart(move |mailbox| {
                shelf.read(mailbox, |store| {
                    ids.iter()
                        .map(|id| id.map_or(Ok(Vec::new()), |id| souvenir::places(store, id)))
                        .collect::<Result<Vec<_>, Error>>()
                })
            })
            .await;
        let places = match read {
            Ok(places) => places,
            Err(error) => {
                tracing::warn!(
                    code = error.code,
                    "les dossiers des résultats ne se lisent pas"
                );
                return found;
            }
        };
        if let Some(rows) = found["rows"].as_array_mut() {
            for (row, places) in rows.iter_mut().zip(places) {
                if let (Some(row), Ok(places)) = (row.as_object_mut(), encode(&places))
                    && places.as_array().is_some_and(|it| !it.is_empty())
                {
                    row.insert("places".to_owned(), places);
                }
            }
        }
        found
    }
}

impl Shelf {
    /// Lit le store par la connexion à part. La boîte n'est prise que pour en connaître la place, à
    /// la première demande.
    fn read<T>(
        &self,
        mailbox: &Mutex<mailcore::Mailbox>,
        action: impl FnOnce(&Store) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let mut slot = lock(&self.store);
        if slot.is_none() {
            let root = held(mailbox).store().root().to_owned();
            *slot = Some(Store::open_reader(&root).map_err(mailapi::dispatch::opaque)?);
        }
        match slot.as_ref() {
            Some(store) => action(store),
            None => Err(Error::new(jsonrpc::INTERNAL_ERROR, "store illisible")),
        }
    }
}

fn nothing_in(id: i64) -> Excerpt {
    Excerpt {
        id,
        ..Excerpt::default()
    }
}

/// Sans index : une liste vide, et `search_available` le dit.
fn nothing() -> Recollected {
    Recollected {
        rows: Vec::new(),
        count: 0,
        truncated: false,
        search_available: false,
        semantic: None,
        interpretation: None,
        total: None,
        total_exact: false,
        complete: None,
        next: None,
        by_meaning: Vec::new(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// La **première** page non plus ne tient pas la boîte pendant qu'elle calcule : retenue au milieu,
    /// elle laisse répondre une autre demande. Le contrôle : elle est bien partie, et finit ensuite.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_first_page_does_not_hold_the_mailbox_while_it_computes() {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        let mailbox = Arc::new(Mutex::new(mailcore::Mailbox::open(&root).unwrap()));
        let jobs = crate::jobs::Jobs::start(
            Arc::clone(&mailbox),
            root,
            crate::jobs::Sources::new(Vec::new()),
        );
        let api = Api::new(Arc::clone(&mailbox), jobs);
        let ask = serde_json::json!({"query": "facture de Paul", "interpret": true});
        // La connexion à part s'ouvre à la première demande, qui prend la boîte pour en lire la place.
        api.recollect(ask.clone()).await.unwrap();

        // Tout le calcul se fait derrière ce verrou-ci : le tenir l'arrête en plein milieu.
        let shelf = Arc::clone(&api.shelf);
        let (stopped, wait) = std::sync::mpsc::channel();
        let (free, freed) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _store = lock(&shelf.store);
            stopped.send(()).unwrap();
            let _ = freed.recv();
        });
        wait.recv().unwrap();
        let searching = {
            let api = api.clone();
            tokio::spawn(async move { api.recollect(ask).await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !searching.is_finished(),
            "la recherche n'est pas passée par là"
        );
        let read = mailapi::jsonrpc::Request {
            jsonrpc: None,
            id: Some(serde_json::json!(1)),
            method: mailapi::method::FOLDERS_LIST.to_owned(),
            params: Value::Null,
        };
        let other = tokio::time::timeout(Duration::from_secs(10), api.handle(read)).await;
        free.send(()).unwrap();
        holder.join().unwrap();
        assert!(other.is_ok(), "la boîte était tenue pendant le calcul");
        searching.await.unwrap().unwrap();
    }
}
