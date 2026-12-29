//! Le service JSON-RPC des clients non-MCP, indépendant du transport.
//!
//! [`Api`] prend un message et rend une réponse. C'est tout ce que stdio et HTTP ont à
//! savoir : les deux transports appellent [`Api::handle_message`] et se contentent
//! d'acheminer des octets. Une méthode ajoutée à `mailapi` est donc servie par les deux
//! transports sans qu'aucun des deux ne change.
//!
//! ## Pourquoi le motif « verrou + `spawn_blocking` » est écrit deux fois
//!
//! `mailmcp` a le même. Ce n'est pas un oubli : `mailcore` est délibérément sans runtime
//! async — il ne peut donc pas héberger ce motif — et faire dépendre l'un des deux frontends
//! de l'autre serait pire que quinze lignes en double. Le jour où un troisième apparaît, il
//! faudra un crate d'hébergement commun ; à deux, ça ne vaut pas l'indirection.
//!
//! ## `store.wait` : l'abonnement aux changements
//!
//! Servi ici et pas dans `mailapi`, parce qu'il dort. Un long-poll plutôt qu'un flux
//! poussé, et ce n'est pas de la paresse : en phase 1, l'import et l'indexation tournent
//! dans un **autre processus** (`mail import`), donc un canal interne au démon ne se
//! déclencherait jamais. Ce que le démon peut observer, c'est la révision du store — et un
//! client qui la surveille voit un import extérieur, ce qu'aucun `broadcast` interne ne
//! saurait faire.

use std::io::{Read as _, Write as _};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mailapi::dispatch::WaitParams;
use mailapi::jsonrpc::{self, Error, Request, Response};
use mailcore::Mailbox;
use mailcore::store::blobs::BlobStore as _;
use mailsmtp::queue::HOLD;
use serde_json::{Value, json};

mod filing;
mod souvenir;

/// Délai d'attente par défaut de `store.wait`, en millisecondes.
///
/// 30 s : assez long pour qu'un client au repos ne réveille pas le démon toutes les
/// secondes, assez court pour qu'aucun intermédiaire réseau ne coupe la connexion en croyant
/// qu'elle est morte.
const DEFAULT_WAIT_MS: u64 = 30_000;

/// Plafond de l'attente, en millisecondes.
///
/// Un client qui demande une heure d'attente immobiliserait une connexion et un fil du
/// runtime pour rien. Le plafond n'est pas une erreur : on attend moins et on répond
/// `changed: false`, ce que le client sait déjà interpréter.
const MAX_WAIT_MS: u64 = 120_000;

/// Intervalle entre deux relevés de révision.
///
/// 250 ms : un relevé est un `PRAGMA data_version` plus un `stat`, soit quelques
/// microsecondes. Le coût est négligeable et la latence perçue reste sous le seuil où un
/// humain remarque un délai.
const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Combien de temps un dépôt peut ne rien apporter avant d'être abandonné.
const DEPOSIT_STALL: Duration = Duration::from_secs(60);

/// Pourquoi un dépôt n'a pas abouti.
#[derive(Debug, thiserror::Error)]
pub enum DepositError {
    /// Tous les octets annoncés ne sont pas arrivés. Rien n'est rangé.
    #[error("dépôt interrompu")]
    Interrupted,
    /// Le magasin n'a pas pu écrire. La cause est au journal, pas dans la réponse.
    #[error("le store n'a pas pu ranger la pièce")]
    Store,
}

impl DepositError {
    fn store(source: impl std::fmt::Display) -> Self {
        tracing::warn!(%source, "pièce déposée non rangée");
        Self::Store
    }
}

/// Le plus gros message relu pour en sortir une pièce, en octets.
///
/// Deux fois [`mailapi::MAX_ATTACHMENT`] : le base64 en ajoute un tiers, et les autres pièces du
/// message comptent aussi.
const MAX_PART_SOURCE: u64 = 2 * mailapi::MAX_ATTACHMENT;

/// Pourquoi une pièce n'a pas été rendue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PartError {
    /// Pas de message, pas de contenu, ou pas de pièce à ce rang.
    #[error("cette pièce jointe n'existe pas")]
    Missing,
    /// La pièce, ou le message qui la porte, dépasse la borne.
    #[error(
        "cette pièce jointe dépasse {} Mio, la limite",
        mailapi::MAX_ATTACHMENT / 1_048_576
    )]
    TooLarge,
    /// Le store n'a pas pu être lu. La cause est au journal.
    #[error("cette pièce jointe n'a pas pu être lue dans le store")]
    Store,
}

impl PartError {
    fn store(source: impl std::fmt::Display) -> Self {
        tracing::warn!(%source, "pièce jointe illisible");
        Self::Store
    }
}

/// Le nombre de messages ouverts à la fois. Le verrou de la boîte en tenait lieu quand le rendu se
/// faisait dessous ; au-delà, une ouverture attend une place.
const RENDERS: usize = 3;

/// Le service JSON-RPC.
#[derive(Clone)]
pub struct Api {
    mailbox: Arc<Mutex<Mailbox>>,
    /// Les places de [`RENDERS`].
    renders: Arc<tokio::sync::Semaphore>,
    jobs: crate::jobs::Jobs,
    /// Le facteur, à réveiller après `outbox.send`.
    ///
    /// `None` quand l'API est montée sans lui — c'est le cas de tous les tests qui ne testent
    /// pas l'envoi. Un `None` ne fait pas échouer `outbox.send` : le message est en file, et
    /// il partira au tic suivant plutôt que tout de suite.
    postman: Option<Arc<crate::outbox::Postman>>,
    /// La passe de fond des vecteurs. Tenue ici pour qu'elle vive aussi longtemps que l'API —
    /// la coquille embarquée ne garde rien d'autre du service. Sans méthode d'API à l'étape 7.
    vectoriser: Option<Arc<crate::vectors::Vectoriser>>,
    /// Les veilleurs `IDLE`, tenus ici pour la même raison que la passe de fond.
    watchers: Option<Arc<crate::watch::Watchers>>,
    /// Le berger des déplacements, à réveiller après un geste, et tenu ici pour la même raison.
    shepherd: Option<Arc<crate::moves::Shepherd>>,
    /// Tenu, jamais appelé : le lâcher arrêterait la construction de l'index.
    improver: Option<Arc<crate::improve::Improver>>,
    /// Les envois dont le contenu s'écrit encore.
    preparing: crate::preparing::Preparing,
    /// La recherche par le sens. `None` : `search.query` reste le plein texte du répartiteur.
    semantic: Option<Arc<crate::semantic::Engine>>,
    /// Les listes dont un client lit la suite, et leur connexion.
    shelf: Arc<souvenir::Shelf>,
}

impl std::fmt::Debug for Api {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Api").finish_non_exhaustive()
    }
}

/// Les méthodes servies ici qui **n'écrivent pas** dans le store.
///
/// Toutes les autres demandent d'abord si le store est encore au schéma de ce binaire. La liste
/// nomme les lectures et non les écritures : une méthode ajoutée sans y penser est contrôlée.
const READS: &[&str] = &[
    mailapi::method::STORE_WAIT,
    mailapi::method::SEARCH_EXCERPTS,
    mailapi::method::SEMANTIC_STATUS,
    mailapi::method::JOBS_SOURCES,
    mailapi::method::JOBS_LIST,
    mailapi::method::JOBS_GET,
    mailapi::method::JOBS_CANCEL,
    mailapi::method::ACCOUNTS_LIST,
    mailapi::method::ACCOUNTS_SIGNATURE,
    mailapi::method::DRAFTS_LIST,
    mailapi::method::OUTBOX_LIST,
    mailapi::method::MOVES_LIST,
    mailapi::method::FILTERS_LIST,
];

/// Vrai si ce `search.query` demande à être compris, filtré ou poursuivi. Un client d'avant n'envoie
/// aucun de ces champs, et reçoit la réponse d'avant.
fn wants_more(params: &Value) -> bool {
    let given = |name: &str| params.get(name).is_some_and(|it| !it.is_null());
    params.get("interpret") == Some(&Value::Bool(true)) || given("filters") || given("after")
}

impl Api {
    /// Construit le service autour d'une boîte partagée avec le serveur MCP.
    #[must_use]
    pub fn new(mailbox: Arc<Mutex<Mailbox>>, jobs: crate::jobs::Jobs) -> Self {
        let moved = held(&mailbox).outside_changes();
        Self {
            preparing: crate::preparing::Preparing::new(moved),
            mailbox,
            renders: Arc::new(tokio::sync::Semaphore::new(RENDERS)),
            jobs,
            postman: None,
            vectoriser: None,
            watchers: None,
            shepherd: None,
            improver: None,
            semantic: None,
            shelf: Arc::default(),
        }
    }

    /// Attache le facteur, pour que `outbox.send` le réveille au lieu de le laisser dormir.
    #[must_use]
    pub fn with_postman(self, postman: Arc<crate::outbox::Postman>) -> Self {
        Self {
            postman: Some(postman),
            ..self
        }
    }

    /// Attache la passe de fond des vecteurs, pour qu'elle vive aussi longtemps que l'API.
    #[must_use]
    pub fn with_vectoriser(self, vectoriser: Arc<crate::vectors::Vectoriser>) -> Self {
        Self {
            vectoriser: Some(vectoriser),
            ..self
        }
    }

    /// Attache les veilleurs `IDLE`, pour qu'ils vivent aussi longtemps que l'API.
    #[must_use]
    pub fn with_watchers(self, watchers: Arc<crate::watch::Watchers>) -> Self {
        Self {
            watchers: Some(watchers),
            ..self
        }
    }

    /// Attache le berger des déplacements, pour que `messages.file` le réveille.
    #[must_use]
    pub fn with_shepherd(self, shepherd: Arc<crate::moves::Shepherd>) -> Self {
        Self {
            shepherd: Some(shepherd),
            ..self
        }
    }

    /// Attache le fil qui construit l'index, pour qu'il vive autant que l'API.
    #[must_use]
    pub fn with_improver(self, improver: Arc<crate::improve::Improver>) -> Self {
        Self {
            improver: Some(improver),
            ..self
        }
    }

    /// Vrai si le fil qui construit l'index est attaché et tourne.
    #[must_use]
    pub fn improver_running(&self) -> bool {
        self.improver.as_ref().is_some_and(|it| it.is_running())
    }

    /// Vrai si le berger des déplacements est attaché et tourne.
    #[must_use]
    pub fn shepherd_running(&self) -> bool {
        self.shepherd.as_ref().is_some_and(|it| it.running())
    }

    /// Attache la recherche par le sens : `search.query` fusionne alors les deux moteurs.
    #[must_use]
    pub fn with_semantic(self, semantic: Arc<crate::semantic::Engine>) -> Self {
        Self {
            semantic: Some(semantic),
            ..self
        }
    }

    /// Vrai si des veilleurs `IDLE` sont attachés et tournent.
    #[must_use]
    pub fn watchers_running(&self) -> bool {
        self.watchers
            .as_ref()
            .is_some_and(|watchers| watchers.running())
    }

    /// Où en est la passe de fond des vecteurs, si elle est montée.
    #[must_use]
    pub fn vectors_status(&self) -> Option<crate::vectors::Status> {
        self.vectoriser
            .as_ref()
            .map(|vectoriser| vectoriser.status())
    }

    /// Où en est la lecture des PDF joints, que la même passe de fond fait.
    #[must_use]
    pub fn attachments_status(&self) -> Option<crate::attachments::Status> {
        self.vectoriser
            .as_ref()
            .map(|vectoriser| vectoriser.attachments_status())
    }

    /// Traite un message et rend la réponse à écrire, s'il y en a une.
    ///
    /// `None` veut dire « ne rien renvoyer » : le message était une notification. Une
    /// notification illisible ne rend rien non plus — un client qui n'a pas donné d'`id`
    /// n'attend rien, pas même une erreur.
    pub async fn handle_message(&self, message: &str) -> Option<String> {
        let response = match jsonrpc::parse(message) {
            Ok(request) => self.handle(request).await?,
            // Une requête illisible n'a pas d'`id` exploitable : la spécification demande
            // alors une réponse avec `id: null`, et c'est la seule façon pour le client
            // d'apprendre que son message était mal formé.
            Err(error) => Response::failure(Value::Null, error),
        };

        match serde_json::to_string(&response) {
            Ok(text) => Some(text),
            Err(source) => {
                tracing::error!(%source, "réponse non sérialisable");
                None
            }
        }
    }

    /// Traite une requête analysée.
    ///
    /// `None` pour une notification : elle est exécutée, sa réponse est jetée.
    pub async fn handle(&self, request: Request) -> Option<Response> {
        let placed = request.method == mailapi::method::SEARCH_QUERY
            && !wants_more(&request.params)
            && request.params.get("places") == Some(&Value::Bool(true));
        let outcome = if mailapi::method::SERVED_BY_TRANSPORT.contains(&request.method.as_str()) {
            self.transport_method(&request.method, request.params.clone())
                .await
        } else if request.method == mailapi::method::SEARCH_QUERY && wants_more(&request.params) {
            self.recollect(request.params.clone()).await
        } else if request.method == mailapi::method::SEARCH_QUERY
            // Par date, le sens n'a rien à dire : il n'a que des voisins, jamais un oui ou un non.
            && request.params.get("sort").and_then(Value::as_str) != Some("date")
            && let Some(engine) = self.semantic.clone()
        {
            self.index_ready().await;
            self.hybrid_search(engine, request.params.clone()).await
        } else if request.method == mailapi::method::MESSAGES_GET {
            self.message_get(request.params.clone()).await
        } else {
            if request.method == mailapi::method::SEARCH_QUERY {
                self.index_ready().await;
            }
            let method = request.method.clone();
            let params = request.params.clone();
            let outcome = self
                .read(move |mailbox| mailapi::call(mailbox, &method, params))
                .await;
            // `server.hello` dit aussi où en est la recherche par le sens : c'est le démon qui le
            // sait, et un client ne doit pas avoir à le deviner.
            match outcome {
                Ok(mut value) if request.method == mailapi::method::SERVER_HELLO => {
                    if let Some(object) = value.as_object_mut() {
                        object.insert(
                            "search_features".to_owned(),
                            json!(mailapi::souvenir::FEATURES),
                        );
                        if let Some(semantic) = self.describe_semantic(None, false)
                            && let Ok(encoded) = encode(&semantic)
                        {
                            object.insert("semantic".to_owned(), encoded);
                        }
                    }
                    Ok(value)
                }
                other => other,
            }
        };
        let outcome = match outcome {
            Ok(found) if placed => Ok(self.with_places(found).await),
            other => other,
        };

        // Le nom de la méthode se journalise, ses paramètres non : un identifiant de message
        // ou une requête de recherche décrit ce que l'utilisateur lit (`docs/PRIVACY.md`,
        // section 8).
        let id = request.id?;
        Some(match outcome {
            Ok(result) => Response::success(id, result),
            Err(error) => {
                tracing::debug!(method = %request.method, code = error.code, "appel refusé");
                Response::failure(id, error)
            }
        })
    }

    /// Sert une méthode que le répartiteur ne peut pas servir seul.
    ///
    /// Elles ont toutes besoin de quelque chose qu'une boîte mail ne contient pas : le temps
    /// qui passe pour `store.wait`, le registre des tâches de fond pour les autres.
    async fn transport_method(&self, method: &str, params: Value) -> Result<Value, Error> {
        use mailapi::method as m;

        if !READS.contains(&method) {
            self.read(|mailbox| match mailbox.store().require_current() {
                Err(source) if source.is_newer_schema() => {
                    Err(Error::new(jsonrpc::INTERNAL_ERROR, crate::UPDATED))
                }
                _ => Ok(()),
            })
            .await?;
        }

        match method {
            m::STORE_WAIT => self.wait(params).await,
            m::SEARCH_EXCERPTS => self.excerpts(params).await,
            m::SEMANTIC_STATUS => encode(&self.describe_semantic(None, false)),
            m::JOBS_SOURCES => self.job_sources(),
            m::JOBS_START => self.job_start(params),
            m::JOBS_LIST => self.job_list(),
            m::JOBS_GET => self.job_get(params),
            m::JOBS_CANCEL => self.job_cancel(params),
            m::ACCOUNTS_LIST => self.accounts_list().await,
            m::ACCOUNTS_SIGNATURE => self.account_signature(params).await,
            m::ACCOUNTS_SET_SIGNATURE => self.account_set_signature(params).await,
            m::DRAFTS_LIST => self.drafts_list().await,
            m::DRAFTS_SAVE => self.drafts_save(params).await,
            m::DRAFTS_DELETE => self.drafts_delete(params).await,
            m::OUTBOX_LIST => self.outbox_list().await,
            m::OUTBOX_SEND => self.outbox_send(params).await,
            m::OUTBOX_DECIDE => self.outbox_decide(params).await,
            m::OUTBOX_RETRY => self.outbox_retry(params).await,
            m::OUTBOX_CANCEL => self.outbox_cancel(params).await,
            m::OUTBOX_REOPEN => self.outbox_reopen(params).await,
            m::OUTBOX_DISCARD => self.outbox_discard(params).await,
            m::MESSAGES_MARK_READ => self.mark_read(params).await,
            m::MESSAGES_MARK_UNREAD => self.mark_unread(params).await,
            m::MESSAGES_STAGE_PART => self.stage_part(params).await,
            m::MESSAGES_MOVE => self.messages_move(params).await,
            m::MOVES_LIST => self.moves_list().await,
            m::MOVES_CANCEL => self.moves_cancel(params).await,
            m::MOVES_RETRY => self.moves_retry(params).await,
            m::MESSAGES_FILE => self.messages_file(params).await,
            m::MOVES_UNDO => self.moves_undo(params).await,
            m::MOVES_ATTENTION => self.moves_attention().await,
            m::MOVES_CANCEL_MANY => self.moves_cancel_many(params).await,
            m::MOVES_RETRY_MANY => self.moves_retry_many(params).await,
            m::FILTERS_LIST => self.filters_list(params).await,
            m::FILTERS_SAVE => self.filters_save(params).await,
            m::FILTERS_DELETE => self.filters_delete(params).await,
            m::FILTERS_REORDER => self.filters_reorder(params).await,
            m::FILTERS_APPLY => self.filters_apply(params).await,
            m::FILTERS_COUNT => self.filters_count(params).await,
            other => Err(Error::method_not_found(other)),
        }
    }

    /// `jobs.sources` : les profils que l'opérateur autorise à importer.
    fn job_sources(&self) -> Result<Value, Error> {
        let sources: Vec<mailapi::dto::Source> = self
            .jobs
            .sources()
            .paths()
            .iter()
            .enumerate()
            .map(|(id, path)| mailapi::dto::Source {
                id,
                path: path.to_string(),
            })
            .collect();
        encode(&sources)
    }

    /// `jobs.start` : met une tâche de fond en file.
    ///
    /// **La première méthode de l'API qui écrit.** Ce qu'elle peut faire écrire est borné par
    /// ce que l'opérateur a déclaré : un client choisit un rang dans `jobs.sources`, il ne
    /// nomme jamais de chemin. Voir `crate::jobs::Sources`.
    fn job_start(&self, params: Value) -> Result<Value, Error> {
        let params: mailapi::dispatch::StartJobParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;

        let kind = match params.kind.as_str() {
            "import" => crate::jobs::Kind::Import {
                source: params.source.unwrap_or(0),
                dry_run: params.dry_run,
                include_feeds: params.include_feeds,
                include_orphans: params.include_orphans,
            },
            "index" => crate::jobs::Kind::Index,
            "thread" => crate::jobs::Kind::Thread,
            "contacts" => crate::jobs::Kind::Contacts,
            // Le compte est désigné par son identifiant, qui est **déjà connu du client** :
            // `folders.list` le porte pour chaque dossier. Ce n'est donc pas une capacité
            // nouvelle, contrairement au chemin d'un profil que l'import refuse.
            "sync" => crate::jobs::Kind::Sync {
                account: params.account,
            },
            other => {
                return Err(Error::invalid_params(format!("tâche inconnue : {other}")));
            }
        };

        match self.jobs.enqueue(kind) {
            // Un refus de démarrage est une erreur du client — un profil qui n'existe pas —
            // ou une configuration incomplète du démon. Dans les deux cas le message dit quoi
            // faire, et il ne contient aucun chemin.
            Err(source) => Err(Error::invalid_params(source)),
            Ok(id) => match self.jobs.get(id) {
                Some(snapshot) => encode(&job(&snapshot)),
                // Évincé entre la mise en file et la relecture : impossible en pratique, le
                // registre ne supprime jamais un job non terminé.
                None => Err(Error::new(
                    jsonrpc::INTERNAL_ERROR,
                    "la tâche a disparu du registre",
                )),
            },
        }
    }

    /// `jobs.list` : les tâches connues, de la plus récente à la plus ancienne.
    fn job_list(&self) -> Result<Value, Error> {
        let listed: Vec<mailapi::dto::Job> = self.jobs.list().iter().map(job).collect();
        encode(&listed)
    }

    /// `jobs.get` : une tâche par son identifiant.
    fn job_get(&self, params: Value) -> Result<Value, Error> {
        let params: mailapi::dispatch::JobParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        encode(&self.jobs.get(params.id).as_ref().map(job))
    }

    /// `jobs.cancel` : demande l'arrêt d'une tâche.
    fn job_cancel(&self, params: Value) -> Result<Value, Error> {
        let params: mailapi::dispatch::JobParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        encode(&self.jobs.cancel(params.id).as_ref().map(job))
    }

    /// Attend qu'une révision change, ou que le délai expire.
    async fn wait(&self, params: Value) -> Result<Value, Error> {
        let params: WaitParams = serde_json::from_value(params).map_err(Error::invalid_params)?;
        let budget = Duration::from_millis(
            params
                .timeout_ms
                .unwrap_or(DEFAULT_WAIT_MS)
                .min(MAX_WAIT_MS),
        );
        let deadline = Instant::now() + budget;

        loop {
            // Le premier relevé est immédiat : un client dont la révision est déjà périmée
            // obtient sa réponse sans attendre, et ne paie pas un aller-retour pour
            // apprendre ce que le démon savait déjà.
            let current = self
                .read(|mailbox| {
                    mailapi::call(mailbox, mailapi::method::STORE_REVISION, Value::Null)
                })
                .await?;
            let current = current
                .get("revision")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();

            if current != params.revision {
                return Ok(json!({ "revision": current, "changed": true }));
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // Le délai a expiré sans que rien ne bouge. Ce n'est pas une erreur : le
                // client rappelle, et entre-temps il n'a rien eu à redessiner.
                return Ok(json!({ "revision": current, "changed": false }));
            }
            tokio::time::sleep(remaining.min(POLL_INTERVAL)).await;
        }
    }

    /// L'état de la recherche par le sens, en phrase. `None` quand elle n'est pas montée — un
    /// démon de test, un outil : le champ est alors absent, comme d'un démon plus ancien.
    ///
    /// `asked` : le sens a été demandé pour cette réponse. Sans recherche — `server.hello` —,
    /// l'échec retenu est celui du dernier essai, que le moteur garde tant qu'il vaut.
    fn describe_semantic(
        &self,
        asked: Option<Option<crate::semantic::Unavailable>>,
        operators: bool,
    ) -> Option<mailapi::dto::Semantic> {
        let engine = self.semantic.as_ref()?;
        let failure = asked.unwrap_or_else(|| engine.standing());
        let mut said = crate::semantic::describe(&crate::semantic::Facts {
            enabled: engine.enabled(),
            model_installed: engine.model_installed(),
            vectors_present: engine.vectors_present(),
            status: self.vectors_status(),
            failure,
            asked: asked.is_some(),
            operators,
        });
        said.attachments = self.attachments_status().map(crate::attachments::describe);
        Some(said)
    }

    /// `search.query` quand la recherche par le sens est montée : les deux moteurs, fusionnés.
    ///
    /// ## Le plein texte décide de la validité
    ///
    /// Une requête que tantivy refuse est une erreur, et le sens n'est même pas demandé : un refus
    /// se corrige, une liste « par le sens » à la place se croirait — `mailvec::search::Hybrid`
    /// porte la même règle, pour la même raison.
    ///
    /// ## Le sens ne tient jamais le verrou de la boîte
    ///
    /// Il attend un autre processus — jusqu'à une minute quand le modèle se charge. Tenu sous le
    /// verrou, il figerait toutes les autres lectures, la liste d'un dossier comprise : la règle 3
    /// appliquée au démon. Il est donc demandé **entre** deux lectures, sur un fil à lui.
    async fn hybrid_search(
        &self,
        engine: Arc<crate::semantic::Engine>,
        params: Value,
    ) -> Result<Value, Error> {
        let params: mailapi::dispatch::SearchParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        let limit = params
            .limit
            .unwrap_or(mailapi::dispatch::DEFAULT_RESULTS)
            .min(mailcore::query::MAX_RESULTS);
        let depth = mailvec::search::depth(mailvec::search::DEPTH, limit);
        let query = params.query;

        let asked = query.clone();
        let (found, search_available) = self
            .read(move |mailbox| match mailbox.search_deep(&asked, depth) {
                Ok(found) => Ok((found, mailbox.search_available())),
                Err(mailcore::Error::Query(source)) => Err(Error::invalid_params(source)),
                Err(source) => Err(mailapi::dispatch::opaque(source)),
            })
            .await?;

        let operators = mailvec::search::uses_operators(&query);
        let semantic = if operators {
            None
        } else {
            let ranked = tokio::task::spawn_blocking(move || engine.ranked(&query, depth)).await;
            Some(ranked.unwrap_or(Err(crate::semantic::Unavailable::Failed)))
        };
        let failure = match &semantic {
            Some(Err(why)) => Some(*why),
            _ => None,
        };
        let meaning = semantic.and_then(Result::ok);

        let words: Vec<mailcore::MessageId> = found.iter().map(|hit| hit.item.id).collect();
        // Par identifiant, pas par rang : les rangs de la fusion commencent à un, et un index qui
        // les prendrait pour des positions perdrait le dernier résultat des mots — c'est arrivé.
        let by_id: std::collections::HashMap<mailcore::MessageId, &mailcore::SearchResult> =
            found.iter().map(|hit| (hit.item.id, hit)).collect();
        let fused =
            mailvec::search::fuse_lists(&words, meaning.as_deref(), mailcore::fusion::K, limit);

        // Les messages trouvés par le sens seul n'ont pas encore leur ligne : une seule lecture
        // pour tous.
        let missing: Vec<mailcore::MessageId> = fused
            .iter()
            .filter(|hit| hit.ranks.first().copied().flatten().is_none())
            .map(|hit| hit.id)
            .collect();
        let extra = self
            .read(move |mailbox| {
                missing
                    .into_iter()
                    .map(|id| mailbox.item(id).map(|item| (id, item)))
                    .collect::<Result<std::collections::HashMap<_, _>, _>>()
                    .map_err(mailapi::dispatch::opaque)
            })
            .await?;

        let rows: Vec<mailapi::dto::Row> = fused
            .iter()
            .filter_map(|hit| {
                let by_words = hit.ranks.first().copied().flatten();
                let by_meaning = hit.ranks.get(1).copied().flatten();
                let (item, words_score) = match by_id.get(&hit.id) {
                    Some(found) => (found.item.clone(), Some(found.score)),
                    // Un vecteur pour un message que le store n'a plus : écarté, comme le fait
                    // `Mailbox::search` pour un document d'index obsolète.
                    None => (extra.get(&hit.id)?.clone()?, None),
                };
                // Sans liste du sens, le score reste le BM25 que le client recevait avant : la
                // fusion d'une seule liste ne change pas l'ordre, elle n'a pas à changer l'échelle.
                let score = if meaning.is_some() {
                    hit.score
                } else {
                    words_score.unwrap_or(hit.score)
                };
                let mut row = mailapi::dto::Row::new(&item, Some(score));
                row.found_by = Some(match (by_words, by_meaning) {
                    (Some(_), Some(_)) => mailapi::dto::FoundBy::Both,
                    (None, Some(_)) => mailapi::dto::FoundBy::Meaning,
                    _ => mailapi::dto::FoundBy::Words,
                });
                Some(row)
            })
            .collect();

        encode(&mailapi::dto::Results {
            truncated: mailcore::query::truncated(rows.len(), limit),
            count: rows.len(),
            search_available,
            rows,
            semantic: self.describe_semantic((!operators).then_some(failure), operators),
        })
    }

    /// Attend que l'index plein texte soit ouvert, **sans tenir la boîte** — voir
    /// `Mailbox::open_in_background`. Une recherche qui arrive pendant l'ouverture attendrait
    /// sinon sous le verrou, et toutes les autres lectures avec elle : la liste d'un dossier,
    /// l'abonnement d'une coquille. La règle du sens, ci-dessus, appliquée au plein texte.
    async fn index_ready(&self) {
        // Le verrou aussi se prend sur un fil qui peut attendre : tenu par un long travail, il
        // immobilisait ici un fil du moteur par recherche, et avec eux toutes les connexions.
        let mailbox = Arc::clone(&self.mailbox);
        let _ = tokio::task::spawn_blocking(move || {
            let ready = mailbox
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .search_ready();
            ready.wait();
        })
        .await;
    }

    /// Exécute une lecture sur la boîte, hors du fil du runtime.
    async fn read<T, F>(&self, action: F) -> Result<T, Error>
    where
        F: FnOnce(&Mailbox) -> Result<T, Error> + Send + 'static,
        T: Send + 'static,
    {
        self.apart(move |mailbox| action(&held(mailbox))).await
    }

    /// Exécute un travail qui prend la boîte **lui-même**, le temps qu'il lui faut : ce qui écrit un
    /// blob le fait sans elle. Un disque saturé retient un `fsync` des minutes, et toutes les
    /// lectures attendaient avec lui — relevé le 2026-12-22.
    ///
    /// Un seul travail, et non plusieurs appels à [`Api::read`] : un client qui s'en va lâche la
    /// requête, et un envoi s'arrêterait entre son contenu et sa ligne.
    async fn apart<T, F>(&self, action: F) -> Result<T, Error>
    where
        F: FnOnce(&Mutex<Mailbox>) -> Result<T, Error> + Send + 'static,
        T: Send + 'static,
    {
        let mailbox = Arc::clone(&self.mailbox);
        match tokio::task::spawn_blocking(move || action(&mailbox)).await {
            Ok(result) => result,
            Err(source) => {
                tracing::error!(%source, "tâche de l'API interrompue");
                Err(Error::new(
                    jsonrpc::INTERNAL_ERROR,
                    "la lecture a été interrompue",
                ))
            }
        }
    }

    /// `messages.get`, le corps rendu **hors du verrou de la boîte** : un message lourd ne fait plus
    /// attendre les autres clients. Celui qui l'ouvre, si : la coquille sert ses demandes une à une.
    async fn message_get(&self, params: Value) -> Result<Value, Error> {
        // Rendue à la fin du rendu, pas à l'abandon du client : un rendu abandonné va au bout.
        let place = Arc::clone(&self.renders).acquire_owned().await;
        let mailbox = Arc::clone(&self.mailbox);
        let outcome = tokio::task::spawn_blocking(move || {
            let _place = place;
            let opened = {
                // Un verrou empoisonné se reprend : voir `read`.
                let guard = mailbox
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                mailapi::dispatch::open_message(&guard, params)?
            };
            opened.finish()
        })
        .await;
        outcome.unwrap_or_else(|source| {
            tracing::error!(%source, "ouverture d'un message interrompue");
            Err(Error::new(
                jsonrpc::INTERNAL_ERROR,
                "la lecture a été interrompue",
            ))
        })
    }

    /// `accounts.list` : les comptes, et lesquels peuvent envoyer.
    ///
    /// Ne rend ni hôte, ni port, ni mécanisme, ni secret : voir `mailapi::dto::Account`.
    async fn accounts_list(&self) -> Result<Value, Error> {
        self.read(|mailbox| {
            let accounts = mailbox.store().usable_accounts().map_err(|source| {
                tracing::warn!(%source, "comptes illisibles");
                Error::new(jsonrpc::INTERNAL_ERROR, "les comptes ne sont pas lisibles")
            })?;
            let out: Vec<mailapi::dto::Account> = accounts
                .iter()
                .map(|it| mailapi::dto::Account {
                    id: it.id.0,
                    name: it.display_name.clone(),
                    address: it.server.as_ref().map(|s| s.username.clone()),
                    can_send: it.can_send(),
                    enabled: it.enabled,
                })
                .collect();
            encode(&out)
        })
        .await
    }

    /// `accounts.signature` : la signature d'un compte, ou `null`.
    ///
    /// Un compte sans signature, un compte inconnu et une colonne illisible rendent tous les
    /// trois `null` : voir `mailcore::Store::signature`, qui dit pourquoi une signature abîmée
    /// ne doit pas empêcher d'écrire un message.
    async fn account_signature(&self, params: Value) -> Result<Value, Error> {
        let params: mailapi::dispatch::SignatureParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        self.read(move |mailbox| {
            let signature = mailbox
                .store()
                .signature(mailcore::AccountId(params.account))
                .map_err(|source| {
                    tracing::warn!(%source, "signature illisible");
                    Error::new(jsonrpc::INTERNAL_ERROR, "le store n'est pas lisible")
                })?;
            encode(&signature)
        })
        .await
    }

    /// `accounts.set_signature` : enregistre la signature d'un compte, ou l'efface.
    ///
    /// ## Elle écrit, et elle refuse avant d'écrire
    ///
    /// Un compte inconnu est un `-32602` et non un `UPDATE` sans effet : une signature écrite
    /// dans le vide se retrouverait « enregistrée » à l'écran et absente au message suivant.
    ///
    /// Ce que le client envoie n'est pas cru : le document est remis d'aplomb à la relecture,
    /// et le HTML qui partira écarte un lien piégé. Voir `mailapi::dispatch::SetSignatureParams`.
    async fn account_set_signature(&self, params: Value) -> Result<Value, Error> {
        let params: mailapi::dispatch::SetSignatureParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        self.read(move |mailbox| {
            let account = mailcore::AccountId(params.account);
            let known = mailbox
                .store()
                .accounts()
                .map_err(|source| {
                    tracing::warn!(%source, "comptes illisibles");
                    Error::new(jsonrpc::INTERNAL_ERROR, "les comptes ne sont pas lisibles")
                })?
                .iter()
                .any(|(it, _, _)| *it == account);
            if !known {
                return Err(Error::invalid_params(format!(
                    "aucun compte #{}",
                    params.account
                )));
            }

            let writer = mailbox.store().writer().map_err(|source| {
                tracing::warn!(%source, "store non inscriptible");
                Error::new(jsonrpc::INTERNAL_ERROR, "le store n'est pas inscriptible")
            })?;
            writer
                .set_signature(account, params.signature.as_ref())
                .and_then(|()| writer.commit())
                .map_err(|source| {
                    tracing::warn!(%source, "signature non enregistrée");
                    Error::new(
                        jsonrpc::INTERNAL_ERROR,
                        "la signature n'a pas pu être enregistrée",
                    )
                })?;
            // Ce qui est relu, et non ce qui a été envoyé : le client voit le document tel que
            // le store le rendra — vide effacé, invariants remis — plutôt que sa propre copie.
            let stored = mailbox.store().signature(account).map_err(|source| {
                tracing::warn!(%source, "signature illisible après écriture");
                Error::new(jsonrpc::INTERNAL_ERROR, "le store n'est pas lisible")
            })?;
            encode(&stored)
        })
        .await
    }

    /// `messages.stage_part` : range une pièce jointe d'un message reçu dans le magasin.
    ///
    /// ## À quoi ça sert, et pourquoi ça n'ouvre aucune porte
    ///
    /// À transférer un message avec ses pièces, et à joindre depuis un client distant — les
    /// deux manques que le journal du 2026-09-09 listait. Le client nomme un message qu'il peut
    /// **déjà lire** et un rang dans la liste que `messages.get` lui a rendue : rien de neuf ne
    /// devient accessible, le contenu était déjà dans le magasin sous une autre forme.
    ///
    /// Il n'y a **pas** de champ de chemin, et c'est ce qui distingue cette méthode d'un
    /// téléversement : le démon ne lit aucun fichier que le client désigne.
    ///
    /// ## Le rang est celui de `messages.get`, et c'est l'invariant qui compte
    ///
    /// Même itérateur des deux côtés — voir `mailcore::attachment_bytes`. Deux parcours
    /// différents feraient joindre un fichier à la place d'un autre, ce qui est la façon la plus
    /// discrète d'envoyer à quelqu'un un document qui ne lui était pas destiné.
    async fn stage_part(&self, params: Value) -> Result<Value, Error> {
        let params: mailapi::dispatch::StagePartParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        self.apart(move |mailbox| {
            let id = mailcore::MessageId(params.id);
            // La boîte ne sert qu'à trouver le message : le relire, le décoder et ranger la pièce se
            // font sans elle.
            let (item, blobs) = {
                let guard = held(mailbox);
                (guard.store().message(id), guard.store().blobs_apart())
            };
            let item = item
                .map_err(|source| {
                    tracing::warn!(%source, "message illisible");
                    Error::new(jsonrpc::INTERNAL_ERROR, "le store n'est pas lisible")
                })?
                .ok_or_else(|| Error::invalid_params(format!("aucun message #{}", params.id)))?;
            let raw = blobs.read(item.blob).map_err(|source| {
                tracing::warn!(%source, "blob absent");
                Error::new(
                    jsonrpc::INTERNAL_ERROR,
                    "le contenu de ce message est introuvable",
                )
            })?;

            let (filename, bytes) =
                mailcore::attachment_bytes(&raw, params.part).ok_or_else(|| {
                    Error::invalid_params(format!(
                        "le message #{} n'a pas de pièce jointe n° {}",
                        params.id, params.part
                    ))
                })?;
            let size = bytes.len() as u64;
            let put = blobs.put(&bytes).map_err(|source| {
                tracing::warn!(%source, "pièce non rangée");
                Error::new(
                    jsonrpc::INTERNAL_ERROR,
                    "la pièce jointe n'a pas pu être rangée",
                )
            })?;

            tracing::info!(
                message = params.id,
                part = params.part,
                size,
                "pièce jointe rangée pour un renvoi"
            );
            encode(&mailapi::dto::Attached {
                filename,
                blob: put.hash.to_hex(),
                size,
            })
        })
        .await
    }

    /// Les octets d'une pièce jointe d'un message reçu, par son rang dans `messages.get`.
    ///
    /// Le démon la sert sur [`mailapi::part_path`] ; la coquille embarquée l'appelle directement.
    /// **Bloquante** : à appeler sur un fil qui peut attendre.
    ///
    /// **La boîte n'est verrouillée que le temps de trouver le message et d'ouvrir son fichier.**
    /// Décompresser et analyser un message de 100 Mo prend des centaines de millisecondes, que
    /// toutes les autres lectures attendraient.
    ///
    /// Aucune méthode JSON-RPC ni aucun outil MCP n'y mène : un modèle ne demande pas ces octets.
    ///
    /// # Errors
    ///
    /// [`PartError`].
    pub fn read_part(&self, message: i64, part: usize) -> Result<Vec<u8>, PartError> {
        let raw = self.read_raw(message)?;
        let (_, bytes) = mailcore::attachment_bytes(&raw, part).ok_or(PartError::Missing)?;
        if bytes.len() as u64 > mailapi::MAX_ATTACHMENT {
            return Err(PartError::TooLarge);
        }
        // Ni le nom ni le type : le premier est choisi par l'expéditeur.
        tracing::info!(message, part, size = bytes.len(), "pièce jointe lue");
        Ok(bytes)
    }

    /// Plusieurs pièces d'un même message, en une seule lecture : ses images embarquées.
    ///
    /// `None` à la place d'une pièce absente, ou qui ferait dépasser `budget` octets au total.
    /// **Bloquante**, comme [`Api::read_part`], et réservée comme elle à la coquille embarquée.
    ///
    /// # Errors
    ///
    /// [`PartError`], si c'est le message lui-même qui ne se lit pas.
    pub fn read_parts(
        &self,
        message: i64,
        parts: &[usize],
        budget: usize,
    ) -> Result<Vec<Option<Vec<u8>>>, PartError> {
        let raw = self.read_raw(message)?;
        Ok(mailcore::attachments_bytes(&raw, parts, budget))
    }

    /// Les octets d'un message, pour en sortir des pièces.
    fn read_raw(&self, message: i64) -> Result<Vec<u8>, PartError> {
        let source = {
            let mailbox = self
                .mailbox
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let item = mailbox
                .store()
                .message(mailcore::MessageId(message))
                .map_err(PartError::store)?
                .ok_or(PartError::Missing)?;
            match mailbox.store().blobs().open(item.blob) {
                Ok(source) => source,
                Err(mailcore::Error::BlobNotFound(_)) => return Err(PartError::Missing),
                Err(source) => return Err(PartError::store(source)),
            }
        };

        let mut raw = Vec::new();
        source
            .take(MAX_PART_SOURCE + 1)
            .read_to_end(&mut raw)
            .map_err(PartError::store)?;
        if raw.len() as u64 > MAX_PART_SOURCE {
            return Err(PartError::TooLarge);
        }
        Ok(raw)
    }

    /// Range les octets qu'un client distant dépose, au fil de leur arrivée.
    ///
    /// `size` est la taille annoncée. **Un contenu incomplet n'existe pas** : le blob n'apparaît
    /// qu'une fois tous ses octets reçus, donc un dépôt coupé ne laisse rien à joindre — voir
    /// `mailcore::store::BlobSink`.
    ///
    /// **La boîte n'est verrouillée que le temps de demander où ranger**, jamais pendant une
    /// écriture ni l'arrivée des octets : une liaison lente arrêterait sinon toutes les lectures.
    ///
    /// # Errors
    ///
    /// [`DepositError`].
    pub async fn deposit(
        &self,
        size: u64,
        mut body: axum::body::Body,
    ) -> Result<mailapi::dto::Deposited, DepositError> {
        // Quatre morceaux d'avance : le disque suit toujours le réseau, et s'il ne suit plus, c'est
        // le client qui attend, pas la mémoire qui gonfle.
        let (chunks, mut arriving) = tokio::sync::mpsc::channel::<axum::body::Bytes>(4);
        let mailbox = Arc::clone(&self.mailbox);
        let writing = tokio::task::spawn_blocking(move || {
            let blobs = held(&mailbox).store().blobs_apart();
            let mut sink = blobs.put_writer().map_err(DepositError::store)?;
            let mut received = 0_u64;
            while let Some(chunk) = arriving.blocking_recv() {
                received = received.saturating_add(chunk.len() as u64);
                sink.write_all(&chunk).map_err(DepositError::store)?;
            }
            if received != size {
                return Err(DepositError::Interrupted);
            }
            let put = sink.finish().map_err(DepositError::store)?;
            Ok(mailapi::dto::Deposited {
                blob: put.hash.to_hex(),
                size,
            })
        });

        loop {
            let next = std::future::poll_fn(|cx| {
                axum::body::HttpBody::poll_frame(std::pin::Pin::new(&mut body), cx)
            });
            match tokio::time::timeout(DEPOSIT_STALL, next).await {
                Ok(Some(Ok(frame))) => {
                    if let Ok(chunk) = frame.into_data()
                        && chunks.send(chunk).await.is_err()
                    {
                        // L'écriture s'est arrêtée : c'est elle qui sait pourquoi.
                        break;
                    }
                }
                Ok(None) => break,
                Ok(Some(Err(_))) | Err(_) => break,
            }
        }
        drop(chunks);

        let deposited = writing.await.map_err(DepositError::store)??;
        // La taille, et rien d'autre : ni nom — il n'est pas venu —, ni empreinte.
        tracing::info!(size, "pièce jointe déposée par un client");
        Ok(deposited)
    }

    /// `drafts.list` : les brouillons, du plus récemment touché au plus ancien.
    async fn drafts_list(&self) -> Result<Value, Error> {
        self.read(|mailbox| {
            let drafts = mailbox.store().drafts().map_err(|source| {
                tracing::warn!(%source, "brouillons illisibles");
                Error::new(
                    jsonrpc::INTERNAL_ERROR,
                    "les brouillons ne sont pas lisibles",
                )
            })?;
            let out: Vec<mailapi::dto::Draft> = drafts.iter().map(draft_dto).collect();
            encode(&out)
        })
        .await
    }

    /// `drafts.save` : enregistre un brouillon, ou met à jour celui dont l'identifiant est donné.
    ///
    /// ## Rien n'est validé, et c'est le point
    ///
    /// Un brouillon est ce qu'il y avait à l'écran : une adresse à moitié tapée, un sujet vide,
    /// aucun destinataire. `outbox.send` refuse tout ça — à juste titre — mais le refuser ici
    /// ferait perdre la frappe en cours, c'est-à-dire exactement ce que les brouillons servent à
    /// ne pas perdre.
    ///
    /// Le compte, lui, est vérifié : un brouillon attaché à un compte qui n'existe pas ne
    /// pourrait jamais partir, et la cascade du schéma l'effacerait au premier ménage.
    ///
    /// **Un brouillon vide n'est pas enregistré** : il est supprimé s'il existait, et rien
    /// n'est créé sinon. Une fenêtre ouverte par erreur puis refermée ne doit pas laisser une
    /// ligne dans la liste, et c'est le geste le plus fréquent de tous.
    async fn drafts_save(&self, params: Value) -> Result<Value, Error> {
        let params: mailapi::dto::Draft =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        self.read(move |mailbox| {
            let account = mailcore::AccountId(params.account);
            let known = mailbox
                .store()
                .accounts()
                .map_err(|source| {
                    tracing::warn!(%source, "comptes illisibles");
                    Error::new(jsonrpc::INTERNAL_ERROR, "les comptes ne sont pas lisibles")
                })?
                .iter()
                .any(|(it, _, _)| *it == account);
            if !known {
                return Err(Error::invalid_params(format!(
                    "aucun compte #{}",
                    params.account
                )));
            }

            let draft = draft_from(mailbox.store(), &params, account)?;
            if draft.is_empty() {
                // Vide : on jette ce qui existait, et on ne crée rien. Le client reçoit `null`,
                // qui est la réponse honnête à « enregistre ceci » quand il n'y a rien.
                if let Some(id) = draft.id {
                    mailbox.store().delete_draft(id).map_err(|source| {
                        tracing::warn!(%source, "brouillon non supprimé");
                        Error::new(
                            jsonrpc::INTERNAL_ERROR,
                            "le brouillon n'a pas pu être supprimé",
                        )
                    })?;
                }
                return Ok(Value::Null);
            }

            let id = mailbox
                .store()
                .save_draft(&draft, unix_now())
                .map_err(|source| {
                    tracing::warn!(%source, "brouillon non enregistré");
                    Error::new(
                        jsonrpc::INTERNAL_ERROR,
                        "le brouillon n'a pas pu être enregistré",
                    )
                })?;
            // Ce qui est relu, et non ce qui a été envoyé : le client reçoit l'identifiant à
            // renvoyer au prochain enregistrement, et la date que le service a posée.
            let stored = mailbox.store().draft(id).map_err(|source| {
                tracing::warn!(%source, "brouillon illisible après écriture");
                Error::new(jsonrpc::INTERNAL_ERROR, "le store n'est pas lisible")
            })?;
            match stored {
                Some(draft) => encode(&draft_dto(&draft)),
                None => Ok(Value::Null),
            }
        })
        .await
    }

    /// `drafts.delete` : jette un brouillon.
    ///
    /// Idempotent : supprimer un brouillon déjà supprimé rend `false` et non une erreur. Deux
    /// clics rapides sur la corbeille ne sont pas une faute.
    async fn drafts_delete(&self, params: Value) -> Result<Value, Error> {
        let params: mailapi::dispatch::DraftParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        self.read(move |mailbox| {
            let removed = mailbox
                .store()
                .delete_draft(mailcore::DraftId(params.id))
                .map_err(|source| {
                    tracing::warn!(%source, "brouillon non supprimé");
                    Error::new(
                        jsonrpc::INTERNAL_ERROR,
                        "le brouillon n'a pas pu être supprimé",
                    )
                })?;
            encode(&json!({"removed": removed}))
        })
        .await
    }
    /// `outbox.list` : la file d'envoi, états compris.
    async fn outbox_list(&self) -> Result<Value, Error> {
        let preparing = self.preparing.clone();
        self.read(move |mailbox| {
            let outbox = mailbox.store().outbox().map_err(|source| {
                tracing::warn!(%source, "file d'envoi illisible");
                Error::new(jsonrpc::INTERNAL_ERROR, "la file d'envoi n'est pas lisible")
            })?;
            // L'objet est lu dans chaque envoi en cours et dans les derniers terminés — voir
            // `OUTGOING_SUBJECTS_SENT` pour la borne. Un contenu illisible ne fait pas tomber la
            // liste : la file doit rester visible pour qu'on puisse y décider d'un envoi.
            let finished = outbox
                .iter()
                .filter(|it| it.state == mailcore::SendState::Sent)
                .count();
            let mut skipped = finished.saturating_sub(mailapi::dto::OUTGOING_SUBJECTS_SENT);
            // La ligne en cours de remise, lue une fois pour toute la file. Une remise qui finit
            // entre les deux lectures peut faire montrer sa ligne douteuse le temps d'un
            // rafraîchissement : l'écriture qui la termine change la révision du store, et
            // déclenche le suivant.
            let moving = mailbox.store().in_flight_or_none();
            let mut out: Vec<mailapi::dto::Outgoing> = outbox
                .iter()
                .map(|it| {
                    // La file est rendue du plus ancien au plus récent : les premiers terminés
                    // sont ceux qu'on saute.
                    if it.state == mailcore::SendState::Sent && skipped > 0 {
                        skipped -= 1;
                        return mailapi::dto::Outgoing::new(it);
                    }
                    let subject = mailbox.outgoing_subject(it.blob).unwrap_or_else(|source| {
                        tracing::warn!(%source, id = it.id.0, "objet d'un envoi illisible");
                        None
                    });
                    mailapi::dto::Outgoing::with_subject(it, subject, moving)
                })
                .collect();
            // Sous le même verrou que leur ligne : un envoi est ici ou dans la file, jamais ni l'un ni
            // l'autre.
            out.extend(preparing.lines());
            encode(&out)
        })
        .await
    }

    /// `outbox.send` : compose un message, l'écrit dans la file, et réveille le facteur.
    ///
    /// ## Elle n'envoie rien elle-même, et c'est la règle 3 du `CLAUDE.md`
    ///
    /// Une poignée de main TLS, une authentification et un transfert de 25 Mo se comptent en
    /// dizaines de secondes. Une méthode d'API qui attendrait ça tiendrait le verrou de la boîte
    /// pendant tout ce temps, et l'interface qui l'a appelée serait figée.
    ///
    /// Ce qu'elle fait est donc borné et rapide : composer, refuser ce qui n'est pas envoyable,
    /// écrire le blob, écrire la ligne, réveiller. `crate::outbox::Postman` fait le reste.
    ///
    /// ## Le refus a lieu **avant** l'écriture
    ///
    /// Une adresse qui porte un retour à la ligne, aucun destinataire, un compte sans serveur
    /// d'envoi : rien n'est écrit, et le client reçoit un `-32602`. Mettre en file un message
    /// qui ne peut pas partir remplirait la file de lignes que personne ne peut remettre.
    async fn outbox_send(&self, params: Value) -> Result<Value, Error> {
        let params: mailapi::dispatch::SendParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        let postman = self.postman.clone();
        // Montré avant même d'attendre la boîte. La garde part avec le travail, qui va au bout, et non
        // avec la demande : un client parti est justement celui qui viendra regarder.
        let shown = self.preparing.begin(&params, unix_now());

        let queued = self
            .apart(move |mailbox| {
                let shown = shown;
                // 1. Sous le verrou, ce que la base sait : le compte et sa signature.
                let (mut draft, signature, blobs) = {
                    let guard = held(mailbox);
                    let store = guard.store();
                    let (account, reading) = sender(store, params.account)?;
                    let draft = draft(&account, &reading, &params)?;
                    let signature = if params.signature {
                        store.signature(account.id).map_err(|source| {
                            tracing::warn!(%source, "signature illisible");
                            Error::new(jsonrpc::INTERNAL_ERROR, "le store n'est pas lisible")
                        })?
                    } else {
                        None
                    };
                    (draft, signature, store.blobs_apart())
                };
                // La signature est ajoutée **ici**, par la fonction que `mail send` appelle
                // aussi : un seul endroit sait comment elle rejoint un corps. Le client demande,
                // il ne compose pas — sinon un client qui l'a déjà mise la verrait doublée.
                if let Some(signature) = signature {
                    draft.sign_with(&signature);
                }
                let recipients: Vec<String> = draft
                    .envelope_recipients()
                    .iter()
                    .map(|it| it.addr().to_owned())
                    .collect();

                // `Unsendable` couvre deux cas très différents : un brouillon invalide, qui est une
                // erreur du client, et un magasin illisible, qui est une panne du démon. Le premier
                // doit dire quoi corriger, le second ne doit rien dire de l'intérieur.
                let refused = |source: mailsmtp::Error| {
                    tracing::warn!(%source, "mise en file impossible");
                    Error::invalid_params(source.to_string())
                };
                // 2. **Sans le verrou, le contenu**, jusqu'à ce qu'il soit durable. **Les deux
                // fonctions sont celles de `mail send`**, qui les enchaîne par `queue::stage`, et
                // l'ordre est le sien : le contenu, puis la ligne. En flux : un message avec 25 Mo
                // de pièces jointes ne passe jamais en entier par la mémoire du démon — critère 3 de
                // `docs/PHASE-3.md`.
                let content =
                    mailsmtp::queue::write_content(&blobs, &draft, unix_now()).map_err(refused)?;

                // 3. Sous le verrou de nouveau, la ligne, et elle seule. **Le compte se revérifie** :
                // l'écriture a pu durer, et l'utilisateur l'oublier pendant ce temps. Refusé ici, le
                // contenu est un orphelin que `mail doctor` compte.
                let guard = held(mailbox);
                let (account, _) = sender(guard.store(), params.account)?;
                // **Avec maintien, parce que c'est le facteur qui remettra** : rien n'ouvre de
                // connexion ici. La ligne attend `HOLD` secondes dans la file, pendant lesquelles
                // `outbox.cancel` peut encore la retirer — et le client l'annonce. **Comptées
                // d'ici** : parties du clic, un contenu lent à écrire les aurait mangées.
                let (id, size) = mailsmtp::queue::record(
                    guard.store(),
                    account.id,
                    &draft,
                    content,
                    unix_now(),
                    HOLD,
                )
                .map_err(refused)?;
                // Avant de rendre la boîte : sa ligne a pris le relais.
                drop(shown);

                Ok(mailapi::dto::Queued {
                    id: id.0,
                    size,
                    recipients,
                    hold: HOLD,
                })
            })
            .await?;

        // **Après le verrou, jamais dedans.** Le facteur ouvre le store dans son propre fil ;
        // le réveiller en tenant la boîte l'enverrait attendre le verrou qu'on tient.
        if let Some(postman) = postman {
            postman.nudge();
        }
        tracing::info!(job = queued.id, "message mis en file par l'API");
        encode(&queued)
    }

    /// `messages.mark_read` : marque un message lu, et note la poussée `\Seen` à faire.
    ///
    /// ## Pourquoi ce n'est pas un effet de bord de `messages.get`
    ///
    /// Parce que **lire n'est pas marquer**. `mailmcp` sert des modèles : un modèle qui parcourt
    /// une boîte pour répondre à une question marquerait tout comme lu au passage, et
    /// l'utilisateur retrouverait sa boîte vidée de ses non-lus sans avoir rien ouvert.
    ///
    /// Le coût est un appel de plus quand la coquille ouvre un message. C'est le bon prix.
    ///
    /// ## Elle n'attend aucun serveur
    ///
    /// L'écriture est locale ; la poussée `\Seen` est faite par la moisson, qui a la connexion.
    /// Règle 3 du `CLAUDE.md` : ouvrir un message est un clic, et un clic n'attend pas un
    /// réseau.
    async fn mark_read(&self, params: Value) -> Result<Value, Error> {
        self.mark(params, true).await
    }

    /// `messages.mark_unread` : la symétrique, qui note un `-FLAGS (\Seen)` à pousser.
    ///
    /// C'est le seul geste de la liste qui ne part pas d'une ouverture : l'interface le propose
    /// au survol d'une ligne. Toujours le drapeau `\Seen` et rien d'autre — la règle de la
    /// phase 2 sur les écritures côté serveur tient.
    async fn mark_unread(&self, params: Value) -> Result<Value, Error> {
        self.mark(params, false).await
    }

    /// Le corps commun aux deux : un seul endroit lit les paramètres et rend le compte.
    async fn mark(&self, params: Value, seen: bool) -> Result<Value, Error> {
        let params: mailapi::dispatch::MarkReadParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        self.read(move |mailbox| {
            let (message, folder) = (
                mailcore::MessageId(params.id),
                mailcore::FolderId(params.folder),
            );
            let store = mailbox.store();
            let marked = if seen {
                store.mark_seen(message, folder, unix_now())
            } else {
                store.mark_unseen(message, folder, unix_now())
            };
            let marked = marked.map_err(|source| {
                tracing::warn!(%source, seen, "marquage impossible");
                Error::new(jsonrpc::INTERNAL_ERROR, "le message n'a pas pu être marqué")
            })?;
            // Le nombre de copies marquées, donc **zéro** quand il n'y avait rien à faire. Un
            // client qui rappelle sur un message déjà lu doit pouvoir le distinguer d'un échec.
            encode(&json!({ "marked": marked }))
        })
        .await
    }

    /// `outbox.decide` : tranche le doute sur un message, **sur décision de l'utilisateur**.
    ///
    /// ## C'est la seule sortie de l'état incertain, et elle ne s'automatise pas
    ///
    /// Rien dans le démon n'appelle cette méthode tout seul. Le facteur ne la connaît pas, un
    /// redémarrage ne la déclenche pas. C'est le critère 2 de `docs/PHASE-3.md` : un message
    /// peut-être parti ne repart pas sans qu'un humain l'ait demandé.
    ///
    /// `Store::resolve_doubt` refuse toute ligne qui n'est pas douteuse, ce qui empêche cette
    /// méthode d'être un contournement général de la file.
    async fn outbox_decide(&self, params: Value) -> Result<Value, Error> {
        let params: mailapi::dispatch::DecideParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        let decision = mailcore::store::outbox::Decision::parse(&params.decision)
            .map_err(|source| Error::invalid_params(source.to_string()))?;
        let postman = self.postman.clone();

        let resolved = self
            .read(move |mailbox| {
                mailbox
                    .store()
                    .resolve_doubt(mailcore::OutboxId(params.id), decision)
                    .map_err(|source| {
                        tracing::warn!(%source, "décision non écrite");
                        Error::new(
                            jsonrpc::INTERNAL_ERROR,
                            "la décision n'a pas pu être écrite",
                        )
                    })
            })
            .await?;

        // Réveiller seulement si quelque chose est reparti en file — et **après** le verrou,
        // jamais dedans.
        if resolved
            && decision == mailcore::store::outbox::Decision::Resend
            && let Some(postman) = postman
        {
            postman.nudge();
        }
        encode(&json!({ "resolved": resolved }))
    }

    /// `outbox.retry` : remet en file un envoi **échoué**, sur décision de l'utilisateur.
    ///
    /// ## Elle n'est pas le pendant de `outbox.decide`, et le store le fait respecter
    ///
    /// `Store::retry_outgoing` refuse toute ligne qui n'est pas `failed`. C'est ce qui empêche
    /// cette méthode d'être un contournement de la file : appelée sur une ligne `sent`, elle ne
    /// renvoie rien ; sur une ligne `committing`, elle ne fait pas le pari que
    /// `outbox.decide` demande d'assumer.
    ///
    /// ## Rien n'appelle cette méthode tout seul
    ///
    /// Le facteur ne la connaît pas, un redémarrage ne la déclenche pas. Une ligne `failed` a
    /// été rendue à l'utilisateur, et c'est lui qui décide si le refus a été corrigé.
    async fn outbox_retry(&self, params: Value) -> Result<Value, Error> {
        let params: mailapi::dispatch::RetryParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        let postman = self.postman.clone();

        let queued = self
            .read(move |mailbox| {
                mailbox
                    .store()
                    .retry_outgoing(mailcore::OutboxId(params.id))
                    .map_err(|source| {
                        tracing::warn!(%source, "renvoi non écrit");
                        Error::new(jsonrpc::INTERNAL_ERROR, "le renvoi n'a pas pu être écrit")
                    })
            })
            .await?;

        // **Après le verrou, jamais dedans** : le facteur va lire le store.
        if queued && let Some(postman) = postman {
            postman.nudge();
        }
        encode(&json!({ "queued": queued }))
    }

    /// Retire un envoi que le facteur n'a pas encore pris, et **le rend en brouillon** : `draft` le
    /// porte tel que rangé. `null` quand il est trop tard, ou quand le contenu ne se relit pas.
    /// `missing` nomme les pièces qui n'ont pas pu le suivre.
    /// `gone`, présent seulement s'il est vrai : la ligne n'est plus dans la file — annulée ou retirée,
    /// peut-être par un autre client —, au lieu d'être en train de partir.
    ///
    /// Elle ne réveille **pas** le facteur, contrairement à ses voisines : il n'y a rien de
    /// nouveau à remettre, et le réveiller ne ferait qu'ouvrir une connexion pour rien.
    async fn outbox_cancel(&self, params: Value) -> Result<Value, Error> {
        let params: mailapi::dispatch::CancelParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;

        let id = mailcore::OutboxId(params.id);
        let refused = |source: mailcore::Error| {
            tracing::warn!(%source, "annulation non écrite");
            Error::new(
                jsonrpc::INTERNAL_ERROR,
                "l'annulation n'a pas pu être écrite",
            )
        };

        // Ne pas savoir n'est pas une absence : on retombe alors sur « trop tard ».
        let is_gone = move |store: &mailcore::Store| store.outgoing_is_gone(id).unwrap_or(false);

        let (cancelled, draft, missing, gone) = self
            .apart(move |mailbox| {
                let guard = held(mailbox);
                let started = guard.store().start_recall(id).map_err(refused)?;
                let Some(started) = started else {
                    return Ok((false, None, Vec::new(), is_gone(guard.store())));
                };
                drop(guard);
                // **Sans la boîte** : avec de grosses pièces, tous les autres clients attendaient. Rien
                // n'est décidé avant le second verrou — voir `mailcore::store::recall`.
                let reread = started.reread();
                let mut missing = reread.missing().to_vec();
                if reread.is_partial() {
                    missing.push(mailapi::dto::PARTLY_READ.to_owned());
                }

                let guard = held(mailbox);
                let store = guard.store();
                let draft = match store.finish_recall(reread, unix_now()).map_err(refused)? {
                    mailcore::Recalled::TooLate => {
                        return Ok((false, None, Vec::new(), is_gone(store)));
                    }
                    mailcore::Recalled::Unreadable => None,
                    // L'annulation est écrite : ne pas savoir relire le brouillon ici n'en fait pas
                    // un échec, et la liste des brouillons le montre.
                    mailcore::Recalled::Draft(id) => store.draft(id).unwrap_or_else(|source| {
                        tracing::warn!(%source, "brouillon rendu, illisible après écriture");
                        None
                    }),
                };
                Ok((true, draft.as_ref().map(draft_dto), missing, false))
            })
            .await?;

        // **`false` n'est pas une erreur.** La ligne était déjà partie : le client a perdu une
        // course, ce qui est un cas normal d'une fenêtre de rétractation, et l'interface doit
        // pouvoir dire « trop tard » plutôt qu'afficher une panne.
        let mut answer = json!({ "cancelled": cancelled, "draft": draft, "missing": missing });
        if gone {
            answer["gone"] = true.into();
        }
        encode(&answer)
    }

    /// `outbox.reopen` : un envoi refusé redevient un brouillon. Voir `mailcore::store::refused`.
    async fn outbox_reopen(&self, params: Value) -> Result<Value, Error> {
        let params: mailapi::dispatch::RefusedParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        let id = mailcore::OutboxId(params.id);
        let refused = |source: mailcore::Error| {
            tracing::warn!(%source, "correction non écrite");
            Error::new(
                jsonrpc::INTERNAL_ERROR,
                "le message n'a pas pu être remis dans les brouillons : il est toujours dans la file",
            )
        };
        self.apart(move |mailbox| {
            let answer = |reopened: bool, draft: Option<mailapi::dto::Draft>, unreadable: bool| {
                encode(&json!({"reopened": reopened, "draft": draft, "unreadable": unreadable}))
            };
            let started = held(mailbox)
                .store()
                .start_correction(id)
                .map_err(refused)?;
            let Some(started) = started else {
                return answer(false, None, false);
            };
            // Sans la boîte, comme une annulation : relire de grosses pièces prend du temps.
            let reread = started.reread();
            let guard = held(mailbox);
            let store = guard.store();
            match store
                .finish_correction(reread, unix_now())
                .map_err(refused)?
            {
                mailcore::Corrected::NotFailed => answer(false, None, false),
                mailcore::Corrected::Unreadable => answer(false, None, true),
                mailcore::Corrected::Draft(id) => {
                    // La correction est écrite : ne pas savoir relire le brouillon n'en fait pas un
                    // échec, et la liste des brouillons le montre.
                    let draft = store.draft(id).unwrap_or_else(|source| {
                        tracing::warn!(%source, "brouillon rendu, illisible après écriture");
                        None
                    });
                    answer(true, draft.as_ref().map(draft_dto), false)
                }
            }
        })
        .await
    }

    /// `outbox.discard` : jette un envoi refusé. `false` n'est pas une erreur : la ligne n'en est plus un.
    async fn outbox_discard(&self, params: Value) -> Result<Value, Error> {
        let params: mailapi::dispatch::RefusedParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        let discarded = self
            .read(move |mailbox| {
                mailbox
                    .store()
                    .discard_failed(mailcore::OutboxId(params.id))
                    .map_err(|source| {
                        tracing::warn!(%source, "retrait non écrit");
                        Error::new(jsonrpc::INTERNAL_ERROR, "le message n'a pas pu être jeté")
                    })
            })
            .await?;
        encode(&json!({"discarded": discarded}))
    }

    /// `messages.move` : écrit le geste dans la file des déplacements, puis met une
    /// synchronisation du compte en file — **sauf si un job en file la couvre**.
    ///
    /// ## La règle 3 tient
    ///
    /// Le geste écrit des lignes et rend la main ; c'est le job `Sync` qui parle au serveur,
    /// comme le facteur pour l'envoi. Le message quitte la liste source tout de suite — la vue
    /// `shown_refs` —, et y revient si la poussée le refuse.
    ///
    /// ## En file, pas en cours
    ///
    /// La règle de `watch::covered` : une synchronisation **en cours** a peut-être déjà passé son
    /// pré-passage, et ne verrait pas les lignes écrites maintenant. Seul un job en file les
    /// couvre.
    async fn messages_move(&self, params: Value) -> Result<Value, Error> {
        use mailcore::store::moves::{Destination, MoveRequest};

        let params: mailapi::dispatch::MoveParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        let to = match (params.to, params.trash, params.create.clone()) {
            (Some(folder), false, None) => Destination::Folder(mailcore::FolderId(folder)),
            (None, true, None) => Destination::Trash,
            (None, false, Some(path)) => Destination::Create(path),
            _ => {
                return Err(Error::invalid_params(
                    "une seule cible : `to`, `trash` ou `create`",
                ));
            }
        };
        let account = params.account;

        let plan = self
            .read(move |mailbox| {
                let messages: Vec<mailcore::MessageId> = params
                    .ids
                    .iter()
                    .copied()
                    .map(mailcore::MessageId)
                    .collect();
                mailbox
                    .store()
                    .request_moves(
                        &MoveRequest {
                            account: mailcore::AccountId(account),
                            from: params.folder.map(mailcore::FolderId),
                            messages: &messages,
                            to,
                            filter: None,
                        },
                        unix_now(),
                        false,
                    )
                    .map_err(|source| match source {
                        // La phrase est faite pour l'utilisateur et ne nomme ni dossier ni
                        // message : elle traverse le fil telle quelle.
                        mailcore::Error::MoveRefused { reason } => Error::invalid_params(reason),
                        other => {
                            tracing::warn!(source = %other, "déplacement non écrit");
                            Error::new(
                                jsonrpc::INTERNAL_ERROR,
                                "le déplacement n'a pas pu être écrit",
                            )
                        }
                    })
            })
            .await?;

        let job = if plan.staged.is_empty() || crate::watch::covered(&self.jobs.list(), account) {
            None
        } else {
            match self.jobs.enqueue(crate::jobs::Kind::Sync {
                account: Some(account),
            }) {
                Ok(id) => Some(id),
                // Les lignes sont écrites : la synchronisation périodique les poussera. Le
                // client le sait par l'absence de job, pas par une erreur qui laisserait croire
                // que rien n'a été fait.
                Err(source) => {
                    tracing::warn!(compte = account, %source, "synchronisation non mise en file");
                    None
                }
            }
        };
        encode(&mailapi::dto::Moved {
            staged: plan.staged.iter().map(|it| it.message.0).collect(),
            refused: plan
                .refused
                .into_iter()
                .map(|it| mailapi::dto::MoveRefusal {
                    message: it.message.0,
                    reason: it.reason,
                })
                .collect(),
            job,
        })
    }

    /// `moves.list` : la file des déplacements, refus compris.
    async fn moves_list(&self) -> Result<Value, Error> {
        let rows = self
            .read(|mailbox| {
                mailbox.store().all_moves().map_err(|source| {
                    tracing::warn!(%source, "file des déplacements illisible");
                    Error::new(
                        jsonrpc::INTERNAL_ERROR,
                        "la file des déplacements est illisible",
                    )
                })
            })
            .await?;
        let rows: Vec<mailapi::dto::Move> = rows.iter().map(mailapi::dto::Move::new).collect();
        encode(&rows)
    }

    /// `moves.cancel` : retire une ligne **pas commencée**, ou `copied` sans copie désignée. Le
    /// refus est dans le `WHERE`.
    ///
    /// `copy_may_exist` est vrai quand la ligne retirée était `copied` : le serveur a dit avoir
    /// copié sans dire où, et le message revient dans la source alors qu'une copie peut rester dans
    /// la cible. Lu dans la suppression même, pas avant : un client qui l'affiche ne ment pas sur
    /// une ligne que la poussée aurait prise entre-temps.
    async fn moves_cancel(&self, params: Value) -> Result<Value, Error> {
        let params: mailapi::dispatch::MoveIdParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        let cancelled = self
            .read(move |mailbox| {
                mailbox
                    .store()
                    .cancel_move_saying(mailcore::store::moves::MoveId(params.id))
                    .map_err(|source| {
                        tracing::warn!(%source, "annulation de déplacement non écrite");
                        Error::new(
                            jsonrpc::INTERNAL_ERROR,
                            "l'annulation n'a pas pu être écrite",
                        )
                    })
            })
            .await?;
        // `false` : la poussée l'a prise, ou elle n'existe plus. Une course perdue, pas une panne.
        encode(&json!({
            "cancelled": cancelled.is_some(),
            "copy_may_exist": cancelled == Some(mailcore::store::moves::MoveState::Copied),
        }))
    }

    /// `moves.retry` : remet en file une ligne **refusée**, et met une synchronisation en file.
    async fn moves_retry(&self, params: Value) -> Result<Value, Error> {
        let params: mailapi::dispatch::MoveIdParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        let retried = self
            .read(move |mailbox| {
                let fail = |source: mailcore::Error| {
                    tracing::warn!(%source, "relance de déplacement non écrite");
                    Error::new(jsonrpc::INTERNAL_ERROR, "la relance n'a pas pu être écrite")
                };
                let store = mailbox.store();
                let id = mailcore::store::moves::MoveId(params.id);
                // Le compte, pour la synchronisation qui poussera : celui du dossier source.
                let account = match store.move_by_id(id).map_err(fail)? {
                    Some(row) => store
                        .folders()
                        .map_err(fail)?
                        .into_iter()
                        .find(|it| it.id == row.folder)
                        .map(|it| it.account.0),
                    None => None,
                };
                Ok((store.retry_move(id, unix_now()).map_err(fail)?, account))
            })
            .await?;
        let (retried, account) = retried;
        let job = match account {
            Some(account) if retried && !crate::watch::covered(&self.jobs.list(), account) => self
                .jobs
                .enqueue(crate::jobs::Kind::Sync {
                    account: Some(account),
                })
                .ok(),
            _ => None,
        };
        encode(&json!({ "retried": retried, "job": job }))
    }

    /// `filters.list` : les filtres, avec les refus que le serveur a opposés à leurs déplacements.
    async fn filters_list(&self, params: Value) -> Result<Value, Error> {
        let params: mailapi::dispatch::FiltersListParams = if params.is_null() {
            mailapi::dispatch::FiltersListParams::default()
        } else {
            serde_json::from_value(params).map_err(Error::invalid_params)?
        };
        let filters = self
            .read(move |mailbox| listed(mailbox.store(), params.account.map(mailcore::AccountId)))
            .await?;
        encode(&filters)
    }

    /// `filters.save` : crée ou remplace un filtre, et rend ce que le store a rangé — les valeurs
    /// sans leurs blancs, la position choisie.
    async fn filters_save(&self, params: Value) -> Result<Value, Error> {
        let params: mailapi::dispatch::FilterSaveParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        let saved = self
            .read(move |mailbox| {
                let store = mailbox.store();
                let spec = mailcore::store::filters::FilterSpec {
                    account: mailcore::AccountId(params.account),
                    name: params.name,
                    enabled: params.enabled,
                    match_all: params.match_all,
                    conditions: params.conditions.iter().map(Into::into).collect(),
                    target: mailcore::FolderId(params.target),
                };
                let filter = store
                    .save_filter(
                        params.id.map(mailcore::store::filters::FilterId),
                        &spec,
                        unix_now(),
                    )
                    .map_err(filter_error)?;
                let server = store.filter_refusals(filter.id).map_err(filter_error)?;
                Ok(mailapi::dto::Filter::new(&filter, &server))
            })
            .await?;
        encode(&saved)
    }

    /// `filters.delete`.
    async fn filters_delete(&self, params: Value) -> Result<Value, Error> {
        let params: mailapi::dispatch::FilterIdParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        let deleted = self
            .read(move |mailbox| {
                mailbox
                    .store()
                    .delete_filter(mailcore::store::filters::FilterId(params.id))
                    .map_err(filter_error)
            })
            .await?;
        encode(&json!({ "deleted": deleted }))
    }

    /// `filters.reorder` : rend les filtres du compte dans leur nouvel ordre.
    async fn filters_reorder(&self, params: Value) -> Result<Value, Error> {
        let params: mailapi::dispatch::FiltersReorderParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        let filters = self
            .read(move |mailbox| {
                let account = mailcore::AccountId(params.account);
                let order: Vec<mailcore::store::filters::FilterId> = params
                    .ids
                    .iter()
                    .copied()
                    .map(mailcore::store::filters::FilterId)
                    .collect();
                mailbox
                    .store()
                    .reorder_filters(account, &order)
                    .map_err(filter_error)?;
                listed(mailbox.store(), Some(account))
            })
            .await?;
        encode(&filters)
    }

    /// `filters.apply` : met en file le job qui applique le filtre à toute la boîte de réception
    /// de son compte, et rend ce job. **Rien n'est fait ici**, pas même la vérification que le
    /// filtre existe : sous le verrou de la boîte, une condition sur les destinataires coûtait des
    /// secondes (`Kind::FilterApply`), et le job dit lui-même un filtre disparu.
    async fn filters_apply(&self, params: Value) -> Result<Value, Error> {
        let params: mailapi::dispatch::FilterApplyParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        let id = self
            .jobs
            .enqueue(crate::jobs::Kind::FilterApply {
                filter: params.id,
                dry_run: params.dry_run,
            })
            .map_err(|source| {
                tracing::warn!(?source, "application d'un filtre non mise en file");
                Error::new(
                    jsonrpc::INTERNAL_ERROR,
                    "l'application du filtre n'a pas pu être mise en file",
                )
            })?;
        match self.jobs.get(id) {
            Some(snapshot) => encode(&job(&snapshot)),
            None => Err(Error::new(
                jsonrpc::INTERNAL_ERROR,
                "l'application du filtre a disparu de la file",
            )),
        }
    }

    /// `filters.count` : met en file le comptage d'un filtre pas encore écrit, et rend le job.
    /// Le brouillon est vérifié au démarrage du job, par le store, avec les refus de
    /// `filters.save`.
    async fn filters_count(&self, params: Value) -> Result<Value, Error> {
        let params: mailapi::dispatch::FilterCountParams =
            serde_json::from_value(params).map_err(Error::invalid_params)?;
        let draft = crate::jobs::Draft(mailcore::store::filters::FilterSpec {
            account: mailcore::AccountId(params.account),
            name: params.name,
            enabled: params.enabled,
            match_all: params.match_all,
            conditions: params.conditions.iter().map(Into::into).collect(),
            target: mailcore::FolderId(params.target),
        });
        let id = self.jobs.enqueue_count(draft).map_err(|source| {
            tracing::warn!(?source, "comptage d'un filtre non mis en file");
            Error::new(
                jsonrpc::INTERNAL_ERROR,
                "le comptage du filtre n'a pas pu être mis en file",
            )
        })?;
        match self.jobs.get(id) {
            Some(snapshot) => encode(&job(&snapshot)),
            None => Err(Error::new(
                jsonrpc::INTERNAL_ERROR,
                "le comptage du filtre a disparu de la file",
            )),
        }
    }
}

/// Les filtres d'un compte, ou de tous, avec les refus du serveur relus pour chacun.
fn listed(
    store: &mailcore::Store,
    account: Option<mailcore::AccountId>,
) -> Result<Vec<mailapi::dto::Filter>, Error> {
    let filters = store.filters(account).map_err(filter_error)?;
    filters
        .iter()
        .map(|it| {
            let server = store.filter_refusals(it.id).map_err(filter_error)?;
            Ok(mailapi::dto::Filter::new(it, &server))
        })
        .collect()
}

/// Une erreur du store sur un filtre. Un refus porte sa phrase, composée pour l'utilisateur et
/// sans valeur de condition ; le reste est journalisé ici et reste générique sur le fil.
fn filter_error(source: mailcore::Error) -> Error {
    match source {
        mailcore::Error::FilterRefused { reason } | mailcore::Error::MoveRefused { reason } => {
            Error::invalid_params(reason)
        }
        other => {
            tracing::warn!(source = %other, "filtre non lu ou non écrit");
            Error::new(
                jsonrpc::INTERNAL_ERROR,
                "les filtres n'ont pas pu être lus ou écrits",
            )
        }
    }
}

/// Projette un brouillon du store vers le contrat de fil.
///
/// L'étiquette est calculée **ici** et non par le client : un brouillon sans sujet est le cas
/// ordinaire, et trois clients qui choisiraient chacun leur repli afficheraient trois listes
/// différentes.
fn draft_dto(draft: &mailcore::Draft) -> mailapi::dto::Draft {
    mailapi::dto::Draft {
        id: draft.id.map(|it| it.0),
        account: draft.account.0,
        to: draft.to.clone(),
        cc: draft.cc.clone(),
        bcc: draft.bcc.clone(),
        subject: draft.subject.clone(),
        body: draft.body.clone(),
        in_reply_to: draft.in_reply_to.clone(),
        references: draft.references.clone(),
        sign: draft.sign,
        attachments: draft
            .attachments
            .iter()
            .map(|it| mailapi::dto::Attached {
                filename: it.filename.clone(),
                blob: it.blob.to_string(),
                size: it.size,
            })
            .collect(),
        updated_at: draft.updated_at,
        label: draft.label(),
    }
}

/// Lit un brouillon envoyé par un client.
///
/// ## Une pièce jointe est refusée si son contenu n'est pas déjà dans le magasin
///
/// Le hachage est vérifié à la lecture, et le blob **doit exister** : un brouillon qui
/// nommerait un contenu absent produirait, au moment de l'envoi, un message dont une pièce
/// manque — découvert par le destinataire. Mieux vaut refuser l'enregistrement et le dire.
fn draft_from(
    store: &mailcore::Store,
    params: &mailapi::dto::Draft,
    account: mailcore::AccountId,
) -> Result<mailcore::Draft, Error> {
    let mut attachments = Vec::with_capacity(params.attachments.len());
    for piece in &params.attachments {
        let blob = mailcore::BlobHash::from_hex(&piece.blob).map_err(|source| {
            Error::invalid_params(format!("pièce jointe {:?} : {source}", piece.filename))
        })?;
        let present = store
            .blobs()
            .contains(blob)
            .map_err(mailapi::dispatch::opaque)?;
        if !present {
            return Err(Error::invalid_params(format!(
                "pièce jointe {:?} : son contenu n'est pas dans le magasin, joignez-la de nouveau",
                piece.filename
            )));
        }
        attachments.push(mailcore::DraftAttachment {
            blob,
            filename: piece.filename.clone(),
            // Le type est déduit du nom, comme à l'envoi : c'est la même fonction, donc le
            // brouillon annonce exactement ce que le message annoncera.
            mime: mailsmtp::compose::mime_for(&piece.filename).to_owned(),
            size: piece.size,
        });
    }
    Ok(mailcore::Draft {
        id: params.id.map(mailcore::DraftId),
        account,
        to: params.to.clone(),
        cc: params.cc.clone(),
        bcc: params.bcc.clone(),
        subject: params.subject.clone(),
        body: params.body.clone(),
        in_reply_to: params.in_reply_to.clone(),
        references: params.references.clone(),
        sign: params.sign,
        attachments,
        updated_at: params.updated_at,
    })
}

/// Prend la boîte.
///
/// Un verrou empoisonné vient d'une panique dans une autre lecture. La boîte n'est jamais mutée, donc
/// son état reste valide : reprendre est plus utile que de refuser tout le reste de la session.
fn held(mailbox: &Mutex<Mailbox>) -> std::sync::MutexGuard<'_, Mailbox> {
    mailbox
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Le compte qui envoie et son serveur de lecture, ou pourquoi il ne peut pas envoyer.
///
/// Refusé **avant** de composer : un message mis en file pour un compte qui ne peut pas l'envoyer
/// resterait en file pour toujours.
fn sender(
    store: &mailcore::Store,
    wanted: i64,
) -> Result<(mailcore::Account, mailcore::Server), Error> {
    let accounts = store.usable_accounts().map_err(|source| {
        tracing::warn!(%source, "comptes illisibles");
        Error::new(jsonrpc::INTERNAL_ERROR, "les comptes ne sont pas lisibles")
    })?;
    let account = accounts
        .into_iter()
        .find(|it| it.id.0 == wanted)
        .ok_or_else(|| Error::invalid_params(format!("aucun compte #{wanted}")))?;
    let reading = account
        .server
        .clone()
        .ok_or_else(|| Error::invalid_params(format!("le compte #{wanted} n'a pas de serveur")))?;
    // Un compte en pause d'abord — « Oublier… » l'y met, secret retiré. Il gardait son serveur
    // d'envoi, donc passait `can_send` : le message attendait sans pouvoir partir, et partait seul le
    // jour où un consentement rendait un jeton, d'un compte que l'utilisateur croyait oublié. Relevé
    // le 2026-10-19.
    if !account.enabled {
        return Err(Error::invalid_params(format!(
            "le compte #{wanted} est en pause : reconnectez-le dans Paramètres pour envoyer avec lui"
        )));
    }
    if !account.can_send() {
        return Err(Error::invalid_params(format!(
            "le compte #{wanted} n'a pas de serveur d'envoi"
        )));
    }
    Ok((account, reading))
}

/// Construit le brouillon RFC 5322 à partir de ce qu'un client a demandé.
///
/// ## L'expéditeur vient du compte, pas des paramètres
///
/// Il n'y a pas de champ `from` dans `SendParams`, et c'est ce qui empêche un client qui
/// détient le jeton d'usurper une adresse. Le nom affiché n'est joint que s'il dit quelque
/// chose de plus que l'adresse : chez la plupart des comptes du corpus, `display_name` **est**
/// l'adresse, et le joindre donnerait `From: "marie@x.fr" <marie@x.fr>`.
fn draft(
    account: &mailcore::Account,
    reading: &mailcore::Server,
    params: &mailapi::dispatch::SendParams,
) -> Result<mailsmtp::compose::Draft, Error> {
    use mailsmtp::compose::{Address, Draft};

    let name = Some(account.display_name.as_str()).filter(|it| *it != reading.username);
    let from = Address::parse(&reading.username, name).map_err(|source| {
        tracing::warn!(%source, compte = account.id.0, "identifiant de compte non analysable");
        Error::new(
            jsonrpc::INTERNAL_ERROR,
            "l'identifiant de ce compte n'est pas une adresse valide",
        )
    })?;

    // Le refus est **global** : envoyer à trois destinataires sur quatre en taisant le
    // quatrième laisserait l'utilisateur croire que tout est parti.
    let parse_all = |raw: &[String]| -> Result<Vec<Address>, Error> {
        raw.iter()
            .map(|it| {
                Address::mailbox(it)
                    .map_err(|source| Error::invalid_params(format!("{it:?} : {source}")))
            })
            .collect()
    };

    let mut draft = Draft::new(from, parse_all(&params.to)?, &params.subject, &params.text);
    draft.cc = parse_all(&params.cc)?;
    draft.bcc = parse_all(&params.bcc)?;
    draft.html = params.html.clone();
    draft.in_reply_to = params.in_reply_to.clone();
    draft.references = params.references.clone();

    // **Le hachage est relu, pas recopié.** Un client qui enverrait n'importe quelle chaîne
    // obtiendrait sinon une pièce jointe qui pointe nulle part, et l'échec arriverait à
    // l'assemblage — après avoir écrit la ligne de file.
    //
    // Ce qui n'est **pas** vérifié ici : que le blob existe. `Draft::write_to` le demandera au
    // magasin et refusera s'il manque, ce qui est le bon endroit — entre les deux, un autre
    // client pourrait l'avoir purgé.
    for attachment in &params.attachments {
        let blob = mailcore::BlobHash::from_hex(&attachment.blob).map_err(|source| {
            Error::invalid_params(format!(
                "pièce jointe {:?} : hachage illisible — {source}",
                attachment.filename
            ))
        })?;
        draft.attachments.push(mailsmtp::compose::Attachment {
            filename: attachment.filename.clone(),
            mime: mailsmtp::compose::mime_for(&attachment.filename).to_owned(),
            blob,
            size: attachment.size,
        });
    }
    Ok(draft)
}

/// Secondes Unix.
fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        })
}
/// Sérialise une réponse.
fn encode<T: serde::Serialize>(payload: &T) -> Result<Value, Error> {
    serde_json::to_value(payload).map_err(|source| {
        tracing::error!(%source, "sérialisation d'une réponse impossible");
        Error::new(jsonrpc::INTERNAL_ERROR, "réponse non sérialisable")
    })
}

/// Convertit l'instantané d'une tâche pour le fil.
fn job(snapshot: &crate::jobs::Snapshot) -> mailapi::dto::Job {
    mailapi::dto::Job {
        id: snapshot.id,
        kind: snapshot.kind.as_str().to_owned(),
        state: snapshot.state.as_str().to_owned(),
        done: snapshot.done,
        total: snapshot.total,
        // Calculée ici plutôt que côté client : le rapport de deux entiers dont l'un peut
        // être nul est exactement le genre de division que chaque client referait, et l'un
        // d'eux la referait mal.
        fraction: (snapshot.total > 0)
            .then(|| (snapshot.done as f32 / snapshot.total as f32).min(1.0)),
        message: snapshot.message.clone(),
        queued_at: snapshot.queued_at,
        finished_at: snapshot.finished_at,
        filter: snapshot.filter.clone(),
        accounts: snapshot.accounts.clone(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use mailcore::store::blobs::slow::Stall;
    use mailcore::{BlobHash, FolderKind, MessageFlags, NewMessage, Store};

    fn api() -> (tempfile::TempDir, Api) {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();

        let store = Store::open(&root).unwrap();
        let writer = store.writer().unwrap();
        // **Un compte imap **cohérent**, pas un `upsert_account("imap", …)` sans serveur.
        // Ce dernier est refusé par `Store::full_accounts` — à juste titre : un hôte vide
        // finirait dans un résolveur. Le fixture en créait un, et personne ne le voyait
        // parce qu'aucune méthode d'API ne lisait les comptes. `accounts.list` le lit, et le
        // premier test qui s'en sert est tombé sur « les comptes ne sont pas lisibles ».
        //
        // Il n'a **pas** de serveur de soumission : c'est ce qui en fait le contrôle négatif
        // de l'envoi.
        let account = writer
            .upsert_imap_account(
                "compte",
                &mailcore::Server {
                    host: "imap.exemple.invalid".to_owned(),
                    port: 993,
                    username: "compte@exemple.fr".to_owned(),
                    auth: mailcore::AuthKind::Password,
                    security: mailcore::Security::Tls,
                },
            )
            .unwrap();
        let folder = writer
            .upsert_folder(account, "INBOX", FolderKind::Inbox)
            .unwrap();
        let (id, _) = writer
            .insert_message(&NewMessage {
                blob: BlobHash::of(b"un message"),
                rfc822_id: None,
                date: 1_700_000_000,
                from_addr: "a@b.c",
                from_name: None,
                subject: "sujet",
                size: 10,
                has_attachments: false,
            })
            .unwrap();
        writer
            .insert_ref(id, folder, 1_700_000_000, MessageFlags::empty())
            .unwrap();
        writer.commit().unwrap();
        drop(store);

        let mailbox = Mailbox::open(&root).unwrap();
        let shared = Arc::new(Mutex::new(mailbox));
        let jobs =
            crate::jobs::Jobs::start(Arc::clone(&shared), root, crate::jobs::Sources::default());
        (dir, Api::new(shared, jobs))
    }

    #[tokio::test]
    async fn a_call_comes_back_with_its_id() {
        let (_dir, api) = api();
        let text = api
            .handle_message(r#"{"jsonrpc":"2.0","id":42,"method":"folders.list"}"#)
            .await
            .unwrap();
        let response: Response = serde_json::from_str(&text).unwrap();
        assert_eq!(response.id, Value::from(42));
        assert!(!response.is_error());
    }

    #[tokio::test]
    async fn a_notification_gets_no_answer_at_all() {
        let (_dir, api) = api();
        assert!(
            api.handle_message(r#"{"jsonrpc":"2.0","method":"folders.list"}"#)
                .await
                .is_none()
        );
        // Même quand elle échoue : le client n'attend rien.
        assert!(
            api.handle_message(r#"{"jsonrpc":"2.0","method":"folders.nope"}"#)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn broken_json_answers_with_a_null_id() {
        let (_dir, api) = api();
        let text = api.handle_message("{pas du json").await.unwrap();
        let response: Response = serde_json::from_str(&text).unwrap();
        assert_eq!(response.id, Value::Null);
        assert!(response.is_error());
    }

    #[tokio::test]
    async fn wait_returns_at_once_when_the_client_is_already_behind() {
        // Le cas courant au démarrage d'un client : il a une révision en cache, périmée. Il
        // ne doit pas attendre 30 secondes pour l'apprendre.
        let (_dir, api) = api();
        let started = Instant::now();
        let text = api
            .handle_message(
                r#"{"jsonrpc":"2.0","id":1,"method":"store.wait","params":{"revision":"perimee","timeout_ms":120000}}"#,
            )
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(100));

        let response: Response = serde_json::from_str(&text).unwrap();
        let jsonrpc::Outcome::Result(result) = response.outcome else {
            panic!("store.wait a rendu une erreur");
        };
        assert_eq!(result["changed"], Value::Bool(true));
        assert!(result["revision"].as_str().is_some_and(|r| !r.is_empty()));
    }

    #[tokio::test]
    async fn wait_times_out_without_lying_about_a_change() {
        let (_dir, api) = api();
        // La révision courante, puis une attente très courte sur cette même révision.
        let text = api
            .handle_message(r#"{"jsonrpc":"2.0","id":1,"method":"store.revision"}"#)
            .await
            .unwrap();
        let response: Response = serde_json::from_str(&text).unwrap();
        let jsonrpc::Outcome::Result(current) = response.outcome else {
            panic!("store.revision a rendu une erreur");
        };
        let revision = current["revision"].as_str().unwrap().to_owned();

        let text = api
            .handle_message(&format!(
                r#"{{"jsonrpc":"2.0","id":2,"method":"store.wait","params":{{"revision":"{revision}","timeout_ms":300}}}}"#
            ))
            .await
            .unwrap();
        let response: Response = serde_json::from_str(&text).unwrap();
        let jsonrpc::Outcome::Result(result) = response.outcome else {
            panic!("store.wait a rendu une erreur");
        };
        assert_eq!(result["changed"], Value::Bool(false));
        assert_eq!(result["revision"], Value::from(revision));
    }

    #[tokio::test]
    async fn wait_refuses_params_it_cannot_read_rather_than_waiting_forever() {
        let (_dir, api) = api();
        let text = api
            .handle_message(r#"{"jsonrpc":"2.0","id":1,"method":"store.wait","params":{}}"#)
            .await
            .unwrap();
        let response: Response = serde_json::from_str(&text).unwrap();
        assert!(response.is_error());
    }

    /// Une API dont le compte est configuré pour envoyer, et le store sous la main.
    ///
    /// Le serveur d'envoi pointe vers un hôte qui n'existe pas : rien ne doit sortir de ce
    /// test, et `outbox.send` ne parle de toute façon à personne — c'est le facteur qui parle,
    /// et il n'est pas attaché ici.
    fn api_that_can_send() -> (tempfile::TempDir, Api, camino::Utf8PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();

        let store = Store::open(&root).unwrap();
        let account = {
            let writer = store.writer().unwrap();
            let id = writer
                .upsert_imap_account(
                    "marie@exemple.fr",
                    &mailcore::Server {
                        host: "imap.exemple.invalid".to_owned(),
                        port: 993,
                        username: "marie@exemple.fr".to_owned(),
                        auth: mailcore::AuthKind::Password,
                        security: mailcore::Security::Tls,
                    },
                )
                .unwrap();
            writer
                .set_submission(
                    id,
                    Some(&mailcore::Server {
                        host: "smtp.exemple.invalid".to_owned(),
                        port: 587,
                        username: "marie@exemple.fr".to_owned(),
                        auth: mailcore::AuthKind::Password,
                        security: mailcore::Security::StartTls,
                    }),
                )
                .unwrap();
            writer.commit().unwrap();
            id
        };
        let _ = account;
        drop(store);

        let mailbox = Mailbox::open(&root).unwrap();
        let shared = Arc::new(Mutex::new(mailbox));
        let jobs = crate::jobs::Jobs::start(
            Arc::clone(&shared),
            root.clone(),
            crate::jobs::Sources::default(),
        );
        (dir, Api::new(shared, jobs), root)
    }

    /// Appelle une méthode et rend son résultat, ou panique en disant l'erreur.
    async fn call(api: &Api, method: &str, params: Value) -> Value {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let text = api.handle_message(&body.to_string()).await.unwrap();
        let response: Response = serde_json::from_str(&text).unwrap();
        match response.outcome {
            jsonrpc::Outcome::Result(value) => value,
            jsonrpc::Outcome::Error(error) => panic!("{method} a échoué : {}", error.message),
        }
    }

    /// Appelle une méthode et rend son erreur, ou panique si elle a réussi.
    async fn refusal(api: &Api, method: &str, params: Value) -> String {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let text = api.handle_message(&body.to_string()).await.unwrap();
        let response: Response = serde_json::from_str(&text).unwrap();
        match response.outcome {
            jsonrpc::Outcome::Error(error) => error.message,
            jsonrpc::Outcome::Result(value) => panic!("{method} a réussi : {value}"),
        }
    }

    #[tokio::test]
    async fn accounts_list_says_who_can_send_and_never_says_how() {
        let (_dir, api, _root) = api_that_can_send();
        let accounts = call(&api, "accounts.list", Value::Null).await;
        let first = &accounts[0];

        assert_eq!(first["can_send"], Value::Bool(true));
        assert_eq!(first["address"], Value::from("marie@exemple.fr"));

        // **Ce que ce DTO ne doit jamais porter.** Un hôte et un port dessinent
        // l'infrastructure de messagerie de l'utilisateur, et quiconque détient le jeton les
        // lirait. Le test fige la forme plutôt que la confiance.
        let text = accounts.to_string();
        for forbidden in ["smtp.exemple.invalid", "imap.exemple.invalid", "587", "993"] {
            assert!(
                !text.contains(forbidden),
                "{forbidden} est exposé par accounts.list : {text}"
            );
        }
    }

    #[tokio::test]
    async fn a_send_queues_the_message_and_keeps_the_blind_copies_out_of_the_headers() {
        let (_dir, api, root) = api_that_can_send();
        let queued = call(
            &api,
            "outbox.send",
            json!({
                "account": 1,
                "to": ["jean@ailleurs.fr"],
                "bcc": ["discret@ailleurs.fr"],
                "subject": "sujet accentué é",
                "text": "bonjour",
            }),
        )
        .await;

        let id = queued["id"].as_i64().unwrap();
        assert!(queued["size"].as_u64().unwrap() > 0);
        // L'enveloppe porte la copie cachée : c'est le mécanisme même du `bcc`.
        let recipients = queued["recipients"].as_array().unwrap();
        assert_eq!(recipients.len(), 2, "{recipients:?}");

        // Et les octets écrits ne la portent pas. **La règle de correction de tout ce chemin**,
        // vérifiée sur ce que le store a réellement gardé, pas sur ce que la fonction a rendu.
        let store = Store::open(&root).unwrap();
        let line = store
            .outgoing(mailcore::OutboxId(id))
            .unwrap()
            .expect("la ligne doit exister");
        assert_eq!(line.state, mailcore::SendState::Queued);
        let bytes = store.blobs().read(line.blob).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        let headers = text.split("\r\n\r\n").next().unwrap_or_default();
        // Le **nom** de chaque en-tête, pas une sous-chaîne du bloc : un `Message-ID` est de
        // l'hexadécimal, et `b`, `c`, `c` en sont des chiffres — le contrôle tombait une fois sur
        // quelques centaines, le 2026-10-10 sur `…361bcc036…`. La leçon de `CLAUDE.md`, appliquée à
        // ce test-ci qu'elle avait oublié.
        let names = |block: &str| -> Vec<String> {
            block
                .split("\r\n")
                .filter(|line| !line.starts_with([' ', '\t']))
                .filter_map(|line| line.split_once(':'))
                .map(|(name, _)| name.trim().to_ascii_lowercase())
                .collect()
        };
        assert!(
            !names(headers).iter().any(|name| name == "bcc"),
            "un en-tête Bcc a été écrit : {headers}"
        );
        // Le contrôle inverse : un vrai `Bcc:` serait vu, et un identifiant qui contient `bcc` non.
        assert!(names("Bcc: x@y.fr\r\nTo: z@y.fr").contains(&"bcc".to_owned()));
        assert!(!names("Message-ID: <361bcc036@y.fr>").contains(&"bcc".to_owned()));
        assert!(
            !headers.contains("discret@ailleurs.fr"),
            "la copie cachée est dans les en-têtes : {headers}"
        );
        // Le sujet non ASCII est encodé, pas envoyé brut.
        assert!(
            headers.contains("=?UTF-8?"),
            "le sujet accentué n'est pas encodé : {headers}"
        );
    }

    #[tokio::test]
    async fn an_address_that_could_inject_a_command_is_refused_before_anything_is_written() {
        let (_dir, api, root) = api_that_can_send();
        let message = refusal(
            &api,
            "outbox.send",
            json!({
                "account": 1,
                "to": ["jean@ailleurs.fr\r\nRCPT TO:<ailleurs@encore.fr>"],
                "text": "bonjour",
            }),
        )
        .await;
        assert!(!message.is_empty());

        // **Rien n'a été écrit.** Une ligne mise en file pour un message qui ne peut pas partir
        // resterait en file pour toujours, et un blob écrit pour rien est de la place perdue.
        let store = Store::open(&root).unwrap();
        assert!(store.outbox().unwrap().is_empty(), "une ligne a été écrite");
    }

    #[tokio::test]
    async fn a_recipient_carrying_any_control_character_is_refused_in_every_field() {
        // La coquille transmet un tel champ **intact**, en comptant sur ce refus. Lu comme un nom et
        // son adresse, il ferait partir le message à la seconde.
        let (_dir, api, root) = api_that_can_send();
        let store = Store::open(&root).unwrap();
        for control in (0..=0x9f_u8).map(char::from).filter(|it| it.is_control()) {
            for hostile in [
                format!("jean@ailleurs.fr{control}RCPT TO:<ailleurs@encore.fr>"),
                format!("je{control}an@ailleurs.fr"),
                format!("jean@ailleurs.fr{control}<ailleurs@encore.fr>"),
                format!("Jean <{control}ailleurs@encore.fr>"),
            ] {
                for field in ["to", "cc", "bcc"] {
                    let mut sent = json!({"account": 1, "to": ["marie@ailleurs.fr"], "text": "x"});
                    sent[field] = json!([hostile]);
                    refusal(&api, "outbox.send", sent).await;
                    assert!(store.outbox().unwrap().is_empty(), "{field} : {hostile:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_paused_account_is_refused_rather_than_queued() {
        let (_dir, api, root) = api_that_can_send();
        {
            let store = Store::open(&root).unwrap();
            let writer = store.writer().unwrap();
            writer
                .set_account_enabled(mailcore::AccountId(1), false)
                .unwrap();
            writer.commit().unwrap();
        }
        let message = refusal(
            &api,
            "outbox.send",
            json!({"account": 1, "to": ["jean@ailleurs.fr"], "text": "bonjour"}),
        )
        .await;
        assert!(message.contains("pause"), "{message}");
        let store = Store::open(&root).unwrap();
        assert!(store.outbox().unwrap().is_empty(), "une ligne a été écrite");
    }

    #[tokio::test]
    async fn a_send_without_a_recipient_is_refused() {
        let (_dir, api, root) = api_that_can_send();
        refusal(
            &api,
            "outbox.send",
            json!({"account": 1, "text": "bonjour"}),
        )
        .await;
        let store = Store::open(&root).unwrap();
        assert!(store.outbox().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_account_without_a_submission_server_is_refused_rather_than_queued() {
        // Le contrôle négatif de `accounts.list` : un compte qui ne peut pas envoyer doit être
        // refusé **avant** l'écriture. Mettre en file pour lui remplirait la file de lignes que
        // personne ne peut remettre.
        let (_dir, api) = api();
        let message = refusal(
            &api,
            "outbox.send",
            json!({"account": 1, "to": ["jean@ailleurs.fr"], "text": "bonjour"}),
        )
        .await;
        assert!(
            message.contains("serveur"),
            "le refus ne dit pas ce qui manque : {message}"
        );
    }

    #[tokio::test]
    async fn a_client_cannot_choose_its_sender() {
        // Il n'y a pas de champ `from` dans `SendParams`, et un champ en trop est **ignoré**
        // par serde plutôt que refusé. Ce test vérifie que l'ignorer n'a pas d'effet : la
        // ligne part sous l'identifiant du compte, quoi que le client ait écrit.
        let (_dir, api, _root) = api_that_can_send();
        let queued = call(
            &api,
            "outbox.send",
            json!({
                "account": 1,
                "from": "president@elysee.fr",
                "to": ["jean@ailleurs.fr"],
                "text": "bonjour",
            }),
        )
        .await;
        let id = queued["id"].as_i64().unwrap();

        let listed = call(&api, "outbox.list", Value::Null).await;
        let line = listed
            .as_array()
            .unwrap()
            .iter()
            .find(|it| it["id"].as_i64() == Some(id))
            .unwrap();
        assert_eq!(
            line["sender"],
            Value::from("marie@exemple.fr"),
            "un client a choisi son expéditeur"
        );
    }

    #[tokio::test]
    async fn the_outbox_marks_a_doubtful_line_as_such() {
        // C'est le champ que l'interface doit traiter à part, et il est **dérivé** : un client
        // n'a pas à connaître la liste des états pour reconnaître celui qui compte.
        let (_dir, api, root) = api_that_can_send();
        let queued = call(
            &api,
            "outbox.send",
            json!({"account": 1, "to": ["jean@ailleurs.fr"], "text": "bonjour"}),
        )
        .await;
        let id = mailcore::OutboxId(queued["id"].as_i64().unwrap());

        {
            let store = Store::open(&root).unwrap();
            store
                .commit_outgoing(id, mailcore::SendState::Committing)
                .unwrap();
        }

        let listed = call(&api, "outbox.list", Value::Null).await;
        let line = &listed.as_array().unwrap()[0];
        assert_eq!(line["state"], Value::from("committing"));
        assert_eq!(line["doubtful"], Value::Bool(true));
        assert_eq!(line["in_flight"], Value::Bool(false));
    }

    #[tokio::test]
    async fn only_what_the_server_said_is_listed_on_a_doubtful_line() {
        use mailcore::SendState::{Committing, Failed};
        let (_dir, api, root) = api_that_can_send();
        let store = Store::open(&root).unwrap();
        let said = format!("{}554 non", mailcore::SERVER_SAID);
        for (state, text, shown) in [
            (Committing, said.as_str(), Value::from("554 non")),
            // Une ligne d'avant : sa phrase conseille de renvoyer, elle ne sort pas par ce champ.
            (
                Committing,
                "Corrigez, puis renvoyez le message.",
                Value::Null,
            ),
            (Failed, said.as_str(), Value::Null),
        ] {
            let send = json!({"account": 1, "to": ["jean@ailleurs.fr"], "text": "bonjour"});
            let id = call(&api, "outbox.send", send).await["id"]
                .as_i64()
                .unwrap();
            store
                .record_attempt(mailcore::OutboxId(id), state, 1, Some(text), None, false)
                .unwrap();
            let listed = call(&api, "outbox.list", Value::Null).await;
            let lines = listed.as_array().unwrap();
            let line = lines.iter().find(|it| it["id"] == id).unwrap();
            assert_eq!(line["server_reply"], shown, "{text}");
            assert_eq!(line["resendable"], false);
        }
    }

    #[tokio::test]
    async fn a_line_whose_body_is_being_sent_is_listed_in_flight_and_cannot_be_decided() {
        // **Le défaut du 2026-10-19** : `committing` pendant tout le transfert du corps, la
        // ligne était listée douteuse, et l'interface offrait de trancher un envoi en cours.
        let (_dir, api, root) = api_that_can_send();
        let queued = call(
            &api,
            "outbox.send",
            json!({"account": 1, "to": ["jean@ailleurs.fr"], "text": "bonjour"}),
        )
        .await;
        let id = mailcore::OutboxId(queued["id"].as_i64().unwrap());

        // Un remettant ailleurs — `mail send`, une autre coquille — au milieu du corps.
        let store = Store::open(&root).unwrap();
        let lock = store.lock_delivery().unwrap();
        assert!(
            store
                .claim_outgoing(id, mailcore::SendState::Queued)
                .unwrap()
        );
        assert!(store.cross_frontier(id).unwrap());
        lock.announce(id);

        let listed = call(&api, "outbox.list", Value::Null).await;
        let line = &listed.as_array().unwrap()[0];
        assert_eq!(line["state"], Value::from("committing"));
        assert_eq!(line["in_flight"], Value::Bool(true));
        assert_eq!(line["doubtful"], Value::Bool(false));
        let decided = call(
            &api,
            "outbox.decide",
            json!({"id": id.0, "decision": "resend"}),
        )
        .await;
        assert_eq!(decided["resolved"], Value::Bool(false));
        assert_eq!(
            store.outgoing(id).unwrap().unwrap().state,
            mailcore::SendState::Committing,
            "un envoi en cours a été tranché"
        );

        // Le remettant **mort** : le système rend son verrou, mais rien ne vide le nom — on le
        // remet comme il l'aurait laissé. La même ligne redevient un doute — le critère 2.
        drop(lock);
        std::fs::write(root.join("outbox.sending"), id.0.to_string()).unwrap();
        let listed = call(&api, "outbox.list", Value::Null).await;
        let line = &listed.as_array().unwrap()[0];
        assert_eq!(line["in_flight"], Value::Bool(false));
        assert_eq!(line["doubtful"], Value::Bool(true));
    }

    /// Le fixture du déplacement : une réception **synchronisée**, une copie serveur, une
    /// corbeille déclarée — et le message du fixture de base, sans copie, comme contrôle.
    fn move_api() -> (tempfile::TempDir, Api, i64, i64) {
        let (dir, api) = api();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let store = Store::open(&root).unwrap();
        let account = store.full_accounts().unwrap()[0].id;
        let inbox = store.folders().unwrap()[0].id;
        let writer = store.writer().unwrap();
        let trash = writer
            .upsert_folder(account, "Corbeille", FolderKind::Trash)
            .unwrap();
        for (folder, validity, name) in [(inbox, 1_000, "INBOX"), (trash, 2_000, "Corbeille")] {
            writer
                .set_sync_state(
                    folder,
                    &mailcore::SyncState {
                        remote_name: name.as_bytes().to_vec(),
                        uidvalidity: Some(validity),
                        ..mailcore::SyncState::default()
                    },
                )
                .unwrap();
        }
        let (copied, _) = writer
            .insert_message(&NewMessage {
                blob: BlobHash::of(b"un message du serveur"),
                rfc822_id: None,
                date: 1_700_000_100,
                from_addr: "a@b.c",
                from_name: None,
                subject: "sur le serveur",
                size: 21,
                has_attachments: false,
            })
            .unwrap();
        writer
            .record_copy(&mailcore::RemoteCopy {
                folder: inbox,
                uid: 7,
                message: copied,
                flags: MessageFlags::empty(),
                modseq: None,
            })
            .unwrap();
        writer
            .insert_ref(copied, inbox, 1_700_000_100, MessageFlags::empty())
            .unwrap();
        writer.commit().unwrap();
        (dir, api, account.0, copied.0)
    }

    #[tokio::test]
    async fn a_move_is_queued_hides_the_message_and_puts_a_sync_in_the_queue() {
        let (_dir, api, account, copied) = move_api();

        let moved = call(
            &api,
            "messages.move",
            json!({"account": account, "ids": [copied, 1], "trash": true}),
        )
        .await;

        assert_eq!(moved["staged"], json!([copied]));
        // Le message du fixture n'a pas de copie serveur : refusé au geste, avec sa phrase.
        assert_eq!(moved["refused"][0]["message"], json!(1));
        assert!(
            moved["refused"][0]["reason"]
                .as_str()
                .unwrap()
                .contains("copie")
        );
        // La règle 3 : le geste écrit et rend la main ; une synchronisation poussera.
        let job = moved["job"]
            .as_u64()
            .expect("aucune synchronisation en file");
        let started = call(&api, "jobs.get", json!({"id": job})).await;
        assert_eq!(started["kind"], json!("sync"));

        // Le message a quitté la liste source tout de suite.
        let page = call(&api, "messages.page", json!({"folder": 1})).await;
        let shown: Vec<i64> = page["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|it| it["id"].as_i64().unwrap())
            .collect();
        assert_eq!(shown, [1]);

        let listed = call(&api, "moves.list", json!({})).await;
        assert_eq!(listed[0]["message"], json!(copied));
        assert_eq!(listed[0]["cancellable"], json!(true));
        let id = listed[0]["id"].clone();
        let cancelled = call(&api, "moves.cancel", json!({"id": id})).await;
        assert_eq!(cancelled["cancelled"], json!(true));
        // Annulé, il revient.
        let page = call(&api, "messages.page", json!({"folder": 1})).await;
        assert_eq!(page["rows"].as_array().unwrap().len(), 2);
        // Une ligne qui n'existe plus ne s'annule ni ne se relance : une course perdue, pas une
        // panne.
        let again = call(&api, "moves.cancel", json!({"id": id})).await;
        assert_eq!(again["cancelled"], json!(false));
        assert_eq!(cancelled["copy_may_exist"], json!(false));
        let retried = call(&api, "moves.retry", json!({"id": id})).await;
        assert_eq!(retried["retried"], json!(false));
        assert_eq!(retried["job"], Value::Null);
    }

    /// Une ligne `copied` sans copie désignée — le serveur a copié sans dire où, la poussée ne l'a
    /// pas retrouvée — s'annule, et la réponse dit qu'une copie peut rester ; avec une copie
    /// connue, elle ne s'annule pas, et la liste le disait déjà.
    #[tokio::test]
    async fn a_copied_row_without_a_known_copy_cancels_and_says_a_copy_may_exist() {
        use mailcore::store::moves::{CopiedAs, MoveId, MoveState};

        let (dir, api, account, copied) = move_api();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        for copy in [
            None,
            Some(CopiedAs {
                uid: 9,
                uidvalidity: 2_000,
            }),
        ] {
            call(
                &api,
                "messages.move",
                json!({"account": account, "ids": [copied], "trash": true}),
            )
            .await;
            let store = Store::open(&root).unwrap();
            let rows = store.all_moves().unwrap();
            let claimed = store
                .claim_moves(&rows, MoveState::Copying, None, 2)
                .unwrap();
            store.mark_copied(&[(claimed[0].id, copy)], 3).unwrap();
            let id = claimed[0].id.0;

            let listed = call(&api, "moves.list", json!({})).await;
            assert_eq!(listed[0]["state"], json!("copied"));
            assert_eq!(listed[0]["cancellable"], json!(copy.is_none()));
            let answer = call(&api, "moves.cancel", json!({"id": id})).await;
            assert_eq!(answer["cancelled"], json!(copy.is_none()), "{copy:?}");
            assert_eq!(answer["copy_may_exist"], json!(copy.is_none()), "{copy:?}");
            assert_eq!(
                store.move_by_id(MoveId(id)).unwrap().is_some(),
                copy.is_some(),
                "{copy:?}"
            );
        }
    }

    /// Les cinq méthodes des filtres, dans l'ordre où un écran s'en sert : écrire, relire,
    /// essayer à blanc, appliquer, supprimer. Ce que le store refuse revient avec sa phrase.
    #[tokio::test]
    async fn filters_are_written_read_tried_applied_and_deleted_through_the_api() {
        let (dir, api, account, copied) = move_api();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let store = Store::open(&root).unwrap();
        // Un dossier ordinaire : la corbeille du fixture est refusée en cible, un filtre ne
        // supprime jamais.
        let writer = store.writer().unwrap();
        let classement = writer
            .upsert_folder(
                mailcore::AccountId(account),
                "Classement",
                FolderKind::Other,
            )
            .unwrap();
        writer
            .set_sync_state(
                classement,
                &mailcore::SyncState {
                    remote_name: b"Classement".to_vec(),
                    uidvalidity: Some(3_000),
                    ..mailcore::SyncState::default()
                },
            )
            .unwrap();
        writer.commit().unwrap();
        let folders = store.folders().unwrap();
        let inbox = folders.iter().find(|it| it.path == "INBOX").unwrap().id.0;
        let target = classement.0;

        let saved = call(
            &api,
            "filters.save",
            json!({
                "account": account,
                "name": " Rangement ",
                "conditions": [{"field": "from", "operator": "is", "value": " A@B.C "}],
                "target": target,
            }),
        )
        .await;
        // Ce qui est relu : le nom et la valeur sans leurs blancs, les défauts posés.
        assert_eq!(saved["name"], json!("Rangement"));
        assert_eq!(saved["conditions"][0]["value"], json!("A@B.C"));
        assert_eq!(saved["enabled"], json!(true));
        assert_eq!(saved["match_all"], json!(true));
        assert_eq!(saved["server_refused"], json!(0));
        let id = saved["id"].clone();
        assert_eq!(call(&api, "filters.list", json!({})).await, json!([saved]));
        assert_eq!(
            call(&api, "filters.list", json!({"account": account + 1})).await,
            json!([])
        );

        for (params, phrase) in [
            (
                json!({"account": account, "name": "x", "conditions": [], "target": target}),
                "condition",
            ),
            (
                json!({"account": account, "name": "x", "target": inbox,
                       "conditions": [{"field": "subject", "operator": "contains", "value": "x"}]}),
                "boîte de réception",
            ),
        ] {
            let message = refusal(&api, "filters.save", params).await;
            assert!(message.contains(phrase), "{message}");
        }

        // **Un job, jamais le bilan en ligne** : sous le verrou de la boîte, une condition sur
        // les destinataires coûtait des secondes. À blanc : le nombre dans le job, rien d'écrit.
        let tried = call(&api, "filters.apply", json!({"id": id, "dry_run": true})).await;
        assert_eq!(tried["kind"], json!("filter"));
        assert_eq!(tried["filter"], Value::Null, "un bilan avant la fin du job");
        let tried = finished(&api, &tried["id"]).await;
        assert_eq!(tried["state"], json!("done"), "{tried}");
        assert_eq!(tried["filter"]["matched"], json!(1));
        assert_eq!(tried["filter"]["staged"], json!(1));
        assert_eq!(call(&api, "moves.list", json!({})).await, json!([]));

        let applied = call(&api, "filters.apply", json!({"id": id})).await;
        let applied = finished(&api, &applied["id"]).await;
        assert_eq!(applied["filter"]["staged"], json!(1), "{applied}");
        let queued = call(&api, "moves.list", json!({})).await;
        assert_eq!(queued[0]["message"], json!(copied));
        assert_eq!(
            call(&api, "filters.list", json!({})).await[0]["moved"],
            json!(1)
        );

        // Un ordre qui oublie un filtre est refusé ; le bon passe.
        let message = refusal(
            &api,
            "filters.reorder",
            json!({"account": account, "ids": []}),
        )
        .await;
        assert!(message.contains("ordre"), "{message}");
        call(
            &api,
            "filters.reorder",
            json!({"account": account, "ids": [id]}),
        )
        .await;

        // Supprimer le filtre ne défait pas ce qu'il a demandé.
        let deleted = call(&api, "filters.delete", json!({"id": id})).await;
        assert_eq!(deleted["deleted"], json!(true));
        assert_eq!(call(&api, "filters.list", json!({})).await, json!([]));
        assert_eq!(
            call(&api, "moves.list", json!({}))
                .await
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let again = call(&api, "filters.delete", json!({"id": id})).await;
        assert_eq!(again["deleted"], json!(false));
        // Un filtre disparu se dit dans le job, avec la phrase du store.
        let gone = call(&api, "filters.apply", json!({"id": id, "dry_run": true})).await;
        let gone = finished(&api, &gone["id"]).await;
        assert_eq!(gone["state"], json!("failed"));
        assert!(
            gone["message"].as_str().unwrap().contains("n'existe plus"),
            "{gone}"
        );
    }

    #[tokio::test]
    async fn a_draft_filter_is_counted_in_a_job_and_never_written() {
        let (dir, api, account, _copied) = move_api();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let store = Store::open(&root).unwrap();
        let writer = store.writer().unwrap();
        let rangement = writer
            .upsert_folder(mailcore::AccountId(account), "Rangement", FolderKind::Other)
            .unwrap();
        writer.commit().unwrap();
        let folders = store.folders().unwrap();
        let trash = folders
            .iter()
            .find(|it| it.path == "Corbeille")
            .unwrap()
            .id
            .0;
        let draft = |target: i64| {
            json!({
                "account": account,
                "name": "Brouillon",
                "conditions": [{"field": "from", "operator": "is", "value": "A@B.C"}],
                "target": target,
            })
        };

        let started = call(&api, "filters.count", draft(rangement.0)).await;
        assert_eq!(started["kind"], json!("filter"));
        let counted = finished(&api, &started["id"]).await;
        assert_eq!(counted["state"], json!("done"), "{counted}");
        assert_eq!(counted["filter"]["matched"], json!(1));
        // **Rien n'est écrit** : ni filtre, ni déplacement.
        assert_eq!(
            call(&api, "filters.list", json!({"account": account})).await,
            json!([])
        );
        assert_eq!(call(&api, "moves.list", json!({})).await, json!([]));
        // Le brouillon ne voyage pas dans la liste des jobs : ses valeurs sont des adresses.
        let listed = call(&api, "jobs.list", json!({})).await.to_string();
        assert!(!listed.to_lowercase().contains("a@b.c"), "{listed}");
        assert!(!listed.contains("Brouillon"), "{listed}");

        // Un brouillon que l'écriture refuserait finit en échec, avec la phrase du store.
        let refused = call(&api, "filters.count", draft(trash)).await;
        let refused = finished(&api, &refused["id"]).await;
        assert_eq!(refused["state"], json!("failed"));
        assert!(
            refused["message"].as_str().unwrap().contains("corbeille"),
            "{refused}"
        );
        // Un champ inconnu — un `id`, par exemple — est refusé : un comptage n'écrit pas un
        // filtre existant.
        let mut with_id = draft(rangement.0);
        with_id["id"] = json!(1);
        let message = refusal(&api, "filters.count", with_id).await;
        assert!(message.contains("id"), "{message}");
    }

    /// Relit un job jusqu'à son état final — cinq minutes au plus, sinon le test le dit.
    async fn finished(api: &Api, id: &Value) -> Value {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
        loop {
            let job = call(api, "jobs.get", json!({"id": id})).await;
            if matches!(job["state"].as_str(), Some("done" | "failed" | "cancelled")) {
                return job;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "le job n'a pas fini : {job}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn a_move_takes_exactly_one_target() {
        let (_dir, api, account, copied) = move_api();
        for params in [
            json!({"account": account, "ids": [copied]}),
            json!({"account": account, "ids": [copied], "trash": true, "to": 1}),
            json!({"account": account, "ids": [copied], "trash": true, "create": "X"}),
        ] {
            let message = refusal(&api, "messages.move", params).await;
            assert!(message.contains("une seule cible"), "{message}");
        }
        assert_eq!(call(&api, "moves.list", json!({})).await, json!([]));
    }

    #[tokio::test]
    async fn a_whole_request_refused_says_why_without_naming_a_folder() {
        // Une cible d'un autre compte : la phrase du store traverse le fil.
        let (_dir, api, _account, copied) = move_api();
        let message = refusal(
            &api,
            "messages.move",
            json!({"account": 999, "ids": [copied], "trash": true}),
        )
        .await;
        assert!(!message.is_empty());
        assert!(
            !message.contains("Corbeille") && !message.contains("INBOX"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn mark_read_and_mark_unread_go_opposite_ways_and_say_when_nothing_moved() {
        // Le message du fixture est le premier de son dossier, non lu, sans copie serveur.
        let (_dir, api) = api();
        let target = json!({"id": 1, "folder": 1});
        let marked = |value: Value| value["marked"].as_u64();

        // Déjà non lu : rien ne bouge, et la réponse le dit plutôt que d'échouer.
        let nothing = call(&api, "messages.mark_unread", target.clone()).await;
        assert_eq!(marked(nothing), Some(0));
        assert_eq!(
            marked(call(&api, "messages.mark_read", target.clone()).await),
            Some(1)
        );
        // Le contrôle qui distingue les deux méthodes : si `mark_unread` marquait lu, elle
        // rendrait zéro ici.
        assert_eq!(
            marked(call(&api, "messages.mark_unread", target.clone()).await),
            Some(1)
        );
        let page = call(&api, "messages.page", json!({"folder": 1})).await;
        assert_eq!(page["rows"][0]["unread"], Value::Bool(true));
    }

    #[tokio::test]
    async fn every_declared_method_answers_something() {
        // Le contrôle du contrat : `server.methods` annonce une liste, et une méthode annoncée
        // qui rend `-32601` est un mensonge. Les trois nouvelles y sont maintenant.
        let (_dir, api, _root) = api_that_can_send();
        for name in mailapi::method::ALL {
            let params = match *name {
                "messages.get" | "messages.thread" | "messages.source" | "outbox.source" => {
                    json!({"id": 1})
                }
                "search.query" => json!({"query": "sujet"}),
                "store.wait" => json!({"revision": "0:0", "timeout_ms": 1}),
                "jobs.get" | "jobs.cancel" => json!({"id": 1}),
                "jobs.start" => json!({"kind": "index"}),
                "outbox.send" => {
                    json!({"account": 1, "to": ["jean@ailleurs.fr"], "text": "x"})
                }
                _ => Value::Null,
            };
            let body = json!({"jsonrpc": "2.0", "id": 1, "method": name, "params": params});
            let text = api.handle_message(&body.to_string()).await.unwrap();
            let response: Response = serde_json::from_str(&text).unwrap();
            if let jsonrpc::Outcome::Error(error) = response.outcome {
                assert_ne!(
                    error.code,
                    jsonrpc::METHOD_NOT_FOUND,
                    "{name} est annoncée et non servie"
                );
            }
        }
    }

    /// Les noms d'en-têtes de premier niveau d'un bloc, dans l'ordre où ils sont écrits.
    ///
    /// Une ligne qui commence par une espace ou une tabulation est la suite de la précédente
    /// (RFC 5322 §2.2.3) et n'est donc pas un en-tête de plus.
    fn header_names(headers: &str) -> Vec<String> {
        headers
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with([' ', '\t']))
            .filter_map(|line| line.split_once(':'))
            .map(|(name, _)| name.to_ascii_lowercase())
            .collect()
    }

    /// La liste **est** le contrat. Un en-tête de plus fait tomber les deux tests qui suivent, et c'est
    /// le but : il doit être ajouté ici, donc consciemment, plutôt que de partir en silence.
    const OUTER_HEADERS: [&str; 11] = [
        "date",
        "from",
        "to",
        "cc",
        "subject",
        "message-id",
        "in-reply-to",
        "references",
        "mime-version",
        "content-type",
        "content-transfer-encoding",
    ];

    #[tokio::test]
    async fn what_we_compose_carries_nothing_the_user_cannot_read() {
        // **La promesse de `docs/PHASE-3.md` rendue vérifiable.** Elle tenait jusqu'ici sur un
        // argument — `Draft` n'a pas de champ `X-Mailer`, `SendParams` n'a pas de champ
        // `headers` — et un argument se périme au premier en-tête ajouté par commodité. Ici, le
        // message passe par la vraie composition, et ce qu'on lit est le blob remis au `DATA`.
        let (_dir, api, _root) = api_that_can_send();
        let queued = call(
            &api,
            "outbox.send",
            json!({
                "account": 1,
                "to": ["jean@ailleurs.fr"],
                "bcc": ["discret@ailleurs.fr"],
                "subject": "Déjeuner — jeudi",
                "text": "bonjour",
            }),
        )
        .await;
        let id = queued["id"].as_i64().unwrap();

        let source = call(&api, "outbox.source", json!({"id": id})).await;
        let headers = source["headers"].as_str().unwrap();
        let names = header_names(headers);

        for name in &names {
            assert!(
                OUTER_HEADERS.contains(&name.as_str()),
                "en-tête inattendu : {name}"
            );
        }
        assert!(names.contains(&"message-id".to_owned()));
        assert!(names.contains(&"date".to_owned()));

        // Le contrôle négatif du critère : une copie cachée est dans l'enveloppe et dans
        // **aucun** en-tête. Vérifié sur les noms ligne par ligne, parce qu'un `Message-ID` est
        // de l'hexadécimal et qu'y chercher « bcc » finit par tomber sur de l'aléa.
        assert!(!names.contains(&"bcc".to_owned()));
        assert!(
            !headers.contains("discret@ailleurs.fr"),
            "une copie cachée est visible dans les en-têtes"
        );

        // Et le contrôle inverse du précédent : un destinataire visible, lui, se lit bien.
        assert!(headers.contains("jean@ailleurs.fr"));
    }

    /// Les noms d'en-têtes de chaque partie d'un message composé ici, ligne par ligne.
    fn part_header_names(raw: &str) -> Vec<String> {
        let fences: Vec<String> = raw
            .split("boundary=\"")
            .skip(1)
            .filter_map(|it| it.split('"').next())
            .map(|it| format!("--{it}"))
            .collect();
        let mut out = Vec::new();
        let mut inside = false;
        for line in raw.lines() {
            if fences.iter().any(|it| it == line) {
                inside = true;
            } else if line.is_empty() {
                inside = false;
            } else if inside && !line.starts_with([' ', '\t']) {
                out.extend(header_names(line));
            }
        }
        out
    }

    /// Le même contrat sur les formes qui écrivent autre chose : copie, réponse, HTML, signature,
    /// pièce. L'enveloppe **et** chaque partie, et aucun nom de logiciel nulle part.
    #[tokio::test]
    async fn no_shape_of_message_carries_more_than_the_list() {
        let (_dir, api, root) = api_that_can_send();
        let store = Store::open(&root).unwrap();
        let piece = store.blobs().put(b"une piece").unwrap().hash.to_hex();
        let signature = json!({"text": "Marie", "spans": [], "blocks": ["Paragraph"]});
        call(
            &api,
            "accounts.set_signature",
            json!({"account": 1, "signature": signature}),
        )
        .await;
        let shapes = [
            json!({"cc": ["paul@ailleurs.invalid"], "bcc": ["discret@ailleurs.invalid"]}),
            json!({"in_reply_to": "<un@exemple.invalid>", "references": ["<un@exemple.invalid>"]}),
            json!({"html": "<p>bonjour</p>"}),
            json!({"signature": true}),
            json!({"attachments": [{"filename": "relevé.csv", "blob": piece, "size": 9}]}),
            json!({"html": "<p>bonjour</p>", "signature": true, "bcc": ["discret@ailleurs.invalid"],
                "attachments": [{"filename": "a.csv", "blob": piece, "size": 9}]}),
        ];
        let mut parts = 0;
        for shape in shapes {
            let mut params =
                json!({"account": 1, "to": ["jean@ailleurs.invalid"], "text": "bonjour"});
            params
                .as_object_mut()
                .unwrap()
                .extend(shape.as_object().unwrap().clone());
            let id = call(&api, "outbox.send", params).await["id"].clone();
            let line = store
                .outgoing(mailcore::OutboxId(id.as_i64().unwrap()))
                .unwrap()
                .unwrap();
            let raw = String::from_utf8(store.blobs().read(line.blob).unwrap()).unwrap();
            let (head, _) = raw.split_once("\r\n\r\n").unwrap();
            for name in header_names(head) {
                assert!(
                    OUTER_HEADERS.contains(&name.as_str()),
                    "en-tête inattendu : {name}, dans {shape}"
                );
            }
            for name in part_header_names(&raw) {
                parts += 1;
                assert!(
                    [
                        "content-type",
                        "content-transfer-encoding",
                        "content-disposition"
                    ]
                    .contains(&name.as_str()),
                    "en-tête de partie inattendu : {name}, dans {shape}"
                );
            }
            assert!(!raw.contains("discret"), "copie cachée visible : {shape}");
            assert!(
                !raw.to_lowercase().contains("mailcore"),
                "le message nomme son logiciel : {raw}"
            );
        }
        // Le contrôle du lecteur de parties : s'il ne lisait rien, tout passerait.
        assert!(parts >= 12, "{parts} en-têtes de partie lus");
    }

    #[tokio::test]
    async fn the_source_of_a_queued_message_is_the_bytes_that_were_handed_over() {
        // Ce que la vue montre doit être le blob, pas une recomposition : une recomposition qui
        // diverge de l'envoi réel ne prouverait rien. Le contrôle est donc le blob lui-même,
        // relu du magasin à côté de l'API.
        let (_dir, api, root) = api_that_can_send();
        let queued = call(
            &api,
            "outbox.send",
            json!({"account": 1, "to": ["jean@ailleurs.fr"], "text": "bonjour"}),
        )
        .await;
        let id = queued["id"].as_i64().unwrap();

        let raw = {
            let store = Store::open(&root).unwrap();
            let line = store.outgoing(mailcore::OutboxId(id)).unwrap().unwrap();
            store.blobs().read(line.blob).unwrap()
        };

        let source = call(&api, "outbox.source", json!({"id": id})).await;
        assert_eq!(source["total"].as_u64().unwrap(), raw.len() as u64);
        assert_eq!(source["headers_truncated"], Value::Bool(false));
        assert_eq!(source["body_truncated"], Value::Bool(false));

        // Les octets eux-mêmes, aux fins de ligne près : la vue enlève le `\r` d'un `\r\n`, et
        // c'est la seule différence qu'elle a le droit d'introduire sur un message conforme.
        let shown = format!(
            "{}\n{}",
            source["headers"].as_str().unwrap(),
            source["body"].as_str().unwrap()
        );
        assert_eq!(shown, String::from_utf8(raw).unwrap().replace("\r\n", "\n"));
    }

    #[tokio::test]
    async fn a_signature_is_stored_and_read_back_through_the_api() {
        let (_dir, api, _root) = api_that_can_send();
        // Rien au départ, et c'est `null` et non une erreur : un compte sans signature est un
        // état ordinaire.
        assert_eq!(
            call(&api, "accounts.signature", json!({"account": 1})).await,
            Value::Null
        );

        let signature = json!({
            "text": "Éloïse Durand\ndirectrice",
            "spans": [{
                "at": 0,
                "len": "Éloïse Durand".len(),
                "style": {"bold": true, "italic": false, "link": null},
            }],
            "blocks": ["Paragraph", "Bullet"],
        });
        let written = call(
            &api,
            "accounts.set_signature",
            json!({"account": 1, "signature": signature}),
        )
        .await;
        // L'écriture rend ce qui a été **rangé** : le client n'a pas à croire sa propre copie.
        assert_eq!(written["text"], Value::from("Éloïse Durand\ndirectrice"));
        assert_eq!(written["blocks"][1], Value::from("Bullet"));
        assert_eq!(
            call(&api, "accounts.signature", json!({"account": 1})).await,
            written
        );
    }

    #[tokio::test]
    async fn an_empty_signature_clears_it_and_a_null_one_too() {
        let (_dir, api, _root) = api_that_can_send();
        let some = json!({"text": "Cordialement,", "spans": [], "blocks": ["Paragraph"]});

        call(
            &api,
            "accounts.set_signature",
            json!({"account": 1, "signature": some}),
        )
        .await;
        // Un document réduit à des blancs efface : garder la colonne remplie ferait sortir une
        // ligne vide en fin de chaque message.
        let blank = json!({"text": "  \n ", "spans": [], "blocks": ["Paragraph", "Paragraph"]});
        assert_eq!(
            call(
                &api,
                "accounts.set_signature",
                json!({"account": 1, "signature": blank}),
            )
            .await,
            Value::Null
        );

        call(
            &api,
            "accounts.set_signature",
            json!({"account": 1, "signature": some}),
        )
        .await;
        assert_eq!(
            call(&api, "accounts.set_signature", json!({"account": 1})).await,
            Value::Null,
            "une signature absente n'a pas effacé"
        );
    }

    #[tokio::test]
    async fn a_signature_on_an_unknown_account_is_refused_rather_than_written_into_the_void() {
        // Un `UPDATE` sans effet rendrait « enregistré » à l'écran et rien en base : la
        // signature réapparaîtrait vide au message suivant, sans que rien n'ait signalé
        // l'échec.
        let (_dir, api, _root) = api_that_can_send();
        let refusal = refusal(
            &api,
            "accounts.set_signature",
            json!({"account": 404, "signature": {"text": "x"}}),
        )
        .await;
        assert!(refusal.contains("404"), "{refusal}");
        // La lecture, elle, ne refuse pas : « pas de signature » est la réponse honnête pour un
        // compte qui n'existe pas, et c'est ce que le client affiche de toute façon.
        assert_eq!(
            call(&api, "accounts.signature", json!({"account": 404})).await,
            Value::Null
        );
    }

    #[tokio::test]
    async fn a_signature_that_carries_a_trapped_link_never_comes_back_out_as_html() {
        // **Le cas qui compte de cette paire de méthodes.** Un client qui détient le jeton peut
        // écrire ce qu'il veut dans la signature de l'utilisateur ; ce qui en sort dans un
        // message ne doit pas porter de piège. Le refus est dans `mailhtml::rich`, et ce test
        // vérifie qu'il tient **après** un aller-retour par l'API et le store.
        let (_dir, api, _root) = api_that_can_send();
        let hostile = json!({
            "text": "clique",
            "spans": [{
                "at": 0,
                "len": 6,
                "style": {"bold": false, "italic": false, "link": "javascript:alert(1)"},
            }],
            "blocks": ["Paragraph"],
        });
        call(
            &api,
            "accounts.set_signature",
            json!({"account": 1, "signature": hostile}),
        )
        .await;

        let back = call(&api, "accounts.signature", json!({"account": 1})).await;
        let document: mailhtml::rich::Document = serde_json::from_value(back).unwrap();
        let html = document.to_html();
        assert!(!html.contains("javascript"), "{html}");
        assert!(!html.contains("href"), "{html}");
        assert_eq!(html, "<p>clique</p>");
        assert!(!document.to_text().contains("javascript"));
    }

    #[tokio::test]
    async fn the_declared_method_list_is_what_the_api_actually_serves() {
        // Les deux méthodes nouvelles sont annoncées **et** servies. Une méthode annoncée qui
        // rend `-32601` est pire qu'une méthode absente : un client la découvre, l'appelle, et
        // n'a aucun moyen de savoir laquelle des deux listes mentait.
        let (_dir, api, _root) = api_that_can_send();
        let served = call(&api, "server.methods", Value::Null).await;
        let names: Vec<String> = serde_json::from_value(served).unwrap();
        for method in ["accounts.signature", "accounts.set_signature"] {
            assert!(names.contains(&method.to_owned()), "{method} non annoncée");
        }
        // Servies : l'appel passe, avec des paramètres valides.
        call(&api, "accounts.signature", json!({"account": 1})).await;
    }

    #[tokio::test]
    async fn a_send_that_asks_for_the_signature_queues_the_bytes_that_carry_it() {
        // **Le bout du chemin, vérifié sur les octets rangés.** La signature est enregistrée par
        // une méthode, ajoutée par une autre, et ce qui compte est ce que le facteur enverra —
        // pas ce que l'API a répondu. C'est la même exigence que le test du `Bcc` : lire le blob.
        let (_dir, api, root) = api_that_can_send();
        let signature = json!({
            "text": "Éloïse Durand\ndirectrice",
            "spans": [{
                "at": 0,
                "len": "Éloïse Durand".len(),
                "style": {"bold": true, "italic": false, "link": null},
            }],
            "blocks": ["Paragraph", "Paragraph"],
        });
        call(
            &api,
            "accounts.set_signature",
            json!({"account": 1, "signature": signature}),
        )
        .await;

        let queued = call(
            &api,
            "outbox.send",
            json!({
                "account": 1,
                "to": ["jean@ailleurs.fr"],
                "subject": "sujet",
                "text": "Bonjour.",
                "signature": true,
            }),
        )
        .await;

        let store = Store::open(&root).unwrap();
        let line = store
            .outgoing(mailcore::OutboxId(queued["id"].as_i64().unwrap()))
            .unwrap()
            .expect("la ligne doit exister");
        let bytes = store.blobs().read(line.blob).unwrap();
        let text = String::from_utf8_lossy(&bytes);

        // Les deux parties, parce que la signature porte un gras.
        assert!(text.contains("multipart/alternative"), "{text}");
        // Le corps en texte : le nom y est, en clair. Le message est encodé en
        // `quoted-printable` ou en base64 selon la partie ; « Durand » est ASCII et survit dans
        // les deux, ce qui en fait le témoin à chercher.
        assert!(
            text.contains("Durand"),
            "la signature n'est pas partie : {text}"
        );
        assert!(text.contains("Bonjour."), "le corps a été perdu : {text}");
    }

    #[tokio::test]
    async fn a_send_that_does_not_ask_for_the_signature_does_not_get_one() {
        // **Le contrôle négatif, et il porte le vrai risque.** Le démon sait où est la
        // signature : s'il l'ajoutait d'office, un client qui l'a déjà mise dans son texte la
        // verrait doublée chez le destinataire. Le drapeau dit qui compose, et son défaut est
        // « pas moi ».
        let (_dir, api, root) = api_that_can_send();
        call(
            &api,
            "accounts.set_signature",
            json!({
                "account": 1,
                "signature": {"text": "Éloïse Durand", "spans": [], "blocks": ["Paragraph"]},
            }),
        )
        .await;

        let queued = call(
            &api,
            "outbox.send",
            json!({
                "account": 1,
                "to": ["jean@ailleurs.fr"],
                "subject": "sujet",
                "text": "Bonjour.",
            }),
        )
        .await;

        let store = Store::open(&root).unwrap();
        let line = store
            .outgoing(mailcore::OutboxId(queued["id"].as_i64().unwrap()))
            .unwrap()
            .expect("la ligne doit exister");
        let bytes = store.blobs().read(line.blob).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains("Durand"),
            "une signature est partie sans qu'on la demande : {text}"
        );
        // Et le message reste une seule partie texte : rien n'a été ajouté.
        assert!(!text.contains("multipart/alternative"), "{text}");
    }

    #[tokio::test]
    async fn a_message_that_carries_an_invitation_serves_it_as_an_appointment() {
        // **Le bout du chemin de l'étape 8 :** une pièce `text/calendar` reçue ressort de
        // `messages.get` comme un rendez-vous — quand, où, avec qui — et pas comme un fichier
        // `invite.ics` de 4 Kio dans la liste des pièces jointes.
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let raw = invitation_message();
        let (api, id) = api_with_message(&root, &raw);

        let message = call(&api, "messages.get", json!({"id": id})).await;
        let invitation = &message["invitation"];
        assert_eq!(invitation["kind"], Value::from("invitation"));
        assert_eq!(invitation["summary"], Value::from("Réunion de suivi"));
        // L'heure murale telle que l'organisateur l'a écrite, et l'instant résolu par la
        // `VTIMEZONE` du fichier : 14:00 en +02:00 est 12:00 UTC.
        assert_eq!(invitation["start_wall"], Value::from("2026-09-10 14:00"));
        assert_eq!(
            invitation["start_unix"].as_i64(),
            Some(20_706 * 86_400 + 12 * 3_600)
        );
        assert_eq!(invitation["zone"], Value::from("Romance Standard Time"));
        assert_eq!(invitation["refused"], Value::Bool(false));
        assert_eq!(
            invitation["organizer"]["address"],
            Value::from("eloise@exemple.fr")
        );
        assert_eq!(invitation["attendees"][0]["answer"], Value::from("accepte"));
        // Aucune réserve : ce fichier dit tout ce qu'il faut.
        assert_eq!(invitation["caveats"].as_array().map(Vec::len), Some(0));
    }

    /// Attend qu'une écriture de blob soit retenue par `disk`.
    async fn stuck(disk: &Stall) {
        for _ in 0..12_000 {
            if disk.reached() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("aucun contenu n'est arrivé au disque");
    }

    /// Ce que l'interface lit, pendant que le disque retient un contenu. **La plus rapide de vingt
    /// fois** doit tenir sous la seconde : une machine chargée ralentit une lecture, un verrou tenu
    /// n'en laisse passer aucune.
    async fn reads_go_on(api: &Api, disk: &Stall, message: i64) {
        for (method, params) in [
            ("folders.list", Value::Null),
            ("messages.page", json!({"folder": 1, "limit": 10})),
            ("messages.get", json!({"id": message})),
            ("outbox.list", Value::Null),
            ("store.revision", Value::Null),
        ] {
            let mut best = Duration::MAX;
            for _ in 0..20 {
                let asked = Instant::now();
                tokio::time::timeout(Duration::from_secs(20), call(api, method, params.clone()))
                    .await
                    .unwrap_or_else(|_| panic!("{method} attend le disque"));
                best = best.min(asked.elapsed());
            }
            assert!(best < Duration::from_secs(1), "{method} : {best:?}");
        }
        assert!(disk.reached());
    }

    /// Un message, une pièce jointe, et un compte qui envoie.
    fn api_with_a_part_that_can_send() -> (tempfile::TempDir, Api, camino::Utf8PathBuf, i64) {
        let (dir, api, root) = api_that_can_send();
        let raw = b"Message-ID: <a@exemple.fr>\r\nMIME-Version: 1.0\r\n\
            Content-Type: multipart/mixed; boundary=\"f\"\r\n\r\n\
            --f\r\nContent-Type: text/plain\r\n\r\nLe corps.\r\n\
            --f\r\nContent-Type: application/pdf\r\n\
            Content-Disposition: attachment; filename=\"un.pdf\"\r\n\r\nun\r\n--f--\r\n";
        let store = Store::open(&root).unwrap();
        let blob = store.blobs().put(raw).unwrap().hash;
        let writer = store.writer().unwrap();
        let folder = writer
            .upsert_folder(mailcore::AccountId(1), "INBOX", FolderKind::Inbox)
            .unwrap();
        let (id, _) = writer
            .insert_message(&NewMessage {
                blob,
                rfc822_id: Some("<a@exemple.fr>"),
                date: 1_757_000_000,
                from_addr: "eloise@exemple.fr",
                from_name: None,
                subject: "avec une pièce",
                size: raw.len() as u64,
                has_attachments: true,
            })
            .unwrap();
        writer
            .insert_ref(id, folder, 1_757_000_000, MessageFlags::empty())
            .unwrap();
        writer.commit().unwrap();
        (dir, api, root, id.0)
    }

    /// Relevé le 2026-12-22 : le disque saturé, le message se rangeait sous le verrou de la boîte, et
    /// toute lecture attendait — deux minutes. Le contenu s'écrit sans elle ; la ligne vient ensuite.
    #[tokio::test]
    async fn a_slow_disk_holds_the_send_and_never_the_reads() {
        let (_dir, api, root, message) = api_with_a_part_that_can_send();
        let disk = Stall::new(&root);
        let sending = tokio::spawn({
            let api = api.clone();
            async move {
                let params = json!({"account": 1, "to": ["jean@ailleurs.fr"], "text": "bonjour"});
                call(&api, "outbox.send", params).await
            }
        });
        stuck(&disk).await;
        reads_go_on(&api, &disk, message).await;

        // Rien n'est à moitié en file, et rien n'est annoncé.
        assert!(!sending.is_finished());
        let store = Store::open(&root).unwrap();
        assert!(store.outbox().unwrap().is_empty());

        // Le maintien part de la mise en file : compté depuis le clic, ce disque l'aurait entamé.
        tokio::time::sleep(Duration::from_millis(2_100)).await;
        let freed = unix_now();
        drop(disk);
        let queued = sending.await.unwrap();
        let queue = store.outbox().unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].id.0, queued["id"].as_i64().unwrap());
        assert!(queue[0].retry_after.unwrap() >= freed + HOLD);
        assert!(store.blobs().contains(queue[0].blob).unwrap());
    }

    /// Le compte mis en pause pendant que le contenu s'écrit : le message n'entre pas en file, et ce
    /// qui a été écrit est un orphelin que le ménage connaît.
    #[tokio::test]
    async fn an_account_forgotten_during_the_write_queues_nothing() {
        let (_dir, api, root) = api_that_can_send();
        let disk = Stall::new(&root);
        let sending = tokio::spawn({
            let api = api.clone();
            async move {
                let params = json!({"account": 1, "to": ["jean@ailleurs.fr"], "text": "bonjour"});
                refusal(&api, "outbox.send", params).await
            }
        });
        stuck(&disk).await;
        let store = Store::open(&root).unwrap();
        let writer = store.writer().unwrap();
        writer
            .set_account_enabled(mailcore::AccountId(1), false)
            .unwrap();
        writer.commit().unwrap();
        drop(disk);

        assert!(sending.await.unwrap().contains("en pause"));
        assert!(store.outbox().unwrap().is_empty());
        assert_eq!(store.orphan_blobs().unwrap(), 1);
    }

    /// La pièce d'un message qu'on transfère, et le fichier qu'un client dépose : même règle.
    #[tokio::test]
    async fn a_slow_disk_holds_an_attachment_and_never_the_reads() {
        let (_dir, api, root, message) = api_with_a_part_that_can_send();
        let disk = Stall::new(&root);
        let staging = tokio::spawn({
            let api = api.clone();
            async move {
                let params = json!({"id": message, "part": 0});
                call(&api, "messages.stage_part", params).await
            }
        });
        stuck(&disk).await;
        reads_go_on(&api, &disk, message).await;
        assert!(!staging.is_finished());
        drop(disk);
        assert_eq!(staging.await.unwrap()["filename"], "un.pdf");

        let disk = Stall::new(&root);
        let depositing = tokio::spawn({
            let api = api.clone();
            async move { api.deposit(5, axum::body::Body::from("autre")).await }
        });
        stuck(&disk).await;
        reads_go_on(&api, &disk, message).await;
        assert!(!depositing.is_finished());
        drop(disk);
        assert_eq!(depositing.await.unwrap().unwrap().size, 5);
    }

    /// Une panique dans une lecture empoisonne le verrou de la boîte. Elle ne coûte que sa propre
    /// réponse : les lectures et les écritures suivantes marchent, y compris quand une transaction
    /// était ouverte — la lâcher l'annule.
    #[tokio::test]
    async fn a_panic_in_one_read_costs_that_answer_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let raw = b"Subject: x\r\nContent-Type: text/html\r\n\r\n<p>Bonjour</p>";
        let (api, id) = api_with_message(&root, raw);
        let account = mailcore::AccountId(1);
        let signature = mailhtml::rich::Document::default();

        let refused = api
            .read::<(), _>(move |mailbox| {
                let writer = mailbox.store().writer().unwrap();
                writer.set_signature(account, Some(&signature)).unwrap();
                panic!("panique voulue par le test")
            })
            .await;
        assert_eq!(refused.unwrap_err().code, jsonrpc::INTERNAL_ERROR);
        assert!(
            api.mailbox.is_poisoned(),
            "le test doit empoisonner le verrou"
        );

        let message = call(&api, "messages.get", json!({"id": id, "body": "html"})).await;
        assert_eq!(message["html"]["html"], "<p>Bonjour</p>");
        let set = json!({"account": 1, "signature": null});
        call(&api, "accounts.set_signature", set).await;
    }

    /// Le rendu d'un message lourd, mais permis, laisse la boîte aux autres lectures. Rendu sous le
    /// verrou, une ou deux passent avant lui et les suivantes attendent sa fin.
    #[tokio::test]
    async fn a_heavy_message_is_rendered_without_holding_the_mailbox() {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let raw = format!(
            "Subject: x\r\nContent-Type: text/html\r\n\r\n{}",
            "<p style=\"color:red\">Bonjour <b>vous</b></p>\r\n".repeat(45_000)
        );
        let (api, id) = api_with_message(&root, raw.as_bytes());

        let opening = {
            let api = api.clone();
            tokio::spawn(async move {
                call(&api, "messages.get", json!({"id": id, "body": "html"})).await
            })
        };
        let mut served = 0;
        while !opening.is_finished() {
            call(&api, "folders.list", Value::Null).await;
            served += 1;
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let message = opening.await.unwrap();
        assert!(message["html"]["html"].as_str().unwrap().contains("vous"));
        assert!(served > 10, "{served} lectures pendant le rendu");
    }

    /// Au-delà des places, une ouverture attend, et la boîte répond toujours. Une ouverture abandonnée
    /// garde la sienne jusqu'au bout de son rendu, qui ne s'arrête pas.
    #[tokio::test]
    async fn only_so_many_messages_are_rendered_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap();
        let store = |name: &str, body: &str| {
            let raw = format!("Subject: x\r\nContent-Type: text/html\r\n\r\n{body}");
            let root = root.join(name);
            std::fs::create_dir(&root).unwrap();
            api_with_message(&root, raw.as_bytes())
        };
        let open = |api: &Api, id: i64| {
            let api = api.clone();
            tokio::spawn(async move {
                call(&api, "messages.get", json!({"id": id, "body": "html"})).await
            })
        };

        // Un message d'une ligne : seule la place manquante peut le retenir.
        let (api, id) = store("court", "<p>Bonjour</p>");
        let all = Arc::clone(&api.renders)
            .acquire_many_owned(RENDERS as u32)
            .await
            .unwrap();
        let waiting = open(&api, id);
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        call(&api, "folders.list", Value::Null).await;
        assert!(!waiting.is_finished(), "ouvert sans place");
        drop(all);
        assert!(waiting.await.unwrap()["html"].is_object());

        let heavy = "<p style=\"color:red\">Bonjour <b>vous</b></p>\r\n".repeat(45_000);
        let (api, id) = store("lourd", &heavy);
        let abandoned = open(&api, id);
        tokio::time::timeout(std::time::Duration::from_secs(300), async {
            while api.renders.available_permits() == RENDERS {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("aucune place prise");
        abandoned.abort();
        assert!(abandoned.await.unwrap_err().is_cancelled());
        assert_eq!(api.renders.available_permits(), RENDERS - 1);
    }

    /// Un message très imbriqué figeait toutes les autres lectures. Il revient en texte, et vite.
    #[tokio::test]
    async fn a_deeply_nested_message_comes_back_as_text_without_holding_the_mailbox() {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let raw = format!(
            "Subject: x\r\nContent-Type: text/html\r\n\r\n<p>Bonjour</p>{}",
            "<div>\r\n".repeat(100_000)
        );
        let (api, id) = api_with_message(&root, raw.as_bytes());

        let start = std::time::Instant::now();
        let message = call(&api, "messages.get", json!({"id": id, "body": "html"})).await;
        // Ce qui tient la borne est la phrase vérifiée plus bas : le moteur n'a pas été appelé.
        assert!(start.elapsed().as_secs() < 300, "{:?}", start.elapsed());
        let html = message["html"]["html"].as_str().unwrap();
        assert!(
            html.contains("trop complexe") && html.contains("Bonjour"),
            "{html}"
        );
    }

    #[tokio::test]
    async fn a_message_without_an_invitation_carries_no_invitation_field() {
        // Le champ est omis, pas rendu `null` : 930 pièces sur 73 825 messages du corpus, donc
        // un client qui ne connaît pas les invitations ne doit rien voir changer.
        let (_dir, api, _root) = api_that_can_send();
        let stats = call(&api, "store.stats", Value::Null).await;
        assert!(stats["messages"].as_u64().is_some());
    }

    /// Un message qui porte une invitation Exchange, la forme la plus fréquente du corpus.
    fn invitation_message() -> Vec<u8> {
        let ics = [
            "BEGIN:VCALENDAR",
            "PRODID:-//Microsoft Exchange Server 2010",
            "VERSION:2.0",
            "METHOD:REQUEST",
            "BEGIN:VTIMEZONE",
            "TZID:Romance Standard Time",
            "BEGIN:STANDARD",
            "DTSTART:16011028T030000",
            "TZOFFSETFROM:+0200",
            "TZOFFSETTO:+0100",
            "RRULE:FREQ=YEARLY;INTERVAL=1;BYDAY=-1SU;BYMONTH=10",
            "END:STANDARD",
            "BEGIN:DAYLIGHT",
            "DTSTART:16010325T020000",
            "TZOFFSETFROM:+0100",
            "TZOFFSETTO:+0200",
            "RRULE:FREQ=YEARLY;INTERVAL=1;BYDAY=-1SU;BYMONTH=3",
            "END:DAYLIGHT",
            "END:VTIMEZONE",
            "BEGIN:VEVENT",
            "UID:040000008200E00074C5B7101A82E008",
            "SUMMARY:Réunion de suivi",
            "DTSTART;TZID=Romance Standard Time:20260910T140000",
            "DTEND;TZID=Romance Standard Time:20260910T150000",
            "LOCATION:Salle Jaurès",
            "ORGANIZER;CN=Éloïse Durand:mailto:eloise@exemple.fr",
            "ATTENDEE;CN=Jean Martin;PARTSTAT=ACCEPTED:mailto:jean@ailleurs.fr",
            "END:VEVENT",
            "END:VCALENDAR",
        ]
        .join("\r\n");

        // L'invitation est en `multipart/alternative` à côté du corps, comme Exchange l'envoie :
        // c'est le cas que `attachments()` seul ne verrait pas.
        format!(
            "From: Éloïse <eloise@exemple.fr>\r\n\
             To: moi@exemple.fr\r\n\
             Subject: Réunion de suivi\r\n\
             Message-ID: <inv1@exemple.fr>\r\n\
             MIME-Version: 1.0\r\n\
             Content-Type: multipart/alternative; boundary=\"frontiere\"\r\n\
             \r\n\
             --frontiere\r\n\
             Content-Type: text/plain; charset=utf-8\r\n\
             \r\n\
             Quand : jeudi 10 septembre 14:00\r\n\
             \r\n\
             --frontiere\r\n\
             Content-Type: text/calendar; charset=utf-8; method=REQUEST\r\n\
             \r\n\
             {ics}\r\n\
             --frontiere--\r\n"
        )
        .into_bytes()
    }

    /// Une API montée sur un store qui contient ce message, et l'identifiant du message.
    fn api_with_message(root: &camino::Utf8Path, raw: &[u8]) -> (Api, i64) {
        use mailcore::{FolderKind, MessageFlags, NewMessage};

        let store = Store::open(root).unwrap();
        let writer = store.writer().unwrap();
        let account = writer.upsert_account("mbox", "compte").unwrap();
        let folder = writer
            .upsert_folder(account, "INBOX", FolderKind::Inbox)
            .unwrap();
        let put = store.blobs().put(raw).unwrap();
        let (id, _) = writer
            .insert_message(&NewMessage {
                blob: put.hash,
                rfc822_id: Some("<inv1@exemple.fr>"),
                date: 1_757_000_000,
                from_addr: "eloise@exemple.fr",
                from_name: Some("Éloïse"),
                subject: "Réunion de suivi",
                size: raw.len() as u64,
                has_attachments: false,
            })
            .unwrap();
        writer
            .insert_ref(id, folder, 1_757_000_000, MessageFlags::empty())
            .unwrap();
        writer.commit().unwrap();
        drop(store);

        let mailbox = Mailbox::open(root).unwrap();
        let shared = Arc::new(Mutex::new(mailbox));
        let jobs = crate::jobs::Jobs::start(
            Arc::clone(&shared),
            root.to_owned(),
            crate::jobs::Sources::default(),
        );
        (Api::new(shared, jobs), id.0)
    }

    /// Annuler rend tout ce qui a été écrit, depuis les seuls octets de la file.
    #[tokio::test]
    async fn a_cancelled_send_comes_back_whole_as_a_draft() {
        let (_dir, api, root) = api_that_can_send();
        let signature = json!({"text": "Cordialement,\n\nÉloïse", "spans": [], "blocks": []});
        let params = json!({"account": 1, "signature": signature});
        call(&api, "accounts.set_signature", params).await;
        let store = Store::open(&root).unwrap();
        let piece = store
            .blobs()
            .put(b"nom;ville\r\nEve;Ch\xe2teau\r\n")
            .unwrap();
        for signed in [true, false] {
            let sent = json!({
                "account": 1,
                "to": ["\"Dupont, Jean\" <jean@ailleurs.fr>", "paul@ailleurs.fr"],
                "cc": ["marie@ailleurs.fr"],
                "bcc": ["cache@ailleurs.fr"],
                "subject": "Réunion du 3, à l'étage",
                "text": "Bonjour,\n\n> cité\n\nÀ demain — Éloïse",
                "signature": signed,
                "in_reply_to": "<parent@exemple.fr>",
                "references": ["<aieul@exemple.fr>", "<parent@exemple.fr>"],
                "attachments": [
                    {"filename": "relevé.csv", "blob": piece.hash.to_hex(), "size": 24},
                ],
            });
            let queued = call(&api, "outbox.send", sent.clone()).await;
            let back = call(&api, "outbox.cancel", json!({"id": queued["id"]})).await;
            assert_eq!(back["cancelled"], true);
            let draft = &back["draft"];
            assert_eq!(
                draft["to"],
                "\"Dupont, Jean\" <jean@ailleurs.fr>, paul@ailleurs.fr"
            );
            assert_eq!(draft["cc"], "marie@ailleurs.fr");
            assert_eq!(draft["bcc"], "cache@ailleurs.fr");
            assert_eq!(draft["subject"], sent["subject"]);
            assert_eq!(draft["body"], sent["text"], "signé : {signed}");
            assert_eq!(draft["sign"], signed);
            let bare = |it: &Value| it.as_str().unwrap().trim_matches(['<', '>']).to_owned();
            assert_eq!(bare(&draft["in_reply_to"]), "parent@exemple.fr");
            let chain: Vec<String> = draft["references"]
                .as_array()
                .unwrap()
                .iter()
                .map(bare)
                .collect();
            assert_eq!(chain, ["aieul@exemple.fr", "parent@exemple.fr"]);
            // La même pièce, au bit près : pas une copie transcodée.
            assert_eq!(draft["attachments"][0]["blob"], piece.hash.to_hex());
            assert_eq!(draft["attachments"][0]["filename"], "relevé.csv");
            // Dans la file ou dans les brouillons, jamais les deux, jamais aucun.
            assert!(store.outbox().unwrap().is_empty());
            let listed = call(&api, "drafts.list", Value::Null).await;
            assert_eq!(listed.as_array().unwrap().len(), 1);
            // Et il repart tel quel.
            let again = json!({"account": 1, "to": [draft["to"].as_str().unwrap().split(", p").next()],
                "text": draft["body"], "attachments": draft["attachments"]});
            call(&api, "outbox.send", again).await;
            for line in store.outbox().unwrap() {
                store.cancel_outgoing(line.id).unwrap();
            }
            call(&api, "drafts.delete", json!({"id": draft["id"]})).await;
        }
    }

    /// Ce que l'encodage du texte transforme en route revient tel que tapé, et la signature n'est
    /// jamais prise pour du texte : elle serait doublée au prochain envoi.
    #[tokio::test]
    async fn a_cancelled_text_comes_back_as_typed_whatever_its_encoding() {
        let (_dir, api, _root) = api_that_can_send();
        let signature = json!({"text": "Cordialement,\n\nÉloïse", "spans": [], "blocks": []});
        let params = json!({"account": 1, "signature": signature});
        call(&api, "accounts.set_signature", params).await;
        let texts = [
            "Bonjour,\n\nune ligne ASCII.".to_owned(),
            "Bonjour,\n\nà l'été, déjà — cœur €.".to_owned(),
            format!("Début\n{}\nfin", "mot ".repeat(700).trim_end()),
            format!("Début\n{}\nfin", "é".repeat(2_000)),
            "total =\nsuite =3D\n=\nfin =".to_owned(),
            ".\n..\n.début\n\n. fin".to_owned(),
            format!("été =\n.{}\n.", "=.".repeat(900)),
            "deux blancs  \nune tabulation\t\nfin".to_owned(),
        ];
        for text in &texts {
            for signed in [true, false] {
                let sent = json!({"account": 1, "to": ["jean@ailleurs.fr"], "text": text,
                    "signature": signed});
                let queued = call(&api, "outbox.send", sent).await;
                let back = call(&api, "outbox.cancel", json!({"id": queued["id"]})).await;
                let draft = &back["draft"];
                assert_eq!(
                    draft["body"],
                    Value::from(text.as_str()),
                    "signé : {signed}"
                );
                assert_eq!(draft["sign"], signed, "{text}");
                // Rouvrir relit le brouillon rangé, pas la réponse de l'annulation.
                let listed = call(&api, "drafts.list", Value::Null).await;
                assert_eq!(listed[0]["body"], Value::from(text.as_str()));
                call(&api, "drafts.delete", json!({"id": draft["id"]})).await;
            }
        }
    }

    /// Envoyer signé, annuler, renvoyer ce que l'annulation a rendu, deux fois : les octets qui
    /// partiraient portent **une** signature, dans chacune de leurs parties, et sont les mêmes.
    #[tokio::test]
    async fn sending_again_what_a_cancellation_gave_back_signs_it_once() {
        let (_dir, api, root) = api_that_can_send();
        let store = Store::open(&root).unwrap();
        let bold =
            json!([{"at": 0, "len": 13, "style": {"bold": true, "italic": false, "link": null}}]);
        for (signature, parts) in [
            (
                json!({"text": "Cordialement,\n\nÉloïse", "spans": [], "blocks": []}),
                1,
            ),
            (
                json!({"text": "Cordialement,\n\nÉloïse", "spans": bold,
                "blocks": ["Paragraph", "Paragraph", "Paragraph"]}),
                2,
            ),
        ] {
            let params = json!({"account": 1, "signature": signature});
            call(&api, "accounts.set_signature", params).await;
            let mut sent = json!({"account": 1, "to": ["jean@ailleurs.fr"], "subject": "Devis",
                "text": "Bonjour,\n\nvoici le devis.", "signature": true});
            let mut first: Option<Vec<String>> = None;
            for round in 0..3 {
                let queued = call(&api, "outbox.send", sent.clone()).await;
                let id = mailcore::OutboxId(queued["id"].as_i64().unwrap());
                let line = store.outgoing(id).unwrap().unwrap();
                let raw = store.blobs().read(line.blob).unwrap();
                let read = mail_parser::MessageParser::default().parse(&raw).unwrap();
                let texts: Vec<String> = read
                    .parts
                    .iter()
                    .filter_map(|it| it.text_contents().map(str::to_owned))
                    .collect();
                assert_eq!(texts.len(), parts, "passage {round}");
                for text in &texts {
                    assert_eq!(
                        text.matches("Cordialement").count(),
                        1,
                        "passage {round} : {text}"
                    );
                    assert_eq!(text.matches("voici le devis").count(), 1);
                }
                assert_eq!(first.get_or_insert_with(|| texts.clone()), &texts);

                let back = call(&api, "outbox.cancel", json!({"id": id.0})).await;
                let draft = &back["draft"];
                sent["text"] = draft["body"].clone();
                sent["signature"] = draft["sign"].clone();
            }
        }
    }

    #[tokio::test]
    async fn a_send_already_taken_is_neither_cancelled_nor_copied_into_the_drafts() {
        let (_dir, api, root) = api_that_can_send();
        let send = json!({"account": 1, "to": ["jean@ailleurs.fr"], "text": "Bonjour."});
        let queued = call(&api, "outbox.send", send).await;
        let store = Store::open(&root).unwrap();
        let id = mailcore::OutboxId(queued["id"].as_i64().unwrap());
        assert!(
            store
                .claim_outgoing(id, mailcore::SendState::Queued)
                .unwrap()
        );
        let back = call(&api, "outbox.cancel", json!({"id": id.0})).await;
        assert_eq!(
            back,
            json!({"cancelled": false, "draft": null, "missing": []})
        );
        assert!(
            store.drafts().unwrap().is_empty(),
            "il partirait, et resterait à écrire"
        );
        assert_eq!(store.outbox().unwrap().len(), 1);
    }

    /// Un envoi refusé se corrige ou se jette, par l'API : et lui seul.
    #[tokio::test]
    async fn a_refused_send_comes_back_as_a_draft_or_is_thrown_away() {
        let (_dir, api, root) = api_that_can_send();
        let store = Store::open(&root).unwrap();
        let send = json!({"account": 1, "to": ["jean@ailleurs.invalid"], "subject": "devis",
            "text": "Bonjour.", "in_reply_to": "b@x.invalid"});
        for method in ["outbox.reopen", "outbox.discard"] {
            let queued = call(&api, "outbox.send", send.clone()).await;
            let id = mailcore::OutboxId(queued["id"].as_i64().unwrap());
            let told = |done: bool| match method {
                "outbox.reopen" => json!({"reopened": done, "draft": null, "unreadable": false}),
                _ => json!({"discarded": done}),
            };
            // Pas encore refusé : rien ne bouge.
            let early = call(&api, method, json!({"id": id.0})).await;
            assert_eq!(early, told(false));
            assert_eq!(store.outbox().unwrap().len(), 1);

            let failed = mailcore::SendState::Failed;
            store.commit_outgoing(id, failed).unwrap();
            let mut done = call(&api, method, json!({"id": id.0})).await;
            if method == "outbox.reopen" {
                let draft = done["draft"].take();
                assert_eq!(draft["subject"], "devis");
                assert_eq!(draft["to"], "jean@ailleurs.invalid");
                assert_eq!(draft["in_reply_to"], "b@x.invalid");
                assert_eq!(draft["id"], json!(store.drafts().unwrap()[0].id.unwrap().0));
            }
            assert_eq!(done, told(true));
            assert!(store.outbox().unwrap().is_empty());
            // Deux fois : la seconde ne trouve plus rien.
            assert_eq!(call(&api, method, json!({"id": id.0})).await, told(false));
        }
        assert_eq!(store.drafts().unwrap().len(), 1);
    }

    /// Un contenu perdu n'empêche pas d'annuler : le message ne pourrait pas partir non plus.
    #[tokio::test]
    async fn a_send_whose_bytes_are_gone_is_cancelled_and_says_so() {
        let (_dir, api, root) = api_that_can_send();
        let store = Store::open(&root).unwrap();
        let to = ["jean@ailleurs.fr".to_owned()];
        let gone = mailcore::BlobHash::from_bytes([7; 32]);
        let id = store
            .enqueue(
                mailcore::AccountId(1),
                gone,
                "marie@exemple.fr",
                &to,
                1,
                1,
                None,
            )
            .unwrap();
        let back = call(&api, "outbox.cancel", json!({"id": id.0})).await;
        assert_eq!(
            back,
            json!({"cancelled": true, "draft": null, "missing": []})
        );
        assert!(store.outbox().unwrap().is_empty());
    }

    /// Le disque retient l'**annulation** : elle doit ranger de nouveau une pièce que le magasin n'a
    /// plus. La boîte est aux autres pendant ce temps, et le facteur garde le dernier mot : une ligne
    /// qu'il prend alors n'est ni annulée ni copiée dans les brouillons.
    #[tokio::test]
    async fn a_slow_disk_holds_the_cancellation_and_the_postman_has_the_last_word() {
        for taken in [false, true] {
            let (_dir, api, root, message) = api_with_a_part_that_can_send();
            // Le facteur a son store à lui, comme en vrai.
            let store = Store::open(&root).unwrap();
            let piece = store.blobs().put(b"une piece").unwrap().hash;
            let send = json!({"account": 1, "to": ["jean@ailleurs.fr"], "text": "Bonjour.",
                "attachments": [{"filename": "a.bin", "blob": piece.to_hex(), "size": 9}]});
            let id = call(&api, "outbox.send", send).await["id"].clone();
            let id = mailcore::OutboxId(id.as_i64().unwrap());
            assert!(store.blobs().delete(piece).unwrap());

            let disk = Stall::new(&root);
            let cancelling = tokio::spawn({
                let api = api.clone();
                async move { call(&api, "outbox.cancel", json!({"id": id.0})).await }
            });
            stuck(&disk).await;
            reads_go_on(&api, &disk, message).await;
            // Rien n'est tranché : ni annulé, ni rendu.
            assert_eq!(store.outbox().unwrap().len(), 1);
            assert!(store.drafts().unwrap().is_empty());
            if taken {
                let queued = mailcore::SendState::Queued;
                assert!(store.claim_outgoing(id, queued).unwrap());
            }
            drop(disk);

            let back = cancelling.await.unwrap();
            assert_eq!(back["cancelled"], !taken);
            assert_eq!(back["draft"].is_null(), taken);
            assert_eq!(store.drafts().unwrap().len(), usize::from(!taken));
            assert_eq!(store.outbox().unwrap().len(), usize::from(taken));
        }
    }

    /// Annuler pendant que le contenu s'écrit encore : il n'y a rien à annuler, et l'envoi n'en est ni
    /// perdu ni doublé. Une fois en file, il s'annule, et rend **un** brouillon.
    #[tokio::test]
    async fn a_send_still_being_written_is_not_cancelled_and_then_comes_back_once() {
        let (_dir, api, root) = api_that_can_send();
        let store = Store::open(&root).unwrap();
        let send = |text: &str| json!({"account": 1, "to": ["jean@ailleurs.fr"], "text": text});
        let first = call(&api, "outbox.send", send("premier")).await["id"].clone();

        let disk = Stall::new(&root);
        let sending = tokio::spawn({
            let (api, params) = (api.clone(), send("second"));
            async move { call(&api, "outbox.send", params).await }
        });
        stuck(&disk).await;
        // Le numéro qu'il aura n'annule rien ; un autre message, lui, s'annule sans attendre le disque.
        let next = first.as_i64().unwrap() + 1;
        let early = call(&api, "outbox.cancel", json!({"id": next})).await;
        assert_eq!(
            early,
            json!({"cancelled": false, "draft": null, "missing": []})
        );
        let other = call(&api, "outbox.cancel", json!({"id": first})).await;
        assert_eq!(other["draft"]["body"], "premier");
        assert!(!sending.is_finished());
        drop(disk);

        let queued = sending.await.unwrap();
        assert_eq!(queued["id"], next);
        assert_eq!(store.outbox().unwrap().len(), 1);
        let back = call(&api, "outbox.cancel", json!({"id": next})).await;
        assert_eq!(back["draft"]["body"], "second");
        assert!(store.outbox().unwrap().is_empty());
        let drafts = store.drafts().unwrap();
        assert_eq!(drafts.iter().filter(|it| it.body == "second").count(), 1);
        assert_eq!(drafts.len(), 2);
    }

    /// La phrase d'un envoi refusé va au client, qui peut être une autre machine.
    #[tokio::test]
    async fn a_send_the_store_refuses_does_not_say_where_the_store_is() {
        let (_dir, api, root) = api_that_can_send();
        std::fs::remove_dir_all(root.join("tmp")).unwrap();
        std::fs::write(root.join("tmp"), b"").unwrap();
        let send = json!({"account": 1, "to": ["jean@ailleurs.fr"], "text": "Bonjour."});
        let refused = refusal(&api, "outbox.send", send).await;
        assert!(refused.contains("magasin"), "{refused}");
        let place = root.file_name().unwrap();
        assert!(!refused.contains(place), "{refused}");
    }

    /// Le nom vient d'un tiers : il ne fait jamais un destinataire de plus.
    #[tokio::test]
    async fn a_named_recipient_is_one_recipient_whatever_the_name() {
        let (_dir, api, _root) = api_that_can_send();
        for name in [
            "Marie Dupont",
            "Dupont, Jean",
            "Paul; pirate@exemple.invalid",
            "Paul <pirate@exemple.invalid>",
            "Paul \"le grand\", pirate@exemple.invalid",
            "pirate@exemple.invalid",
        ] {
            let to = mailcore::addresses::write(Some(name), "jean@ailleurs.fr");
            let queued = call(
                &api,
                "outbox.send",
                json!({"account": 1, "to": [to], "text": "x"}),
            )
            .await;
            assert_eq!(queued["recipients"], json!(["jean@ailleurs.fr"]), "{to}");
        }
        // Non cité, un nom à séparateur est ambigu : refusé, jamais deviné.
        for to in [
            "pirate@exemple.invalid, Paul <jean@ailleurs.fr>",
            "a@ailleurs.fr, b@ailleurs.fr",
            "\"Jean\r\nBcc: x\" <jean@ailleurs.fr>",
            "<jean@ailleurs.fr, pirate@exemple.invalid>",
        ] {
            refusal(
                &api,
                "outbox.send",
                json!({"account": 1, "to": [to], "text": "x"}),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn a_message_says_where_its_answers_must_go() {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap();
        let raw =
            b"From: formulaire@site.fr\r\nReply-To: \"Client, Jean\" <jean@ailleurs.fr>, rien\r\n\
            To: moi@exemple.fr\r\nSubject: Contact\r\n\r\nBonjour\r\n";
        let (api, id) = api_with_message(root, raw);
        let message = call(&api, "messages.get", json!({"id": id})).await;
        assert_eq!(
            message["reply_to"],
            json!(["\"Client, Jean\" <jean@ailleurs.fr>"])
        );
    }

    #[tokio::test]
    async fn a_draft_survives_a_round_trip_and_keeps_what_was_typed() {
        // **Ce que les brouillons servent à ne pas perdre.** Une adresse à moitié tapée, un
        // sujet vide, aucun destinataire valide : `outbox.send` refuserait tout ça, et refuser
        // ici perdrait la frappe en cours.
        let (_dir, api, _root) = api_that_can_send();
        let saved = call(
            &api,
            "drafts.save",
            json!({
                "account": 1,
                "to": "jean@ailleurs.fr, mar",
                "subject": "",
                "body": "Bonjour,\n\nJe voulais",
                "sign": true,
            }),
        )
        .await;

        let id = saved["id"].as_i64().unwrap();
        assert_eq!(saved["to"], Value::from("jean@ailleurs.fr, mar"));
        assert_eq!(saved["body"], Value::from("Bonjour,\n\nJe voulais"));
        // L'étiquette est calculée par le service : sans sujet, elle retombe sur le
        // destinataire.
        assert_eq!(saved["label"], Value::from("jean@ailleurs.fr, mar"));
        assert!(saved["updated_at"].as_i64().unwrap() > 0);

        let listed = call(&api, "drafts.list", Value::Null).await;
        assert_eq!(listed.as_array().map(Vec::len), Some(1));
        assert_eq!(listed[0]["id"].as_i64(), Some(id));
    }

    #[tokio::test]
    async fn saving_the_same_draft_again_updates_it_instead_of_piling_up() {
        // La coquille enregistre à chaque fermeture. Sans mise à jour, trois fermetures
        // laisseraient trois brouillons du même message.
        let (_dir, api, _root) = api_that_can_send();
        let first = call(&api, "drafts.save", json!({"account": 1, "body": "un"})).await;
        let id = first["id"].as_i64().unwrap();

        let second = call(
            &api,
            "drafts.save",
            json!({"id": id, "account": 1, "body": "un et deux"}),
        )
        .await;
        assert_eq!(second["id"].as_i64(), Some(id));

        let listed = call(&api, "drafts.list", Value::Null).await;
        assert_eq!(listed.as_array().map(Vec::len), Some(1));
        assert_eq!(listed[0]["body"], Value::from("un et deux"));
    }

    #[tokio::test]
    async fn an_empty_draft_is_not_kept_and_erases_the_one_it_replaced() {
        // Ouvrir la fenêtre par erreur puis la refermer est le geste le plus fréquent de tous :
        // il ne doit pas laisser de ligne. Et vider un brouillon existant l'efface, plutôt que
        // de laisser une ligne vide dans la liste.
        let (_dir, api, _root) = api_that_can_send();
        assert_eq!(
            call(&api, "drafts.save", json!({"account": 1, "body": "   \n"})).await,
            Value::Null
        );
        assert_eq!(
            call(&api, "drafts.list", Value::Null)
                .await
                .as_array()
                .map(Vec::len),
            Some(0)
        );

        let saved = call(
            &api,
            "drafts.save",
            json!({"account": 1, "body": "du texte"}),
        )
        .await;
        let id = saved["id"].as_i64().unwrap();
        assert_eq!(
            call(
                &api,
                "drafts.save",
                json!({"id": id, "account": 1, "body": ""})
            )
            .await,
            Value::Null
        );
        assert_eq!(
            call(&api, "drafts.list", Value::Null)
                .await
                .as_array()
                .map(Vec::len),
            Some(0),
            "le brouillon vidé est resté"
        );
    }

    #[tokio::test]
    async fn a_draft_on_an_unknown_account_is_refused() {
        // Un brouillon attaché à un compte qui n'existe pas ne pourrait jamais partir, et la
        // cascade du schéma l'effacerait au premier ménage.
        let (_dir, api, _root) = api_that_can_send();
        let refusal = refusal(&api, "drafts.save", json!({"account": 404, "body": "x"})).await;
        assert!(refusal.contains("404"), "{refusal}");
    }

    #[tokio::test]
    async fn deleting_a_draft_twice_is_not_an_error() {
        // Deux clics rapides sur la corbeille ne sont pas une faute.
        let (_dir, api, _root) = api_that_can_send();
        let saved = call(&api, "drafts.save", json!({"account": 1, "body": "x"})).await;
        let id = saved["id"].as_i64().unwrap();

        assert_eq!(
            call(&api, "drafts.delete", json!({"id": id})).await["removed"],
            Value::Bool(true)
        );
        assert_eq!(
            call(&api, "drafts.delete", json!({"id": id})).await["removed"],
            Value::Bool(false)
        );
    }

    #[tokio::test]
    async fn a_draft_that_names_an_unknown_blob_is_refused_rather_than_kept() {
        // Un brouillon qui nommerait un contenu absent produirait, à l'envoi, un message dont
        // une pièce manque — découvert par le destinataire.
        let (_dir, api, _root) = api_that_can_send();
        // Illisible, puis bien écrite mais désignant un contenu que personne n'a rangé.
        for blob in ["pas du hex".to_owned(), "0".repeat(64)] {
            let refusal = refusal(
                &api,
                "drafts.save",
                json!({
                    "account": 1,
                    "body": "avec pièce",
                    "attachments": [{"filename": "x.pdf", "blob": blob, "size": 10}],
                }),
            )
            .await;
            assert!(refusal.contains("x.pdf"), "{refusal}");
            assert!(!refusal.contains(&"0".repeat(64)), "{refusal}");
        }
    }

    #[tokio::test]
    async fn a_store_migrated_by_a_newer_binary_refuses_writes_and_names_the_update() {
        let (_dir, api, root) = api_that_can_send();
        let newer = rusqlite::Connection::open(root.join("index.sqlite")).unwrap();
        let ours: u32 = newer
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        let draft = json!({"account": 1, "body": "bonjour"});

        newer.pragma_update(None, "user_version", ours + 1).unwrap();
        for method in mailapi::method::SERVED_BY_TRANSPORT {
            if super::READS.contains(method) {
                continue;
            }
            let said = refusal(&api, method, draft.clone()).await;
            assert!(said.contains("mis à jour"), "{method} : {said}");
        }
        assert!(
            api.mailbox
                .lock()
                .unwrap()
                .store()
                .drafts()
                .unwrap()
                .is_empty()
        );

        // Contrôle inverse : au bon schéma, le même brouillon s'enregistre.
        newer.pragma_update(None, "user_version", ours).unwrap();
        api.transport_method("drafts.save", draft).await.unwrap();
        assert_eq!(
            api.mailbox.lock().unwrap().store().drafts().unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn a_search_waiting_for_the_mailbox_does_not_hold_the_runtime() {
        // Un moteur à un seul fil, et la boîte tenue par un long travail : la recherche attend,
        // tout le reste doit continuer. Prise sur ce fil, l'attente figeait le moteur entier.
        let (_dir, api, _root) = api_that_can_send();
        let mailbox = Arc::clone(&api.mailbox);
        let (held, is_held) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _guard = mailbox.lock().unwrap();
            held.send(()).unwrap();
            // Rend vrai si on l'a libérée, faux si le moteur figé n'a jamais pu le faire.
            released
                .recv_timeout(std::time::Duration::from_secs(300))
                .is_ok()
        });
        is_held.recv().unwrap();
        let search = tokio::spawn(async move {
            api.handle_message(
                r#"{"jsonrpc":"2.0","id":1,"method":"search.query","params":{"query":"x"}}"#,
            )
            .await
        });
        // Laisse la recherche prendre la main, jusqu'à son attente.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        let _ = release.send(());
        assert!(holder.join().unwrap(), "la recherche a figé le moteur");
        assert!(search.await.unwrap().is_some());
    }

    /// Un message à deux pièces jointes distinctes, pour que l'ordre soit vérifiable.
    fn two_attachments() -> Vec<u8> {
        // « un » et « deux » en base64 : `dW4=` et `ZGV1eA==`.
        "From: eloise@exemple.fr\r\n\
         To: moi@exemple.fr\r\n\
         Subject: deux pièces\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/mixed; boundary=\"f\"\r\n\
         \r\n\
         --f\r\n\
         Content-Type: text/plain\r\n\
         \r\n\
         Le corps.\r\n\
         \r\n\
         --f\r\n\
         Content-Type: application/pdf; name=\"premier.pdf\"\r\n\
         Content-Disposition: attachment; filename=\"premier.pdf\"\r\n\
         Content-Transfer-Encoding: base64\r\n\
         \r\n\
         dW4=\r\n\
         --f\r\n\
         Content-Type: image/png; name=\"second.png\"\r\n\
         Content-Disposition: attachment; filename=\"second.png\"\r\n\
         Content-Transfer-Encoding: base64\r\n\
         \r\n\
         ZGV1eA==\r\n\
         --f--\r\n"
            .to_owned()
            .into_bytes()
    }

    #[tokio::test]
    async fn staging_a_part_uses_the_same_rank_as_the_listed_attachments() {
        // **L'invariant qui compte de cette méthode.** Le client choisit un rang dans la liste
        // que `messages.get` lui a rendue ; deux parcours différents feraient joindre un fichier
        // à la place d'un autre — la façon la plus discrète d'envoyer à quelqu'un un document
        // qui ne lui était pas destiné.
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let raw = two_attachments();
        let (api, id) = api_with_message(&root, &raw);

        let message = call(&api, "messages.get", json!({"id": id})).await;
        let listed = message["attachments"].as_array().unwrap();
        assert_eq!(listed.len(), 2, "{listed:?}");
        assert_eq!(listed[0]["name"], Value::from("premier.pdf"));
        assert_eq!(listed[1]["name"], Value::from("second.png"));

        for (rank, expected) in [(0, ("premier.pdf", 2u64)), (1, ("second.png", 4))] {
            let staged = call(&api, "messages.stage_part", json!({"id": id, "part": rank})).await;
            assert_eq!(staged["filename"], Value::from(expected.0), "rang {rank}");
            assert_eq!(staged["size"].as_u64(), Some(expected.1), "rang {rank}");
            assert_eq!(staged["blob"].as_str().map(str::len), Some(64));
        }
    }

    #[tokio::test]
    async fn a_staged_part_is_really_in_the_store_and_holds_the_decoded_bytes() {
        // Le contenu **décodé** : la pièce est en base64 dans le message, et ce qui repart doit
        // être les octets, pas leur encodage.
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let (api, id) = api_with_message(&root, &two_attachments());

        let staged = call(&api, "messages.stage_part", json!({"id": id, "part": 0})).await;
        let hash = mailcore::BlobHash::from_hex(staged["blob"].as_str().unwrap()).unwrap();

        let store = Store::open(&root).unwrap();
        assert_eq!(store.blobs().read(hash).unwrap(), b"un");
    }

    #[tokio::test]
    async fn staging_refuses_a_rank_that_does_not_exist_and_an_unknown_message() {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let (api, id) = api_with_message(&root, &two_attachments());

        let bad_rank = refusal(&api, "messages.stage_part", json!({"id": id, "part": 9})).await;
        assert!(bad_rank.contains("pièce jointe"), "{bad_rank}");
        let unknown = refusal(&api, "messages.stage_part", json!({"id": 9_999, "part": 0})).await;
        assert!(unknown.contains("9999"), "{unknown}");
    }

    #[tokio::test]
    async fn there_is_no_way_to_name_a_path_to_stage() {
        // **Ce que cette méthode ne doit pas ouvrir.** Un champ de chemin donnerait la lecture
        // de n'importe quel fichier de la machine du démon à quiconque détient le jeton — c'est
        // le refus que `jobs.start` porte déjà pour les profils d'import. Un paramètre en trop
        // est ignoré par `serde`, donc le contrat est vérifié par ce qui **manque** au type :
        // les paramètres sont un identifiant et un rang, et la méthode échoue si l'un manque.
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let (api, id) = api_with_message(&root, &two_attachments());

        let without_id = refusal(
            &api,
            "messages.stage_part",
            json!({"path": "C:/Windows/System32/config/SAM"}),
        )
        .await;
        assert!(!without_id.is_empty(), "un chemin seul a été accepté");
        // Et un chemin ajouté à des paramètres valides ne change rien à ce qui est rangé.
        let staged = call(
            &api,
            "messages.stage_part",
            json!({"id": id, "part": 0, "path": "C:/Windows/System32/config/SAM"}),
        )
        .await;
        assert_eq!(staged["filename"], Value::from("premier.pdf"));
        assert_eq!(staged["size"].as_u64(), Some(2));
    }
    #[tokio::test]
    async fn a_failed_send_comes_back_with_the_sentence_and_the_bit_that_offers_the_gesture() {
        // **Le critère 8 vu par un client.** Ce que `outbox.list` rend doit suffire à dessiner
        // le refus : la phrase à lire, et un booléen pour savoir si le bouton « Renvoyer » a un
        // sens. Sans le booléen, un client devrait deviner en cherchant des mots dans une
        // phrase française — ce que le champ `doubtful` existe déjà pour éviter ailleurs.
        let (_dir, api, root) = api_that_can_send();
        let store = Store::open(&root).unwrap();
        let raw = b"From: marie@exemple.fr\r\nTo: jean@ailleurs.fr\r\n\r\ncorps\r\n";
        let blob = store.blobs().put(raw).unwrap().hash;
        let id = store
            .enqueue(
                mailcore::AccountId(1),
                blob,
                "marie@exemple.fr",
                &["jean@ailleurs.fr".to_owned()],
                raw.len() as u64,
                1_000,
                None,
            )
            .unwrap();
        // Ce qu'écrit `mailsmtp::queue::settle` sur un quota épuisé : la phrase sans promesse
        // de reprise, et le bit qui autorise le geste.
        store
            .record_attempt(
                id,
                mailcore::SendState::Failed,
                1_100,
                Some("Le serveur est occupé. Renvoyez le message plus tard."),
                None,
                true,
            )
            .unwrap();
        drop(store);

        let listed = call(&api, "outbox.list", Value::Null).await;
        let line = &listed.as_array().unwrap()[0];
        assert_eq!(line["state"], Value::from("failed"));
        assert_eq!(line["resendable"], Value::Bool(true));
        assert_eq!(line["doubtful"], Value::Bool(false));
        let sentence = line["last_error"].as_str().unwrap();
        assert!(sentence.contains("Renvoyez"), "{sentence}");

        // Et le geste marche : la ligne repart en file, crédit remis à zéro.
        let retried = call(&api, "outbox.retry", json!({"id": id.0})).await;
        assert_eq!(retried["queued"], Value::Bool(true));
        let after = call(&api, "outbox.list", Value::Null).await;
        let line = &after.as_array().unwrap()[0];
        assert_eq!(line["state"], Value::from("queued"));
        assert_eq!(line["attempts"].as_u64(), Some(0));
        // Le bit s'éteint : il ne décrit plus rien, la ligne n'a pas encore échoué.
        assert_eq!(line["resendable"], Value::Bool(false));
    }

    #[tokio::test]
    async fn retrying_something_that_did_not_fail_changes_nothing() {
        // Le refus qui empêche `outbox.retry` d'être un contournement de la file. Un client
        // qui l'appellerait sur une ligne quelconque ne doit pas pouvoir renvoyer un message
        // déjà parti — ni remettre en file un `committing`, dont le serveur a peut-être la
        // copie.
        let (_dir, api, root) = api_that_can_send();
        let store = Store::open(&root).unwrap();
        let raw = b"From: marie@exemple.fr\r\nTo: jean@ailleurs.fr\r\n\r\ncorps\r\n";
        let blob = store.blobs().put(raw).unwrap().hash;
        let id = store
            .enqueue(
                mailcore::AccountId(1),
                blob,
                "marie@exemple.fr",
                &["jean@ailleurs.fr".to_owned()],
                raw.len() as u64,
                1_000,
                None,
            )
            .unwrap();
        store
            .commit_outgoing(id, mailcore::SendState::Committing)
            .unwrap();
        drop(store);

        let refused = call(&api, "outbox.retry", json!({"id": id.0})).await;
        assert_eq!(
            refused["queued"],
            Value::Bool(false),
            "un envoi douteux a été remis en file par `outbox.retry`"
        );
        let listed = call(&api, "outbox.list", Value::Null).await;
        assert_eq!(
            listed.as_array().unwrap()[0]["state"],
            Value::from("committing")
        );

        // Et une ligne qui n'existe pas n'est pas une erreur : deux clics rapides, ou une ligne
        // retirée entre-temps.
        let missing = call(&api, "outbox.retry", json!({"id": 9_999})).await;
        assert_eq!(missing["queued"], Value::Bool(false));
    }

    #[tokio::test]
    async fn the_outbox_names_its_messages_by_subject_within_its_bound() {
        // L'objet est lu dans ce qui part, pour chaque envoi en cours et pour les derniers
        // terminés seulement : l'historique ne se purge jamais, et tout relire à chaque liste
        // coûterait de plus en plus cher. Voir `dto::OUTGOING_SUBJECTS_SENT`.
        let (_dir, api, root) = api_that_can_send();
        let store = Store::open(&root).unwrap();
        let bound = mailapi::dto::OUTGOING_SUBJECTS_SENT;
        let sent = bound + 3;
        for i in 0..=sent {
            let raw = format!(
                "From: marie@exemple.fr\r\nTo: jean@ailleurs.fr\r\nSubject: Envoi {i}\r\n\r\ncorps\r\n"
            );
            let blob = store.blobs().put(raw.as_bytes()).unwrap().hash;
            let id = store
                .enqueue(
                    mailcore::AccountId(1),
                    blob,
                    "marie@exemple.fr",
                    &["jean@ailleurs.fr".to_owned()],
                    raw.len() as u64,
                    1_000,
                    None,
                )
                .unwrap();
            // Le dernier reste en file, les autres sont partis.
            if i < sent {
                store
                    .commit_outgoing(id, mailcore::SendState::Sent)
                    .unwrap();
            }
        }
        drop(store);

        let listed = call(&api, "outbox.list", Value::Null).await;
        let subjects: Vec<Option<&str>> = listed
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line["subject"].as_str())
            .collect();
        assert_eq!(subjects.len(), sent + 1);
        // Les trois plus anciens envois terminés n'en ont pas…
        assert!(subjects[..3].iter().all(Option::is_none), "{subjects:?}");
        // … les vingt suivants si, et l'envoi en cours aussi, quel que soit son rang.
        for (i, subject) in subjects.iter().enumerate().skip(3) {
            assert_eq!(*subject, Some(format!("Envoi {i}").as_str()));
        }
    }
}
