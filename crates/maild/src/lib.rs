//! # maild
//!
//! Le démon. Il stocke, indexe et expose. Tout le reste — l'UI, un LLM, la CLI — n'est qu'un
//! client. Voir `docs/ARCHITECTURE.md`.
//!
//! ## Pourquoi c'est une bibliothèque, et pas seulement un binaire
//!
//! Le déploiement de référence met le démon sur une machine dédiée, et les clients parlent
//! HTTP. Mais **quelqu'un qui ne veut aucun serveur doit pouvoir tout avoir dans une seule
//! application**, sans port ouvert et sans jeton à gérer.
//!
//! Ce mode-là n'est possible que si le service est importable. La coquille Tauri consomme
//! donc [`api::jsonrpc::Api`] directement et appelle
//! [`api::jsonrpc::Api::handle_message`] en fonction, là où le mode réseau passe par
//! `axum`. **C'est le même code** dans les deux cas : le service n'a jamais connu son
//! transport, et c'est ce qui rend l'embarquement gratuit plutôt que dangereux.
//!
//! Réimplémenter le dispatch côté UI aurait été l'erreur : deux surfaces qui divergent, dont
//! une moins relue. Il n'y en a qu'une.
//!
//! ## Ce que l'embarquement change à la sécurité
//!
//! Il l'améliore. En mode réseau, `maild` écoute sur le bouclage : tout processus local peut
//! frapper à la porte, y compris un onglet de navigateur exécutant du JavaScript hostile —
//! la menace même qui impose le jeton sur le bouclage (`docs/PHASE-1.md`, critère 10).
//!
//! Embarqué, **rien n'écoute**. Le seul canal est l'IPC du webview que l'application a
//! elle-même créé. Il n'y a pas de jeton parce qu'il n'y a pas de canal à authentifier.
//!
//! La contrepartie est que la frontière de confiance devient « notre propre page ne doit pas
//! être compromise ». Ce n'était déjà pas différent : le jeton d'un client vit dans un
//! stockage que sa page peut lire, donc il ne protégeait pas d'une XSS. Ce qui protège est
//! ailleurs — l'`<iframe>` à origine opaque pour le corps des messages, et la CSP de
//! l'application (`docs/PRIVACY.md`).
//!
//! ## Les deux transports du mode réseau
//!
//! - **stdio** — le client tourne à côté du démon. Pas d'authentification : qui peut lancer
//!   le processus peut déjà lire le store. C'est le transport à garder fonctionnel en
//!   permanence, parce que c'est lui qui permet d'isoler un bug du transport d'un bug du
//!   cœur.
//! - **HTTP** — le client est ailleurs sur le réseau. Jeton porteur obligatoire, TLS
//!   obligatoire hors bouclage, **refus de démarrer sinon** (critère 10).
//!
//! Un serveur MCP joignable seulement en stdio n'est utilisable que depuis la machine du
//! démon, ce qui exclut le déploiement de référence de `docs/PHASE-1.md`.

#![forbid(unsafe_code)]

pub mod api;
pub mod attachments;
pub mod config;
pub mod improve;
pub mod jobs;
pub mod logging;
pub mod moves;
pub mod outbox;
pub mod panics;
mod preparing;
mod relay;
pub mod semantic;
pub mod vectors;
pub mod watch;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use camino::Utf8Path;
use mailcore::Mailbox;

/// Tout ce qu'il faut pour servir une boîte, sans avoir choisi de transport.
///
/// C'est le point d'entrée du mode embarqué : ouvrir, puis appeler
/// [`api::jsonrpc::Api::handle_message`]. Le binaire s'en sert aussi, en montant un transport
/// par-dessus.
#[derive(Debug)]
pub struct Service {
    /// La boîte, partagée avec le serveur MCP et le fil des tâches de fond.
    pub mailbox: Arc<Mutex<Mailbox>>,
    /// L'API JSON-RPC, indépendante du transport.
    pub api: api::jsonrpc::Api,
    /// Le registre des tâches de fond.
    pub jobs: jobs::Jobs,
    /// Les veilleurs `IDLE`, un par compte IMAP actif.
    ///
    /// Ils ne sont là que pour être tenus en vie : tout ce qu'ils font passe par `jobs`.
    /// Les détruire les arrête.
    pub watchers: Arc<watch::Watchers>,
    /// Le facteur : le fil qui vide la file d'envoi.
    ///
    /// Partagé avec l'API, qui le réveille quand un client met un message en file. Le
    /// détruire l'arrête.
    pub postman: Arc<outbox::Postman>,
    /// Le berger des déplacements : la synchronisation à la fin du délai d'annulation.
    pub shepherd: Arc<moves::Shepherd>,
    /// La passe de fond des vecteurs. Partagée avec l'API, qui la garde en vie — voir
    /// [`vectors`].
    pub vectoriser: Arc<vectors::Vectoriser>,
    /// La recherche par le sens, partagée avec l'API pour la même raison. L'enfant qui la sert
    /// ne naît qu'à la première requête.
    pub semantic: Arc<semantic::Engine>,
    /// Le fil qui construit l'index tolérant. Partagé avec l'API, pour la même raison.
    pub improver: Arc<improve::Improver>,
}

/// Combien de temps l'arrêt attend le job en cours — voir [`jobs::Jobs::settle`].
///
/// Vingt secondes : une moisson regarde l'annulation entre deux lots, et une indexation finit sa
/// fusion. Au-delà, c'est un serveur qui ne répond plus, et couper ne perd rien.
const JOB_PATIENCE: Duration = Duration::from_secs(20);

/// Ce qu'on dit d'un store qu'un mailcore plus récent a migré sous ce service resté ouvert.
///
/// Composée à un seul endroit : les tâches, l'API et le journal disent la même chose.
pub(crate) const UPDATED: &str = "mailcore a été mis à jour pendant que ce programme tournait : \
                                  fermez et rouvrez l'application, ou redémarrez maild. D'ici là, \
                                  rien n'est reçu, envoyé ni enregistré.";

impl Service {
    /// Arrête tout, dans l'ordre, et attend.
    ///
    /// **Tout est prévenu avant que quoi que ce soit ne soit attendu** : l'arrêt dure le plus long
    /// des délais, pas leur somme, et rien ne démarre pendant qu'on attend le reste.
    ///
    /// Le facteur est attendu en dernier et **sans borne de notre part** : un message coupé pendant
    /// son transfert devient douteux, et demande à l'utilisateur une décision que personne ne
    /// voulait (critère 2 de `docs/PHASE-3.md`). La borne est chez qui arrête le processus.
    ///
    /// Appelé deux fois, le second appel n'attend rien.
    pub fn stop(&self) {
        self.jobs.close();
        self.watchers.halt();
        self.postman.halt();
        self.shepherd.halt();
        self.improver.halt();
        self.semantic.stop();

        self.vectoriser.stop();
        if !self.jobs.settle(JOB_PATIENCE) {
            tracing::warn!("un job tourne encore : il est coupé, et reprendra au démarrage");
        }
        self.watchers.stop();
        self.shepherd.stop();
        self.postman.stop();
        // En dernier : une fusion en cours peut le retenir quelques secondes, et le couper ne perd
        // que du travail à refaire.
        self.improver.stop();
    }

    /// Ouvre un store et monte le service autour.
    ///
    /// `profiles` sont les profils qu'un client aura le droit de faire importer. Vide veut dire
    /// aucun : c'est un fail closed, et c'est le défaut — voir [`jobs::Sources`].
    ///
    /// # Errors
    ///
    /// Si le store est illisible.
    pub fn open(
        store: &Utf8Path,
        profiles: Vec<camino::Utf8PathBuf>,
        launch: vectors::Launch,
    ) -> Result<Self> {
        // **L'index plein texte s'ouvre dans un fil**, depuis le 2026-10-20 : la coquille embarquée
        // attend cette ouverture avant sa première image, et un index fragmenté et froid y mettait
        // 4,3 s — voir `Mailbox::open_in_background`. Un index illisible le dit dans le journal,
        // depuis ce fil, et la boîte répond sans recherche.
        let mailbox = Mailbox::open_in_background(store)
            .with_context(|| format!("ouverture du store {store}"))?;

        // **Pas de compte de messages ici.** Il y en avait un, pour cette seule ligne de journal :
        // 20 ms sur 73 658 messages, payées **avant la fenêtre** de la coquille embarquée, donc
        // sur le seuil de démarrage de 225 ms — mesuré le 2026-10-09, il faisait passer la
        // coquille de 220 à 240 ms. `server.hello` rend le même compte, sur le fil du service,
        // une fois la fenêtre ouverte.
        tracing::info!(store = %store, "boîte ouverte, index plein texte en cours d'ouverture");

        // Une seule boîte pour toutes les surfaces : ouvrir le store deux fois donnerait deux
        // `Searcher` et deux connexions SQLite pour lire les mêmes octets.
        let shared = Arc::new(Mutex::new(mailbox));

        // Le compteur d'activité est créé **avant** les jobs : la passe de fond des vecteurs s'y
        // abonne, et aucune fin de job ne doit lui échapper.
        let activity = jobs::Activity::default();
        let jobs = jobs::Jobs::start_with(
            Arc::clone(&shared),
            store.to_owned(),
            jobs::Sources::new(profiles),
            activity.clone(),
        );
        let improver = Arc::new(improve::Improver::start(
            store,
            &shared,
            jobs.clone(),
            activity.clone(),
            vectors::startup_delay(),
        ));
        let api = api::jsonrpc::Api::new(Arc::clone(&shared), jobs.clone());

        // La veille est montée **après** les jobs, parce qu'elle en dépend : un veilleur ne
        // synchronise pas, il met un job en file.
        let watchers = Arc::new(watch::Watchers::start(store, jobs.clone()));

        // Le facteur est monté avec le reste, et **partagé avec l'API** : `outbox.send` écrit
        // la ligne puis le réveille. Sans ce partage, un envoi attendrait le tic suivant.
        // Un message parti demande une synchronisation de son compte : c'est elle qui dépose la
        // copie dans « Envoyés » (`mailsync::sent`), sur la session IMAP — le facteur parle SMTP.
        let sent_jobs = jobs.clone();
        let postman = Arc::new(outbox::Postman::start(store, move |account| {
            watch::trigger(account.0, &sent_jobs);
        }));
        let due_jobs = jobs.clone();
        let shepherd = Arc::new(moves::Shepherd::start(store, move |account| {
            watch::trigger(account.0, &due_jobs);
        }));
        // Les veilleurs aussi, depuis le 2026-10-08 : la coquille embarquée ne garde que l'API et
        // la boîte, et des veilleurs tenus seulement par `Service` mouraient à son démarrage —
        // le courrier n'y arrivait que sur une moisson demandée. Une relecture l'a trouvé.
        let api = api
            .with_postman(Arc::clone(&postman))
            .with_watchers(Arc::clone(&watchers))
            .with_shepherd(Arc::clone(&shepherd))
            .with_improver(Arc::clone(&improver));

        // La passe de fond des vecteurs, **accrochée à l'API** comme le facteur : la coquille
        // embarquée ne garde que l'API et la boîte, et un fil tenu ailleurs mourrait au démarrage
        // — c'est ce qui arrive à la veille `IDLE` dans la coquille.
        // Le même exécutable sert la recherche par le sens, dans un autre enfant : monté avant que
        // `launch` ne parte à la passe de fond.
        let semantic = Arc::new(semantic::Engine::start(store, &launch, activity.clone()));
        let vectoriser = Arc::new(vectors::Vectoriser::start(store, activity, launch));
        // Quand l'enfant de la recherche est chaud, c'est lui qui fait la passe : il a déjà le
        // modèle. Voir `Vectoriser::delegate_to`.
        vectoriser.delegate_to(&semantic);
        // Le texte des PDF lus doit entrer dans l'index plein texte, et seul un job y écrit : la
        // passe de fond en demande un, que les jobs coalescent — voir `jobs::Jobs::follow`.
        let follow_jobs = jobs.clone();
        vectoriser.on_follow(move || {
            let _ = follow_jobs.follow();
        });
        let api = api
            .with_vectoriser(Arc::clone(&vectoriser))
            .with_semantic(Arc::clone(&semantic));

        Ok(Self {
            mailbox: shared,
            api,
            jobs,
            watchers,
            postman,
            shepherd,
            vectoriser,
            semantic,
            improver,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::Service;

    #[tokio::test]
    async fn a_search_by_date_reaches_the_words_behind_the_meaning() {
        // Le service livré monte la recherche par le sens, qui a son propre chemin : l'ordre par
        // date doit passer par les mots seuls, et pas y être ignoré.
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap();
        let store = mailcore::Store::open(root).unwrap();
        let writer = store.writer().unwrap();
        let account = writer.upsert_account("import", "compte").unwrap();
        let kind = mailcore::FolderKind::Inbox;
        let folder = writer.upsert_folder(account, "INBOX", kind).unwrap();
        for (date, subject) in [(1, "facture facture"), (2, "une facture parmi d'autres")] {
            let blob = store.blobs().put(subject.as_bytes()).unwrap().hash;
            let (id, _) = writer
                .insert_message(&mailcore::NewMessage {
                    blob,
                    rfc822_id: None,
                    date,
                    from_addr: "a@exemple.invalid",
                    from_name: None,
                    subject,
                    size: 1,
                    has_attachments: false,
                })
                .unwrap();
            writer
                .insert_ref(id, folder, date, mailcore::MessageFlags::empty())
                .unwrap();
        }
        writer.commit().unwrap();
        mailcore::index::update(&store, &mailcore::Progress::new()).unwrap();

        let service = Service::open(root, Vec::new(), crate::vectors::Launch::disabled()).unwrap();
        let mut dates = Vec::new();
        for sort in ["date", "relevance"] {
            let asked = serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "search.query",
                "params": {"query": "facture", "sort": sort},
            });
            let said = service
                .api
                .handle_message(&asked.to_string())
                .await
                .unwrap();
            let said: serde_json::Value = serde_json::from_str(&said).unwrap();
            let rows = said["result"]["rows"].as_array().unwrap().clone();
            assert_eq!(rows[0]["score"].is_null(), sort == "date", "{said}");
            dates.push(
                rows.iter()
                    .map(|row| row["date"].as_i64())
                    .collect::<Vec<_>>(),
            );
        }
        assert_eq!(dates, [[Some(2), Some(1)], [Some(1), Some(2)]]);
    }

    /// Un store dont l'index est encore celui d'avant, avec `mails` messages dedans.
    fn former_store(mails: i64) -> (tempfile::TempDir, mailcore::Store) {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap();
        let store = mailcore::Store::open(root).unwrap();
        mailcore::index::upgrade::create_former_in(&store.former_search_dir()).unwrap();
        for number in 0..mails {
            arrive(&store, number, "Courrier", "bonjour");
        }
        mailcore::index::update(&store, &mailcore::Progress::new()).unwrap();
        (dir, store)
    }

    fn arrive(store: &mailcore::Store, number: i64, subject: &str, body: &str) {
        let raw = format!("From: a@x.invalid\r\nMessage-ID: <{number}@x>\r\n\r\n{body}\r\n");
        let blob = store.blobs().put(raw.as_bytes()).unwrap().hash;
        let writer = store.writer().unwrap();
        writer
            .insert_message(&mailcore::NewMessage {
                blob,
                rfc822_id: None,
                date: number,
                from_addr: "a@x.invalid",
                from_name: None,
                subject,
                size: raw.len() as u64,
                has_attachments: false,
            })
            .unwrap();
        writer.commit().unwrap();
    }

    type Shared = std::sync::Arc<std::sync::Mutex<mailcore::Mailbox>>;

    fn until(what: &str, done: impl Fn() -> bool) {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(300);
        while !done() {
            assert!(std::time::Instant::now() < end, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn serve(root: &camino::Utf8Path) -> (Shared, crate::jobs::Jobs, crate::jobs::Activity) {
        let mailbox = std::sync::Arc::new(std::sync::Mutex::new(
            mailcore::Mailbox::open_in_background(root).unwrap(),
        ));
        let activity = crate::jobs::Activity::default();
        let jobs = crate::jobs::Jobs::start_with(
            std::sync::Arc::clone(&mailbox),
            root.to_owned(),
            crate::jobs::Sources::default(),
            activity.clone(),
        );
        mailbox.lock().unwrap().search_ready().wait();
        (mailbox, jobs, activity)
    }

    fn upgrades(jobs: &crate::jobs::Jobs) -> Vec<crate::jobs::Snapshot> {
        let mut listed = jobs.list();
        listed.retain(|job| job.kind == crate::jobs::Kind::Upgrade);
        listed
    }

    #[test]
    fn a_former_index_answers_then_is_rebuilt_in_the_background() {
        let (_dir, store) = former_store(60);
        let (mailbox, jobs, activity) = serve(store.root());
        let hello = || {
            mailapi::call(
                &mailbox.lock().unwrap(),
                mailapi::method::SERVER_HELLO,
                serde_json::Value::Null,
            )
            .unwrap()
        };
        let before = hello();
        assert_eq!(before["search_available"], true);
        assert_eq!(before["search_upgrading"], true);

        let start = || {
            crate::improve::Improver::start(
                store.root(),
                &mailbox,
                jobs.clone(),
                activity.clone(),
                std::time::Duration::ZERO,
            )
        };
        let improver = start();
        until("jamais refait", || {
            !mailbox.lock().unwrap().search_upgrading()
        });
        let after = hello();
        assert_eq!(after["search_available"], true);
        assert_eq!(after["search_upgrading"], false);
        assert_ne!(
            after["revision"], before["revision"],
            "aucun client ne le saurait"
        );
        assert_eq!(upgrades(&jobs).len(), 1);
        until("le fil reste", || !improver.is_running());

        // Le contrôle : un index à jour ne demande rien.
        let improver = start();
        until("le fil reste", || !improver.is_running());
        assert_eq!(upgrades(&jobs).len(), 1);
    }

    #[test]
    fn building_the_index_makes_no_task_wait() {
        // Assez de messages pour que la passe dure pendant tout l'essai.
        let (_dir, store) = former_store(4_000);
        let (mailbox, jobs, activity) = serve(store.root());
        let started = std::time::Instant::now();
        let improver = crate::improve::Improver::start(
            store.root(),
            &mailbox,
            jobs.clone(),
            activity.clone(),
            std::time::Duration::ZERO,
        );
        until("jamais commencé", || store.search_dir().exists());

        arrive(&store, 9_999, "Tardif", "les livraisons");
        let id = jobs.enqueue(crate::jobs::Kind::Follow).unwrap();
        until("la tâche attend", || {
            jobs.get(id).is_some_and(|job| job.state.is_final())
        });
        // **Finie avant la passe** : elle ne l'a pas attendue, si lente que soit la machine.
        assert!(
            upgrades(&jobs).is_empty() && mailcore::index::pending(&store),
            "la tâche a attendu la passe"
        );
        assert_eq!(
            mailbox
                .lock()
                .unwrap()
                .search("livraisons", 5)
                .unwrap()
                .len(),
            1,
            "arrivé pendant la passe, trouvable aussitôt"
        );

        until("jamais refait", || {
            !mailbox.lock().unwrap().search_upgrading()
        });
        until("la tâche ne finit pas", || {
            upgrades(&jobs)[0].finished_at.is_some()
        });
        let last = &upgrades(&jobs)[0];
        // La fin ne tient la file qu'une petite part de ce que la passe a duré.
        let held = last.finished_at.unwrap() - last.queued_at;
        let built = i64::try_from(started.elapsed().as_secs()).unwrap() - held;
        assert!(
            held <= built.max(2),
            "{held} s dans la file, {built} s hors d'elle"
        );
        assert_eq!(
            mailbox
                .lock()
                .unwrap()
                .search("livraison", 5)
                .unwrap()
                .len(),
            1,
            "et au singulier après"
        );
        drop(improver);
    }

    #[test]
    fn stopping_in_the_middle_keeps_what_was_built() {
        const DONE: u64 = 100;
        let (_dir, store) = former_store(400);
        let (mailbox, jobs, activity) = serve(store.root());
        // La passe s'annonce au centième message et l'y attend : l'arrêt tombe au milieu, quelle que
        // soit la vitesse de la machine.
        let (reached, at_the_middle) = std::sync::mpsc::channel();
        let improver = crate::improve::Improver::start_watched(
            store.root(),
            &mailbox,
            jobs,
            activity,
            Box::new(move |done, stop| {
                if done == DONE && reached.send(()).is_ok() {
                    until("jamais arrêté", || {
                        stop.load(std::sync::atomic::Ordering::SeqCst)
                    });
                }
            }),
        );
        at_the_middle.recv().unwrap();
        drop(improver);

        // L'arrêt n'a pas attendu la fin de la passe, et tout ce qui était fait est gardé.
        let (index, _) = mailcore::index::open_existing_in(&store.search_dir()).unwrap();
        let kept = mailcore::index::Searcher::open(&index)
            .unwrap()
            .document_count();
        assert_eq!(kept, DONE);
        assert!(mailcore::index::pending(&store));
    }

    #[test]
    fn what_an_embedding_shell_keeps_keeps_the_background_alive() {
        // La coquille embarquée ne garde que l'API et la boîte du service, et détruit le reste.
        // Les veilleurs `IDLE` mouraient ainsi au démarrage, et le courrier n'arrivait plus que sur
        // une moisson demandée. Le défaut, reproduit ici : ne garder que l'API.
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap();
        let service = Service::open(root, Vec::new(), crate::vectors::Launch::disabled()).unwrap();
        let api = service.api.clone();
        drop(service);
        assert!(
            api.watchers_running(),
            "les veilleurs sont morts avec le service"
        );
        assert!(
            api.shepherd_running(),
            "le berger des déplacements est mort avec le service"
        );
        assert!(
            api.improver_running(),
            "le fil de l'index est mort avec le service"
        );
        assert!(
            api.vectors_status().is_some(),
            "la passe de fond est morte avec le service"
        );
    }

    #[test]
    fn stopping_lets_a_transfer_finish_and_leaves_every_other_line_as_it_was() {
        // **Le démon embarqué qu'on ferme pendant un envoi.** Un message en plein transfert va au
        // bout ; tout autre état est celui d'avant. Le transfert est retenu par un canal, pas par
        // une durée : le test ne dépend pas de la vitesse de la machine.
        use mailcore::SendState;
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::Duration;

        struct Slow<'a> {
            entered: mpsc::Sender<()>,
            release: Arc<Mutex<mpsc::Receiver<()>>>,
            stop: &'a std::sync::atomic::AtomicBool,
        }
        impl mailsmtp::queue::Transport for Slow<'_> {
            fn deliver(
                &mut self,
                _job: &mailcore::Outgoing,
                body: &mut dyn std::io::Read,
                frontier: &mut dyn FnMut() -> mailsmtp::Result<()>,
            ) -> mailsmtp::Result<()> {
                frontier()?;
                self.entered.send(()).unwrap();
                // Rendu, ou plus personne pour le rendre : un message de trop fait tomber le test au
                // lieu de le pendre.
                let _ = self.release.lock().unwrap().recv();
                // **Pas fini avant que l'arrêt ne soit demandé.** Sur une machine chargée, le fil qui
                // le demande peut tarder : le facteur prenait alors le message suivant.
                let asked = std::time::Instant::now();
                while !self.stop.load(std::sync::atomic::Ordering::Relaxed)
                    && asked.elapsed() < Duration::from_secs(60)
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                std::io::copy(body, &mut std::io::sink()).unwrap();
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap();
        let store = mailcore::Store::open(root).unwrap();
        let writer = store.writer().unwrap();
        // En pause : la veille ne le surveille pas, et rien ici ne joint un serveur.
        let account = writer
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
        writer.set_account_enabled(account, false).unwrap();
        writer.commit().unwrap();
        let blob = store
            .blobs()
            .put(b"From: marie@exemple.fr\r\n\r\nbonjour\r\n")
            .unwrap()
            .hash;
        let far = i64::from(u32::MAX);
        let line = |held: Option<i64>| {
            store
                .enqueue(
                    account,
                    blob,
                    "marie@exemple.fr",
                    &["jean@ailleurs.fr".to_owned()],
                    42,
                    1_000,
                    held,
                )
                .unwrap()
        };

        let mut service =
            Service::open(root, Vec::new(), crate::vectors::Launch::disabled()).unwrap();
        // Le facteur ordinaire parle TLS : il laisse sa place à un facteur au transport retenu,
        // **avant** qu'une ligne n'existe.
        service.postman.stop();

        let doubtful = line(None);
        assert!(store.claim_outgoing(doubtful, SendState::Queued).unwrap());
        assert!(store.cross_frontier(doubtful).unwrap());
        let refused = line(None);
        store
            .record_attempt(
                refused,
                SendState::Failed,
                1_000,
                Some("refusé"),
                None,
                true,
            )
            .unwrap();
        let held = line(Some(far));
        let moving = line(None);
        let waiting = line(None);

        let (entered, has_entered) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let released = Arc::new(Mutex::new(released));
        service.postman = Arc::new(crate::outbox::Postman::start_with(
            root,
            |_| {},
            Box::new(move |store, _, job, now, stop| {
                let mut transport = Slow {
                    entered: entered.clone(),
                    release: Arc::clone(&released),
                    stop,
                };
                mailsmtp::queue::deliver_one(store, &mut transport, job, now)
                    .is_ok_and(|it| it == mailsmtp::queue::Outcome::Sent)
            }),
            Duration::from_secs(30),
        ));
        has_entered.recv_timeout(Duration::from_secs(300)).unwrap();
        let state = |id| store.outgoing(id).unwrap().unwrap().state;
        assert_eq!(state(moving), SendState::Committing);

        let (stopped, has_stopped) = mpsc::channel();
        std::thread::scope(|scope| {
            let service = &service;
            scope.spawn(move || {
                service.stop();
                stopped.send(()).unwrap();
            });
            // Retenu : l'arrêt attend le transfert au lieu de le couper.
            let early = has_stopped.recv_timeout(Duration::from_millis(500));
            let during = state(moving);
            release.send(()).unwrap();
            drop(release);
            assert!(
                early.is_err(),
                "l'arrêt n'a pas attendu le message en cours"
            );
            assert_eq!(during, SendState::Committing);
            // **Borné** : une fois le transfert fini, rien d'autre ne retient l'arrêt.
            has_stopped
                .recv_timeout(Duration::from_secs(300))
                .expect("le transfert fini, l'arrêt n'en finit pas");
        });

        assert_eq!(state(moving), SendState::Sent);
        // Pas entamées : elles partiront à la prochaine ouverture, rétractation comprise.
        assert_eq!(state(waiting), SendState::Queued);
        assert_eq!(state(held), SendState::Queued);
        assert_eq!(
            store.outgoing(held).unwrap().unwrap().retry_after,
            Some(far)
        );
        // Et ce qui attend une décision l'attend encore.
        assert_eq!(state(doubtful), SendState::Committing);
        assert_eq!(state(refused), SendState::Failed);
        assert!(
            has_entered.try_recv().is_err(),
            "un autre message est parti pendant l'arrêt"
        );
    }

    #[test]
    fn a_stopped_service_starts_nothing_more_and_stops_twice_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap();
        let service = Service::open(root, Vec::new(), crate::vectors::Launch::disabled()).unwrap();
        // Le témoin : avant l'arrêt, un job entre bien en file.
        service.jobs.enqueue(crate::jobs::Kind::Contacts).unwrap();

        service.stop();
        assert!(!service.watchers.running());
        assert!(!service.shepherd.running());
        assert!(format!("{:?}", service.postman).contains("en_vie: false"));
        assert!(matches!(
            service.jobs.enqueue(crate::jobs::Kind::Contacts),
            Err(crate::jobs::StartError::Stopping)
        ));

        let again = std::time::Instant::now();
        service.stop();
        assert!(again.elapsed() < crate::JOB_PATIENCE);
    }
}
