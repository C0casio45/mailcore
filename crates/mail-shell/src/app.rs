//! L'assemblage : trois panneaux, un modèle, et rien qui bloque.
//!
//! ## Le modèle est plat, et volontairement
//!
//! Un `Vec<dto::Row>` dense pour la liste, un `Option<dto::Message>` pour le message ouvert,
//! des drapeaux pour ce qui est en vol. Pas de machine à états, pas de graphe réactif : egui
//! reconstruit l'interface à chaque image depuis ce modèle, et une image coûte 1,47 ms de p95
//! sur 20 544 lignes (mesuré). Ce qui rend ça possible est la virtualisation — seules les
//! quarante lignes visibles sont construites, quel que soit le total.
//!
//! ## Ce qui est en vol n'est jamais attendu
//!
//! Toute demande partie vers le service revient par [`crate::worker::Reply`], à l'image
//! suivante ou dans dix images. L'interface dessine ce qu'elle a et marque ce qui manque : une
//! ligne pas encore chargée est **vide**, pas « chargement… » — un mot qui défile est plus
//! agité qu'un blanc, et le blanc dit la même chose.
//!
//! ## La liste est dense, et c'est la pagination du service qui l'impose
//!
//! Les pages s'obtiennent **en séquence** (`docs/ARCHITECTURE.md` : jamais d'`OFFSET`), donc
//! les lignes arrivent dans l'ordre et un `Vec` qu'on étend suffit. La contrepartie est connue
//! et assumée : tirer la barre de défilement au milieu d'un dossier de 20 000 messages montre
//! des lignes vides le temps que les pages intermédiaires arrivent.

use std::time::Instant;

use mailapi::dto;
use mailapi::sender::honest_name;
use mailcore::addresses;
use mailhtml::blocks::{Block, Kind, Source, Style};

use crate::spoken::Spoken as _;
use crate::theme::{self, ROW_HEIGHT};
use crate::worker::{Compose, HOME, Reply, Request, Worker};
use crate::{Bench, MARK};
use dates::{appointment_span, full_date, header_date, list_date, wall_offset, zone_said};
use egui::gui_zoom::kb_shortcuts as zooms;

/// Les dates écrites à l'écran et dans les citations.
#[path = "dates.rs"]
mod dates;

/// Une ligne de la liste.
#[path = "rows.rs"]
mod rows;

/// La liste.
#[path = "list.rs"]
mod list;

/// Archiver, mettre à la corbeille, déplacer, annuler. Voir [`moving`].
#[path = "moving.rs"]
mod moving;

/// « Paramètres », dans la fenêtre. Voir [`pages`].
#[path = "pages.rs"]
mod pages;

/// Choisir plusieurs messages. Voir [`picking`].
#[path = "picking.rs"]
mod picking;

/// Écrire, dans la fenêtre. Voir [`writing`].
#[path = "writing.rs"]
mod writing;

/// La colonne de gauche.
#[path = "column.rs"]
mod column;

/// Ce que devient le message qu'on vient d'envoyer, au bas de la fenêtre.
#[path = "departure.rs"]
mod departure;

/// La disposition des zones, la barre du haut et le bas de fenêtre.
#[path = "panes.rs"]
mod panes;

/// Le mode capture, enfant de ce module pour lire l'état de la coquille sans l'exposer.
#[path = "capture.rs"]
pub mod capture;

/// Le lecteur : mise en page, pièces et liens. Enfant de ce module pour la même raison.
#[path = "reading.rs"]
mod reading;

/// La fermeture, qui attend les enregistrements.
#[path = "closing.rs"]
mod closing;

/// La lecture de bout en bout. Joué par `tests/rendu.rs`, qui sait être l'enfant de rendu.
#[cfg(test)]
#[path = "end_to_end.rs"]
#[allow(dead_code, clippy::unwrap_used)]
pub mod end_to_end;

/// Ce que la coquille fait de réponses en retard, en échec ou dans le désordre.
#[cfg(test)]
#[path = "answers.rs"]
mod answers;

/// Ce que l'écran affirme, et ce qu'il demande de faire.
#[cfg(test)]
#[path = "said_tests.rs"]
mod said_tests;

/// Chaque écran, et tout ce qui s'y clique.
#[cfg(test)]
#[path = "feedback_scenes.rs"]
mod feedback_scenes;

/// La recherche : la place qu'elle rend, et ce qu'elle annonce.
#[cfg(test)]
#[path = "search_tests.rs"]
mod search_tests;

/// Le clavier dans la fenêtre entière, tel que le système l'envoie.
#[cfg(test)]
#[path = "keyboard_tests.rs"]
mod keyboard_tests;

/// Lignes demandées par page. Le défaut du service.
pub const PAGE: u32 = 100;

/// Résultats de recherche demandés.
const RESULTS: u32 = 200;

/// Après une page que le réseau n'a pas rendue, quand la redemander.
const PAGE_RETRY: std::time::Duration = std::time::Duration::from_secs(5);

/// Après une recherche servie pendant que le sens démarrait, quand la refaire.
const SEMANTIC_RETRY: std::time::Duration = std::time::Duration::from_secs(1);

/// Intervalle de relève des tâches de fond, tant qu'il y en a une active.
const JOBS_POLL: std::time::Duration = std::time::Duration::from_millis(500);

/// Au repos, sans tâche connue : de quoi voir un compte refusé en fond, sans peser.
const JOBS_IDLE: std::time::Duration = std::time::Duration::from_secs(60);

/// Au-delà, le banc de démarrage renonce à attendre une ligne : le store est vide.
const STARTUP_PATIENCE: std::time::Duration = std::time::Duration::from_secs(10);

/// Blocs de corps affichés d'emblée, et par clic sur « afficher la suite ».
///
/// 400 : de quoi lire un mail humain en entier, y compris une longue conversation citée, sans
/// construire les vingt mille blocs qu'un mail pathologique peut produire. Le volet de lecture
/// n'est pas virtualisé — un bloc n'a pas de hauteur fixe — donc c'est ici que la borne se pose.
const BODY_STEP: usize = 400;

/// Images du banc de défilement, au repos puis en défilant.
const IDLE_FRAMES: usize = 120;
const SCROLL_FRAMES: usize = 600;

/// Au-delà, le banc de défilement se contente de ce qu'il a chargé.
///
/// Existe pour le critère 4 : un dossier qu'on est en train de remplir ne se charge jamais en
/// entier, parce que chaque `Changed` relance la pagination. Sur un store au repos — le cas du
/// critère 2 — la pagination des 20 544 lignes du corpus réel finit en quelques secondes, et
/// cette borne ne se déclenche pas.
const LOAD_PATIENCE: std::time::Duration = std::time::Duration::from_secs(25);

/// En dessous, défiler ne mesurerait rien : il faut de quoi remplir plusieurs écrans.
const MIN_SCROLL_ROWS: usize = 500;

/// Le nombre de messages que le banc du critère 5 ouvre.
///
/// Trente, et **trente distincts** : ouvrir deux fois le même mesurerait un cache de blob
/// chaud, donc le meilleur cas plutôt que le cas ordinaire. Trente suffit à un p95 lisible et
/// tient dans quelques secondes.
const OPEN_SAMPLES: usize = 30;

/// Combien de lignes le document du banc de signature porte. Le critère en demande 200.
const SIGNATURE_LINES: usize = 200;

/// Combien d'images le banc de signature relève en frappe.
///
/// 240 : quatre secondes à 60 Hz, assez pour qu'un p95 porte sur des dizaines d'images et pas
/// sur trois. C'est le nombre de la sonde, gardé pour que les deux relevés se comparent.
const SIGNATURE_FRAMES: usize = 240;

/// Lequel des trois champs de destinataires a la main.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    /// « À ».
    To,
    /// « Copie ».
    Cc,
    /// « Copie cachée ».
    Bcc,
}

/// Ce que le lecteur propose d'écrire à partir du message ouvert.
///
/// Trois gestes qui produisent trois messages différents, et les distinguer par un booléen —
/// « répondre à tous, oui ou non » — laissait le transfert sans place. Un `enum` force à traiter
/// les trois là où la décision se prend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    /// Répondre à l'expéditeur seul.
    Sender,
    /// Répondre à l'expéditeur, les autres destinataires en copie.
    Everyone,
    /// Transférer à quelqu'un d'autre, hors du fil.
    Forward,
    /// Ouvrir la source du message : les octets tels qu'ils sont.
    Source,
    /// Retourner le drapeau lu du message ouvert.
    ToggleRead,
}

/// Toutes les boîtes de réception réunies, comme un dossier ; `None` s'il n'y en a pas plusieurs.
fn home_of(folders: &[dto::Folder]) -> Option<dto::Folder> {
    let inboxes = || folders.iter().filter(|it| it.kind == "inbox");
    (inboxes().count() > 1).then(|| dto::Folder {
        id: HOME,
        account: String::new(),
        account_id: None,
        path: "Toutes les boîtes".to_owned(),
        kind: "other".to_owned(),
        total: inboxes().map(|it| it.total).sum(),
        unread: inboxes().map(|it| it.unread).sum(),
    })
}

/// Sans cette phrase, il manquerait une partie du courrier sans qu'on sache pourquoi.
const NO_HOME: &str = "Le service mailcore doit être mis à jour pour réunir vos boîtes de \
                       réception. En attendant, ouvrez-les une par une.";

/// Les touches, telles que le menu les montre.
const SHORTCUTS: [(&str, &str); 20] = [
    ("J  K  ou  ↓  ↑", "Message suivant, précédent"),
    ("Page préc., suiv.", "Faire défiler le message"),
    ("Entrée", "Ouvrir le message choisi"),
    ("/", "Rechercher"),
    ("E", "Archiver"),
    ("Suppr", "Mettre à la corbeille"),
    ("D", "Déplacer"),
    ("X, Ctrl+clic, Maj+clic", "Choisir plusieurs messages"),
    ("Ctrl Z", "Annuler le dernier rangement"),
    ("C", "Écrire"),
    ("R", "Répondre"),
    ("A", "Répondre à tous"),
    ("F", "Transférer"),
    ("U", "Lu, non lu"),
    ("M", "Mise en page, texte"),
    ("V", "Aperçu de la première pièce jointe"),
    ("S", "Enregistrer la pièce en aperçu"),
    ("←  →", "Pièce précédente, suivante"),
    ("Échap", "Revenir en arrière"),
    ("Ctrl+Entrée", "Envoyer"),
];

/// Ce que la colonne centrale montre.
///
/// ## Pourquoi la file, les brouillons et l'activité sont des vues, et plus des panneaux
///
/// Ils étaient trois panneaux dépliés **sous la barre du haut**, dans le même panneau qu'elle :
/// en ouvrir un poussait les trois colonnes vers le bas, en ouvrir trois laissait une liste de
/// quelques lignes. Ils sont maintenant des entrées de la colonne de gauche, sous les dossiers,
/// et s'ouvrent à la place de la liste — comme un dossier, ce qu'ils sont pour l'utilisateur :
/// un endroit où regarder ce qui n'est pas encore parti, ou ce qui tourne.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    /// Un dossier, ou des résultats de recherche.
    Messages,
    /// La file d'envoi.
    Outbox,
    /// Les brouillons.
    Drafts,
}

/// Ce que le formulaire de rédaction relève pendant le dessin.
///
/// ## Pourquoi ces cinq champs voyagent ensemble
///
/// Le formulaire reçoit `&self` — il dessine, il ne décide pas — et chacune de ces actions
/// demande `&mut self` pour être exécutée : demander une complétion, ranger un fichier, ouvrir
/// l'éditeur de signature, mettre un message en file. Elles sont donc **relevées** pendant le
/// dessin et consommées après, quand le `Ui` a rendu la main.
///
/// Un seul objet plutôt que cinq paramètres : à huit arguments, l'ordre d'appel devient une
/// chose à vérifier, et deux `&mut bool` voisins s'échangent sans que le compilateur bronche.
#[derive(Default)]
struct Pending {
    /// Le champ qui a le focus, et son contenu — pour la complétion.
    active: Option<(Field, String)>,
    /// Une proposition cliquée, à insérer dans son champ.
    insert: Option<(Field, String)>,
    /// Le rang d'une pièce jointe à retirer.
    detach: Option<usize>,
    /// L'utilisateur a cliqué « Envoyer ».
    send: bool,
    /// L'utilisateur veut modifier sa signature.
    edit_signature: bool,
    /// Un champ d'adresses vient d'être cliqué.
    clicked: bool,
    /// « Joindre un fichier ».
    pick: bool,
    /// « Jeter le brouillon ».
    throw: bool,
}

/// L'état de l'application.
pub struct Shell {
    worker: Worker,
    started: Instant,
    bench: Bench,
    announced: bool,

    /// Ce que le service dit de lui-même.
    hello: Option<dto::Hello>,
    /// Un désaccord de version du contrat : irrattrapable, l'interface s'arrête là.
    fatal: Option<String>,

    folders: Vec<dto::Folder>,
    current: Option<i64>,
    /// Les lignes du dossier courant, dans l'ordre, telles qu'elles sont arrivées.
    rows: Vec<dto::Row>,
    cursor: Option<String>,
    exhausted: bool,
    loading_page: bool,
    /// Une page de rafraîchissement de tête est en vol. Voir `merge_head`.
    refreshing_head: bool,
    /// Le store a encore bougé pendant qu'une première page voyageait : la relire à son retour.
    head_stale: bool,
    /// Le premier écran est arrivé.
    bootstrapped: bool,
    /// Un dossier a été ouvert : le premier écran, s'il arrive après, ne le ferme pas.
    chosen: bool,
    /// Pas de nouvelle page avant cet instant : la dernière a échoué par le réseau.
    page_retry: Option<Instant>,
    /// Pourquoi le service a refusé la dernière page. Elle ne se redemande que sur un geste.
    page_refused: Option<String>,
    /// Les pages dont le lecteur doit défiler à la prochaine image.
    reader_scroll: f32,

    selected: Option<i64>,
    message: Option<Box<dto::Message>>,
    /// Le corps découpé en blocs, calculé une fois par message et non à chaque image.
    body: Vec<Block>,
    /// Combien de blocs du corps sont affichés. Voir [`BODY_STEP`].
    body_shown: usize,
    /// Une demande d'ouverture attend sa réponse : la dernière, `open_ask`.
    opening: bool,
    /// Le numéro de la dernière demande d'ouverture. Voir [`Request::Open`].
    open_ask: u64,
    /// Les gestes de rangement en cours, et de quoi les annuler.
    moving: moving::Moving,
    picking: picking::Picking,
    /// Le bouton de la phrase du bas, quand elle en a un.
    offer: Option<moving::Offer>,
    /// Depuis quand le lecteur montre autre chose que le message choisi.
    behind: Option<Instant>,
    open_error: Option<String>,
    /// Toujours faux aujourd'hui : aucun geste ne demande les images, faute d'un rendu qui les charge.
    images_shown: bool,
    /// Sous la largeur des trois volets : la liste et le lecteur se remplacent au lieu de se
    /// côtoyer. Recalculé à chaque image.
    narrow: bool,
    /// Un menu était ouvert avant de dessiner. egui le retire dès qu'il voit Échap, sans prendre la
    /// touche : demandé après, il n'y a plus de menu, et Échap ferme aussi ce qu'il couvrait.
    menu_open: bool,
    /// Ce qui avait le focus avant la question ou le menu.
    under: crate::spoken::Under,
    /// Dans ce cas, c'est le lecteur qui est devant.
    reader_front: bool,
    /// Les largeurs voulues des volets : ce que l'utilisateur a tiré, pas ce que la fenêtre du
    /// moment permet. `None` tant que le lecteur n'a pas été tiré.
    side_width: f32,
    /// La largeur de la liste à côté d'un message, quand on l'a tirée.
    list_width: Option<f32>,
    /// Le fil du message ouvert, quand il en a un. Vide sinon.
    thread: Vec<dto::Row>,
    /// La mise en page du message ouvert. Voir [`crate::page`].
    page: crate::page::Page,
    /// Le fil qui la calcule, dans un enfant. Voir [`crate::studio`].
    studio: crate::studio::Studio<crate::parts::Picture>,
    /// Ses pièces jointes. Voir [`crate::parts`].
    parts: crate::parts::Parts,
    /// Le message dont les images embarquées ont été demandées, pour y renoncer en le quittant.
    inline_of: Option<i64>,
    /// Le message ouvert a une mise en page à montrer. Jugé une fois, à l'ouverture.
    has_layout: bool,
    /// Certaines n'ont pas pu être lues.
    inline_missing: bool,
    /// L'enfant a été lancé d'avance.
    studio_warmed: bool,
    /// Un lien cliqué, qui attend une confirmation. Voir [`crate::links`].
    following: Option<crate::links::Asking>,
    /// La fermeture demandée, quand elle attend.
    closing: closing::Closing,

    query: String,
    /// Les résultats de recherche, ou `None` quand on regarde un dossier.
    results: Option<Vec<dto::Row>>,
    /// Ce que le démon dit de la recherche par le sens pour la dernière requête. Affiché au-dessus
    /// des résultats quand elle n'a pas répondu, avec le geste qui la répare — le critère 7.
    semantic: Option<dto::Semantic>,
    /// La recherche à refaire quand le sens démarrait : quand, laquelle, combien d'essais encore.
    /// Sans elle, le sens n'apparaissait qu'à la frappe suivante — l'utilisateur aurait cru que
    /// la première liste était tout ce qu'il y avait.
    semantic_retry: Option<(Instant, String, u8)>,
    /// La recherche dont on attend la réponse. Toute autre réponse est en retard.
    searching: Option<String>,
    /// Ce que les résultats affichés répondent : la saisie a pu changer depuis.
    searched: String,
    /// Elle n'a pas pu être faite : l'index manque ou ne se lit pas. Une liste vide ne veut alors rien
    /// dire.
    search_broken: bool,
    focus_search: bool,

    sources: Vec<dto::Source>,
    jobs: Vec<dto::Job>,
    jobs_polled: Option<Instant>,
    /// La relève précédente n'est pas revenue.
    jobs_waited: bool,
    /// Où en est la recherche par le sens, hors de toute recherche : `server.hello` au démarrage,
    /// puis `semantic.status` relevé avec les tâches. C'est ce qui rend visible un rattrapage de
    /// la passe de fond, qui ne se voyait qu'au-dessus des résultats d'une recherche.
    background: Option<dto::Semantic>,
    /// Vrai quand le service ne connaît pas `semantic.status` — un démon plus ancien : on cesse
    /// de le demander, et rien ne s'affiche en rouge pour ça.
    background_unsupported: bool,
    /// Ce que la colonne centrale montre. Voir [`View`].
    view: View,

    /// Le dernier message à montrer à l'utilisateur — erreur d'appel, bilan de tâche —, avec
    /// ce qu'il veut dire. Voir [`theme::Tone`] : la couleur suit le sens, jamais l'inverse.
    status: Option<(theme::Tone, String)>,

    /// La ligne de file que la bannière propose encore d'annuler.
    ///
    /// ## Pourquoi le bouton est **dans** la bannière
    ///
    /// C'est le seul endroit où l'utilisateur regarde à cet instant : il vient de cliquer
    /// « Envoyer », la confirmation apparaît, et c'est en la lisant qu'il réalise qu'il s'est
    /// trompé de destinataire. Un bouton rangé dans le panneau de la file demanderait de
    /// chercher, et la fenêtre de rétractation se compte en secondes.
    ///
    /// Vidé en même temps que `status` : une bannière fermée ne laisse pas un bouton orphelin,
    /// et le panneau de la file reste le chemin de celui qui a fermé trop vite.
    cancellable: Option<i64>,

    /// Le message dont la phrase du bas suit le départ.
    leaving: Option<departure::Leaving>,

    /// La panne de transport en cours, s'il y en a une.
    ///
    /// **Critère 9** : ce qui est déjà chargé reste consultable, et l'état dégradé est visible
    /// plutôt que deviné. Rien n'est effacé — une liste qui se vide parce que le réseau a
    /// hoqueté est exactement ce que le critère interdit.
    offline: Option<String>,

    /// L'hôte du démon, en mode distant : la clé du cache de lecture. `None` en embarqué.
    cache_host: Option<String>,
    /// Le répertoire du journal, quand ce lancement a pu y ouvrir son fichier. Voir
    /// [`crate::journal`].
    journal: Option<camino::Utf8PathBuf>,
    /// Dernière écriture du cache. Sert à ne pas réécrire à chaque page.
    cache_saved: Option<Instant>,
    /// Vrai après une purge : **plus rien n'est écrit jusqu'au prochain lancement**.
    ///
    /// Sans ce drapeau, le bouton de purge était un aller-retour à vide : le fichier était
    /// effacé, puis réécrit quelques dizaines de millisecondes plus tard par la réponse
    /// suivante du démon. Un bouton qui n'efface que jusqu'à la prochaine page n'efface pas.
    cache_disabled: bool,

    /// Vrai dès que la première ligne a été dessinée : le jalon ne se pose qu'une fois.
    rows_announced: bool,

    /// L'état du banc de mesure, quand l'outillage en demande un.
    bench_state: BenchState,

    /// Les comptes, et lesquels peuvent envoyer.
    ///
    /// Demandés au démarrage. Vides tant que la réponse n'est pas là : le bouton « écrire »
    /// est alors désactivé, ce qui vaut mieux qu'ouvrir une fenêtre sans savoir sous quelle
    /// adresse elle enverrait.
    accounts: Vec<dto::Account>,
    /// Le service a répondu : une liste vide veut alors dire « aucun compte », et plus « pas encore lus ».
    accounts_known: bool,
    /// La file d'envoi, telle que le démon la voit.
    outbox: Vec<dto::Outgoing>,
    /// Les gestes en cours sur un envoi refusé.
    refused: crate::refused::Desk,
    /// Le brouillon en cours, quand la fenêtre de rédaction est ouverte.
    ///
    /// Fermer sa fenêtre, ou l'application, le range dans les brouillons du service. Il n'est
    /// écrit nulle part avant.
    compose: Option<Compose>,
    /// Ce qui l'entoure : ce qu'on a quitté, jeté, ou choisi de joindre.
    writing: writing::Writing,
    /// La page « Paramètres », quand elle prend la place du courrier.
    pages: pages::Pages,
    /// Un envoi est en vol. Le bouton est désactivé pendant ce temps.
    ///
    /// Sans lui, deux clics rapides mettent **deux** messages en file — et le destinataire en
    /// reçoit deux. C'est le seul doublon de tout le chemin que la file d'envoi ne peut pas
    /// empêcher : elle garantit qu'un message part une fois, pas que l'utilisateur n'en a
    /// demandé qu'un.
    ///
    /// Avec lui, les pièces en route et le numéro de chaque fenêtre : voir [`crate::drafting`].
    flight: crate::drafting::InFlight,
    /// Le message dont l'envoi est en vol, tel qu'il a été confié.
    sending: Option<Compose>,
    /// Le dernier mis en file, avec sa ligne : de quoi le rouvrir s'il est annulé.
    last_sent: Option<(i64, Compose)>,
    /// Les envois annulés pendant qu'un envoi est en vol, et la rédaction revenue si le service en a
    /// rendu le message.
    ///
    /// L'envoi a son propre fil : sa ligne se voit dans la file, donc s'annule, avant que sa réponse
    /// n'arrive. Celle-ci annoncerait alors un message en file, et effacerait la seule copie de l'autre.
    undone: Vec<(i64, Option<u64>)>,
    /// Les pièces qu'un message annulé n'a pas pu reprendre, par brouillon. Rouvert plus tard, il
    /// partirait sans elles et sans un mot.
    lacking: std::collections::HashMap<i64, Vec<String>>,
    /// Les envois annulés d'ici : un second « Annuler » du même ne trouve plus sa ligne, et ce n'est pas
    /// que le message est parti.
    called_off: Vec<i64>,
    /// Les brouillons que le service n'a pas pu prendre, à lui redonner à son retour.
    unsaved: Vec<Compose>,
    /// Le brouillon cliqué, le temps de le relire : voir [`Request::Drafts`].
    reopening: Option<dto::Draft>,
    /// Les propositions de complétion affichées, et pour quel champ.
    ///
    /// ## Pourquoi le champ fait partie de l'état
    ///
    /// Trois champs de destinataires — À, Copie, Copie cachée — et un seul jeu de propositions.
    /// Sans savoir lequel a la main, la liste s'afficherait sous les trois, et un clic
    /// insérerait dans le mauvais.
    suggestions: Vec<dto::Suggestion>,
    /// Le champ qui a demandé les propositions affichées.
    suggesting: Option<Field>,
    /// Le jeton de la dernière demande de complétion.
    ///
    /// Une réponse qui ne porte pas ce jeton est **jetée** : le fil est sériel, donc une
    /// réponse peut arriver après que l'utilisateur a tapé une lettre de plus, et l'afficher
    /// ferait clignoter la liste entre deux états. Même leçon que le curseur de `Reply::Page`.
    suggest_token: u64,
    /// Le texte pour lequel les propositions affichées ont été demandées.
    ///
    /// Sert à ne pas redemander à chaque image : `egui` redessine soixante fois par seconde, et
    /// une demande par image serait soixante appels par seconde pour un texte qui n'a pas bougé.
    suggest_for: String,

    /// Les signatures connues, par compte. `None` dit « ce compte n'en a pas », et l'absence
    /// de clé dit « on ne sait pas » : le service la joindra peut-être, et l'écran ne doit ni la
    /// dire absente ni proposer d'en écrire une par-dessus.
    signatures: std::collections::HashMap<i64, Option<mailhtml::rich::Document>>,
    /// Les comptes dont la signature est demandée : une fois, pas soixante par seconde.
    signatures_asked: std::collections::HashSet<i64>,
    /// Les brouillons connus, du plus récemment touché au plus ancien.
    ///
    /// Relus au démarrage et après chaque écriture : un brouillon enregistré par un autre
    /// client — la CLI, un modèle — doit apparaître sans qu'on clique.
    drafts: Vec<dto::Draft>,
    /// L'éditeur de signature, quand sa fenêtre est ouverte.
    editor: Option<crate::signature::Editor>,
    /// La fenêtre « source du message », quand elle est ouverte.
    source: Option<SourceView>,
    /// La page de paramètres, quand sa fenêtre est ouverte.
    settings: Option<crate::settings::Page>,
    /// L'écran des filtres, quand sa fenêtre est ouverte.
    filters: Option<crate::filters::Page>,

    /// Le nom court de chaque compte.
    names: crate::names::Names,
    /// La taille du texte et les couleurs.
    look: crate::look::Look,
    /// Où se trouve chaque ligne du dossier ouvert.
    spans: crate::spans::Spans,
    /// Ce qui se déduit des résultats affichés.
    found: list::Found,
    /// Une ligne à ramener dans la partie visible de la liste.
    reveal: Option<i64>,
    /// La liste vient de changer d'objet : elle repart du haut.
    to_top: bool,
    /// La recherche qu'on attend est neuve : sa réponse repartira du haut. D'ici là, c'est encore la
    /// liste d'avant qu'on regarde, et elle ne bouge pas.
    fresh_search: bool,
    /// L'ordre demandé avec la recherche en cours : par date, ou le plus pertinent d'abord. Celui de la
    /// liste affichée est dans `found`.
    newest: bool,
    /// Le service a ignoré la demande de tri : elle ne se propose plus, jusqu'à son retour.
    sort_unknown: bool,
    /// Le dernier message refermé : le clavier repart de là.
    left_at: Option<i64>,
    /// Le focus est sur une ligne : les flèches parcourent la liste, pas les boutons.
    row_focused: bool,
    /// La ligne choisie doit prendre le focus.
    follow_focus: bool,
    /// Quand [`Self::status`] a été dit.
    said_at: Option<Instant>,
    /// Depuis quand le service ne répond plus.
    offline_since: Option<i64>,
    /// Le dernier « Réessayer », à l'heure d'egui.
    retried: Option<f64>,
    /// Les comptes vus d'ici : lequel n'a plus de quoi s'ouvrir.
    details: Vec<crate::settings::AccountDetail>,
    details_asked: bool,

    /// Ce qui est déplié dans la colonne de gauche.
    folds: crate::side::Folds,
    recent: crate::recent::Recent,
    /// La colonne, refaite seulement quand les dossiers ou les plis changent.
    side: Vec<crate::side::Line>,
    /// Ce que [`Self::home`] comptait quand sa liste s'est trouvée complète.
    counted: u64,
    /// Toutes les boîtes de réception réunies, quand il y en a plusieurs. Voir [`HOME`].
    home: Option<dto::Folder>,
    /// Le service ne sait pas les réunir.
    home_unknown: bool,

    /// Le relevé des deux actions tentées hors ligne — banc du critère 9.
    probe: Probe,

    /// La capture demandée par l'outillage, s'il y en a une. Voir [`capture`].
    capture: Option<capture::Capture>,
    /// Vrai pour toute la durée d'une capture : [`Self::capture`] est vide pendant son propre pas,
    /// il ne peut donc pas le dire.
    capturing: bool,
}

/// La fenêtre « source du message ».
///
/// ## Elle garde ce qu'elle a demandé
///
/// `of` est ce qui a été demandé, et la réponse porte la même valeur : une fenêtre rouverte sur
/// une autre cible pendant l'appel jetterait la réponse en retard plutôt que d'afficher les
/// octets d'un message sous le titre d'un autre. C'est la leçon du curseur de `Reply::Page`,
/// et elle compte davantage ici : une vue dont le rôle est de vérifier ne peut pas se tromper
/// de sujet.
#[derive(Debug)]
struct SourceView {
    of: crate::worker::SourceOf,
    /// Comment la nommer, calculé à l'ouverture — le message peut être refermé entre-temps.
    title: String,
    /// La source, quand elle est arrivée.
    found: Option<dto::MessageSource>,
    /// Le refus du service, le cas échéant.
    error: Option<String>,
}

/// Ce que le banc de défilement accumule.
#[derive(Default)]
struct BenchState {
    phase: Phase,
    offset: f32,
    last: Option<Instant>,
    idle: Vec<(f64, f64)>,
    scrolling: Vec<(f64, f64)>,
    /// Changements du store reçus **pendant** la phase de défilement.
    ///
    /// Le contrôle du critère 4 : un zéro veut dire que rien n'écrivait, donc que le relevé
    /// ne dit rien de ce qu'il prétend dire.
    changed_while_scrolling: usize,
    /// Banc du critère 5 : les délais relevés, en millisecondes, et ce qu'on attend.
    opens: Vec<f64>,
    open_at: Option<Instant>,
    open_target: Option<i64>,
    open_index: usize,
    /// Les messages sans corps affichable. Comptés, jamais mélangés aux relevés : rien n'a été
    /// dessiné, donc il n'y a pas de délai d'affichage à mesurer.
    open_empty: usize,
    /// Le nombre de blocs dessinés, cumulé. C'est ce qui empêche un p95 flatteur de venir de
    /// trente messages vides.
    open_blocks: usize,
    /// Ce que le service a coûté, par ouverture. Voir `worker::Opened::served_ms` : ce chiffre
    /// ne dépend pas de la cadence du compositeur, contrairement à `opens`.
    open_served: Vec<f64>,
    /// Le nombre d'images écoulées entre la demande et le dessin.
    ///
    /// C'est ce qui rend le relevé interprétable au lieu de plausible : si le délai vaut deux
    /// images, il suit la cadence de l'écran et non notre travail, et le dire demande de les
    /// avoir comptées.
    open_frames: Vec<f64>,
    /// Les images écoulées depuis la demande en cours.
    open_waited: usize,
    /// Banc du critère 5 de la phase 3 : les images qui suivent le collage.
    after_paste: Vec<(f64, f64)>,
    /// Ce que la conversion du collage a coûté, en millisecondes.
    paste_ms: Option<f64>,
    /// La taille du HTML collé, pour que le chiffre ci-dessus soit interprétable.
    paste_bytes: usize,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Phase {
    #[default]
    Waiting,
    Idle,
    Scrolling,
    /// Banc du critère 9 : le service est encore là, on attend qu'il tombe.
    WaitingDown,
    /// Banc du critère 9 : les deux actions de sonde sont en vol.
    Probing,
    /// Banc du critère 5 : les ouvertures se succèdent.
    Opening,
    /// Banc du critère 5 de la phase 3 : un caractère par image dans l'éditeur.
    Typing,
    /// Le même banc : l'image du collage de 50 Ko.
    Pasting,
    /// Le même banc : les images qui suivent le collage.
    AfterPaste,
    Done,
}

/// Ce que le banc du critère 9 a constaté des deux actions tentées hors ligne.
///
/// Le critère demande qu'elles « échouent proprement avec un état visible ». Les trois issues
/// se distinguent, et une seule est la bonne :
///
/// - `echec_propre` — le transport a échoué, l'interface l'a dit, rien n'a gelé ;
/// - `refus` — le service a répondu et a dit non : il n'est donc pas tombé, le banc est
///   invalide ;
/// - `servi` — l'action a réussi : le service est toujours là, le banc est invalide.
#[derive(Default)]
struct Probe {
    open: Option<&'static str>,
    search: Option<&'static str>,
}

impl Probe {
    /// Classe un échec selon sa cause.
    const fn verdict(transport: bool) -> &'static str {
        if transport { "echec_propre" } else { "refus" }
    }

    /// Vrai quand les deux sondes ont répondu.
    const fn complete(&self) -> bool {
        self.open.is_some() && self.search.is_some()
    }
}

/// Ce dont l'application a besoin pour démarrer.
///
/// Une structure et non cinq arguments : le compilateur nomme alors ce qu'on oublie, et l'appel
/// se lit sans compter les positions.
pub struct Setup {
    pub worker: Worker,
    pub started: Instant,
    pub bench: Bench,
    /// L'hôte du démon, en mode distant. `None` en embarqué : pas de cache à tenir.
    pub cache_host: Option<String>,
    /// Ce que le cache de lecture avait gardé, s'il y en avait.
    pub seed: Option<crate::cache::Snapshot>,
    /// Le store de cette machine, en embarqué : ce que la colonne retient est propre à une boîte.
    pub store: Option<camino::Utf8PathBuf>,
    /// Le répertoire du journal de ce lancement — voir [`crate::journal`].
    pub journal: Option<camino::Utf8PathBuf>,
    /// La capture demandée — voir [`capture`].
    pub capture: Option<capture::Capture>,
}

impl Shell {
    /// Monte l'application autour d'un fil déjà démarré.
    pub fn new(setup: Setup) -> Self {
        let Setup {
            worker,
            started,
            bench,
            cache_host,
            seed,
            store,
            journal,
            capture,
        } = setup;

        // Le fuseau se lit pendant que la fenêtre se crée : les premières lignes en ont besoin.
        crate::clock::warm();

        // **Le premier écran vient du cache, avant tout réseau.** La réponse du démon écrasera
        // tout ça sans arbitrage ni fusion : le cache n'est jamais une source de vérité, il est
        // ce qu'on affiche en attendant celle-ci.
        let (folders, current, rows) = match seed {
            Some(seed) => (seed.folders, seed.folder, seed.rows),
            None => (Vec::new(), None, Vec::new()),
        };

        // Un fichier par boîte : les numéros de dossiers de l'une ne disent rien de l'autre.
        let of = cache_host
            .as_deref()
            .or_else(|| store.as_ref().map(|it| it.as_str()))
            .filter(|_| capture.is_none() && bench == Bench::None);
        let folds = crate::side::Folds::load(of.and_then(crate::cache::folds));
        let recent = crate::recent::Recent::load(of.and_then(crate::cache::recent));

        // Une par machine : la taille du texte ne dépend pas de la boîte.
        // Sans boîte — un test —, rien ne se lit ni ne s'écrit.
        let remembers = cache_host.is_some() || store.is_some();
        let look = crate::look::Look::load(
            (remembers && capture.is_none() && bench == Bench::None)
                .then(crate::cache::look)
                .flatten(),
        );
        let names = crate::names::Names::of(&folders, &[]);

        Self {
            side: crate::side::lines(&folders, &folds, &names),
            names,
            look,
            spans: crate::spans::Spans::default(),
            found: list::Found::default(),
            reveal: None,
            to_top: false,
            fresh_search: false,
            newest: false,
            sort_unknown: false,
            left_at: None,
            row_focused: false,
            follow_focus: false,
            said_at: None,
            offline_since: None,
            retried: None,
            details: Vec::new(),
            details_asked: false,
            counted: 0,
            folds,
            recent,
            home: home_of(&folders),
            home_unknown: false,
            worker,
            started,
            bench,
            cache_host,
            journal,
            cache_saved: None,
            cache_disabled: false,
            announced: false,
            hello: None,
            fatal: None,
            folders,
            current,
            rows,
            cursor: None,
            // Le cache ne garde pas de curseur : ses lignes sont un instantané, pas une
            // position dans une pagination. La première page du démon les remplace, et c'est
            // elle qui rétablit le curseur.
            exhausted: false,
            loading_page: false,
            refreshing_head: false,
            head_stale: false,
            bootstrapped: false,
            chosen: false,
            page_retry: None,
            page_refused: None,
            reader_scroll: 0.0,
            selected: None,
            message: None,
            body: Vec::new(),
            body_shown: BODY_STEP,
            opening: false,
            open_ask: 0,
            moving: moving::Moving::default(),
            picking: picking::Picking::default(),
            offer: None,
            behind: None,
            open_error: None,
            images_shown: false,
            narrow: false,
            menu_open: false,
            under: crate::spoken::Under::default(),
            reader_front: false,
            side_width: panes::SIDE_DEFAULT,
            list_width: None,
            thread: Vec::new(),
            page: crate::page::Page::default(),
            studio: crate::studio::Studio::new(),
            parts: crate::parts::Parts::default(),
            inline_of: None,
            has_layout: false,
            inline_missing: false,
            studio_warmed: false,
            following: None,
            closing: closing::Closing::default(),
            query: String::new(),
            results: None,
            semantic: None,
            semantic_retry: None,
            searching: None,
            searched: String::new(),
            search_broken: false,
            focus_search: false,
            sources: Vec::new(),
            jobs: Vec::new(),
            jobs_polled: None,
            jobs_waited: false,
            background: None,
            background_unsupported: false,
            view: View::Messages,
            status: None,
            cancellable: None,
            leaving: None,
            offline: None,
            rows_announced: false,
            bench_state: BenchState::default(),
            probe: Probe::default(),
            capturing: capture.is_some(),
            capture,
            accounts: Vec::new(),
            accounts_known: false,
            outbox: Vec::new(),
            refused: crate::refused::Desk::default(),
            compose: None,
            writing: writing::Writing::default(),
            pages: pages::Pages::default(),
            flight: crate::drafting::InFlight::default(),
            sending: None,
            last_sent: None,
            undone: Vec::new(),
            lacking: std::collections::HashMap::new(),
            called_off: Vec::new(),
            unsaved: Vec::new(),
            reopening: None,
            suggestions: Vec::new(),
            suggesting: None,
            suggest_token: 0,
            suggest_for: String::new(),
            signatures: std::collections::HashMap::new(),
            signatures_asked: std::collections::HashSet::new(),
            drafts: Vec::new(),
            editor: None,
            source: None,
            settings: None,
            filters: None,
        }
    }

    /// Pose la taille du texte et les couleurs choisies, avant la première image.
    pub fn dress(&self, ctx: &egui::Context) {
        self.look.apply(ctx);
    }

    /// Met une phrase dans la barre d'état, avec ce qu'elle veut dire.
    ///
    /// Une nouvelle phrase retire le bouton « Annuler l'envoi » de la précédente : il portait
    /// sur **celle-là**, et le laisser sous une autre phrase ferait annuler un envoi dont on ne
    /// parle plus.
    fn say(&mut self, tone: theme::Tone, text: impl Into<String>) {
        self.status = Some((tone, text.into()));
        self.said_at = Some(Instant::now());
        self.cancellable = None;
        self.leaving = None;
        self.offer = None;
    }

    /// Le dossier courant, s'il est connu.
    fn folder(&self) -> Option<&dto::Folder> {
        let id = self.current?;
        if id == HOME {
            return self.home.as_ref();
        }
        self.folders.iter().find(|it| it.id == id)
    }

    /// Le service ne sait pas réunir les boîtes : on ouvre la première, on le dit **une fois**, et on
    /// n'en parle plus.
    fn without_home(&mut self) {
        let news = !std::mem::replace(&mut self.home_unknown, true);
        self.home = None;
        if self.current == Some(HOME)
            && let Some(id) = self.first_folder()
        {
            self.open_folder(id);
        }
        if news {
            self.say(theme::Tone::Attention, NO_HOME);
        }
    }

    /// Ce qu'on ouvre quand rien n'est ouvert.
    fn first_folder(&self) -> Option<i64> {
        if self.home.is_some() {
            return Some(HOME);
        }
        self.folders
            .iter()
            .find(|it| it.kind == "inbox")
            .or_else(|| self.folders.first())
            .map(|it| it.id)
    }

    /// Retient la liste des dossiers, et ce qui s'en déduit.
    fn know_folders(&mut self, folders: Vec<dto::Folder>) {
        self.home = home_of(&folders).filter(|_| !self.home_unknown);
        self.folders = folders;
        self.lay_the_column();
    }

    /// Refait la colonne : les dossiers, les comptes ou les plis ont changé.
    fn lay_the_column(&mut self) {
        self.names = crate::names::Names::of(&self.folders, &self.accounts);
        self.side = crate::side::lines(&self.folders, &self.folds, &self.names);
    }

    /// Les lignes affichées : les résultats de recherche, ou le dossier.
    fn visible(&self) -> &[dto::Row] {
        self.results.as_deref().unwrap_or(&self.rows)
    }

    /// Le nombre de lignes que la liste doit prévoir.
    ///
    /// Le total du dossier, **connu sans avoir chargé une seule ligne** : `folders.list` rend
    /// déjà les compteurs, donc la barre de défilement est juste dès la première image.
    fn total(&self) -> usize {
        if let Some(results) = &self.results {
            return results.len();
        }
        // Un message arrivé dans deux boîtes y compte deux fois, et ne sort qu'une.
        if self.current == Some(HOME) && self.exhausted {
            return self.rows.len();
        }
        self.folder()
            .map_or(0, |it| usize::try_from(it.total).unwrap_or(usize::MAX))
    }

    /// Ouvre un dossier : vide la liste et demande la première page.
    fn open_folder(&mut self, id: i64) {
        self.view = View::Messages;
        self.current = Some(id);
        self.chosen = true;
        self.reader_front = false;
        self.results = None;
        self.searching = None;
        self.semantic_retry = None;
        self.refreshing_head = false;
        self.head_stale = false;
        // La page d'un autre dossier peut voyager encore : elle sera jetée, celle-ci se demande.
        self.loading_page = false;
        self.page_retry = None;
        self.page_refused = None;
        self.rows.clear();
        self.cursor = None;
        self.exhausted = false;
        self.close_message();
        self.left_at = None;
        self.to_top = true;
        self.request_page();
    }

    /// Relit le dossier courant **sans rien fermer**.
    ///
    /// La différence avec [`Self::open_folder`] est tout le sujet : ici, l'utilisateur n'a rien
    /// demandé. C'est le store qui a bougé sous lui — un import en cours, un autre client — et
    /// la seule chose à refaire est la liste. Le message ouvert, la sélection et le fil restent
    /// où ils sont, parce que rien de ce que l'utilisateur regarde n'a changé.
    fn reload_folder(&mut self, id: i64) {
        // **Un dossier différent : on repart de zéro.** Rien à conserver, les lignes
        // appartenaient à autre chose.
        if self.current != Some(id) {
            self.current = Some(id);
            self.rows.clear();
            self.cursor = None;
            self.exhausted = false;
            self.refreshing_head = false;
            self.request_page();
            return;
        }
        // Une première page voyage déjà, et elle a pu être lue avant ce changement : une seule autre
        // la suivra. Deux relectures en vol se fusionnaient mal, et doublaient les lignes.
        if self.refreshing_head || (self.loading_page && self.cursor.is_none()) {
            self.head_stale = true;
            return;
        }

        // Le **même** dossier, qui a bougé. Voir `merge_head` : la liste garde ce qu'elle a
        // chargé, et la première page est fusionnée par-dessus.
        self.refreshing_head = true;
        self.worker.ask(Request::Page {
            folder: id,
            after: None,
            limit: PAGE,
        });
    }

    /// Fusionne la première page par-dessus les lignes déjà chargées.
    ///
    /// ## Ce que la remise à zéro coûtait
    ///
    /// La version précédente vidait la liste et repaginait. C'est correct — les lignes
    /// reviennent — mais **la liste s'effondre sous l'utilisateur** : il était à la
    /// cinq-millième ligne, il se retrouve avec cent lignes et une position de défilement qui
    /// pointe au-delà de la fin.
    ///
    /// Ce n'est pas théorique. Le banc du critère 4 l'a rendu visible : pendant une
    /// synchronisation qui émet une soixantaine de changements en vingt secondes, la liste
    /// n'accumule **jamais** plus de quelques pages. Le relevé de défilement portait sur
    /// 200 lignes au lieu de 20 000, et c'est en cherchant pourquoi que le défaut est sorti.
    ///
    /// C'est le frère du bug corrigé le 2026-09-03 — `Changed` fermait le message ouvert. La
    /// relecture avait trouvé celui-là et pas celui-ci.
    ///
    /// ## Pourquoi une fusion en tête suffit
    ///
    /// La liste est triée par `(date DESC, id DESC)`. Un message qui arrive est plus récent
    /// que ceux qu'on a, donc il se place **en tête** : recharger la première page et la
    /// fusionner par-dessus attrape tout le nouveau courrier sans toucher au reste.
    ///
    /// ## Ce qui n'est plus là s'en va
    ///
    /// Un déplacement ou un filtre retire des messages tous les jours. Une ligne qui devrait être
    /// dans la page fraîche et n'y est pas est partie ; et une page sans suite **est** le dossier.
    /// Si rien de l'ancienne liste ne s'y retrouve, plus de courrier est arrivé qu'elle n'en
    /// montre : on repart d'elle, plutôt que de laisser un trou que rien ne signalerait.
    ///
    /// Ce que ça ne rattrape pas : un message parti, ou arrivé, plus bas que cette page. Il se
    /// corrige au prochain vrai rechargement.
    fn merge_head(&mut self, rows: Vec<dto::Row>, next: Option<String>) {
        self.spans.forget();
        let known: std::collections::HashSet<i64> = self.rows.iter().map(|it| it.id).collect();
        let arrived = rows.iter().filter(|it| !known.contains(&it.id)).count() as u64;
        let mut kept = std::mem::take(&mut self.rows);
        let bottom = rows.last().map(|it| (it.date, it.id));
        if next.is_none() || arrived == rows.len() as u64 {
            kept.clear();
        }
        let fresh: std::collections::HashSet<i64> = rows.iter().map(|it| it.id).collect();
        kept.retain(|it| !fresh.contains(&it.id) && Some((it.date, it.id)) < bottom);

        // **L'accueil complet ne compte que ses lignes** : du courrier ancien arrivé derrière lui —
        // un compte qu'on vient d'ajouter — manquerait sans que rien ne le dise. Quand il est venu
        // plus que la tête n'en montre, la liste se relit depuis le haut.
        let now = self.home.as_ref().map_or(0, |it| it.total);
        if self.current == Some(HOME)
            && self.exhausted
            && next.is_some()
            && now > self.counted + arrived
        {
            kept.clear();
        }
        self.counted = now;

        let had_rows = !kept.is_empty();
        self.rows = rows;
        self.rows.extend(kept);

        // Le curseur ne bouge que si la liste était vide : sinon il pointe déjà plus loin que
        // la page qu'on vient de fusionner, et le remplacer ferait repaginer depuis le haut.
        if !had_rows {
            self.cursor = next.clone();
            self.exhausted = next.is_none();
        }
        self.save_cache();
    }

    /// Retient ce que l'accueil comptait : voir [`Self::merge_head`].
    fn count_home(&mut self) {
        self.counted = self.home.as_ref().map_or(0, |it| it.total);
    }

    /// Demande la page suivante, si elle a un sens.
    fn request_page(&mut self) {
        let Some(folder) = self.current else {
            return;
        };
        if self.loading_page
            || self.exhausted
            || self.results.is_some()
            || self.page_refused.is_some()
        {
            return;
        }
        // Une page que le réseau a refusée le serait encore à l'image suivante.
        if self.page_retry.is_some_and(|at| Instant::now() < at) {
            return;
        }
        self.page_retry = None;
        self.loading_page = true;
        self.worker.ask(Request::Page {
            folder,
            after: self.cursor.clone(),
            limit: PAGE,
        });
    }

    /// Demande un message au service, sous un numéro neuf : les réponses aux demandes d'avant ne
    /// comptent plus.
    fn ask_open(&mut self, id: i64, remote_images: bool) {
        self.open_ask += 1;
        self.opening = true;
        self.worker.ask(Request::Open {
            id,
            remote_images,
            ask: self.open_ask,
        });
    }

    /// Cette réponse est-elle celle qu'on attend ? Un message refermé n'attend plus rien.
    fn awaits(&self, ask: u64) -> bool {
        self.opening && ask == self.open_ask
    }

    /// Ouvre un message.
    fn open_message(&mut self, id: i64, with_images: bool) {
        if !self.makes_room_for(id) {
            return;
        }
        self.moving.no_longer_quiet();
        self.show_message(id, with_images);
        self.mark_opened(id);
    }

    /// Ouvre un message que personne n'a demandé : le suivant de celui qu'on range. Il ne devient lu
    /// que si on le regarde. Voir [`moving`].
    fn open_quietly(&mut self, id: i64) {
        self.show_message(id, false);
        self.moving.opened_alone(id);
    }

    fn show_message(&mut self, id: i64, with_images: bool) {
        self.stop_picking();
        self.selected = Some(id);
        self.reader_front = true;
        self.open_error = None;
        self.images_shown = with_images;
        self.ask_open(id, with_images);
    }

    fn mark_opened(&mut self, id: i64) {
        // **Marquer lu, dans le dossier ouvert.** Les drapeaux appartiennent à la référence,
        // pas au message : le même contenu peut être non lu ailleurs, et c'est celui qu'on
        // regarde qui devient lu.
        //
        // Un résultat de recherche n'a pas de dossier, et alors rien n'est marqué : il est survolé,
        // pas forcément lu — et deviner le dossier parmi ceux qui contiennent le message serait
        // choisir à la place de l'utilisateur.
        //
        // Dans un dossier, l'appel est **inconditionnel** : `Store::mark_seen` est idempotent — un
        // message déjà lu ne produit aucune écriture —, et la ligne peut ne pas être chargée.
        // Une capture ne change pas la boîte : la suivante doit montrer la même liste.
        if !self.capturing && self.results.is_none() {
            self.mark_read(id);
        }
    }

    /// Lance la recherche saisie.
    fn run_search(&mut self) {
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
        self.ask_search(query);
    }

    /// Demande une recherche, sans rien changer à ce qu'on regarde.
    fn ask_search(&mut self, query: String) {
        self.searching = Some(query.clone());
        self.worker.ask(Request::Search {
            query,
            limit: RESULTS,
            newest: self.newest,
        });
    }

    /// Traite les réponses arrivées depuis la dernière image.
    fn absorb(&mut self) {
        // Relu **une fois**, quel que soit le nombre de changements annoncés : fenêtre réduite, ils
        // s'accumulent, et passeraient tous devant le prochain clic.
        let mut changed = false;
        for reply in self.worker.drain() {
            let reply = crate::plain::reply(reply);
            match reply {
                Reply::Bootstrap {
                    folders,
                    folder,
                    page,
                } => {
                    // Le premier écran arrive d'un bloc : dossiers, dossier ouvert, première
                    // page. Rien à enchaîner, donc rien à attendre une image de plus.
                    // Plusieurs boîtes, et le premier écran n'en montre qu'une : le service est trop
                    // ancien pour les réunir. Ne pas proposer ce qui échouerait.
                    let unknown = folder != HOME && crate::worker::inboxes(&folders) > 1;
                    if unknown && !self.home_unknown {
                        self.say(theme::Tone::Attention, NO_HOME);
                    }
                    self.home_unknown = unknown;
                    let empty = folders.is_empty();
                    self.know_folders(folders);
                    self.bootstrapped = true;
                    self.ask_attention();
                    // Un dossier choisi entre-temps, sur la liste du cache, est ce qu'on veut voir.
                    if self.chosen {
                        continue;
                    }
                    self.refreshing_head = false;
                    // Aucun dossier : `Reply::Folders` ouvrira le premier qui viendra.
                    self.current = (!empty).then_some(folder);
                    self.spans.forget();
                    self.rows = page.rows;
                    self.cursor = page.next.clone();
                    self.exhausted = page.next.is_none();
                    self.count_home();
                    // Le premier écran du démon est exactement ce qu'il faut garder pour le
                    // prochain démarrage.
                    self.save_cache();
                }
                Reply::Hello(hello) => {
                    // Le contrat est partagé en Rust, donc un champ renommé casse à la
                    // compilation. Le numéro reste vérifié : un binaire de coquille et un
                    // service de versions différentes peuvent se croiser sur le même store.
                    if hello.protocol == mailapi::PROTOCOL {
                        self.background.clone_from(&hello.semantic);
                        self.hello = Some(hello);
                        // Il répond : la panne est finie, même si l'abonnement ne l'a pas encore vu.
                        if self.offline.is_some() {
                            self.back_online();
                        }
                    } else {
                        tracing::error!(
                            application = mailapi::PROTOCOL,
                            service = hello.protocol,
                            "versions du protocole incompatibles"
                        );
                        self.fatal = Some(
                            "Cette application et le service mailcore n'ont pas la même version. \
                             Mettez les deux à jour."
                                .to_owned(),
                        );
                    }
                }
                Reply::Folders(folders) => {
                    self.know_folders(folders);
                    // Le premier écran n'a eu que les dossiers : la liste du cache se relit.
                    if !std::mem::replace(&mut self.bootstrapped, true)
                        && !self.chosen
                        && let Some(id) = self.current
                    {
                        self.reload_folder(id);
                    }
                    // À la première liste, ouvrir la boîte de réception : sans ça, la
                    // première image serait un panneau de dossiers et un vide.
                    if self.current.is_none()
                        && let Some(id) = self.first_folder()
                    {
                        self.open_folder(id);
                    }
                }
                Reply::Page {
                    folder,
                    after,
                    mut page,
                } => {
                    // Un geste en cours a déjà retiré ces lignes : la page a pu être lue avant lui.
                    page.rows
                        .retain(|it| !self.moving.hides(Some(folder), it.id));
                    // Une page de rafraîchissement de tête : `after` est vide et on l'avait
                    // demandée. Elle ne suit pas le curseur, donc elle se fusionne au lieu de
                    // s'ajouter.
                    if self.refreshing_head && after.is_none() && self.current == Some(folder) {
                        self.refreshing_head = false;
                        self.page_refused = None;
                        self.merge_head(page.rows, page.next);
                        self.reload_if_stale(folder);
                        continue;
                    }

                    self.loading_page = false;
                    // **Le dossier et le curseur doivent tous deux correspondre.** Une page
                    // d'un autre dossier est une réponse en retard, et une page du bon dossier
                    // mais d'un autre curseur l'est aussi — c'est ce second cas qui trouait la
                    // liste quand un import rechargeait le dossier en cours de pagination.
                    if self.current == Some(folder) && self.cursor == after {
                        self.page_refused = None;
                        // Une première page est le haut de la liste, jamais sa suite.
                        if after.is_none() {
                            self.spans.forget();
                            self.rows.clear();
                        }
                        self.rows.extend(page.rows);
                        self.cursor = page.next.clone();
                        self.exhausted = page.next.is_none();
                        self.count_home();
                        self.save_cache();
                        self.reload_if_stale(folder);
                    } else {
                        tracing::debug!(
                            dossier = folder,
                            "page en retard jetée : la liste a changé entre-temps"
                        );
                    }
                }
                Reply::Open { ask, .. } | Reply::OpenFailed { ask, .. } if !self.awaits(ask) => {
                    // On a demandé autre chose depuis, ou refermé : ni le message, ni son absence
                    // n'est plus la question. Une coupure, elle, reste une coupure.
                    if let Reply::OpenFailed {
                        message,
                        transport: true,
                        ..
                    } = reply
                    {
                        self.offline = Some(message);
                    }
                }
                Reply::OpenFailed {
                    message, transport, ..
                } => {
                    self.opening = false;
                    self.open_error = Some(message.clone());
                    if self.bench_state.phase == Phase::Probing {
                        self.probe.open = Some(Probe::verdict(transport));
                    }
                    if transport {
                        self.offline = Some(message);
                    } else {
                        self.say(theme::Tone::Failed, format!("Message : {message}"));
                    }
                }
                Reply::Open { found, .. } => {
                    self.opening = false;
                    if self.bench_state.phase == Phase::Probing {
                        self.probe.open = Some("servi");
                    }
                    match *found {
                        Some(opened) => {
                            if self.bench == Bench::Open {
                                self.bench_state.open_served.push(opened.served_ms);
                            }
                            self.reading_opened(&opened);
                            // Le corps arrive **déjà découpé** : l'analyse a eu lieu sur le fil
                            // d'API, hors du chemin du dessin. Voir `worker::Opened`.
                            self.body = opened.body;
                            // Un nouveau message repart du plafond : « afficher la suite »
                            // vaut pour le message qu'on lisait, pas pour le suivant.
                            self.body_shown = BODY_STEP;
                            // Le fil se demande seulement quand le message en a un : la passe
                            // de threading est dérivée et peut ne pas avoir tourné.
                            self.thread.clear();
                            if opened.message.thread.is_some() {
                                self.worker.ask(Request::Thread {
                                    id: opened.message.row.id,
                                });
                            }
                            self.message = Some(Box::new(opened.message));
                        }
                        None => {
                            self.message = None;
                            self.reading_closed();
                            self.body.clear();
                            self.thread.clear();
                            self.open_error =
                                Some("ce message n'existe plus dans le store".to_owned());
                        }
                    }
                }
                Reply::Thread { of, thread } => {
                    if self.message.as_ref().is_some_and(|it| it.row.id == of) {
                        self.thread = thread.rows;
                    }
                }
                Reply::AccountsDetail(found) => {
                    self.details.clone_from(&found);
                    if let Some(page) = &mut self.settings {
                        page.accounts = found;
                    }
                }
                Reply::KnownAccounts(known) => {
                    if let Some(page) = &mut self.settings {
                        page.known = known;
                    }
                }
                Reply::ConsentUrl(url) => {
                    if let Some(page) = &mut self.settings {
                        // Le formulaire cède la place à l'attente : garder les deux ferait
                        // croire qu'il reste quelque chose à remplir.
                        page.consenting = None;
                        page.consent_url = Some(url);
                    }
                }
                Reply::AccountWritten { from, said } => {
                    if let Some(page) = &mut self.settings {
                        page.message = Some(said);
                        page.failed = false;
                        page.written(from);
                    }
                    // L'écriture a changé les comptes : les relire tout de suite, ici et pour
                    // le reste de l'interface — la fenêtre de rédaction lit `can_send`.
                    self.worker.ask(Request::AccountsDetail);
                    self.worker.ask(Request::Accounts);
                }
                Reply::Source { of, found } => {
                    // Une réponse qui ne correspond plus à ce que la fenêtre demande est jetée,
                    // pas affichée : voir `SourceView`.
                    if let Some(view) = &mut self.source
                        && view.of == of
                    {
                        view.found = *found;
                        if view.found.is_none() {
                            view.error =
                                Some("introuvable, ou son contenu manque du magasin".to_owned());
                        }
                    }
                }
                Reply::Search {
                    query,
                    newest,
                    results,
                } => {
                    // On est passé à autre chose : un dossier, une autre recherche, ou un autre ordre.
                    if newest != self.newest || self.searching.take_if(|it| *it == query).is_none()
                    {
                        continue;
                    }
                    if self.bench_state.phase == Phase::Probing {
                        self.probe.search = Some("servi");
                    }
                    let mut results = *results;
                    results.rows.retain(|it| !self.moving.hides(None, it.id));
                    // Le sens démarrait : la même recherche est refaite dans une seconde, tant que
                    // la saisie n'a pas changé — trente fois au plus, le temps d'un chargement lent.
                    let starting = results
                        .semantic
                        .as_ref()
                        .is_some_and(|it| it.state == dto::SemanticState::Starting);
                    self.semantic_retry = match self.semantic_retry.take() {
                        _ if !starting => None,
                        Some((_, again, left)) if again == query => {
                            (left > 0).then(|| (Instant::now() + SEMANTIC_RETRY, again, left))
                        }
                        _ => Some((Instant::now() + SEMANTIC_RETRY, query.clone(), 30)),
                    };
                    self.to_top |= std::mem::take(&mut self.fresh_search);
                    self.searched = query;
                    self.semantic = results.semantic;
                    self.found.cut = results.truncated;
                    self.learn_the_order(newest, &results.rows);
                    if results.search_available {
                        self.show_results(results.rows);
                    } else {
                        // Rien n'a été cherché : la liste le dit, avec le geste.
                        self.show_results(Vec::new());
                    }
                    self.search_broken = !results.search_available;
                }
                Reply::Sources(sources) => self.sources = sources,
                Reply::Jobs(jobs) => {
                    self.jobs_waited = false;
                    self.jobs = jobs;
                    if let Some(page) = &mut self.filters
                        && page.follow(&self.jobs)
                        && let Some(account) = page.account
                    {
                        // Une application réelle a fini : les compteurs du filtre ont bougé.
                        self.worker.ask(Request::Filters { account });
                    }
                }
                Reply::SemanticStatus(said) => self.background = said.map(|said| *said),
                Reply::Accounts(accounts) => {
                    self.accounts = accounts;
                    self.accounts_known = true;
                    self.lay_the_column();
                    // L'écran des filtres ouvert avant que les comptes soient connus attend
                    // celui-ci pour savoir quoi montrer : sa lecture fait partie du clic qui l'a
                    // ouvert.
                    if let Some(page) = &mut self.filters
                        && page.account.is_none()
                        && let Some(first) = self.accounts.first()
                    {
                        page.account = Some(first.id);
                        self.worker.ask(Request::Filters { account: first.id });
                    }
                }
                Reply::Filters { account, found } => {
                    if let Some(page) = &mut self.filters {
                        page.listed(account, found);
                    }
                }
                Reply::FilterSaved(filter) => {
                    if let Some(page) = &mut self.filters {
                        page.saved(&filter);
                    }
                    self.worker.ask(Request::Filters {
                        account: filter.account,
                    });
                }
                Reply::Moves(answer) => self.absorb_moves(answer),
                Reply::Refused(answer) => self.absorb_refused(answer),
                Reply::FilterDeleted { account, deleted } => {
                    if let Some(page) = &mut self.filters {
                        page.busy = false;
                        page.failed = false;
                        page.message = Some(if deleted {
                            "Filtre supprimé.".to_owned()
                        } else {
                            "Ce filtre n'existait déjà plus.".to_owned()
                        });
                    }
                    self.worker.ask(Request::Filters { account });
                }
                Reply::FilterJob { id, dry_run, job } => {
                    if let Some(page) = &mut self.filters {
                        page.started(id, dry_run, &job);
                    }
                    // **La relève suit ce job même activité fermée** : `poll_jobs` ne relève que
                    // si un job de la liste est actif, et la liste ne le connaît pas encore.
                    self.jobs.insert(0, *job);
                    self.jobs_polled = None;
                    self.worker.ask(Request::Jobs);
                }
                Reply::Attached { window, attached } => {
                    self.flight.attached(window);
                    // **À la fenêtre qui l'a demandé, et à aucune autre.** Si elle est fermée, le
                    // fichier n'est joint à rien, et c'est dit : un brouillon rangé sans sa pièce
                    // ne doit pas passer pour complet. Reste un blob orphelin, que `mail doctor`
                    // compte.
                    let dropped = self.was_dropped(window);
                    match self.written_by(window) {
                        Some(draft) => {
                            // Déposée de nouveau après un échec : elle ne manque plus.
                            // Une relecture incomplète, elle, n'est pas une pièce : aucun nom de
                            // fichier ne la règle, même s'il se lit dans la phrase.
                            draft.missing.retain(|it| {
                                it == dto::PARTLY_READ || !it.contains(&attached.filename)
                            });
                            draft.attachments.push(*attached);
                        }
                        None if dropped => {}
                        None => self.say(
                            theme::Tone::Attention,
                            format!(
                                "« {} » est arrivé après la fermeture de son message : il n'y est \
                                 pas joint.",
                                attached.filename
                            ),
                        ),
                    }
                    self.save_what_waited();
                }
                Reply::AttachFailed {
                    window,
                    message,
                    transport,
                } => {
                    self.flight.attached(window);
                    if transport {
                        self.offline = Some(message.clone());
                    }
                    // Dans la fenêtre du message, qui est celle qu'on regarde ; et ici, même si le
                    // service est injoignable : le bandeau disparaît à son retour, la pièce manque
                    // toujours.
                    if let Some(open) = self.written_by(window) {
                        open.missing.push(message.clone());
                    }
                    self.save_what_waited();
                    if self.was_dropped(window) {
                        continue;
                    }
                    let said = format!("Pièce non jointe — {message}");
                    // Le message se range sans elle : l'application ne se ferme pas toute seule.
                    self.closing.failed(said.clone());
                    self.say(theme::Tone::Failed, said);
                }
                // Une écriture est passée. Le `Changed` de l'abonnement suivra et rechargera
                // ce qu'il faut ; il n'y a rien à faire ici.
                Reply::Acknowledged => {}
                Reply::Complete { token, found } => {
                    // Une réponse en retard est jetée : voir `suggest_token`.
                    if token == self.suggest_token {
                        self.suggestions = found;
                    }
                }
                Reply::Outbox(outbox) => {
                    self.outbox = outbox;
                    self.follow_leaving();
                }
                Reply::Drafts { opening, found } => {
                    self.drafts = found;
                    self.hide_tossed();
                    if let Some(wanted) = self
                        .reopening
                        .take_if(|it| opening.is_some() && it.id == opening)
                    {
                        let fresh = self.drafts.iter().find(|it| it.id == wanted.id).cloned();
                        match fresh {
                            Some(draft) if self.flight.is_leaving(draft.id) => {
                                self.say_leaving();
                            }
                            Some(draft) if !self.flight.is_being_deleted(draft.id) => {
                                self.replace_compose(draft);
                            }
                            _ => self.say(
                                theme::Tone::Attention,
                                "Ce brouillon n'existe plus : il a été envoyé ou jeté ailleurs.",
                            ),
                        }
                    }
                }
                Reply::DraftDeleted { id } => {
                    self.flight.deleted(id);
                }
                Reply::DraftKept {
                    id,
                    message,
                    transport,
                } => {
                    if transport {
                        self.offline = Some(message.clone());
                    }
                    // Pas de seconde demande d'ici : la première a pu aboutir sans le dire, et ce
                    // numéro serait alors celui d'un autre brouillon.
                    let said = if self.flight.deleted(id) {
                        format!(
                            "Ne le renvoyez pas : ce message va partir. Son brouillon est resté, \
                             supprimez-le ({}).",
                            message.trim_end_matches('.')
                        )
                    } else {
                        format!("Brouillon non supprimé — {message}")
                    };
                    self.closing.failed(said.clone());
                    // Sans passer par `say` : le bouton « Annuler » de l'envoi reste.
                    self.status = Some((theme::Tone::Failed, said));
                }
                Reply::Saved { window, id } => {
                    let id = self.flight.saved(window, id);
                    self.flight.keep(window, id);
                    self.closing.stored(window);
                    if self.flight.was_sent(window) {
                        // Rangé pendant que l'envoi voyageait, et l'envoi est passé : le laisser
                        // ferait réapparaître dans les brouillons un message qui est parti.
                        if let Some(id) = id {
                            self.delete_draft(id, true);
                        }
                    } else {
                        self.draft_stored(window, id);
                    }
                    self.worker.ask(Request::Drafts { opening: None });
                }
                Reply::SaveFailed {
                    draft,
                    message,
                    transport,
                } => {
                    self.flight.saved(draft.window, None);
                    if transport {
                        self.offline = Some(message.clone());
                    }
                    if self.flight.was_sent(draft.window) {
                        // Le message est en file : il n'y a plus rien à sauver, et le rouvrir le
                        // ferait envoyer deux fois.
                        continue;
                    }
                    self.closing.not_stored(&draft, &message);
                    if (self.compose.as_ref()).is_some_and(|it| it.window == draft.window) {
                        // Il est encore à l'écran : c'est lui, le message, pas cette copie.
                        self.say(
                            theme::Tone::Failed,
                            format!("Brouillon non enregistré — {message}"),
                        );
                    } else if transport {
                        self.unsaved.push(*draft);
                        self.say(
                            theme::Tone::Failed,
                            "Brouillon gardé ici en attendant le service : ne fermez pas mailcore.",
                        );
                    } else {
                        // Un refus ne se répare pas en réessayant : la fenêtre revient, si la place
                        // est libre.
                        if self.compose.is_none() {
                            self.put_on_screen(*draft);
                        } else {
                            self.unsaved.push(*draft);
                        }
                        self.say(
                            theme::Tone::Failed,
                            format!("Brouillon non enregistré — {message}"),
                        );
                    }
                }
                Reply::Signature { account, found } => {
                    // La réponse d'un enregistrement passe par ici aussi : l'éditeur se ferme
                    // sur ce qui a été **rangé**, pas sur ce qui a été envoyé. Un document vide
                    // revient donc à « pas de signature » sans que cette fenêtre connaisse la
                    // règle.
                    self.signatures.insert(account, found);
                    if let Some(editor) = self.editor.as_ref()
                        && editor.account == account
                        && editor.saving
                    {
                        self.editor = None;
                        self.say(theme::Tone::Done, "Signature enregistrée.");
                    }
                }
                Reply::Queued(queued) => {
                    // Le message est en file, pas parti. Le dire ainsi : « envoyé » serait
                    // faux tant que le facteur n'a pas eu la réponse du serveur, et c'est
                    // exactement la confusion que le critère 2 cherche à éviter chez
                    // l'utilisateur autant que dans le code.
                    let sent = self.flight.sent();
                    let window = sent.map(|(window, _)| window);
                    // Seule la fenêtre **de ce message** se ferme : on a pu en ouvrir une autre
                    // pendant qu'il voyageait.
                    let closed = self.compose.take_if(|it| Some(it.window) == window);
                    // Ni la copie que le service n'avait pas prise pendant ce temps.
                    self.unsaved.retain(|it| Some(it.window) != window);
                    // Le brouillon de ce message n'a plus de raison d'être : il est en file, et
                    // le laisser ferait réapparaître dans les brouillons un message qui est
                    // parti. Supprimé **après** la mise en file et jamais avant : si l'envoi
                    // avait été refusé, c'est le brouillon qui aurait sauvé la frappe.
                    let draft = closed
                        .and_then(|it| it.draft)
                        .or(sent.and_then(|(_, draft)| draft));
                    // Avec lui, ceux qu'une fermeture a rangés pendant qu'il voyageait.
                    let mut useless = self.flight.take_kept();
                    useless.extend(draft);
                    useless.sort_unstable();
                    useless.dedup();
                    let undone = std::mem::take(&mut self.undone);
                    let undone = undone.iter().find(|(id, _)| *id == queued.id);
                    for id in useless {
                        // Annulé, il n'est plus en file : un brouillon resté ne dira pas qu'il l'est.
                        self.delete_draft(id, undone.is_none());
                    }
                    if let Some(&(_, back)) = undone {
                        // Annulé avant cette réponse : rien ne partira, donc rien à annoncer.
                        match (self.sending.take(), back) {
                            // Revenue sans qu'on sache encore que c'était ce message : sa place aussi.
                            (Some(sent), Some(back)) => {
                                if let Some(back) = self.written_by(back) {
                                    back.under = sent.under;
                                }
                            }
                            (Some(sent), None) => {
                                self.bring_back(sent, false, CALLED_OFF);
                            }
                            (None, _) => {}
                        }
                        self.worker.ask(Request::Outbox);
                        self.worker.ask(Request::Drafts { opening: None });
                        continue;
                    }
                    let first = queued.recipients.first().map_or("", String::as_str);
                    let said = match queued.recipients.len().saturating_sub(1) {
                        0 => format!("Envoi à {first}."),
                        more => {
                            format!("Envoi à {first} et {}.", plural(more, "autre", "autres"))
                        }
                    };
                    self.is_leaving(queued.id, queued.hold, said);
                    self.last_sent = self.sending.take().map(|it| (queued.id, it));
                    self.worker.ask(Request::Outbox);
                    self.worker.ask(Request::Drafts { opening: None });
                }
                Reply::Cancelled {
                    id,
                    cancelled,
                    draft,
                    missing,
                } => {
                    if let Some(draft) = draft.as_ref().and_then(|it| it.id)
                        && !missing.is_empty()
                    {
                        self.lacking.insert(draft, missing);
                    }
                    self.cancelled(id, cancelled, draft.map(|it| *it));
                }
                Reply::CancelGone { id } => self.already_gone(id),
                Reply::Started => {
                    // La tâche est en file. Forcer la relève tout de suite plutôt que d'attendre
                    // l'intervalle : c'est le moment où l'utilisateur regarde le panneau.
                    self.jobs_polled = None;
                    self.worker.ask(Request::Jobs);
                }
                Reply::Changed => {
                    changed = true;
                    // **Compté pendant le défilement, et c'est un contrôle du banc.** Le
                    // critère 4 de `docs/PHASE-2.md` mesure le travail par image *pendant*
                    // qu'une synchronisation écrit. Sans ce compteur, un relevé pris après la
                    // fin de la moisson serait indiscernable d'un vrai — et il mesurerait le
                    // critère 2 sous un autre nom.
                    if self.bench_state.phase == Phase::Scrolling {
                        self.bench_state.changed_while_scrolling += 1;
                    }
                }
                Reply::HomeUnknown => self.without_home(),
                Reply::Unsure { what } => self.unsure(what, crate::filing::UNREAD),
                Reply::HomeKnown => {
                    // L'accueil se propose à nouveau, sans rien changer à ce qu'on regarde.
                    self.home_unknown = false;
                    let folders = std::mem::take(&mut self.folders);
                    self.know_folders(folders);
                }
                Reply::Online => {
                    // Mis à jour entre-temps, il n'est plus celui qui s'était présenté.
                    if self.hello.is_some() {
                        self.worker.ask(Request::Hello);
                    }
                    self.back_online();
                }
                Reply::Failed {
                    what,
                    message,
                    transport,
                } => {
                    // **Critère 9.** Une panne de transport met l'interface en mode dégradé
                    // visible et n'efface rien de ce qu'elle a ; un refus du service est une
                    // erreur de la demande, affichée comme telle.
                    if transport {
                        self.offline = Some(message.clone());
                    }
                    if what == "recherche" && self.bench_state.phase == Phase::Probing {
                        self.probe.search = Some(Probe::verdict(transport));
                    }
                    if what == "page" {
                        let awaited = std::mem::take(&mut self.loading_page);
                        self.refreshing_head = false;
                        self.head_stale = false;
                        if transport {
                            // Le service revenu la redemande ; ce délai couvre une coupure que
                            // personne d'autre n'aurait vue finir.
                            self.page_retry = Some(Instant::now() + PAGE_RETRY);
                        } else if awaited {
                            // La redemander à chaque image serait une boucle : la liste le dit, à
                            // la place des lignes qui manquent, et porte le geste.
                            self.page_refused = Some(message);
                            continue;
                        }
                    }
                    if what == "recherche" {
                        self.searching = None;
                        self.fresh_search = false;
                        self.newest = self.found.newest;
                        // Refusée, elle le serait encore.
                        self.semantic_retry = None;
                    }
                    if what == "tâches" {
                        self.jobs_waited = false;
                    }
                    // Un démon plus ancien ne connaît pas `semantic.status` : on cesse de le
                    // demander, et ce n'est pas une erreur à montrer — la phrase de `hello`
                    // reste, figée au démarrage.
                    if what == "sens" && !transport {
                        self.background_unsupported = true;
                        continue;
                    }
                    if (what == "compte" || what == "comptes" || what == crate::worker::CONSENT)
                        && let Some(page) = &mut self.settings
                    {
                        // Dans la page, et en couleur d'alerte : un refus affiché seulement
                        // dans la barre d'état passe inaperçu quand on regarde un formulaire.
                        page.message = Some(message.clone());
                        page.failed = true;
                        // L'attente du navigateur s'arrête aussi : un consentement refusé ou
                        // expiré laisserait sinon un écran « en cours » pour toujours, et
                        // aucun bouton pour recommencer. Le refus d'un autre geste, lui, n'y
                        // touche pas : l'adresse est peut-être le seul moyen de finir.
                        if what == crate::worker::CONSENT {
                            page.consent_url = None;
                        }
                    }
                    if what == "filtres"
                        && let Some(page) = &mut self.filters
                    {
                        // Dans la fenêtre : un refus de « Enregistrer » montré dans la barre
                        // d'état de la fenêtre principale passerait inaperçu.
                        page.refused(message.clone());
                    }
                    if what == "source"
                        && let Some(view) = &mut self.source
                    {
                        // Le refus est affiché **dans la fenêtre**, et pas seulement dans la
                        // barre d'état : une fenêtre qui reste vide sans rien dire ferait
                        // croire à un message sans en-têtes.
                        view.error = Some(message.clone());
                    }
                    if what == "enregistrement de la signature" {
                        // Le texte est toujours dans sa fenêtre : le bouton doit resservir.
                        if let Some(editor) = &mut self.editor {
                            editor.saving = false;
                        }
                        self.closing.failed(format!(
                            "La signature n'a pas pu être enregistrée — {message}"
                        ));
                        self.say(
                            theme::Tone::Failed,
                            format!("Signature non enregistrée — {message}"),
                        );
                    }
                    if what == "brouillons"
                        && let Some(wanted) = self.reopening.take()
                    {
                        // Service injoignable : mieux vaut la copie qu'on a que rien, et celle qu'on
                        // garde ici est la plus récente.
                        let id = wanted.id;
                        match self.unsaved.iter().position(|it| it.draft == id) {
                            _ if self.flight.is_leaving(id) => self.say_leaving(),
                            Some(at) => self.reopen_unsaved(at),
                            None => self.replace_compose(wanted),
                        }
                    }
                    if what == "annulation" {
                        if transport {
                            // Le bandeau dirait « service injoignable », et pas que le message
                            // part peut-être quand même.
                            self.unsure(what, "Le service s'est coupé");
                        } else {
                            self.flight.cancelled();
                            self.closing.failed(format!(
                                "L'envoi n'a pas pu être annulé — {message}. Le message part \
                                 peut-être quand même."
                            ));
                        }
                    }
                    if what == "envoi" {
                        // **Une coupure n'est pas un refus** : le service a pu mettre le message en
                        // file et ne pas pouvoir le dire.
                        if transport {
                            self.unsure(what, "Le service s'est coupé");
                        } else {
                            self.closing.not_sent(&message);
                            self.not_queued();
                        }
                    }
                    // **Une panne de transport n'entre pas dans la barre d'état** : le bandeau
                    // « Service injoignable » la dit déjà, et il disparaît au retour du service.
                    // La barre, elle, gardait « abonnement : … » en rouge après la reprise —
                    // un échec affiché pour une situation déjà réparée.
                    // Et ce que la page « Paramètres » vient d'écrire en rouge ne se répète pas
                    // quarante lignes plus bas.
                    let told = if what == "filtres" {
                        self.filters.is_some() && self.pages.shows(pages::Tab::Filters)
                    } else {
                        (what == "compte" || what == "comptes" || what == crate::worker::CONSENT)
                            && self.settings.is_some()
                            && self.pages.shows(pages::Tab::Accounts)
                    };
                    if !transport && !told {
                        self.say(
                            theme::Tone::Failed,
                            format!("{} : {message}", capitalized(what)),
                        );
                    }
                }
            }
        }
        if changed {
            self.store_changed();
        }
    }

    /// L'envoi en vol n'a pas mis le message en file, ou on n'en sait rien.
    ///
    /// **Le brouillon n'est pas fermé.** Un refus veut dire que le message n'est pas en file — une
    /// adresse mal écrite, un compte sans serveur d'envoi — et jeter ce que l'utilisateur vient
    /// d'écrire serait le punir d'une faute de frappe.
    fn not_queued(&mut self) {
        self.sending = None;
        self.undone.clear();
        self.flight.refused();
    }

    /// Un envoi, ou son annulation, dont on ne sait pas s'il est fait. « Renvoyez » ferait un doublon
    /// chez le destinataire ; la file, elle, sait. **Rien n'est redemandé d'office.**
    fn unsure(&mut self, what: &str, cause: &str) {
        let said = if what == "annulation" {
            self.flight.cancelled();
            // Annulé, il est peut-être revenu là.
            self.worker.ask(Request::Drafts { opening: None });
            let said = format!(
                "{cause} pendant l'annulation : le message part peut-être quand même. Regardez \
                 « Boîte d'envoi »."
            );
            self.closing.failed(said.clone());
            said
        } else {
            self.closing.maybe_sent(cause);
            self.not_queued();
            format!(
                "Regardez « Boîte d'envoi » avant de le renvoyer : ce message est peut-être déjà \
                 en train de partir ({cause} pendant « Envoyer »)."
            )
        };
        self.say(theme::Tone::Failed, said);
        self.worker.ask(Request::Outbox);
    }

    /// Jusqu'à quand la file se vide : le facteur est chez le démon, ou **dans cette application**.
    fn sent_while(&self) -> departure::SentWhile {
        if self.worker.is_remote() {
            departure::SentWhile::Always
        } else {
            departure::SentWhile::Open
        }
    }

    /// Une annulation d'envoi est tranchée : **le message revient à l'écran**, prêt à être corrigé.
    ///
    /// Le service l'a déjà remis dans les brouillons, dans la même écriture que l'annulation. Un
    /// démon d'avant ne le fait pas : ce qu'on vient d'envoyer est encore ici, et on le range.
    fn cancelled(&mut self, id: i64, cancelled: bool, draft: Option<dto::Draft>) {
        self.flight.cancelled();
        self.worker.ask(Request::Outbox);
        let kept = self.last_sent.take_if(|(sent, _)| *sent == id);
        if !cancelled && self.called_off.contains(&id) {
            // Ce qu'a dit la première réponse reste vrai.
            return;
        }
        if !cancelled {
            // Un « trop tard » est un cas normal de la fenêtre de rétractation : le facteur avait
            // déjà la ligne. Pas un échec de l'interface, d'où l'ambre.
            self.say_even_closing(
                "Trop tard pour annuler. « Boîte d'envoi » dit où en est le message.",
            );
            return;
        }
        self.called_off.push(id);
        let known = draft.is_some();
        let under = kept.as_ref().and_then(|(_, it)| it.under);
        let early = kept.is_none() && self.flight.is_sending();
        let back = draft
            .map(|it| self.reopened(it))
            .or_else(|| kept.map(|(_, it)| it));
        let Some(mut back) = back else {
            if early {
                self.undone.push((id, None));
            }
            self.say_even_closing(
                "Envoi annulé. Le texte du message n'a pas pu être récupéré : il n'est pas dans les \
                 brouillons.",
            );
            return;
        };
        // Une réponse revient sous son message.
        back.under = under;
        let window = self.bring_back(back, known, CALLED_OFF);
        if early {
            self.undone.push((id, Some(window)));
        }
    }

    /// Un envoi refusé a été rouvert ou jeté. **Le message n'est jamais perdu en silence** : ce qui n'a
    /// pas marché dit où il est.
    fn absorb_refused(&mut self, answer: crate::refused::Answer) {
        use crate::refused::Answer;
        self.refused.asked = false;
        self.worker.ask(Request::Outbox);
        let (tone, said) = match answer {
            Answer::Reopened { id, draft } => {
                let kept = self.last_sent.take_if(|(sent, _)| *sent == id);
                let Some(draft) = draft else {
                    self.worker.ask(Request::Drafts { opening: None });
                    self.say(theme::Tone::Done, "Le message est dans les brouillons.");
                    return;
                };
                let mut back = self.reopened(*draft);
                back.under = kept.and_then(|(_, it)| it.under);
                self.bring_back(back, true, "Le message est");
                return;
            }
            Answer::Discarded => (theme::Tone::Done, "Message jeté.".to_owned()),
            Answer::Unchanged(why) => (theme::Tone::Attention, why.to_owned()),
            Answer::Failed { message, transport } => {
                if transport {
                    self.offline = Some(message.clone());
                }
                // Peut-être fait quand même : les brouillons aussi se relisent.
                self.worker.ask(Request::Drafts { opening: None });
                (theme::Tone::Failed, message)
            }
        };
        self.say(tone, said);
    }

    /// La ligne à annuler n'est plus dans la file. Pas « trop tard » : rien ne dit qu'elle est partie.
    fn already_gone(&mut self, id: i64) {
        self.flight.cancelled();
        self.worker.ask(Request::Outbox);
        self.worker.ask(Request::Drafts { opening: None });
        if self.called_off.contains(&id) {
            // Annulé d'ici : la première réponse l'a dit.
            return;
        }
        self.say_even_closing(
            "Regardez dans les brouillons : ce message n'attend plus de partir. Il a déjà été annulé \
             ou retiré, peut-être depuis un autre ordinateur.",
        );
    }

    /// Une annulation qui n'a pas donné ce qu'on attendait. Fermer aussitôt après « Annuler l'envoi »
    /// attend cette réponse : sans la retenir, la fenêtre partirait avec la phrase.
    fn say_even_closing(&mut self, said: &str) {
        self.closing.failed(said.to_owned());
        self.say(theme::Tone::Attention, said);
    }

    /// Rouvre un message annulé ou refusé, ou le laisse dans les brouillons si une rédaction est
    /// ouverte. `known` : le service l'a déjà rangé, sous le numéro que `back` porte. `is` commence la
    /// phrase qui le dit. Rend sa fenêtre.
    fn bring_back(&mut self, mut back: Compose, known: bool, is: &str) -> u64 {
        self.worker.ask(Request::Drafts { opening: None });
        // Une fenêtre neuve : l'ancienne compte comme envoyée, et ses enregistrements s'effacent.
        let window = self.flight.open();
        back.window = window;
        if !known {
            back.draft = None;
        }
        let without = match &back.missing[..] {
            [] => None,
            some if some.iter().any(|it| it == dto::PARTLY_READ) => {
                Some("mais n'a pas pu être relu en entier".to_owned())
            }
            [name] => Some(format!("sans sa pièce {}", elide(name, 60))),
            many => Some(format!("sans {} de ses pièces", many.len())),
        };
        let place = if self.compose.is_none() {
            self.put_on_screen(back);
            "rouvert"
        } else {
            if !known {
                self.save_draft(back);
            }
            "dans les brouillons"
        };
        let said = format!("{is} {place}");
        match without {
            Some(without) => self.say_even_closing(&format!("{said}, {without}.")),
            None => self.say(theme::Tone::Done, format!("{said}.")),
        }
        window
    }

    /// La fenêtre de rédaction d'un brouillon rangé.
    fn reopened(&mut self, draft: dto::Draft) -> Compose {
        let lacking = draft.id.and_then(|it| self.lacking.get(&it));
        Compose {
            account: draft.account,
            to: draft.to,
            cc: draft.cc,
            bcc: draft.bcc,
            subject: draft.subject,
            text: draft.body,
            in_reply_to: draft.in_reply_to,
            references: draft.references,
            sign: draft.sign,
            attachments: draft.attachments,
            draft: draft.id,
            window: self.flight.open(),
            notice: None,
            missing: lacking.cloned().unwrap_or_default(),
            under: None,
        }
    }

    /// Le store a bougé — un import, une indexation, un autre client : les compteurs et la liste
    /// courante sont à relire.
    ///
    /// **Sans toucher au message ouvert.** Un import émet un changement à chaque lot de 5 000
    /// messages : `open_folder` remettait alors le volet de lecture à « aucun message sélectionné »,
    /// une quinzaine de fois pendant un import du corpus réel. Ce qu'on lit ne dépend pas de ce qui
    /// s'écrit.
    fn store_changed(&mut self) {
        self.worker.ask(Request::Folders);
        // **La file aussi.** Sans ça, le badge « File (1) » restait affiché après qu'un message était
        // parti : le facteur travaille en fond, l'écriture bouge la révision du store, et
        // l'abonnement le dit déjà — il suffisait de l'écouter.
        self.worker.ask(Request::Outbox);
        // Et les brouillons : un autre client — la CLI, un modèle — peut en avoir écrit un, et le
        // compteur doit le dire sans qu'on clique.
        self.worker.ask(Request::Drafts { opening: None });
        // Un rangement avance, ou se fait refuser : c'est aussi ce qui permet de l'annuler.
        self.ask_attention();
        self.ask_undo();
        // Et le sens : une moisson apporte du courrier à vectoriser, et la passe de fond pose ses
        // drapeaux dans le store. C'est ce qui fait voir un rattrapage qui commence ; la relève des
        // tâches le suit ensuite jusqu'au bout.
        if !self.background_unsupported {
            self.worker.ask(Request::SemanticStatus);
        }
        // Et la présentation, tant que l'index s'ouvrait quand elle a été donnée : la fin de
        // l'ouverture est un changement, et c'est elle qui dit si l'index répond.
        if self
            .hello
            .as_ref()
            .is_some_and(|it| it.search_opening || it.search_upgrading)
        {
            self.worker.ask(Request::Hello);
        }
        if let Some(id) = self.current {
            self.reload_folder(id);
        }
    }

    /// Le store a bougé pendant que cette première page voyageait : la relire, une fois.
    fn reload_if_stale(&mut self, folder: i64) {
        if std::mem::take(&mut self.head_stale) {
            self.reload_folder(folder);
        }
    }

    /// Redemande ce que le lancement n'a pas reçu : l'application démarrée avant son service.
    ///
    /// Sans les comptes, « Écrire » reste éteint ; sans la présentation, deux versions incompatibles
    /// du protocole se parlent sans que rien ne l'arrête.
    fn ask_what_never_came(&mut self) {
        if !self.bootstrapped {
            self.worker.ask(Request::Bootstrap { limit: PAGE });
        }
        if self.hello.is_none() {
            self.worker.ask(Request::Hello);
        }
        if self.accounts.is_empty() {
            self.worker.ask(Request::Accounts);
        }
        self.worker.ask(Request::Drafts { opening: None });
    }

    /// Le service est revenu.
    fn back_online(&mut self) {
        self.offline = None;
        self.page_retry = None;
        self.page_refused = None;
        self.ask_what_never_came();
        // Ce que la panne a empêché de ranger, et ce qu'elle a empêché de savoir.
        self.save_the_unsaved();
        self.signatures_asked.clear();
        self.worker.ask(Request::Outbox);
        // Un geste coupé en route : seul le service sait s'il est écrit.
        let stale = std::mem::take(&mut self.moving.stale);
        if self.moving.may_know_again() || stale {
            self.ask_attention();
        }
        if stale {
            self.reread();
        }
        self.ask_what_it_did_not_know();
    }

    /// Le service qui revient est peut-être plus récent que celui qui est parti : ce qu'il ne savait
    /// pas faire se redemande, une fois et sans rien dire. S'il ne sait toujours pas, sa réponse remet
    /// chaque chose où elle était.
    fn ask_what_it_did_not_know(&mut self) {
        self.parts.server_is_back();
        self.sort_unknown = false;
        if std::mem::take(&mut self.background_unsupported) {
            self.worker.ask(Request::SemanticStatus);
        }
        // Pas supposé : proposé puis refusé au clic, l'accueil fermerait ce qu'on lit.
        if self.home_unknown {
            self.worker.ask(Request::JoinedInbox);
        }
    }

    /// Écrit le cache de lecture, si le mode le demande et si l'écriture précédente est loin.
    ///
    /// **Bornée dans le temps**, pas à chaque page : charger un dossier de 20 000 messages
    /// déclencherait 205 écritures d'un fichier de cent kilo-octets pour un seul résultat utile.
    fn save_cache(&mut self) {
        /// Intervalle minimal entre deux écritures.
        const EVERY: std::time::Duration = std::time::Duration::from_secs(5);

        let Some(host) = self.cache_host.clone() else {
            return;
        };
        // Une purge vaut pour toute la session : voir `cache_disabled`.
        if self.cache_disabled {
            return;
        }
        if self.cache_saved.is_some_and(|last| last.elapsed() < EVERY) {
            return;
        }

        let revision = self
            .hello
            .as_ref()
            .map(|it| it.revision.clone())
            .unwrap_or_default();
        let snapshot =
            crate::cache::Snapshot::new(revision, self.folders.clone(), self.current, &self.rows);
        if !snapshot.worth_writing() {
            return;
        }
        self.cache_saved = Some(Instant::now());
        crate::cache::save(&host, snapshot);
    }

    /// Refait la recherche dont le sens démarrait, si la saisie n'a pas changé entre-temps.
    fn retry_semantic(&mut self, ctx: &egui::Context) {
        let Some((at, query, left)) = &mut self.semantic_retry else {
            return;
        };
        // Plus de recherche à l'écran, une autre saisie, ou une autre vue : la reprise n'a plus
        // d'objet — et elle ramènerait à la liste quelqu'un qui est allé voir sa file.
        if self.results.is_none()
            || self.query.trim() != query.as_str()
            || self.view != View::Messages
        {
            self.semantic_retry = None;
            return;
        }
        let now = Instant::now();
        if now < *at || self.searching.is_some() {
            ctx.request_repaint_after(at.saturating_duration_since(now));
            return;
        }
        // Compté à l'envoi : une réponse qui ne vient pas compte aussi. Et rien d'autre ne bouge —
        // quelqu'un lit peut-être un des résultats.
        *left = left.saturating_sub(1);
        let query = query.clone();
        self.ask_search(query);
    }

    /// Relève les tâches de fond quand il y en a d'actives.
    ///
    /// Une minuterie ici, contrairement à l'abonnement : la révision du store ne change pas à
    /// chaque page importée, et une barre de progression qui n'avance qu'à la fin ne sert à
    /// rien.
    fn poll_jobs(&mut self, ctx: &egui::Context) {
        let active = self
            .jobs
            .iter()
            .any(|job| job.state == "running" || job.state == "queued");
        if !active && !self.catching_up() && !self.pages.shows(pages::Tab::Upkeep) {
            // Au ralenti, jamais à l'arrêt : le service relève le courrier de lui-même, et un mot de
            // passe refusé en fond n'était vu de personne tant qu'aucune page ne le demandait.
            let last = *self.jobs_polled.get_or_insert_with(Instant::now);
            let left = JOBS_IDLE.saturating_sub(last.elapsed());
            if left.is_zero() && !self.jobs_waited && self.offline.is_none() {
                self.jobs_waited = true;
                self.jobs_polled = Some(Instant::now());
                self.worker.ask(Request::Jobs);
            }
            ctx.request_repaint_after(if left.is_zero() { JOBS_IDLE } else { left });
            return;
        }
        let due = self
            .jobs_polled
            .is_none_or(|last| last.elapsed() >= JOBS_POLL);
        // Une relève lente ne s'empile pas devant le prochain clic.
        if due && !self.jobs_waited {
            self.jobs_waited = true;
            self.jobs_polled = Some(Instant::now());
            self.worker.ask(Request::Jobs);
            if !self.background_unsupported {
                self.worker.ask(Request::SemanticStatus);
            }
        }
        ctx.request_repaint_after(JOBS_POLL);
    }

    /// Vrai pendant que la passe de fond rattrape du courrier : la relève continue jusqu'à ce
    /// qu'elle ait fini, sans quoi le compte affiché resterait celui du démarrage.
    fn catching_up(&self) -> bool {
        // Un démon qui ne sait pas répondre ne dira jamais que c'est fini : l'état de `hello`
        // resterait « en cours » toute la session, relevé toutes les 500 ms.
        // La lecture des PDF joints est faite par la même passe : un rattrapage de PDF se relève
        // comme un rattrapage de vecteurs.
        !self.background_unsupported
            && self.background.as_ref().is_some_and(|said| {
                said.state == dto::SemanticState::Working
                    || said
                        .attachments
                        .as_ref()
                        .is_some_and(|pdf| pdf.state == dto::AttachmentsState::Working)
            })
    }
}

impl eframe::App for Shell {
    /// Tourne aussi fenêtre réduite, où `ui` ne tourne pas.
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.guard_closing(ctx);
    }

    fn ui(&mut self, root: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = root.ctx().clone();
        let now = Instant::now();
        let delta = self
            .bench_state
            .last
            .map(|last| now.duration_since(last).as_secs_f64() * 1000.0);
        self.bench_state.last = Some(now);
        let work = frame.info().cpu_usage.map(|it| f64::from(it) * 1000.0);

        self.absorb();
        self.absorb_reading(&ctx);
        self.poll_jobs(&ctx);
        self.retry_semantic(&ctx);
        self.ask_details_once();
        self.follow_moves(&ctx);
        self.take_picked();

        if let Some(message) = self.fatal.clone() {
            fatal(root, &message);
        } else {
            self.panes(root);
            // Après les panneaux : une fenêtre egui se dessine au-dessus, et l'ordre d'appel
            // décide de qui reçoit le clic.
            self.source_window(&ctx);
            self.keyboard(&ctx);
            // Après le clavier : la confirmation vient de prendre la touche qui la ferme.
            self.link_window(&ctx);
        }
        // Même quand plus rien d'autre ne se dessine : sans la question, la croix ne ferait rien.
        self.closing_window(&ctx);
        self.guard_closing(&ctx);

        // **Deux jalons, et il faut les deux.** La première image est le moment où la fenêtre
        // répond ; les premières lignes sont le moment où elle sert à quelque chose. Les
        // demandes partent avant la création de la fenêtre, donc l'écart est petit — mais il
        // n'est pas nul, et le mesurer vaut mieux que choisir celui qui flatte.
        if !self.announced {
            self.announced = true;
            tracing::info!(
                "{MARK} coquille etape=premiere_image ms={:.1}",
                self.started.elapsed().as_secs_f64() * 1000.0
            );
            // La police de repli — CJK — se charge maintenant, hors du chemin de démarrage.
            let fallback = theme::spawn_fallback(&ctx);
            if let Some(capture) = &mut self.capture {
                capture.fallback(fallback);
            }

            // En mesure, la fenêtre est mise devant. **Ce n'est pas de la triche, c'est une
            // condition de validité** : le compositeur bride la cadence d'une fenêtre qui n'a
            // pas le premier plan, et les sondes du 2026-09-02 ont relevé 55 Hz puis 32 Hz sur
            // le même code. Sans ça, l'écart entre la première image et les premières lignes
            // se mesure en images bridées, pas en travail.
            if self.bench != Bench::None {
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
        }

        if !self.rows_announced && !self.rows.is_empty() {
            self.rows_announced = true;
            tracing::info!(
                "{MARK} coquille etape=premieres_lignes ms={:.1} lignes={}",
                self.started.elapsed().as_secs_f64() * 1000.0,
                self.rows.len()
            );
        }

        match self.bench {
            // Le banc de démarrage se referme sur les **premières lignes**, pas sur la
            // première image : c'est le jalon comparable au `paint` de la coquille Tauri, qui
            // dessinait déjà des lignes venues de son cache.
            Bench::Startup if self.rows_announced => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            // Un store vide n'aura jamais de ligne. Ne pas rester ouvert pour autant : sans
            // cette sortie, l'outillage attendrait sa patience entière pour rien.
            Bench::Startup if self.started.elapsed() > STARTUP_PATIENCE => {
                tracing::warn!("{MARK} coquille diag aucune ligne : store vide ?");
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Bench::Startup => ctx.request_repaint(),
            Bench::Scroll => self.advance_bench(&ctx, delta, work),
            Bench::Offline => self.advance_offline(&ctx, delta, work),
            Bench::Open => self.advance_open(&ctx),
            Bench::Signature => self.advance_signature(&ctx, delta, work),
            Bench::None => {}
        }
        self.advance_capture(&ctx);
    }
}

impl Shell {
    /// Le message ouvert est à l'écran : à côté de la liste, ou à sa place dans une petite
    /// fenêtre.
    fn reader_visible(&self) -> bool {
        (!self.narrow || self.reader_front)
            && !self.covers_the_reader()
            && !self.pages.is_open()
            && !self.is_picking()
    }

    /// Change la vue centrale, et relit ce qu'elle montre.
    ///
    /// Relire **à l'ouverture** : c'est le moment où l'utilisateur regarde, et le compteur de la
    /// colonne de gauche peut avoir été calculé avant le dernier changement.
    fn show_view(&mut self, view: View) {
        self.view = view;
        match view {
            View::Messages => {}
            View::Outbox => self.worker.ask(Request::Outbox),
            View::Drafts => self.worker.ask(Request::Drafts { opening: None }),
        }
    }

    /// Quitte la recherche et revient au dossier.
    fn clear_search(&mut self) {
        self.results = None;
        self.searching = None;
        self.semantic = None;
        self.semantic_retry = None;
        // Pour des résultats que personne n'a vus : le dossier, lui, garde sa place.
        self.to_top = false;
        self.fresh_search = false;
        self.query.clear();
    }

    /// Le panneau des brouillons : ce qui n'est pas encore parti et qu'on n'a pas fini.
    ///
    /// ## Rouvrir remet le formulaire dans l'état où il était
    ///
    /// Adresses telles que tapées, fragment inclus, et le même identifiant de brouillon — donc
    /// le prochain enregistrement met à jour la même ligne au lieu d'en créer une deuxième.
    ///
    /// ## Une seule fenêtre de rédaction à la fois
    ///
    /// Rouvrir un brouillon alors qu'on écrit déjà **enregistre** ce qui est en cours avant de
    /// le remplacer. Sans ça, le clic perdrait la frappe — et un panneau qui fait perdre du
    /// texte est pire qu'un panneau absent.
    fn drafts_view(&mut self, ui: &mut egui::Ui) {
        let mut to_open: Option<dto::Draft> = None;
        let mut to_delete: Option<i64> = None;

        view_header(
            ui,
            "Brouillons",
            &match self.drafts.len() {
                0 => String::new(),
                1 => "1 brouillon".to_owned(),
                n => format!("{n} brouillons"),
            },
        );
        ui.weak("Ce qu'on quitte sans l'envoyer. Rien ne part d'ici tout seul.");
        ui.separator();

        // Ce que le service n'a pas pris n'existe qu'ici : sans cette liste, un brouillon refusé
        // derrière une autre rédaction n'était visible nulle part.
        let mut to_recover = None;
        for (at, draft) in self.unsaved.iter().enumerate() {
            ui.horizontal(|ui| {
                ui.set_height(ROW_HEIGHT);
                if ui.button("Rouvrir").clicked() {
                    to_recover = Some(at);
                }
                let label = [&draft.subject, &draft.to, &draft.text]
                    .into_iter()
                    .find(|it| !it.trim().is_empty())
                    .map_or("sans objet", |it| it.trim());
                let text = format!("Pas encore rangé : {}", elide(label, 70));
                ui.colored_label(theme::warn(ui.ctx()), text);
            });
        }
        if let Some(at) = to_recover {
            self.reopen_unsaved(at);
        }

        if self.drafts.is_empty() && self.unsaved.is_empty() {
            empty_state(
                ui,
                "Aucun brouillon.",
                "Un message qu'on ferme sans l'envoyer arrive ici, et se rouvre d'un clic.",
            );
            return;
        }

        egui::ScrollArea::vertical()
            .id_salt("brouillons")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for draft in &self.drafts {
                    ui.horizontal(|ui| {
                        ui.set_height(ROW_HEIGHT);
                        ui.add_sized(
                            [DATE_COLUMN, ROW_HEIGHT],
                            egui::Label::new(
                                egui::RichText::new(list_date(draft.updated_at)).weak(),
                            ),
                        );
                        // L'étiquette vient du service : un brouillon sans sujet est le cas
                        // ordinaire, et trois clients qui choisiraient chacun leur repli
                        // afficheraient trois listes différentes.
                        let label = elide(&draft.label, 90);
                        let link = ui.add(theme::link(ui, &label));
                        link.widget_info(|| {
                            egui::WidgetInfo::labeled(egui::WidgetType::Link, true, &label)
                        });
                        if link.on_hover_text("Rouvrir ce brouillon").clicked() {
                            to_open = Some(draft.clone());
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            // À son nom, pas à son rang : le suivant ne prend pas le focus d'une
                            // touche encore tenue.
                            let throw = ui.push_id(draft.id, |ui| ui.small_button("Jeter")).inner;
                            if throw
                                .on_hover_text("Jette ce brouillon. Rien n'est envoyé.")
                                .clicked()
                            {
                                to_delete = draft.id;
                            }
                            if !draft.attachments.is_empty() {
                                ui.weak(format!("📎 {}", draft.attachments.len()));
                            }
                        });
                    });
                }
            });

        if let Some(draft) = to_open {
            if self.compose.as_ref().is_some_and(|it| it.draft == draft.id) {
                // Déjà ouvert : ce qu'on y a tapé est plus récent que cette liste.
                self.reader_front = true;
            } else {
                // La liste date peut-être d'avant le dernier enregistrement : on ouvre ce que le
                // service rendra, jamais cette copie — la refermer l'écrirait par-dessus.
                self.worker.ask(Request::Drafts { opening: draft.id });
                self.reopening = Some(draft);
            }
        }
        if let Some(id) = to_delete {
            self.toss(id);
        }
    }

    /// Rouvre un brouillon que le service n'a pas pris.
    fn reopen_unsaved(&mut self, at: usize) {
        let Some(asked) = self.unsaved.get(at) else {
            return;
        };
        if self.flight.sends(asked.window) {
            self.say_leaving();
            return;
        }
        let mut next = self.unsaved.remove(at);
        next.window = self.flight.open();
        self.park_compose();
        self.put_on_screen(next);
    }

    /// Le compte sous lequel écrire, par défaut.
    ///
    /// Le premier qui peut envoyer. Pas le premier de la liste : ouvrir la fenêtre sur un
    /// compte qui n'a pas de serveur d'envoi ferait un formulaire dont le bouton est
    /// désactivé, sans dire pourquoi.
    fn default_sender(&self) -> Option<i64> {
        self.accounts
            .iter()
            .find(|it| it.can_send && it.enabled)
            .map(|it| it.id)
    }

    /// Le compte sous lequel répondre à ce message, ou le transférer : **celui qui l'a reçu**.
    ///
    /// La boîte de la ligne d'abord. Une recherche n'en a pas : c'est alors le destinataire qui le
    /// dit, puis le dossier du message s'il ne se trouve que dans un compte. Un compte qui ne sait
    /// pas envoyer ne répond pas. Rien ne tranche : le compte par défaut, visible et modifiable.
    fn sender_for(&self, message: &dto::Message) -> Option<i64> {
        let owner = |folder: &dto::Folder| folder.account_id;
        let opened = self
            .folder_of(message.row.id)
            .filter(|_| self.results.is_none())
            .and_then(|id| self.folders.iter().find(|it| it.id == id))
            .and_then(owner);
        let addressed = || {
            let to: Vec<String> = message
                .to
                .iter()
                .map(|it| addresses::one(it).1.to_lowercase())
                .collect();
            let mine = |it: &&dto::Account| own_address(it).is_some_and(|own| to.contains(&own));
            self.accounts
                .iter()
                .filter(|it| it.can_send && it.enabled)
                .find(mine)
                .map(|it| it.id)
        };
        let filed = || {
            let holds = |it: &&dto::Folder| message.folders.iter().any(|at| at.path == it.path);
            let mut owners = self.folders.iter().filter(holds).filter_map(owner);
            let first = owners.next()?;
            owners.all(|it| it == first).then_some(first)
        };
        let able = |id: &i64| {
            let mut all = self.accounts.iter();
            all.any(|it| it.id == *id && it.can_send && it.enabled)
        };
        opened
            .filter(able)
            .or_else(addressed)
            .or_else(|| filed().filter(able))
            .or_else(|| self.default_sender())
    }

    /// Où régler un compte : le bouton de Paramètres, ou l'autre ordinateur. À distance la page
    /// n'a ni compte ni bouton, donc aucun n'est nommé.
    fn where_to_set(&self, button: &str) -> String {
        if self.worker.is_remote() {
            "À régler sur l'ordinateur qui relève le courrier.".to_owned()
        } else {
            format!("Paramètres → Comptes → « {button} ».")
        }
    }

    /// Pourquoi on ne peut pas écrire, et quoi faire. Trois cas : dire « pas de serveur d'envoi » à qui
    /// n'a pas de compte, ou les a mis en pause, l'envoyait chercher un bouton absent.
    ///
    /// À distance, la page n'a ni compte ni bouton, donc aucun n'est nommé.
    fn cannot_write(&self) -> &'static str {
        let far = self.worker.is_remote();
        if !self.accounts_known && self.accounts.is_empty() {
            return "Vos comptes ne sont pas encore chargés.";
        }
        if self.accounts.is_empty() {
            if far {
                "Il n'y a pas encore de compte. À régler sur l'ordinateur qui relève le courrier."
            } else {
                "Pour écrire, ajoutez d'abord un compte : Paramètres → Comptes."
            }
        } else if self.accounts.iter().any(|it| it.can_send && !it.enabled)
            || self.accounts.iter().all(|it| !it.enabled)
        {
            if far {
                "Tous les comptes qui envoient sont en pause. À régler sur l'ordinateur qui relève le courrier."
            } else {
                "Tous les comptes qui envoient sont en pause. Paramètres → Comptes → « Reconnecter… »."
            }
        } else if far {
            "Aucun compte n'a de serveur d'envoi. À régler sur l'ordinateur qui relève le courrier."
        } else {
            "Aucun compte n'a de serveur d'envoi. Paramètres → Comptes → « Serveur d'envoi… »."
        }
    }

    /// Ouvre la fenêtre de rédaction, vide.
    fn start_compose(&mut self) {
        let Some(account) = self.default_sender() else {
            self.say(theme::Tone::Attention, self.cannot_write());
            return;
        };
        let window = self.flight.open();
        self.open_compose(Compose {
            account,
            window,
            ..Compose::default()
        });
    }

    /// Demande au service de ranger ce message. **Le seul endroit qui le demande** : la fermeture de
    /// l'application attend tout ce qui passe par ici.
    fn save_draft(&mut self, draft: Compose) {
        self.flight.save(draft.window);
        if let Some(id) = draft.draft
            && draft.missing.is_empty()
        {
            // Jointes de nouveau, ou laissées de côté en connaissance de cause.
            self.lacking.remove(&id);
        }
        self.worker.ask(Request::SaveDraft(Box::new(draft)));
    }

    /// Demande la suppression d'un brouillon ; `sent` quand son message est en file. **Le seul
    /// endroit qui la demande** : la fermeture de l'application l'attend aussi.
    fn delete_draft(&mut self, id: i64, sent: bool) {
        self.forget_kept(id);
        if self.flight.delete(id, sent) {
            self.worker.ask(Request::DeleteDraft { id });
        }
    }

    fn say_leaving(&mut self) {
        self.say(
            theme::Tone::Attention,
            "Ce message est en train de partir : il ne se rouvre pas.",
        );
    }

    /// Redonne au service ce qu'il n'avait pas pu prendre.
    fn save_the_unsaved(&mut self) {
        for draft in std::mem::take(&mut self.unsaved) {
            self.save_draft(draft);
        }
    }

    /// Ouvre une réponse au message ouvert, à l'expéditeur seul ou à tout le monde.
    ///
    /// ## Le fil est repris depuis les en-têtes du message, pas reconstruit
    ///
    /// `In-Reply-To` prend le `Message-ID` du message auquel on répond, et `References`
    /// **prolonge** la chaîne existante — RFC 5322 §3.6.4. La reconstruire depuis le fil local
    /// donnerait une chaîne différente de celle des autres clients, et un lecteur qui regroupe
    /// sur `References` verrait deux fils au lieu d'un.
    ///
    /// Un message sans `Message-ID` — ça existe, le corpus en a — donne une réponse sans
    /// `In-Reply-To` plutôt qu'un en-tête inventé.
    ///
    /// ## « À tous » veut dire « tous sauf soi »
    ///
    /// Se mettre en copie de sa propre réponse est le défaut le plus visible d'un « répondre à
    /// tous » écrit vite : le message revient dans sa propre boîte, et sur un fil de dix
    /// échanges il y revient dix fois. Les adresses des comptes connus sont donc retirées de la
    /// copie — c'est la seule chose que la coquille sait de « soi ».
    ///
    /// ## Le message d'origine est cité
    ///
    /// Sans citation, le destinataire d'une réponse ne sait pas à quoi elle répond — surtout si
    /// elle arrive trois jours plus tard. La citation est du texte, préfixé de `> `, comme tous
    /// les clients depuis trente ans : elle se relit dans n'importe quel lecteur, y compris un
    /// lecteur en texte brut.
    fn start_reply(&mut self, everyone: bool) {
        if !self.acts_on_shown() {
            return;
        }
        let Some(message) = self.message.as_ref() else {
            return;
        };
        let Some(account) = self.sender_for(message) else {
            self.say(theme::Tone::Attention, self.cannot_write());
            return;
        };
        // Refusé plutôt que coupé : une liste raccourcie en silence oublierait quelqu'un.
        if everyone && is_a_crowd(message) {
            let said = if message.to.len() > RECIPIENTS_CROWD {
                format!(
                    "Ce message a {} destinataires : « Répondre à tous » s'arrête à \
                     {RECIPIENTS_CROWD}. « Répondre » écrit à son expéditeur.",
                    message.to.len()
                )
            } else {
                "Les destinataires de ce message sont trop longs pour « Répondre à tous ». \
                 « Répondre » écrit à son expéditeur."
                    .to_owned()
            };
            self.say(theme::Tone::Attention, said);
            return;
        }

        // **La règle de fil vit dans `mailsmtp::compose`**, pas ici. Elle était écrite dans
        // cette fonction, donc invérifiable ailleurs : le banc du critère 1 la vérifie
        // maintenant sur les vrais fils du corpus, et il appelle la même fonction que cette
        // fenêtre. Deux copies auraient fini par ne plus dire la même chose, et un fil cassé
        // ne se voit que chez le destinataire.
        let threading =
            mailsmtp::compose::reply_threading(message.message_id.as_deref(), &message.references);
        let subject = rows::start(&message.row.subject, rows::LONGEST);
        let subject = mailsmtp::compose::reply_subject(&subject);

        // Les destinataires d'origine, moins soi et moins l'expéditeur — qui est déjà dans
        // « À ». Sans le second filtre, l'expéditeur reçoit la réponse deux fois.
        let (to, notice) = writing::answer_to(message);
        let cc = if everyone {
            let others: Vec<String> = self
                .everyone_else(message, &to)
                .iter()
                .map(|(name, address)| addresses::write(name.as_deref(), address))
                .collect();
            others.join(", ")
        } else {
            String::new()
        };

        let next = Compose {
            account,
            to: to.join(", "),
            cc,
            notice,
            subject,
            text: quoted(message),
            in_reply_to: threading.in_reply_to,
            references: threading.references,
            under: Some(message.row.id),
            window: self.flight.open(),
            ..Compose::default()
        };
        self.read_now();
        self.open_compose(next);
    }

    /// Ouvre un transfert du message ouvert.
    ///
    /// ## Un transfert n'est pas une réponse, et n'entre pas dans le fil
    ///
    /// Ni `In-Reply-To`, ni `References` : le message part vers quelqu'un qui n'a pas suivi la
    /// conversation, et l'accrocher au fil d'origine le ferait ranger dans une discussion que
    /// le destinataire n'a jamais vue.
    ///
    /// ## Les pièces jointes ne suivent pas, et c'est dit
    ///
    /// Le brouillon ne désigne que du contenu **déjà dans le magasin de blobs** — c'est ce qui
    /// empêche un client de faire lire un fichier arbitraire au démon. Rattacher les pièces du
    /// message d'origine demanderait de les y ranger d'abord, donc une méthode d'API qui
    /// n'existe pas. Le dire dans le statut vaut mieux que de laisser découvrir l'absence à la
    /// réception.
    fn start_forward(&mut self) {
        if !self.acts_on_shown() {
            return;
        }
        let Some(message) = self.message.as_ref() else {
            return;
        };
        let Some(account) = self.sender_for(message) else {
            self.say(theme::Tone::Attention, self.cannot_write());
            return;
        };

        let subject = rows::start(&message.row.subject, rows::LONGEST);
        let subject = if subject.to_lowercase().starts_with("tr:") {
            subject.into_owned()
        } else {
            format!("Tr: {subject}")
        };

        // **Les pièces jointes du message d'origine sont reprises.** Chacune est rangée dans le
        // magasin par le service — `messages.stage_part` — et arrive par `Reply::Attached`,
        // comme un fichier déposé sur la fenêtre. L'interface n'attend pas : une pièce de 25 Mo
        // se range en fond, et le brouillon la reçoit quand elle est là. Règle 3 du `CLAUDE.md`.
        //
        // Le rang est celui de la liste que le service a rendue, jamais un chemin : voir
        // `mailapi::dispatch::StagePartParams`.
        let pieces = message.attachments.len();
        let id = message.row.id;
        let next = Compose {
            account,
            subject,
            text: forwarded(message),
            window: self.flight.open(),
            ..Compose::default()
        };
        if pieces > 0 {
            self.say(
                theme::Tone::Info,
                match pieces {
                    1 => "Ajout de la pièce jointe…".to_owned(),
                    many => format!("Ajout des {many} pièces jointes…"),
                },
            );
            for part in 0..pieces {
                self.flight.attach(next.window);
                self.worker.ask(Request::StagePart {
                    id,
                    part,
                    window: next.window,
                });
            }
        }

        self.read_now();
        self.open_compose(next);
    }

    /// Ouvre l'écran des filtres sur le premier compte, et demande sa liste.
    fn open_filters(&mut self) {
        let account = self.accounts.first().map(|it| it.id);
        self.filters = Some(crate::filters::Page::on(account));
        match account {
            Some(account) => self.worker.ask(Request::Filters { account }),
            // Les comptes ne sont pas encore là : leur réponse choisira le premier et demandera
            // sa liste.
            None => self.worker.ask(Request::Accounts),
        }
        // Les dossiers cibles viennent de la liste des dossiers ; relue, pour qu'un dossier créé
        // depuis le démarrage soit proposé.
        self.worker.ask(Request::Folders);
    }

    /// Ouvre la page de paramètres et demande l'état des comptes.
    fn open_settings(&mut self) {
        self.settings = Some(crate::settings::Page {
            // La page doit savoir si elle peut écrire **avant** de dessiner un bouton :
            // proposer « Déclarer un compte » à un client distant serait promettre un geste
            // impossible, ce que le critère 8 interdit ailleurs pour la même raison.
            remote: self.worker.is_remote(),
            journal: self.journal.clone(),
            ..crate::settings::Page::default()
        });
        self.worker.ask(Request::AccountsDetail);
    }

    /// Ouvre la fenêtre de source sur une cible, et demande les octets.
    ///
    /// La demande part **à l'ouverture** et pas avec le message : elle pèse la taille du
    /// message, et l'immense majorité des ouvertures ne la regarde jamais.
    fn open_source(&mut self, of: crate::worker::SourceOf, title: String) {
        self.source = Some(SourceView {
            of,
            title,
            found: None,
            error: None,
        });
        self.worker.ask(Request::Source { of });
    }

    /// La fenêtre « source du message ».
    ///
    /// ## Du texte, et rien qui l'interprète
    ///
    /// Pas de `mailhtml`, pas de blocs, pas de mise en forme : un `TextEdit` en lecture seule
    /// et une police à chasse fixe. C'est le sens de la vue — et c'est aussi ce qui la rend
    /// inoffensive, puisqu'il n'y a rien à interpréter dans un message affiché comme du texte.
    /// Les caractères de contrôle, eux, sont déjà neutralisés par `mailcore::source`.
    fn source_window(&mut self, ctx: &egui::Context) {
        let Some(view) = &self.source else {
            return;
        };
        let mut open = true;

        crate::window::show(
            ctx,
            "mailcore-source",
            format!("Source — {}", view.title),
            [760.0, 560.0],
            [420.0, 320.0],
            |window| {
                if window.input(|it| it.viewport().close_requested()) {
                    open = false;
                }
                egui::CentralPanel::default().show(window, |ui| {
                    if let Some(error) = &view.error {
                        ui.colored_label(theme::error(ui.ctx()), error);
                        return;
                    }
                    let Some(source) = &view.found else {
                        ui.weak("lecture…");
                        return;
                    };
                    source_body(ui, source);
                });
            },
        );

        if !open {
            self.source = None;
        }
    }

    /// Le panneau de la file d'envoi.
    ///
    /// ## Les envois douteux sont traités à part, et c'est tout l'intérêt du panneau
    ///
    /// Un message en `committing` a peut-être été remis. Rien ne le renverra tout seul, et
    /// l'interface doit le dire avec les mots de la situation — pas avec un code, pas avec une
    /// icône d'erreur qui laisserait croire qu'il n'est pas parti. C'est le critère 8 de
    /// `docs/PHASE-3.md` appliqué au cas le plus délicat.
    fn outbox_view(&mut self, ui: &mut egui::Ui) {
        view_header(ui, "Boîte d'envoi", &outbox_summary(&self.outbox));
        ui.separator();
        if self.outbox.is_empty() {
            empty_state(
                ui,
                "Rien n'attend de partir.",
                "Un message envoyé passe ici le temps de partir, et y reste s'il est refusé.",
            );
            return;
        }
        egui::ScrollArea::vertical()
            .id_salt("file")
            .auto_shrink([false, false])
            .show(ui, |ui| self.outbox_lines(ui));
    }

    /// Les lignes de la file : ce qui n'est pas fini, puis les derniers envoyés.
    fn outbox_lines(&mut self, ui: &mut egui::Ui) {
        // **Ce qui n'est pas fini d'abord, l'historique ensuite et borné.** Le panneau montrait
        // toutes les lignes, `sent` comprises, et elles ne se purgent jamais : après un mois
        // d'usage, la seule ligne qui demande une décision était noyée dans un mur de
        // « envoyé ».
        let (open, done): (Vec<_>, Vec<_>) = self
            .outbox
            .iter()
            .cloned()
            .partition(|it| it.state != "sent");

        let mut decision: Option<(i64, &'static str)> = None;
        let mut resend: Option<i64> = None;
        let mut cancel: Option<i64> = None;
        // **Le bouton qui rend la promesse vérifiable.** C'est ici, et pas dans le lecteur, que
        // « rien n'est ajouté au message en secret » se contrôle : le lecteur montre ce que les
        // autres nous écrivent, la file montre ce que nous écrivons. Voir `outbox.source`.
        let mut show_source: Option<(i64, String)> = None;
        for line in &open {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.set_min_height(ROW_HEIGHT);
                // L'état en premier, dans la couleur de ce qu'il demande : l'ambre pour le doute
                // — une décision à prendre —, le rouge pour le refus, le gris pour l'attente.
                let (state, color) = if line.doubtful {
                    ("À VÉRIFIER", theme::warn(ui.ctx()))
                } else if line.in_flight {
                    // `committing` pendant tout le transfert du corps, et pas douteuse pour
                    // autant : son remettant est vivant. Voir `dto::Outgoing::in_flight`.
                    ("ENVOI EN COURS", ui.visuals().weak_text_color())
                } else {
                    match line.state.as_str() {
                        "queued" => ("EN ATTENTE", ui.visuals().weak_text_color()),
                        "sending" => ("ENVOI EN COURS", ui.visuals().weak_text_color()),
                        // Sans refus définitif, personne n'a dit non : le mot ne l'accuse pas.
                        "failed" if line.resendable => ("NON ENVOYÉ", theme::error(ui.ctx())),
                        "failed" => ("REFUSÉ", theme::error(ui.ctx())),
                        other => (other, ui.visuals().weak_text_color()),
                    }
                };
                ui.label(
                    egui::RichText::new(state)
                        .color(color)
                        .strong()
                        .size(theme::SMALL_SIZE),
                );
                // L'objet d'abord : c'est par lui qu'on reconnaît un message, pas par ses
                // destinataires — trois envois au même correspondant se lisaient pareil.
                outgoing_subject(ui, line);
                ui.weak(format!("→ {}", line.recipients.join(", ")));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // En préparation, son contenu ne se relit pas encore.
                    if line.state != dto::PREPARING && source_button(ui).clicked() {
                        show_source = Some((line.id, outgoing_title(line)));
                    }
                    ui.weak(list_date(line.queued_at));
                });
            });

            // **La phrase du refus n'est pas en gris.** Elle l'était, avec l'état en texte
            // normal à côté : le mot « échoué » ressortait, et ce qu'il fallait faire
            // s'effaçait. Le critère 8 demande l'inverse — l'état se devine, l'action non.
            if !line.doubtful
                && let Some(error) = &line.last_error
            {
                ui.horizontal_wrapped(|ui| {
                    ui.add_space(12.0);
                    ui.label(error);
                });
            }

            // **Une ligne en attente s'annule ici aussi**, pas seulement dans le bandeau qui suit
            // l'envoi et disparaît au message suivant. Une ligne qui attend un compte réparé —
            // « annulez-le », dit sa phrase — n'avait sinon aucun geste à portée de clic. Le
            // store tranche : une ligne prise entre-temps n'est pas retirée.
            if line.state == "queued" && !line.doubtful {
                ui.horizontal_wrapped(|ui| {
                    ui.add_space(12.0);
                    // À son nom, pas à son rang : une touche tenue n'annule pas le suivant.
                    let undo = |ui: &mut egui::Ui| ui.small_button("Annuler l'envoi");
                    if ui
                        .push_id(line.id, undo)
                        .inner
                        .on_hover_text("Le message ne partira pas, s'il n'est pas déjà en route.")
                        .clicked()
                    {
                        cancel = Some(line.id);
                    }
                });
            }

            // Les gestes que la phrase demande, à portée de clic : voir `crate::refused`.
            // À son nom, pas à son rang : une touche tenue ne passe pas à la ligne suivante.
            let refused = &mut self.refused;
            let chosen = ui.push_id(line.id, |ui| refused.gestures(ui, line)).inner;
            match chosen {
                Some(crate::refused::Choice::Ask(ask)) => self.worker.ask(Request::Refused(ask)),
                Some(crate::refused::Choice::Resend(id)) => resend = Some(id),
                None => {}
            }

            if line.doubtful {
                // **Les deux issues du doute.** Le panneau disait « rien ne sera renvoyé
                // automatiquement » et n'offrait aucun moyen de décider : un avertissement
                // qu'on ne peut pas lever finit par ne plus être lu, y compris le jour où il
                // compte. Le protocole ne peut pas trancher ; l'utilisateur peut aller
                // regarder ses messages envoyés chez son fournisseur.
                ui.horizontal_wrapped(|ui| {
                    ui.add_space(12.0);
                    ui.weak(doubt_explained(line));
                });
                ui.horizontal_wrapped(|ui| {
                    ui.add_space(12.0);
                    let again = "Il n'est pas arrivé — renvoyer";
                    if crate::settle::button(ui, ("renvoyer", line.id), again) {
                        decision = Some((line.id, "resend"));
                    }
                    let done = |ui: &mut egui::Ui| ui.button("Il est arrivé — clore");
                    if ui
                        .push_id(line.id, done)
                        .inner
                        .on_hover_text("Le range parmi les envoyés, sans rien renvoyer.")
                        .clicked()
                    {
                        decision = Some((line.id, "accept"));
                    }
                });
            }
        }

        if !done.is_empty() {
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new("Envoyés récemment")
                    .weak()
                    .strong()
                    .size(theme::SMALL_SIZE),
            );
            // Les derniers envoyés seulement, et le total dit ce qui n'est pas montré. Une
            // liste tronquée sans son compte laisserait croire que c'est tout.
            let shown = done.len().min(OUTBOX_HISTORY);
            for line in done.iter().rev().take(shown) {
                ui.horizontal_wrapped(|ui| {
                    ui.set_min_height(ROW_HEIGHT);
                    ui.weak(list_date(line.queued_at));
                    outgoing_subject(ui, line);
                    ui.weak(format!("→ {}", line.recipients.join(", ")));
                    // Sur une ligne **envoyée** surtout : c'est après coup qu'on veut savoir ce
                    // qui est parti, et le message ne reviendra du dossier « Envoyés » qu'à la
                    // prochaine moisson.
                    if source_button(ui).clicked() {
                        show_source = Some((line.id, outgoing_title(line)));
                    }
                });
            }
            if done.len() > shown {
                let more = done.len().saturating_sub(shown);
                ui.weak(format!(
                    "… et {}",
                    plural(more, "autre envoyé", "autres envoyés")
                ));
            }
        }

        if let Some((id, choice)) = decision {
            self.worker.ask(Request::Decide {
                id,
                decision: choice,
            });
            // La ligne va changer d'état côté service ; la relire tout de suite plutôt que
            // d'attendre le `Changed`, parce que c'est le moment où l'utilisateur regarde.
            self.worker.ask(Request::Outbox);
        }
        if let Some(id) = resend {
            self.worker.ask(Request::Retry { id });
            self.worker.ask(Request::Outbox);
        }
        if let Some(id) = cancel {
            self.flight.cancel();
            self.worker.ask(Request::Cancel { id });
            self.worker.ask(Request::Outbox);
        }
        if let Some((id, title)) = show_source {
            self.open_source(crate::worker::SourceOf::Outgoing(id), title);
        }
    }
    /// L'activité : les tâches de fond, les sources à importer, l'index et le cache.
    ///
    /// **Un rang, jamais un chemin** : la coquille choisit dans la liste que le service rend,
    /// exactement comme un client distant (`mailapi`, documentation de `jobs.start`).
    fn activity_body(&mut self, ui: &mut egui::Ui) {
        self.attention_body(ui);
        section(ui, "Tâches");
        if self.jobs.is_empty() {
            ui.weak("Aucune tâche depuis le démarrage du service.");
        }
        let mut repair = false;
        for job in &self.jobs {
            ui.horizontal(|ui| {
                ui.set_height(ROW_HEIGHT);
                ui.label(job_label(job));
                let (state, color) = match job.state.as_str() {
                    "queued" => ("en attente", ui.visuals().weak_text_color()),
                    "running" => ("en cours", ui.visuals().weak_text_color()),
                    "done" => ("terminée", theme::ok(ui.ctx())),
                    "cancelled" => ("annulée", ui.visuals().weak_text_color()),
                    "failed" => ("en échec", theme::error(ui.ctx())),
                    other => (other, ui.visuals().weak_text_color()),
                };
                ui.colored_label(color, state);
                match job.fraction {
                    // Une barre indéterminée est honnête ; une barre à zéro qui ne bouge pas
                    // ressemble à une panne.
                    Some(fraction) if job.state == "running" => {
                        ui.add(egui::ProgressBar::new(fraction).desired_width(180.0));
                    }
                    None if job.state == "running" => {
                        ui.spinner();
                    }
                    _ => {}
                }
                // Une synchronisation qui échoue est d'abord un mot de passe ou une autorisation
                // refusés : l'écran qui les remplace est à côté de l'erreur. À distance, il ne
                // peut rien écrire.
                if job.kind == "sync"
                    && job.state == "failed"
                    && !self.worker.is_remote()
                    && ui
                        .small_button("Vérifier les comptes…")
                        .on_hover_text("Changer un mot de passe, ou redonner une autorisation")
                        .clicked()
                {
                    repair = true;
                }
                if let Some(message) = &job.message {
                    ui.add(egui::Label::new(egui::RichText::new(message).weak()).truncate())
                        .on_hover_text(message);
                }
            });
        }
        if repair {
            self.show_page(pages::Tab::Accounts);
        }

        // La passe de fond n'est pas une tâche — on ne l'annule pas, elle cède d'elle-même à
        // toute tâche —, mais un rattrapage d'une heure doit se voir ailleurs qu'au-dessus des
        // résultats d'une recherche.
        if let Some(said) = &self.background {
            section(ui, "Recherche par le sens");
            match said.state {
                // Le bandeau des résultats tait l'état normal ; ici, une section vide ferait
                // croire à un oubli.
                dto::SemanticState::Ready | dto::SemanticState::Disabled => {
                    ui.weak(&said.sentence);
                }
                _ => semantic_banner(ui, said),
            }
            // La lecture des PDF joints, faite par la même passe : la phrase du démon, telle
            // quelle, et un indicateur pendant qu'elle lit.
            if let Some(pdf) = &said.attachments {
                section(ui, "PDF joints");
                ui.horizontal(|ui| {
                    if pdf.state == dto::AttachmentsState::Working {
                        ui.spinner();
                    }
                    match pdf.state {
                        dto::AttachmentsState::Unavailable => {
                            ui.colored_label(ui.visuals().warn_fg_color, &pdf.sentence);
                        }
                        dto::AttachmentsState::Working => {
                            ui.label(&pdf.sentence);
                        }
                        _ => {
                            ui.weak(&pdf.sentence);
                        }
                    }
                });
            }
        }

        section(ui, "Importer");
        if self.sources.is_empty() {
            ui.weak(
                "Aucun profil Thunderbird détecté sur cette machine. Rien à importer : la \
                 coquille ne lit que ce que le service a déclaré.",
            );
        }
        for source in self.sources.clone() {
            ui.horizontal(|ui| {
                ui.set_height(ROW_HEIGHT);
                if ui.button("Importer").clicked() {
                    self.worker.ask(Request::StartImport { source: source.id });
                    self.worker.ask(Request::Jobs);
                }
                ui.weak(source.path);
            });
        }

        // **Toujours là.** Le bouton n'apparaissait qu'avec une source à importer : sur une
        // machine sans Thunderbird, un index perdu ne se reconstruisait pas depuis la coquille —
        // et la barre d'état disait justement de le reconstruire.
        section(ui, "Recherche plein texte");
        ui.horizontal(|ui| {
            ui.set_height(ROW_HEIGHT);
            if ui.button("Reconstruire l'index").clicked() {
                self.worker.ask(Request::StartIndex);
                self.worker.ask(Request::Jobs);
            }
            ui.weak("relit tout le courrier rangé et refait l'index des mots");
        });

        // **Le bouton qui rend le cache acceptable.** `docs/PRIVACY.md` §8 : les sujets et les
        // expéditeurs d'une boîte sont presque aussi révélateurs que le courrier. Un cache
        // qu'on ne peut pas effacer est une trace qu'on ne peut pas retirer.
        if let Some(host) = self.cache_host.clone() {
            section(ui, "Cache de lecture");
            ui.horizontal(|ui| {
                ui.set_height(ROW_HEIGHT);
                let label = if self.cache_disabled {
                    "Cache purgé — plus rien n'est écrit"
                } else {
                    "Purger le cache de lecture"
                };
                if ui
                    .add_enabled(!self.cache_disabled, egui::Button::new(label))
                    .clicked()
                {
                    match crate::cache::purge(&host) {
                        Ok(path) => {
                            // **La purge vaut pour toute la session.** Sans ce drapeau, la
                            // réponse suivante du démon réécrivait le fichier quelques dizaines
                            // de millisecondes plus tard : le bouton n'effaçait alors que
                            // jusqu'à la page suivante, ce qui n'est pas effacer.
                            self.cache_disabled = true;
                            self.cache_saved = None;
                            self.say(
                                theme::Tone::Done,
                                format!(
                                    "Cache effacé : {path}. Plus rien ne sera écrit jusqu'au \
                                     prochain lancement."
                                ),
                            );
                            // La liste à l'écran, elle, ne bouge pas : elle vient du démon, pas
                            // du cache. La vider donnerait l'impression d'avoir perdu son
                            // courrier pour avoir nettoyé un fichier.
                        }
                        Err(source) => {
                            self.say(theme::Tone::Failed, format!("Cache non effacé : {source}"));
                        }
                    }
                }
                ui.weak("sujets et expéditeurs gardés hors ligne, pour ce démon");
            });
        }
    }

    /// Marque lu dans le dossier ouvert.
    ///
    /// Depuis l'accueil, dans **toutes** les boîtes de réception : le même message peut y être deux
    /// fois, l'accueil montre la copie non lue, et n'en marquer qu'une le laisserait non lu. Sans
    /// effet là où il n'est pas ; et rien à dire quand il est déjà lu.
    fn mark_read(&mut self, id: i64) {
        for folder in self.read_in(id) {
            self.worker.ask(Request::MarkRead { id, folder });
        }
        self.show_unread(id, false);
    }

    /// La ligne montre le geste tout de suite. Le store ne la corrigerait que si elle est dans la
    /// première page : plus bas, elle resterait en gras, et « U » marquerait lu ce qui l'est déjà.
    fn show_unread(&mut self, id: i64, unread: bool) {
        if let Some(row) = self.rows.iter_mut().find(|it| it.id == id) {
            row.unread = unread;
        }
    }

    fn read_in(&self, id: i64) -> Vec<i64> {
        if self.current != Some(HOME) {
            return self.current.into_iter().collect();
        }
        if !self.visible().iter().any(|it| it.id == id && it.unread) {
            return Vec::new();
        }
        self.folders
            .iter()
            .filter(|it| it.kind == "inbox")
            .map(|it| it.id)
            .collect()
    }

    /// Le dossier d'un message de la liste ouverte. Quand elle réunit plusieurs boîtes, c'est la
    /// ligne qui le dit.
    fn folder_of(&self, id: i64) -> Option<i64> {
        match self.current? {
            HOME => self.rows.iter().find(|it| it.id == id)?.folder,
            folder => Some(folder),
        }
    }

    /// Le dossier dans lequel un drapeau lu peut être posé ou retiré, s'il y en a un.
    ///
    /// Aucun pendant une recherche : un résultat n'a pas de dossier, et le message peut vivre
    /// dans plusieurs. C'est la règle d'`open_message`, appliquée au geste inverse.
    fn markable_folder(&self, id: i64) -> Option<i64> {
        self.folder_of(id).filter(|_| self.results.is_none())
    }

    /// Retourne le drapeau lu d'un message du dossier ouvert : lu devient non lu, et l'inverse.
    ///
    /// L'état de départ se lit sur la ligne de liste, qui est ce que l'utilisateur voit au moment
    /// du geste. Une ligne qui n'est pas chargée ne se retourne pas : on ne sait pas dans quel
    /// sens, et deviner pourrait faire l'inverse de ce qui est affiché.
    fn toggle_read(&mut self, id: i64) {
        self.moving.no_longer_quiet();
        let Some(folder) = self.markable_folder(id) else {
            return;
        };
        let Some(unread) = self
            .visible()
            .iter()
            .find(|row| row.id == id)
            .map(|row| row.unread)
        else {
            return;
        };
        if unread {
            self.mark_read(id);
        } else {
            self.worker.ask(Request::MarkUnread { id, folder });
            self.show_unread(id, true);
        }
    }

    /// Le volet de lecture.
    fn reader_pane(&mut self, ui: &mut egui::Ui) {
        fill_panel(ui);
        if self.shows_the_next(ui) {
            return;
        }
        if let Some(error) = &self.open_error {
            ui.colored_label(ui.visuals().error_fg_color, format!("✖ {error}"));
            ui.add_space(8.0);
            if let Some(id) = self.selected
                && ui.button("Réessayer").clicked()
            {
                self.open_message(id, false);
            }
            return;
        }
        if self.message.is_none() {
            if self.opening {
                ui.weak("Ouverture…");
            }
            return;
        }

        if self.parts.is_previewing() {
            let enabled = self.acts_on_shown();
            let drawn =
                ui.add_enabled_ui(enabled, |ui| self.parts.preview(ui, reading::spoken_links));
            if let Some(url) = drawn.inner {
                self.follow_in_piece(&url);
            }
            return;
        }

        // **Emprunté, pas cloné.** La première version faisait `self.message.clone()` à chaque
        // image pour contourner l'emprunt : jusqu'à deux mégaoctets de corps HTML recopiés
        // soixante fois par seconde. Le `take` sort la valeur de `self` le temps du dessin et la
        // remet ensuite, ce qui coûte deux déplacements de pointeur.
        // Lu avant de sortir le message : pendant qu'un autre s'ouvre, celui qu'on voit encore
        // ne reçoit aucun geste.
        let frozen = !self.acts_on_shown();
        let message = self.message.take();
        let body = std::mem::take(&mut self.body);
        let mut to_open = None;
        let mut more = false;
        let mut followed = None;

        if let Some(message) = &message {
            self.ask_for_page(ui, message);
            let pages = std::mem::take(&mut self.reader_scroll);
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if pages != 0.0 {
                        // Un peu moins qu'un écran : la dernière ligne lue reste en vue.
                        let height = ui.clip_rect().height() * 0.9;
                        ui.scroll_with_delta(egui::vec2(0.0, -pages * height));
                    }
                    ui.scope(|ui| {
                        ui.set_max_width(ui.available_width().min(READ_MEASURE));
                        header(ui, &message.row, Some(message), &self.names);
                    });
                    ui.add_space(6.0);
                    // **Le rendez-vous avant le corps, et pas dans les pièces jointes.** Quand
                    // un message porte une invitation, ce qu'on veut savoir est quand, où et
                    // avec qui — pas « invite.ics, 4 Kio ». Le corps d'une invitation Exchange
                    // est de toute façon un doublon en texte de ce que le fichier dit mieux.
                    if let Some(invitation) = &message.invitation {
                        appointment(ui, invitation);
                        ui.separator();
                    }
                    ui.add_space(8.0);
                    if !self.parts.is_empty() {
                        ui.add_enabled_ui(!frozen, |ui| self.parts.panel(ui));
                        ui.add_space(8.0);
                    }
                    if image_banner(ui, message, self.images_shown) {
                        ui.add_space(8.0);
                    }
                    // **La colonne de lecture.** Bornée pour le corps seul : le volet, lui,
                    // garde la largeur qu'on lui a donnée.
                    self.body_notes(ui, message);
                    if self.page.is_shown() {
                        followed = self
                            .page
                            .show(ui, |links| reading::spoken_links(links, &body));
                    } else {
                        ui.scope(|ui| {
                            ui.set_max_width(ui.available_width().min(READ_MEASURE));
                            if body.is_empty() {
                                // Pas de partie HTML : le texte tel que le service l'a extrait.
                                ui.label(
                                    egui::RichText::new(&message.body)
                                        .size(BODY_TEXT)
                                        .line_height(Some(line_height(BODY_TEXT))),
                                );
                            } else {
                                // **Le corps est borné, contrairement à la liste qui est virtualisée.**
                                // Un bloc n'a pas de hauteur fixe, donc `show_rows` ne s'applique pas :
                                // il faudrait mettre en page chaque bloc pour connaître sa taille, ce
                                // qui est exactement le travail qu'on veut éviter. `mailhtml::blocks`
                                // plafonne à 20 000 blocs ; les construire tous à chaque image
                                // coûterait des dizaines de millisecondes sur un mail pathologique.
                                //
                                // Le plafond est donc ici, et il est **visible** : le lecteur sait
                                // qu'il manque quelque chose et peut en demander plus.
                                let shown = self.body_shown.min(body.len());
                                followed = render_blocks(ui, &body[..shown]);
                                if shown < body.len() {
                                    ui.add_space(6.0);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.weak(format!(
                                            "{} blocs affichés sur {} —",
                                            shown,
                                            body.len()
                                        ));
                                        if ui.button("afficher la suite").clicked() {
                                            more = true;
                                        }
                                    });
                                }
                            }
                            if message.body_truncated {
                                ui.add_space(6.0);
                                ui.weak("[corps tronqué par le service]");
                            }
                        });
                    }
                    ui.scope(|ui| {
                        ui.set_max_width(ui.available_width().min(READ_MEASURE));
                        to_open = self.thread_pane(ui, message.row.id);
                    });
                });
        }

        if let Some(url) = followed {
            self.follow(&url, &body);
        }
        self.message = message;
        self.body = body;
        if more {
            self.body_shown = self.body_shown.saturating_add(BODY_STEP);
        }

        if let Some(id) = to_open {
            self.open_message(id, false);
        }
    }

    /// Les autres messages du même échange, quand il y en a : une ligne chacun, qui l'ouvre.
    ///
    /// Rendu **après** le corps et non avant : ce qu'on vient d'ouvrir est ce qu'on veut lire,
    /// et l'échange est un moyen de naviguer, pas l'objet de la page.
    fn thread_pane(&self, ui: &mut egui::Ui, current: i64) -> Option<i64> {
        let others = || self.thread.iter().filter(|it| it.id != current);
        others().next()?;
        let mut to_open = None;
        ui.add_space(20.0);
        let title = egui::RichText::new("Dans le même échange").weak();
        ui.label(title.size(SECONDARY_TEXT));
        ui.add_space(2.0);
        ui.spacing_mut().item_spacing.y = 0.0;
        for row in others() {
            if self.exchange_line(ui, row).clicked() {
                to_open = Some(row.id);
            }
        }
        to_open
    }

    /// Une ligne de l'échange : la flèche, qui, quoi, et quand. Peinte, comme celles de la liste.
    fn exchange_line(&self, ui: &mut egui::Ui, row: &dto::Row) -> egui::Response {
        const LINE: f32 = 30.0;
        const ARROW: f32 = 19.0;
        let row = &*rows::short(row);
        let size = egui::vec2(ui.available_width(), LINE);
        let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
        let who = if self.names.own(&row.from).is_some() {
            "Vous"
        } else {
            row.sender()
        };
        let date = list_date(row.date);
        response.widget_info(|| {
            let said = format!("Ouvrir {who}, {}, {date}", row.subject);
            egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), said)
        });
        // Un échange de plusieurs centaines de messages ne met en page que ce qui se voit.
        if !ui.is_rect_visible(rect) {
            return response;
        }
        let none = egui::CornerRadius::ZERO;
        let over = response.hovered() || response.has_focus();
        let down = response.is_pointer_button_down_on();
        if let Some(fill) = theme::row_ground(ui.ctx(), false, over, down) {
            ui.painter().rect_filled(rect, none, fill);
        }
        // Le fond du survol, seul, ne se distingue pas du volet : 1,1 pour 3 demandés.
        if response.has_focus() {
            let edge = egui::Stroke::new(2.0, theme::accent(ui.ctx()));
            ui.painter()
                .rect_stroke(rect, none, edge, egui::StrokeKind::Inside);
        }
        let (strong, weak) = (
            ui.visuals().strong_text_color(),
            ui.visuals().weak_text_color(),
        );
        let small = egui::FontId::proportional(theme::SMALL_SIZE);
        let date = ui.painter().layout_no_wrap(date, small, weak);
        let right = rect.right() - date.size().x;
        rows::put(ui, rect, right, date, weak);
        let left = rect.left() + ARROW;
        let bold = theme::strong_font(ui.ctx(), theme::BODY_SIZE);
        let name = rows::cut(ui, who, bold, strong, (right - left) / 2.0);
        let subject = left + name.size().x + 10.0;
        rows::put(ui, rect, left, name, strong);
        let body = egui::FontId::proportional(theme::BODY_SIZE);
        let said = rows::cut(ui, &row.subject, body, weak, right - subject - 12.0);
        rows::put(ui, rect, subject, said, weak);
        column::triangle(
            ui.painter(),
            egui::pos2(rect.left() + 5.0, rect.center().y),
            false,
            weak,
        );
        let line = ui.visuals().widgets.noninteractive.bg_stroke;
        ui.painter()
            .hline(rect.x_range(), rect.bottom() - 0.5, line);
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    }

    /// Pendant qu'un message s'ouvre : le sien, dès que ça dure (DESIGN §3.8). Rend vrai si le
    /// volet est à lui.
    ///
    /// L'ancien reste [`HANDOVER`] à l'écran, sans actions : le retirer tout de suite ferait
    /// clignoter le volet à chaque J. Au-delà, on croirait lire celui qu'on a choisi.
    ///
    /// On compare ce qui est **choisi** à ce qui est montré, et pas `opening`.
    fn shows_the_next(&mut self, ui: &mut egui::Ui) -> bool {
        let Some(wanted) = self.selected.filter(|_| {
            self.message.is_some() && self.open_error.is_none() && !self.acts_on_shown()
        }) else {
            self.behind = None;
            return false;
        };
        let since = *self.behind.get_or_insert_with(Instant::now);
        let rest = HANDOVER.saturating_sub(since.elapsed());
        if !rest.is_zero() {
            ui.ctx().request_repaint_after(rest);
            return false;
        }
        let mut rows = self.visible().iter().chain(&self.thread);
        if let Some(row) = rows.find(|row| row.id == wanted) {
            header(ui, row, None, &self.names);
            ui.add_space(8.0);
        }
        ui.weak("Ouverture…");
        true
    }

    /// Vrai quand le message affiché est celui qu'on a choisi et qu'aucune ouverture n'a échoué.
    ///
    /// Pendant qu'un autre s'ouvre, l'ancien reste à l'écran : « R » lui aurait répondu.
    fn acts_on_shown(&self) -> bool {
        self.open_error.is_none()
            && self
                .message
                .as_ref()
                .is_some_and(|it| self.selected == Some(it.row.id))
    }

    /// Les raccourcis clavier.
    ///
    /// `j`/`k` et les flèches pour se déplacer, `Entrée` pour ouvrir, `/` ou Ctrl+F pour chercher,
    /// `Échap` pour revenir au dossier. Les mêmes que la liste du front web.
    fn keyboard(&mut self, ctx: &egui::Context) {
        // La taille du texte, d'où qu'on soit : trois crans, et « Ctrl 0 » pour revenir.
        let pressed = |it| ctx.input_mut(|input| input.consume_shortcut(it));
        let text = self.look.text();
        let wanted = if pressed(&zooms::ZOOM_RESET) {
            crate::look::Text::Normal
        } else if pressed(&zooms::ZOOM_IN) || pressed(&zooms::ZOOM_IN_SECONDARY) {
            text.step(1)
        } else if pressed(&zooms::ZOOM_OUT) {
            text.step(-1)
        } else {
            text
        };
        if wanted != text {
            self.look.choose_text(wanted, ctx);
        }

        // Rien quand une **saisie** a le focus : sinon taper « j » dans la recherche déplacerait
        // la sélection. Un bouton atteint par Tab, lui, ne prend que ses touches (`on_widget`).
        // Un menu ouvert prend les touches : Échap le ferme, lui et rien d'autre.
        if ctx.text_edit_focused() || egui::Popup::is_any_open(ctx) || self.is_covered() {
            return;
        }
        // AltGr+E écrit « € » : il n'archive pas.
        ctx.input_mut(crate::typed::keep_what_was_typed);
        // Les touches du lecteur visent un message : ni sous la page « Paramètres », ni à côté de ce
        // qu'on écrit.
        let writing = self.compose.is_some() || self.editor.is_some();
        if !self.pages.is_open() && !writing && !self.is_picking() && self.reading_keys(ctx) {
            return;
        }
        let on_widget = on_widget(ctx);
        // Une ligne de la liste a beau avoir le focus, les flèches changent de ligne.
        let arrows = !on_widget || self.row_focused;

        let (down, up, open, search, escape, page) = ctx.input(|input| {
            (
                input.key_pressed(egui::Key::J)
                    || (arrows && input.key_pressed(egui::Key::ArrowDown)),
                input.key_pressed(egui::Key::K)
                    || (arrows && input.key_pressed(egui::Key::ArrowUp)),
                !on_widget && input.key_pressed(egui::Key::Enter),
                // « / » demande Maj sur un clavier AZERTY, d'où le second chemin.
                input.key_pressed(egui::Key::Slash)
                    || (input.modifiers.command && input.key_pressed(egui::Key::F)),
                input.key_pressed(egui::Key::Escape),
                f32::from(i8::from(input.key_pressed(egui::Key::PageDown)))
                    - f32::from(i8::from(input.key_pressed(egui::Key::PageUp))),
            )
        });
        // La page « Paramètres » cache le courrier : rien de ce qui s'y tape ne le vise.
        if self.pages.is_open() {
            if escape {
                self.leave_page();
            }
            return;
        }
        // On écrit : seul Échap répond. Une lettre tapée à côté du texte ne range ni n'ouvre rien.
        if writing {
            self.focus_search |= search;
            // L'aperçu ouvert à côté se referme d'abord.
            if escape && !self.narrow && self.parts.is_previewing() {
                self.parts.close();
            } else if escape {
                self.step_back();
            }
            return;
        }
        // Maj et une flèche : le message d'à côté en plus.
        let delta = i32::from(down) - i32::from(up);
        if delta != 0 && self.view == View::Messages && ctx.input(|it| it.modifiers.shift_only()) {
            self.pick_next(delta > 0);
            return;
        }
        // Les gestes d'écriture, sans modificateur : une seule touche, comme `j` et `k`. Un
        // modificateur enfoncé les désactive — Ctrl+C copie, il n'écrit pas un message.
        let (write, reply, everyone, forward, toggle_read) = ctx.input(|input| {
            let plain = !input.modifiers.any();
            (
                plain && input.key_pressed(WRITE_KEY),
                plain && input.key_pressed(REPLY_KEY),
                plain && input.key_pressed(EVERYONE_KEY),
                plain && input.key_pressed(FORWARD_KEY),
                plain && input.key_pressed(UNREAD_KEY),
            )
        });

        // **Une répétition ne range rien** : « Suppr » maintenue viderait la boîte.
        let fresh = |wanted: egui::Key| {
            ctx.input(|input| {
                input.events.iter().any(|it| {
                    matches!(it, egui::Event::Key { key, pressed: true, repeat: false, modifiers, .. }
                        if *key == wanted && !modifiers.any())
                })
            })
        };
        if fresh(moving::ARCHIVE_KEY) {
            self.file_aimed(moving::Goal::Archive);
        } else if fresh(moving::TRASH_KEY) {
            self.file_aimed(moving::Goal::Trash);
        } else if fresh(moving::MOVE_KEY) {
            self.move_aimed(ctx);
        } else if fresh(picking::PICK_KEY) {
            self.ask_to_pick();
        }
        if ctx.input_mut(|it| it.consume_key(egui::Modifiers::COMMAND, egui::Key::Z)) {
            self.undo_last();
        }

        if search {
            self.focus_search = true;
        }
        // Pendant qu'on choisit, une touche ne vise ni n'ouvre le message d'en dessous.
        if self.is_picking() {
            if escape {
                self.stop_picking();
            }
            return;
        }
        if escape {
            // Échap remonte d'un cran : d'une vue vers la liste, du message vers la liste, de la
            // recherche vers le dossier.
            if self.view != View::Messages {
                self.view = View::Messages;
            } else if self.narrow && self.reader_front {
                self.reader_front = false;
            } else if !self.narrow && self.selected.is_some() {
                self.close_message();
            } else if self.results.is_some() {
                self.clear_search();
            }
        }

        let can_send = self.default_sender().is_some();
        if write && can_send {
            self.start_compose();
        }
        // Répondre porte sur le message ouvert, et seulement quand on le voit : depuis la file,
        // `r` ne doit pas répondre à un message qui n'est plus à l'écran.
        if self.view == View::Messages
            && self.reader_visible()
            && can_send
            && self.message.is_some()
        {
            if reply {
                self.start_reply(false);
            } else if everyone && self.message.as_ref().is_some_and(|it| it.to.len() > 1) {
                self.start_reply(true);
            } else if forward {
                self.start_forward();
            }
        }
        if self.view != View::Messages {
            // Les flèches et `j`/`k` parcourent la liste des messages ; dans une autre vue, elles
            // ouvriraient un message invisible.
            return;
        }
        // `u` retourne le drapeau lu du message choisi, comme le bouton du survol. Seulement
        // dans la liste, pour la même raison que les flèches.
        if toggle_read
            && self.acts_on_shown()
            && let Some(id) = self.selected
        {
            self.toggle_read(id);
        }

        // Le message qu'on lit défile, comme l'aide le dit ; il ne change pas.
        if page != 0.0 && self.reader_visible() && self.message.is_some() {
            self.reader_scroll = page;
            ctx.request_repaint();
        }

        if delta != 0 {
            let rows = self.visible();
            let position = self.place_in_list();
            let next = match position {
                Some(at) => i64::try_from(at).unwrap_or(0) + i64::from(delta),
                // Sans sélection, une flèche vers le bas prend la première ligne.
                None => 0,
            };
            let next = usize::try_from(next.max(0)).unwrap_or(0);
            if let Some(row) = rows.get(next) {
                let id = row.id;
                self.reveal = Some(id);
                self.follow_focus = self.row_focused;
                self.open_message(id, false);
            } else if next >= rows.len() {
                // Le clavier a dépassé ce qui est chargé : demander la suite plutôt que de
                // bloquer la sélection à la dernière ligne connue.
                self.request_page();
            }
        }
        if open && let Some(id) = self.selected.or(self.left_at) {
            self.open_message(id, self.images_shown);
        }
    }

    /// Fait avancer le banc de mesure d'une image.
    fn advance_bench(&mut self, ctx: &egui::Context, delta: Option<f64>, work: Option<f64>) {
        ctx.request_repaint();
        let sample = delta.zip(work);

        match self.bench_state.phase {
            Phase::Waiting => {
                // Le banc attend que le plus gros dossier soit chargé en entier : défiler sur
                // des lignes vides mesurerait un dessin qu'on n'affiche jamais.
                let biggest = self
                    .folders
                    .iter()
                    .max_by_key(|it| it.total)
                    .map(|it| it.id);
                match biggest {
                    Some(id) if self.current != Some(id) => self.open_folder(id),
                    Some(_) if self.exhausted => {
                        tracing::info!("{MARK} coquille diag {} lignes chargées", self.rows.len());
                        self.bench_state.phase = Phase::Idle;
                    }
                    // **Un dossier qu'on est en train de remplir ne se charge jamais en
                    // entier.** Chaque `Changed` relance la pagination depuis la première page
                    // — c'est correct pour l'affichage, mais ça veut dire qu'« tout chargé »
                    // n'arrive qu'une fois les écritures finies.
                    //
                    // Sans cette patience, le banc du critère 4 ne défilait donc qu'**après**
                    // la moisson, et il mesurait le critère 2 sous un autre nom. Sur le corpus
                    // réel au repos, la pagination se termine en quelques secondes et cette
                    // borne ne change rien.
                    Some(_)
                        if self.started.elapsed() > LOAD_PATIENCE
                            && self.rows.len() >= MIN_SCROLL_ROWS =>
                    {
                        tracing::info!(
                            "{MARK} coquille diag {} lignes chargées, pagination inachevée : \
                             le store est en cours d'écriture",
                            self.rows.len()
                        );
                        self.bench_state.phase = Phase::Idle;
                    }
                    Some(_) => self.request_page(),
                    None => {}
                }
            }
            Phase::Idle => {
                if let Some(sample) = sample {
                    self.bench_state.idle.push(sample);
                }
                if self.bench_state.idle.len() >= IDLE_FRAMES {
                    self.bench_state.phase = Phase::Scrolling;
                }
            }
            Phase::Scrolling => {
                if let Some(sample) = sample {
                    self.bench_state.scrolling.push(sample);
                }
                let distance = self.list_height();
                #[allow(clippy::cast_precision_loss)]
                let step = distance / SCROLL_FRAMES as f32;
                self.bench_state.offset += step;
                if self.bench_state.scrolling.len() >= SCROLL_FRAMES {
                    self.report_bench();
                    self.bench_state.phase = Phase::Done;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            // Les deux phases de la coupure appartiennent au banc du critère 9.
            Phase::WaitingDown | Phase::Probing | Phase::Opening | Phase::Typing => {}
            Phase::Pasting | Phase::AfterPaste | Phase::Done => {}
        }
    }

    /// Le banc du critère 5 : ouvrir un message depuis la liste, et chronométrer jusqu'au
    /// dessin.
    ///
    /// ## Ce que l'API ne mesurait pas
    ///
    /// Le critère 5 était relevé côté démon : 4,31 ms pour `messages.get` sur un corps HTML.
    /// C'est la moitié du trajet. L'autre moitié est ce que le critère dit vraiment —
    /// « ouverture d'un message **depuis la liste** » — et elle contient le passage par le fil
    /// d'API, le découpage du corps en blocs, et la mise en page de ces blocs.
    ///
    /// ## Où commence et où s'arrête le chronomètre
    ///
    /// Il part au moment où la demande est émise, comme si l'utilisateur venait de cliquer, et
    /// il s'arrête à la fin de l'image où le corps a été mis en page. La présentation à l'écran
    /// — le `present` et l'attente de la synchronisation verticale — n'y est pas.
    ///
    /// **C'est la même convention que le critère 2**, qui compte le travail par image et non la
    /// cadence du compositeur, et pour la même raison : ce qui est mesurable est ce dont on
    /// répond. Un budget de 50 ms laisse de toute façon trois images de marge à 60 Hz.
    ///
    /// ## Ce qui rendrait le relevé faux
    ///
    /// Ouvrir deux fois le même message : le deuxième passage lit un blob déjà décompressé et
    /// un cache de pages chaud. Le banc ouvre donc **trente messages distincts**, et compte les
    /// blocs dessinés — un p95 flatteur obtenu sur des messages vides se verrait à ce chiffre.
    /// La première ouverture est rapportée à part : elle paie ce que les suivantes trouvent
    /// déjà chaud.
    fn advance_open(&mut self, ctx: &egui::Context) {
        ctx.request_repaint();

        match self.bench_state.phase {
            // Une page suffit : trente ouvertures se prennent dans les cent premières lignes.
            Phase::Waiting => {
                let biggest = self
                    .folders
                    .iter()
                    .max_by_key(|it| it.total)
                    .map(|it| it.id);
                match biggest {
                    Some(id) if self.current != Some(id) => self.open_folder(id),
                    Some(_) if self.rows.len() >= OPEN_SAMPLES => {
                        self.bench_state.phase = Phase::Opening;
                    }
                    Some(_) if self.exhausted => {
                        tracing::warn!(
                            "{MARK} coquille diag {} lignes seulement : banc invalide",
                            self.rows.len()
                        );
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    Some(_) => self.request_page(),
                    None => {}
                }
            }
            Phase::Opening => {
                match self.bench_state.open_target {
                    // Une ouverture est en vol. `absorb` a tourné avant `panes` dans cette
                    // image : si le message attendu est là et que rien n'est plus en vol, son
                    // corps vient d'être mis en page, ici, à l'instant.
                    Some(target) => {
                        // Chaque image passée à attendre est comptée, celle-ci comprise. Une
                        // ouverture servie à l'image suivante vaut donc 1.
                        self.bench_state.open_waited += 1;
                        if self.opening {
                            return;
                        }
                        let drawn = self
                            .message
                            .as_ref()
                            .is_some_and(|it| it.row.id == target && !self.body.is_empty());
                        if let Some(at) = self.bench_state.open_at {
                            if drawn {
                                self.bench_state
                                    .opens
                                    .push(at.elapsed().as_secs_f64() * 1000.0);
                                self.bench_state.open_blocks += self.body.len();
                                #[allow(clippy::cast_precision_loss)]
                                self.bench_state
                                    .open_frames
                                    .push(self.bench_state.open_waited as f64);
                            } else {
                                // Ni corps ni message : rien n'a été dessiné, donc il n'y a pas
                                // de délai d'affichage. Compté, pas mélangé.
                                self.bench_state.open_empty += 1;
                            }
                        }
                        self.bench_state.open_at = None;
                        self.bench_state.open_target = None;
                    }
                    // Rien en vol : lancer la suivante, ou refermer.
                    None => {
                        let done = self.bench_state.opens.len() + self.bench_state.open_empty;
                        match self.rows.get(self.bench_state.open_index).map(|it| it.id) {
                            Some(id) if done < OPEN_SAMPLES => {
                                self.bench_state.open_index += 1;
                                self.bench_state.open_target = Some(id);
                                self.bench_state.open_at = Some(Instant::now());
                                self.bench_state.open_waited = 0;
                                self.open_message(id, false);
                            }
                            _ => {
                                self.report_open();
                                self.bench_state.phase = Phase::Done;
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                        }
                    }
                }
            }
            Phase::Idle | Phase::Scrolling | Phase::WaitingDown | Phase::Probing => {}
            Phase::Typing | Phase::Pasting | Phase::AfterPaste | Phase::Done => {}
        }
    }

    /// Le banc du **critère 5 de la phase 3** : taper dans l'éditeur de signature livré.
    ///
    /// ## Pourquoi il existe alors que la sonde a déjà répondu
    ///
    /// La sonde `mail-spike-richtext` a mesuré la **faisabilité** : un modèle simple met en page
    /// 9 800 glyphes en quatorze microsecondes. Elle ne mesurait pas l'éditeur, qui n'existait
    /// pas — ni son layouter, ni le rattrapage du document sur le tampon à chaque image, ni le
    /// `TextEdit` qui gère curseur et sélection par-dessus. Ce banc mesure ce qui est livré.
    ///
    /// ## Les trois régimes, et ce que chacun dit
    ///
    /// - **au repos** — l'éditeur est ouvert sur 200 lignes stylées, rien ne bouge. `egui` met
    ///   en cache la mise en page d'un `LayoutJob` par son empreinte : ce régime doit donc être
    ///   quasi gratuit, et s'il ne l'est pas, c'est que le layouter reconstruit un job différent
    ///   à chaque image — et le relevé de frappe ne voudrait plus rien dire ;
    /// - **en frappe** — un caractère inséré au milieu du tampon par image. C'est le pire cas
    ///   réel : le texte change, donc l'empreinte change, donc les 200 lignes sont remises en
    ///   page. C'est ce régime que le critère borne ;
    /// - **après un collage** de 50 Ko de HTML — le second régime du critère, celui qui demande
    ///   que l'interface ne fige pas.
    ///
    /// Les contrôles vont dans le relevé, parce que sans eux il est plausible et pas
    /// interprétable : le nombre de glyphes et le nombre d'intervalles stylés. Un p95 obtenu sur
    /// trois lignes serait indiscernable d'un vrai.
    fn advance_signature(&mut self, ctx: &egui::Context, delta: Option<f64>, work: Option<f64>) {
        ctx.request_repaint();
        let sample = delta.zip(work);

        match self.bench_state.phase {
            Phase::Waiting => {
                self.editor = Some(crate::signature::Editor::for_bench(SIGNATURE_LINES));
                self.bench_state.phase = Phase::Idle;
            }
            Phase::Idle => {
                if let Some(sample) = sample {
                    self.bench_state.idle.push(sample);
                }
                if self.bench_state.idle.len() >= IDLE_FRAMES {
                    self.bench_state.phase = Phase::Typing;
                }
            }
            Phase::Typing => {
                if let Some(sample) = sample {
                    self.bench_state.scrolling.push(sample);
                }
                if let Some(editor) = self.editor.as_mut() {
                    // Un caractère accentué : sur un corpus français, c'est le cas ordinaire, et
                    // c'est celui dont les frontières d'octets coûtent quelque chose.
                    editor.type_in_the_middle('é');
                }
                if self.bench_state.scrolling.len() >= SIGNATURE_FRAMES {
                    self.bench_state.phase = Phase::Pasting;
                }
            }
            Phase::Pasting => {
                // Le coût de la conversion, mesuré directement : c'est le travail que le collage
                // ajoute, et il ne dépend pas de la cadence de l'écran.
                let html = pasted_html();
                let at = Instant::now();
                if let Some(editor) = self.editor.as_mut() {
                    editor.paste(&html);
                }
                self.bench_state.paste_ms = Some(at.elapsed().as_secs_f64() * 1000.0);
                self.bench_state.paste_bytes = html.len();
                self.bench_state.phase = Phase::AfterPaste;
            }
            Phase::AfterPaste => {
                // Les images **après** le collage : c'est là que se joue « ne doit pas figer ».
                // La conversion est finie ; ce qui reste est la mise en page du document collé.
                if let Some(sample) = sample {
                    self.bench_state.after_paste.push(sample);
                }
                if self.bench_state.after_paste.len() >= IDLE_FRAMES {
                    self.report_signature();
                    self.bench_state.phase = Phase::Done;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            Phase::Scrolling
            | Phase::WaitingDown
            | Phase::Probing
            | Phase::Opening
            | Phase::Done => {}
        }
    }

    /// Écrit le relevé du critère 5 de la phase 3.
    fn report_signature(&self) {
        let typing: Vec<f64> = self.bench_state.scrolling.iter().map(|it| it.0).collect();
        let work: Vec<f64> = self.bench_state.scrolling.iter().map(|it| it.1).collect();
        let idle: Vec<f64> = self.bench_state.idle.iter().map(|it| it.0).collect();
        let after: Vec<f64> = self.bench_state.after_paste.iter().map(|it| it.0).collect();
        let after_work: Vec<f64> = self.bench_state.after_paste.iter().map(|it| it.1).collect();
        let (glyphes, styles) = self
            .editor
            .as_ref()
            .map_or((0, 0), |it| (it.glyphs(), it.styles()));

        tracing::info!(
            "{MARK} coquille critere=5p3 lignes={SIGNATURE_LINES} images={} glyphes={glyphes} \
             styles={styles} repos={:.2} p50={:.2} p95={:.2} pire={:.2} travail_p50={:.2} \
             travail_p95={:.2} travail_pire={:.2} collage_octets={} collage={:.2} \
             apres_p95={:.2} apres_pire={:.2} apres_travail_p95={:.2}",
            typing.len(),
            percentile(&idle, 0.5),
            percentile(&typing, 0.5),
            percentile(&typing, 0.95),
            percentile(&typing, 1.0),
            percentile(&work, 0.5),
            percentile(&work, 0.95),
            percentile(&work, 1.0),
            self.bench_state.paste_bytes,
            self.bench_state.paste_ms.unwrap_or(0.0),
            percentile(&after, 0.95),
            percentile(&after, 1.0),
            percentile(&after_work, 0.95),
        );
    }

    /// Écrit le relevé du critère 5.
    fn report_open(&self) {
        let opens = &self.bench_state.opens;
        let served = &self.bench_state.open_served;
        let frames = &self.bench_state.open_frames;
        tracing::info!(
            "{MARK} coquille critere=5 ouvertures={} vides={} blocs={} premiere={:.2} \
             p50={:.2} p95={:.2} pire={:.2} service_premiere={:.2} service_p50={:.2} \
             service_p95={:.2} service_pire={:.2} images_p50={:.1} images_pire={:.1}",
            opens.len(),
            self.bench_state.open_empty,
            self.bench_state.open_blocks,
            opens.first().copied().unwrap_or(0.0),
            percentile(opens, 0.5),
            percentile(opens, 0.95),
            percentile(opens, 1.0),
            served.first().copied().unwrap_or(0.0),
            percentile(served, 0.5),
            percentile(served, 0.95),
            percentile(served, 1.0),
            percentile(frames, 0.5),
            percentile(frames, 1.0),
        );
    }

    /// Le banc du critère 9 : charger, subir la coupure, vérifier ce qui marche encore.
    ///
    /// ## Ce qu'il vérifie exactement
    ///
    /// Le critère dit : « la liste déjà chargée reste défilable, la recherche et l'ouverture
    /// d'un message échouent proprement avec un état visible, rien ne gèle et rien ne ment ».
    /// Chacun de ces quatre mots se mesure :
    ///
    /// 1. **déjà chargée** — le banc charge un bon millier de lignes avant la coupure ;
    /// 2. **reste défilable** — il défile 600 images après la coupure et relève le travail par
    ///    image, comme le banc du critère 2 ;
    /// 3. **échouent proprement** — il tente une ouverture et une recherche, et classe les
    ///    deux réponses : `echec_propre`, `refus`, ou `servi` ;
    /// 4. **rien ne gèle** — si l'interface bloquait, aucune de ces images n'existerait et le
    ///    relevé ne sortirait pas.
    ///
    /// La coupure elle-même est faite par l'outillage, qui tue le démon en voyant le jalon
    /// `etape=charge`. C'est le seul moyen honnête : un service qu'on coupe soi-même de
    /// l'intérieur ne prouve rien.
    fn advance_offline(&mut self, ctx: &egui::Context, delta: Option<f64>, work: Option<f64>) {
        /// Lignes chargées avant la coupure. Assez pour que le défilement porte sur du vrai
        /// contenu, pas assez pour que le chargement domine la durée du banc.
        const ROWS: usize = 1_000;

        ctx.request_repaint();
        let sample = delta.zip(work);

        match self.bench_state.phase {
            Phase::Waiting => {
                let biggest = self
                    .folders
                    .iter()
                    .max_by_key(|it| it.total)
                    .map(|it| it.id);
                match biggest {
                    Some(id) if self.current != Some(id) => self.open_folder(id),
                    Some(_) if self.rows.len() >= ROWS || self.exhausted => {
                        // L'outillage attend ce jalon pour couper le service.
                        tracing::info!("{MARK} coquille etape=charge lignes={}", self.rows.len());
                        self.bench_state.phase = Phase::WaitingDown;
                    }
                    Some(_) => self.request_page(),
                    None => {}
                }
            }
            Phase::WaitingDown => {
                // L'abonnement découvre la coupure tout seul, en deux secondes au plus.
                if self.offline.is_some() {
                    let target = self.rows.first().map(|row| row.id);
                    self.bench_state.phase = Phase::Probing;
                    if let Some(id) = target {
                        self.ask_open(id, false);
                    } else {
                        self.probe.open = Some("aucune ligne");
                    }
                    self.searching = Some("facture".to_owned());
                    self.ask_search("facture".to_owned());
                }
            }
            Phase::Probing => {
                if self.probe.complete() {
                    // Les séries repartent de zéro : ce qui compte est le défilement **après**
                    // la coupure.
                    self.bench_state.idle.clear();
                    self.bench_state.scrolling.clear();
                    self.bench_state.phase = Phase::Scrolling;
                }
            }
            Phase::Scrolling => {
                if let Some(sample) = sample {
                    self.bench_state.scrolling.push(sample);
                }
                // Le défilement porte sur ce qui est **chargé**, pas sur le total du dossier :
                // le critère parle de ce qui est en cache.
                let distance = self.list_height();
                #[allow(clippy::cast_precision_loss)]
                let step = distance / SCROLL_FRAMES as f32;
                self.bench_state.offset += step;
                if self.bench_state.scrolling.len() >= SCROLL_FRAMES {
                    self.report_offline();
                    self.bench_state.phase = Phase::Done;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            Phase::Idle | Phase::Opening | Phase::Done => {}
            Phase::Typing | Phase::Pasting | Phase::AfterPaste => {}
        }
    }

    /// Écrit le relevé du critère 9.
    fn report_offline(&self) {
        let deltas: Vec<f64> = self.bench_state.scrolling.iter().map(|it| it.0).collect();
        let work: Vec<f64> = self.bench_state.scrolling.iter().map(|it| it.1).collect();

        tracing::info!(
            "{MARK} coquille critere=9 lignes={} images={} hors_ligne={} ouverture={} \
             recherche={} p50={:.2} p95={:.2} travail_p50={:.2} travail_p95={:.2} \
             travail_pire={:.2}",
            self.rows.len(),
            deltas.len(),
            u8::from(self.offline.is_some()),
            self.probe.open.unwrap_or("sans réponse"),
            self.probe.search.unwrap_or("sans réponse"),
            percentile(&deltas, 0.5),
            percentile(&deltas, 0.95),
            percentile(&work, 0.5),
            percentile(&work, 0.95),
            percentile(&work, 1.0),
        );
    }

    /// Écrit le relevé du critère 2, dans le format des sondes.
    fn report_bench(&self) {
        let deltas: Vec<f64> = self.bench_state.scrolling.iter().map(|it| it.0).collect();
        let work: Vec<f64> = self.bench_state.scrolling.iter().map(|it| it.1).collect();
        let idle_deltas: Vec<f64> = self.bench_state.idle.iter().map(|it| it.0).collect();
        let idle_work: Vec<f64> = self.bench_state.idle.iter().map(|it| it.1).collect();

        tracing::info!(
            "{MARK} coquille critere=2 lignes={} images={} changements={} repos={:.2} \
             p50={:.2} p95={:.2} pire={:.2} travail_repos={:.2} travail_p50={:.2} \
             travail_p95={:.2} travail_pire={:.2}",
            self.rows.len(),
            deltas.len(),
            self.bench_state.changed_while_scrolling,
            percentile(&idle_deltas, 0.5),
            percentile(&deltas, 0.5),
            percentile(&deltas, 0.95),
            percentile(&deltas, 1.0),
            percentile(&idle_work, 0.5),
            percentile(&work, 0.5),
            percentile(&work, 0.95),
            percentile(&work, 1.0),
        );
    }
}

/// Le percentile d'une série, par interpolation basse.
///
/// Une série vide rend zéro : un banc qui n'a rien relevé doit sortir un chiffre qu'on
/// reconnaît comme absent, pas paniquer sur un index.
fn percentile(series: &[f64], fraction: f64) -> f64 {
    if series.is_empty() {
        return 0.0;
    }
    let mut sorted = series.to_vec();
    sorted.sort_by(f64::total_cmp);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let rank = ((fraction * sorted.len() as f64) as usize).min(sorted.len() - 1);
    sorted[rank]
}

/// La ligne qui dit pourquoi la recherche par le sens n'a pas répondu, et comment l'obtenir.
///
/// Rien quand elle a répondu : une ligne qui dirait « tout va bien » au-dessus de chaque recherche
/// serait du bruit, et le bruit apprend à ne plus lire la ligne le jour où elle compte. La phrase
/// et le geste viennent du démon ; cette fonction ne les compose pas, elle les montre.
///
/// Aucune commande ne s'y affiche : voir [`crate::plain`].
fn semantic_banner(ui: &mut egui::Ui, semantic: &dto::Semantic) {
    use dto::SemanticState as State;
    match semantic.state {
        State::Ready | State::Disabled => {}
        State::Working | State::Starting => {
            ui.weak(&semantic.sentence);
        }
        State::ModelAbsent | State::NeedsPass | State::Unavailable => {
            let text = egui::RichText::new(&semantic.sentence).color(ui.visuals().warn_fg_color);
            ui.add(egui::Label::new(text).wrap());
        }
    }
}

/// L'en-tête d'un message ouvert.
fn header(
    ui: &mut egui::Ui,
    row: &dto::Row,
    message: Option<&dto::Message>,
    names: &crate::names::Names,
) {
    let row = &*rows::short(row);
    ui.add_space(4.0);
    // Deux lignes au plus, puis élidé : egui met alors le sujet entier en infobulle.
    let mut subject = egui::text::LayoutJob::default();
    egui::RichText::new(&row.subject)
        .strong()
        .size(SUBJECT_TEXT)
        .line_height(Some(28.0))
        .append_to(
            &mut subject,
            ui.style(),
            egui::FontSelection::Default,
            egui::Align::BOTTOM,
        );
    subject.wrap.max_rows = 2;
    ui.add(egui::Label::new(subject).wrap());
    ui.add_space(8.0);
    // Le nom en clair, l'adresse en gris, la date à droite : on lit d'abord **qui**, et
    // l'adresse sert à vérifier — c'est elle qu'un hameçonnage imite mal.
    //
    // La date est posée **d'abord**, à droite, et l'expéditeur prend ce qui reste en se
    // tronquant : posée après, elle se dessinait par-dessus une adresse longue dès que le volet
    // était étroit.
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let date = ui.label(
                egui::RichText::new(header_date(row.date))
                    .size(SECONDARY_TEXT)
                    .weak(),
            );
            // Le dossier se vérifie, il ne se lit pas à chaque message : au survol de la date.
            if let Some(message) = message.filter(|it| !it.folders.is_empty()) {
                let paths: Vec<&str> = message.folders.iter().map(|it| it.path.as_str()).collect();
                date.on_hover_text(format!("dans {}", paths.join(", ")));
            }
            ui.with_layout(
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| match honest_name(row.from_name.as_deref(), &row.from) {
                    Some(name) => {
                        ui.add(egui::Label::new(bold(ui, name)).truncate());
                        ui.add(egui::Label::new(egui::RichText::new(&row.from).weak()).truncate())
                            .on_hover_text(&row.from);
                    }
                    None => {
                        ui.add(egui::Label::new(bold(ui, &row.from)).truncate())
                            .on_hover_text(&row.from);
                    }
                },
            );
        });
    });
    if let Some(message) = message.filter(|it| !it.to.is_empty()) {
        recipients(ui, message, names);
    }
    // Un expéditeur connu et une réponse qui part ailleurs : le ressort de bien des hameçonnages,
    // et le fonctionnement ordinaire d'une liste. On le dit, sans juger.
    let asked = message.map(answers_of).filter(Answers::elsewhere);
    if let Some(asked) = asked {
        ui.add_space(4.0);
        // Les adresses seules : le nom que le message leur donne peut en imiter une autre.
        let text = format!("Les réponses iront à {}", asked.said());
        let text = egui::RichText::new(text).size(SECONDARY_TEXT);
        ui.add(egui::Label::new(text.color(theme::warn(ui.ctx()))).wrap());
    }
}

/// Le message demande une réponse ailleurs que chez son expéditeur.
fn answers_elsewhere(message: &dto::Message) -> bool {
    answers_of(message).elsewhere()
}

/// Où le message demande que la réponse aille, sans les noms qu'il y met.
struct Answers<'a> {
    from: &'a str,
    /// Les premières, chacune une fois.
    to: Vec<String>,
    /// Il en reste, qu'on n'a pas lues.
    more: bool,
}

fn answers_of(message: &dto::Message) -> Answers<'_> {
    Answers::read(&message.row.from, message.reply_to.iter())
}

impl<'a> Answers<'a> {
    /// Se recompose à chaque image, et un `Reply-To` peut porter cent mille adresses : on n'en lit que
    /// les premières. **Ce qui n'est pas lu se dit** — l'adresse qu'on n'attend pas peut s'y cacher.
    fn read<'m>(from: &'a str, mut asked: impl Iterator<Item = &'m String>) -> Self {
        let mut to: Vec<String> = Vec::new();
        for mailbox in asked.by_ref().take(ANSWERS_READ) {
            let address = addresses::one(mailbox).1;
            if !to.iter().any(|it| addresses::same_mailbox(it, &address)) {
                to.push(address);
            }
        }
        let more = asked.next().is_some();
        Self { from, to, more }
    }

    /// Celle qu'on n'attend pas, parmi les lues.
    fn unexpected(&self) -> Option<&String> {
        self.to
            .iter()
            .find(|it| !it.eq_ignore_ascii_case(self.from))
    }

    fn elsewhere(&self) -> bool {
        self.more || self.unexpected().is_some()
    }

    fn said(&self) -> String {
        let shown = self.to.iter().take(ANSWERS_SHOWN);
        let shown: Vec<_> = shown.map(|it| elide_address(it, ADDRESS_MAX)).collect();
        let shown = shown.join(", ");
        match self.to.len().saturating_sub(ANSWERS_SHOWN) {
            _ if self.more => format!("{shown} et à beaucoup d'autres adresses"),
            0 => shown,
            rest => format!(
                "{shown} et à {}",
                plural(rest, "autre adresse", "autres adresses")
            ),
        }
    }

    /// Le bouton du pied : celle qu'on n'attend pas d'abord, la réponse part à toutes.
    fn briefly(&self) -> String {
        let Some(it) = self.unexpected() else {
            return "plusieurs adresses".to_owned();
        };
        let shown = elide_address(it, 60);
        match self.to.len() {
            _ if self.more => format!("{shown} et beaucoup d'autres adresses"),
            1 => shown,
            2 => format!("{shown} et une autre adresse"),
            many => format!("{shown} et {} autres adresses", many - 1),
        }
    }
}

/// L'adresse d'un compte, pour s'y reconnaître.
fn own_address(account: &dto::Account) -> Option<String> {
    account.address.as_ref().map(|it| it.to_lowercase())
}

/// Les destinataires : trois, puis « +N autres » qui les déplie dans une hauteur bornée. Sans
/// ça, un envoi groupé repoussait le corps hors de l'écran.
fn recipients(ui: &mut egui::Ui, message: &dto::Message, names: &crate::names::Names) {
    // Le dépliage vit dans la mémoire d'egui, par message : il ne décide de rien d'autre.
    let key = egui::Id::new(("destinataires", message.row.id));
    let hidden = message.to.len().saturating_sub(RECIPIENTS_SHOWN);
    let open = hidden > 0 && ui.data(|data| data.get_temp::<bool>(key).unwrap_or(false));
    let grey = |text: String| egui::RichText::new(text).size(SECONDARY_TEXT).weak();
    let toggle = |ui: &mut egui::Ui, label: String| {
        if ui
            .add(theme::quiet(
                ui,
                egui::RichText::new(label).size(SECONDARY_TEXT),
                false,
            ))
            .clicked()
        {
            ui.data_mut(|data| data.insert_temp(key, !open));
        }
    };
    let crowd = || is_a_crowd(message);
    if open && crowd() {
        // Une foule se déplie en une adresse par ligne : seules celles qu'on voit sont mises en page,
        // et toutes se lisent en défilant.
        let font = egui::FontId::proportional(SECONDARY_TEXT);
        let height = ui.fonts_mut(|it| it.row_height(&font));
        egui::ScrollArea::vertical()
            .id_salt(key)
            .max_height(RECIPIENTS_HEIGHT)
            .show_rows(ui, height, message.to.len(), |ui, range| {
                for it in &message.to[range] {
                    ui.add(egui::Label::new(grey(elide(it, rows::LONGEST))).truncate());
                }
            });
        toggle(ui, "replier".to_owned());
    } else if open {
        egui::ScrollArea::vertical()
            .id_salt(key)
            .max_height(RECIPIENTS_HEIGHT)
            .show(ui, |ui| {
                ui.add(egui::Label::new(grey(format!("à {}", message.to.join(", ")))).wrap());
            });
        toggle(ui, "replier".to_owned());
    } else {
        ui.horizontal_wrapped(|ui| {
            let (line, full) = recipients_line(&message.to, names);
            ui.add(egui::Label::new(grey(line)).wrap())
                .on_hover_text(full);
            if hidden > 0 {
                toggle(ui, format!("+{}", plural(hidden, "autre", "autres")));
            }
        });
    }
}

/// La ligne repliée, et ce que son survol montre : les mêmes personnes, adresses entières.
///
/// **« vous » d'abord**, et par quel compte quand il y en a plusieurs : c'est ce qu'on cherche,
/// et l'adresse qu'on connaît le mieux. Une adresse démesurée est coupée à l'écran, jamais au
/// survol.
///
/// Notre adresse se cherche parmi les premiers seulement : la ligne se recompose à chaque image, et
/// un envoi peut porter cent mille destinataires. Au-delà, « vous » se trouve en dépliant.
fn recipients_line(to: &[String], names: &crate::names::Names) -> (String, String) {
    let mut people: Vec<(Option<String>, &String)> = to
        .iter()
        .take(RECIPIENTS_READ)
        .map(|it| {
            let you = match names.own(&addresses::one(it).1) {
                Some(account) if names.several() => Some(format!("vous ({account})")),
                Some(_) => Some("vous".to_owned()),
                None => None,
            };
            (you, it)
        })
        .collect();
    people.sort_by_key(|it| it.0.is_none());
    let all = people.len() <= RECIPIENTS_SHOWN;
    people.truncate(RECIPIENTS_SHOWN);
    let people: Vec<(String, &str)> = people
        .into_iter()
        .map(|(you, it)| {
            let shown = you.unwrap_or_else(|| {
                // Ce nom vient du message : il ne peut pas se faire passer pour nous.
                let (name, address) = addresses::one(it);
                let name = name.as_deref().map(|it| rows::start(it, rows::LONGEST));
                let shown = mailapi::sender::shown(name.as_deref(), &address);
                elide(shown, ADDRESS_MAX)
            });
            (shown, &**it)
        })
        .collect();
    let full: Vec<_> = people.iter().map(|it| rows::start(it.1, 10_000)).collect();
    let mut line: Vec<&str> = people.iter().map(|it| it.0.as_str()).collect();
    // « a, b et c » quand tout le monde y est ; « a, b, c » quand « +N autres » suit.
    let last = line.pop().filter(|_| all && !line.is_empty());
    let line = match last {
        Some(last) => format!("à {} et {last}", line.join(", ")),
        None => format!(
            "à {}",
            people
                .iter()
                .map(|it| it.0.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    (line, full.join("\n"))
}

/// Ce que le bandeau des images dit : ce qui n'a pas été chargé, et rien qui le promette.
fn banner_sentence(images: usize, trackers: usize) -> String {
    let mut parts = Vec::new();
    if images > 0 {
        parts.push(plural(
            images,
            "image distante non chargée",
            "images distantes non chargées",
        ));
    }
    if trackers > 0 {
        parts.push(plural(trackers, "traceur bloqué", "traceurs bloqués"));
    }
    parts.join(" · ")
}

/// Le bandeau des images distantes et des traceurs. Rend faux quand il n'a rien dessiné.
///
/// **Pas de bouton** : le rendu en blocs ne sait charger aucune image, et celui qui existait
/// annonçait des requêtes qui ne partaient pas.
fn image_banner(ui: &mut egui::Ui, message: &dto::Message, images_shown: bool) -> bool {
    let Some(html) = &message.html else {
        return false;
    };
    let images = if images_shown { 0 } else { html.blocked_images };
    let sentence = banner_sentence(images, html.trackers.len());
    if sentence.is_empty() {
        return false;
    }
    egui::Frame::new()
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
        .inner_margin(4)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            let text = egui::RichText::new(sentence).size(SECONDARY_TEXT).weak();
            if html.trackers.is_empty() {
                ui.label(text);
                return;
            }
            // L'hôte, jamais l'URL — `docs/PRIVACY.md`. Ce qui compte est « qui aurait été
            // prévenu », pas le jeton qui l'aurait identifié.
            let hosts: Vec<&str> = html.trackers.iter().map(|it| it.host.as_str()).collect();
            let header = egui::CollapsingHeader::new(text).id_salt(("traceurs", message.row.id));
            theme::fold(ui, header, |ui| {
                ui.add(egui::Label::new(hosts.join(", ")).wrap());
            });
        });
    true
}

/// Le bouton qui ouvre la source, avec la même étiquette partout.
///
/// Une seule fonction plutôt que trois littéraux : trois emplacements finiraient par porter
/// trois formulations, et l'utilisateur ne reconnaîtrait pas que c'est la même chose.
fn source_button(ui: &mut egui::Ui) -> egui::Response {
    // `{ }` et plus `⛭` : ce dernier se lisait comme l'engrenage des paramètres, à côté de
    // l'engrenage des paramètres.
    ui.small_button("{ } Source")
        .on_hover_text("Les octets du message, tels qu'ils sont : rien n'est décodé")
}

/// Le contenu de la fenêtre de source : les réserves, puis les en-têtes, puis le corps.
///
/// Les réserves passent **avant** ce qu'elles qualifient. Une troncature annoncée sous mille
/// lignes n'est jamais lue, et c'est pourtant elle qui dit ce que la vue ne montre pas.
fn source_body(ui: &mut egui::Ui, source: &dto::MessageSource) {
    ui.horizontal_wrapped(|ui| {
        ui.weak(mailapi::human::bytes(source.total));
        if source.invalid_sequences > 0 {
            ui.colored_label(
                theme::warn(ui.ctx()),
                format!(
                    "{} séquence(s) non UTF-8, rendues par « \u{fffd} »",
                    source.invalid_sequences
                ),
            );
        }
        if source.escaped_controls > 0 {
            ui.colored_label(
                theme::warn(ui.ctx()),
                format!(
                    "{} caractère(s) de contrôle rendus visibles",
                    source.escaped_controls
                ),
            );
        }
        if source.headers_truncated {
            ui.colored_label(theme::warn(ui.ctx()), "En-têtes tronqués");
        }
    });
    ui.separator();

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // Un `TextEdit` en lecture seule plutôt qu'un label : il donne la sélection et la
            // copie, qui sont la moitié de l'intérêt d'une vue de vérification — on veut
            // pouvoir coller un en-tête ailleurs.
            monospace(ui, &source.headers);
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(8.0);
            monospace(ui, &source.body);
            if source.body_truncated {
                ui.add_space(4.0);
                ui.colored_label(
                    theme::warn(ui.ctx()),
                    format!(
                        "Corps tronqué — le message fait {}",
                        mailapi::human::bytes(source.total)
                    ),
                );
            }
        });
}

/// Un bloc de texte à chasse fixe, sélectionnable et non modifiable.
fn monospace(ui: &mut egui::Ui, text: &str) {
    // `TextEdit` veut une `String` en écriture. La copie est refaite à chaque image depuis la
    // réponse, donc une frappe disparaît aussitôt : le champ donne la sélection et la copie
    // sans rien laisser modifier. C'est le seul moyen d'avoir l'une sans l'autre dans egui.
    let mut shown = text.to_owned();
    ui.add(
        egui::TextEdit::multiline(&mut shown)
            .font(egui::TextStyle::Monospace)
            .desired_width(f32::INFINITY)
            .interactive(true),
    )
    .named("Source du message");
}

fn render_blocks(ui: &mut egui::Ui, body: &[Block]) -> Option<String> {
    let mut previous = None;
    let mut followed = None;
    for block in body {
        if let Some(previous) = previous {
            ui.add_space(block_gap(previous, block));
        }
        previous = Some(&block.kind);
        match &block.kind {
            Kind::Rule => {
                ui.separator();
            }
            Kind::Image { alt, source } => {
                // **Annoncée, jamais chargée.** C'est la garantie de `docs/PRIVACY.md` obtenue
                // par construction : cette coquille n'a aucun code capable d'aller chercher
                // une ressource distante.
                let label = match (alt.trim().is_empty(), source) {
                    (true, Some(Source::Embedded)) => "[image embarquée]".to_owned(),
                    (true, Some(Source::Remote)) => "[image distante, non chargée]".to_owned(),
                    (true, None) => "[image bloquée]".to_owned(),
                    (false, Some(Source::Embedded)) => format!("[image : {alt}]"),
                    (false, Some(Source::Remote)) => format!("[image distante : {alt}]"),
                    (false, None) => format!("[image bloquée : {alt}]"),
                };
                ui.weak(label);
            }
            Kind::Heading(level) => {
                ui.add_space(4.0);
                let size = match level {
                    1 => 19.0,
                    2 => 17.0,
                    _ => BODY_TEXT,
                };
                followed = paragraph(ui, block, Some(size), true, 0.0).or(followed);
            }
            Kind::Quote(depth) => {
                #[allow(clippy::cast_precision_loss)]
                let indent = f32::from(*depth) * 10.0;
                followed = paragraph(ui, block, None, false, indent).or(followed);
            }
            Kind::Item { depth, ordered } => {
                let indent = f32::from(*depth) * 12.0;
                // En colonnes : les lignes suivantes restent alignées sous le texte, pas sous
                // la puce.
                ui.horizontal_top(|ui| {
                    ui.add_space(indent);
                    ui.weak(if *ordered { "—" } else { "•" });
                    let job = block_job(ui.style(), block, None, false);
                    followed = block_label(ui, block, job).or(followed.take());
                });
            }
            Kind::Pre | Kind::Paragraph => {
                followed = paragraph(ui, block, None, false, 0.0).or(followed);
            }
        }
    }
    followed
}

/// Ce qui sépare deux blocs qui se suivent. Une ligne suivante ([`Block::tight`]) touche la
/// précédente, les puces respirent un peu, le reste est un paragraphe ou une ligne vide.
fn block_gap(previous: &Kind, next: &Block) -> f32 {
    match (previous, &next.kind) {
        _ if !next.tight => 8.0,
        (Kind::Item { .. }, Kind::Item { .. }) => 2.0,
        _ => 0.0,
    }
}

/// Un bloc de texte, avec son indentation. Rend le lien cliqué.
fn paragraph(
    ui: &mut egui::Ui,
    block: &Block,
    size: Option<f32>,
    strong: bool,
    indent: f32,
) -> Option<String> {
    let job = block_job(ui.style(), block, size, strong);
    if indent > 0.0 {
        ui.horizontal_top(|ui| {
            ui.add_space(indent);
            // La barre de citation : un filet, pas une couleur de fond — la hiérarchie passe
            // par l'espacement.
            ui.weak("│");
            block_label(ui, block, job)
        })
        .inner
    } else {
        block_label(ui, block, job)
    }
}

/// Le texte d'un bloc, sélectionnable, et le lien qu'on y a cliqué.
fn block_label(ui: &mut egui::Ui, block: &Block, job: egui::text::LayoutJob) -> Option<String> {
    let width = ui.available_width();
    let response = ui.add(egui::Label::new(job.clone()).wrap());
    reading::text_link(ui, &response, block, job, width)
}

/// Les fragments d'un bloc en **un seul texte** : un `Label` par fragment laissait un trou de
/// l'espacement horizontal autour de chaque gras et de chaque lien.
///
/// Refait à chaque image : egui met en cache la mise en page, et la construction seule coûte
/// moins que les `Label` séparés qu'elle remplace.
fn block_job(
    style: &egui::Style,
    block: &Block,
    size: Option<f32>,
    strong: bool,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    for run in &block.runs {
        styled(
            run,
            size.unwrap_or(BODY_TEXT),
            strong,
            style.visuals.hyperlink_color,
        )
        .append_to(
            &mut job,
            style,
            egui::FontSelection::Default,
            egui::Align::BOTTOM,
        );
    }
    job
}

/// Vrai si un bouton ou un lien a le focus. Entrée le choisit et les flèches le quittent : ces
/// touches-là sont à lui, les lettres restent à la liste.
fn on_widget(ctx: &egui::Context) -> bool {
    ctx.memory(|memory| memory.focused().is_some())
}

/// Une ligne de texte courant a de l'air : 24 points pour 15.
fn line_height(size: f32) -> f32 {
    (size * 1.6).round()
}

/// Un nom en demi-gras.
fn bold(ui: &egui::Ui, text: &str) -> egui::RichText {
    egui::RichText::new(text)
        .font(theme::strong_font(ui.ctx(), theme::BODY_SIZE))
        .color(ui.visuals().strong_text_color())
}

/// Applique le style d'un fragment.
///
/// Un lien est souligné et coloré. Le suivre passe par [`crate::links`] : la cible se voit au
/// survol, et un clic **demande** avant d'ouvrir une adresse écrite par l'expéditeur.
fn styled(
    run: &mailhtml::blocks::Run,
    size: f32,
    strong: bool,
    link_color: egui::Color32,
) -> egui::RichText {
    let mut text = egui::RichText::new(&run.text)
        .size(size)
        .line_height(Some(line_height(size)));
    let Style {
        bold,
        italic,
        code,
        strike,
        link,
    } = &run.style;
    if *bold || strong {
        text = text.strong();
    }
    if *italic {
        text = text.italics();
    }
    if *code {
        text = text.code();
    }
    if *strike {
        text = text.strikethrough();
    }
    if link.is_some() {
        text = text.underline().color(link_color);
    }
    text
}

/// Les 50 Ko de HTML du banc de collage.
///
/// ## Pourquoi il est fabriqué et pas lu d'un fichier
///
/// Le critère parle d'« un collage de 50 Ko de HTML depuis un navigateur ». Un fichier
/// d'échantillon serait une pièce de plus à garder à jour, et surtout : ce qui coûte est le
/// **nombre de fragments stylés**, pas la provenance des octets. Le motif répété en porte trois
/// par ligne — un gras, un lien, du texte courant — ce qui donne un document dense en
/// changements de style plutôt qu'un mur de texte qui flatterait le relevé.
fn pasted_html() -> String {
    let line = "<p>Une ligne de signature avec un <b>mot en gras</b> et un \
                <a href=\"https://exemple.fr\">lien</a>, puis du texte courant.</p>";
    line.repeat(50_000 / line.len() + 1)
}

/// Un rendez-vous, dessiné comme un rendez-vous.
///
/// ## Ce que ce cadre montre, et dans quel ordre
///
/// Quand, où, avec qui — l'ordre des questions qu'on se pose en recevant une invitation. Le
/// titre d'abord, parce que c'est ce qui permet de reconnaître la réunion dont on parle.
///
/// ## Les réserves sont affichées **à côté** de l'heure, jamais à sa place
///
/// C'est la moitié du critère 6. Une invitation à heure flottante s'affiche « 14:00 » avec la
/// phrase qui dit que ce 14:00 est celui du lecteur ; une invitation sans début lisible
/// n'affiche pas d'heure du tout et dit pourquoi. La panne qu'on évite est un rendez-vous
/// affiché à une heure qui n'est pas la bonne, sans que rien ne le signale.
///
/// ## Aucune requête ne part d'ici
///
/// Les URL de l'invitation sont **listées**, pas suivies : `docs/PRIVACY.md`, règle 5. Comme
/// les liens du corps, elles sont soulignées et non cliquables — ouvrir une adresse écrite par
/// l'organisateur est une action de l'utilisateur, et elle demandera un clic explicite le jour
/// où le volet de lecture saura le faire.
fn appointment(ui: &mut egui::Ui, invitation: &dto::Invitation) {
    let annulé = invitation.kind == "annulation"
        || invitation
            .status
            .as_deref()
            .is_some_and(|it| it.eq_ignore_ascii_case("CANCELLED"));

    ui.horizontal_wrapped(|ui| {
        // Le genre de pièce, en tête : une annulation et une invitation se ressemblent trop
        // pour être distinguées par leur contenu, et les confondre fait aller à une réunion
        // qui n'a pas lieu.
        let label = if annulé {
            egui::RichText::new("✖ Annulé")
                .strong()
                .color(ui.visuals().error_fg_color)
        } else {
            egui::RichText::new(format!("📅 {}", invitation.kind)).strong()
        };
        ui.label(label);
        if let Some(summary) = &invitation.summary {
            ui.label(egui::RichText::new(rows::brief(summary, 3)).strong());
        }
    });

    egui::Grid::new("rendez-vous")
        .num_columns(2)
        .spacing([10.0, 3.0])
        .show(ui, |ui| {
            if let Some(start) = &invitation.start_wall {
                ui.weak("Quand");
                ui.vertical(|ui| {
                    // L'heure de fin sur la même ligne quand il y en a une : « de 14:00 à 15:00 »
                    // se lit d'un coup d'œil, deux lignes non.
                    let end = invitation.end_wall.as_deref();
                    let instants = (invitation.start_unix, invitation.end_unix);
                    ui.label(appointment_span(start, end, instants));
                    let offset = wall_offset(start, invitation.start_unix);
                    if let Some(zone) = &invitation.zone {
                        let zone = rows::brief(zone, 1);
                        let zone = zone_said(&zone, invitation.all_day, offset);
                        // Le fuseau est **toujours** affiché, même quand c'est le nôtre : une
                        // heure sans fuseau est ce qui fait rater un rendez-vous, et
                        // l'utilisateur n'a aucun moyen de savoir lequel a été appliqué.
                        ui.weak(zone);
                    }
                });
                ui.end_row();
            }
            if let Some(location) = &invitation.location {
                ui.weak("Où");
                ui.label(rows::brief(location, 8));
                ui.end_row();
            }
            if let Some(organizer) = &invitation.organizer {
                ui.weak("Organisé par");
                ui.label(who(organizer));
                ui.end_row();
            }
            if !invitation.attendees.is_empty() {
                ui.weak("Participants");
                ui.vertical(|ui| {
                    // Bornés : une invitation d'entreprise en porte des dizaines, et le corpus
                    // en a une à 8 150 pour 930 pièces. Le compte total est dit.
                    let shown = invitation.attendees.len().min(ATTENDEES_SHOWN);
                    for attendee in &invitation.attendees[..shown] {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(who(attendee));
                            // La réponse de chacun, en gris : c'est ce qui dit si la réunion
                            // aura du monde, et ce n'est pas ce qu'on lit en premier.
                            ui.weak(format!("— {}", attendee.answer));
                            if !attendee.required {
                                ui.weak("(optionnel)");
                            }
                        });
                    }
                    if invitation.attendees.len() > shown {
                        ui.weak(format!(
                            "… et {} autres",
                            invitation.attendees.len() - shown
                        ));
                    }
                });
                ui.end_row();
            }
            if let Some(rule) = &invitation.recurrence {
                ui.weak("Répétition");
                // **La règle telle qu'écrite, jamais interprétée.** « FREQ=WEEKLY;BYDAY=TH »
                // n'est pas joli, et c'est le prix de ne pas déduire une occurrence de travers
                // — ce qui déplacerait un rendez-vous. Traduire la règle en français est un
                // travail à part, qui commence par savoir laquelle des vingt formes on gère.
                ui.label(egui::RichText::new(rows::brief(rule, 3)).monospace().small())
                    .on_hover_text("La règle du fichier, affichée telle quelle : aucune occurrence n'est calculée.");
                ui.end_row();
            }
        });

    if !invitation.urls.is_empty() {
        ui.add_space(2.0);
        ui.weak("Liens de l'invitation (non suivis) :");
        for url in &invitation.urls {
            // Soulignés et **pas cliquables** : contrairement à ceux du corps, ils ne passent pas
            // encore par la confirmation de `crate::links`.
            ui.label(
                egui::RichText::new(elide(&rows::brief(url, 1), 110))
                    .underline()
                    .color(ui.visuals().hyperlink_color),
            )
            .on_hover_text(rows::brief(url, 1));
        }
    }

    if !invitation.caveats.is_empty() {
        ui.add_space(2.0);
        for caveat in &invitation.caveats {
            // En couleur d'avertissement, et jamais en erreur : le fichier n'est pas invalide,
            // il est incomplet. La nuance est ce qui permet à quelqu'un de demander la bonne
            // chose à l'organisateur.
            let caveat = rows::brief(caveat, 3);
            ui.colored_label(ui.visuals().warn_fg_color, format!("⚠ {caveat}"));
        }
    }

    if invitation.extra_events > 0 {
        ui.weak(format!(
            "Cette pièce porte {} rendez-vous de plus, non affichés.",
            invitation.extra_events
        ));
    }
}

/// Un participant, tel qu'on l'affiche : son nom, et son adresse quand elle ajoute quelque
/// chose.
///
/// Le nom seul ne permet pas de distinguer deux homonymes, et l'adresse seule est illisible
/// quand un nom existe. Les deux, donc — sauf quand le nom **est** l'adresse, cas fréquent des
/// serveurs qui n'envoient pas de `CN`.
fn who(person: &dto::Participant) -> String {
    let start = |it: &'_ Option<String>| -> Option<String> {
        it.as_deref().map(|it| rows::brief(it, 1).into_owned())
    };
    let (name, address) = (start(&person.name), start(&person.address));
    let address = address.as_deref();
    let name = honest_name(name.as_deref(), address.unwrap_or_default());
    match (name, address) {
        (Some(name), Some(address)) => format!("{name} <{address}>"),
        (Some(name), None) => name.to_owned(),
        (None, Some(address)) => address.to_owned(),
        (None, None) => "(inconnu)".to_owned(),
    }
}
/// L'aperçu d'une signature, telle qu'elle partira.
///
/// ## Pourquoi elle est **rendue** et pas montrée en texte brut
///
/// Parce que ce qui part porte des styles, et qu'un aperçu qui les cacherait ne dirait pas la
/// vérité sur ce que le destinataire verra. C'est la même exigence que « rien de ce qu'on ajoute
/// au message n'est invisible à l'utilisateur » : la montrer sans ses gras ni ses liens serait
/// la montrer à moitié.
///
/// La puce, elle, est **écrite** ici — « • » — là où l'éditeur ne peut que l'indenter : un
/// aperçu n'a pas de curseur à faire correspondre au texte, donc rien n'empêche d'ajouter le
/// caractère qui rend la liste lisible.
fn signature_preview(ui: &mut egui::Ui, signature: &mailhtml::rich::Document) {
    let mut at = 0usize;
    for (rank, line) in signature.text.split('\n').enumerate() {
        let start = at;
        // `+ 1` pour le saut de ligne que le découpage a consommé.
        at += line.len() + 1;
        let bullet = signature.blocks.get(rank) == Some(&mailhtml::rich::Block::Bullet);
        // Une ligne vide n'a pas de fragment : sans ce cas, les lignes blanches de la signature
        // disparaîtraient de l'aperçu alors qu'elles partent bien dans le message.
        if line.is_empty() {
            ui.label(" ");
            continue;
        }
        let at = start;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            if bullet {
                ui.weak("• ");
            }
            for fragment in signature.fragments(at, at + line.len()) {
                let mut text = egui::RichText::new(fragment.text);
                if fragment.style.bold {
                    text = text.strong();
                }
                if fragment.style.italic {
                    text = text.italics();
                }
                if fragment.style.link.is_some() {
                    // Souligné, et **pas cliquable** : la même règle que dans le volet de
                    // lecture, pour la même raison. Ici la cible a été écrite par
                    // l'utilisateur, mais un aperçu qui ouvre un navigateur serait une action
                    // déclenchée par un affichage.
                    text = text.underline().color(ui.visuals().hyperlink_color);
                }
                ui.label(text);
            }
        });
    }
}

/// L'en-tête d'une vue centrale : son titre, et à droite ce qu'elle compte.
///
/// Une seule fonction pour la liste, la file, les brouillons et l'activité : quatre en-têtes
/// écrits à la main avaient fini par en faire quatre — un titre en gras ici, aucun là.
fn view_header(ui: &mut egui::Ui, title: &str, meta: &str) {
    ui.horizontal(|ui| {
        ui.set_height(VIEW_HEADER);
        ui.label(egui::RichText::new(title).strong().size(SUBJECT_TEXT));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if !meta.is_empty() {
                ui.weak(meta);
            }
        });
    });
    ui.add_space(4.0);
}

/// Ce qu'une vue dit quand elle n'a rien à montrer : ce qui se passe, puis quoi faire.
///
/// Une zone blanche ne distingue pas « rien » de « pas encore » ni de « en panne ». La phrase
/// le fait, et la seconde dit le geste — critère 8 de la phase 3, appliqué au vide.
fn empty_state(ui: &mut egui::Ui, what: &str, hint: &str) {
    let margin = egui::Margin {
        left: 28,
        right: 28,
        top: 60,
        bottom: 0,
    };
    egui::Frame::NONE.inner_margin(margin).show(ui, |ui| {
        ui.add(egui::Label::new(egui::RichText::new(what).strong().size(SUBJECT_TEXT)).wrap());
        if !hint.is_empty() {
            ui.add_space(8.0);
            ui.add(egui::Label::new(egui::RichText::new(hint).weak()).wrap());
        }
    });
}

/// Un titre de section dans une vue.
fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(10.0);
    section_label(ui, title);
    ui.add_space(2.0);
}

/// L'intitulé d'un groupe : un compte dans la colonne de gauche, une section dans une vue.
/// Petit, gris et en gras — il range, il ne se lit pas.
fn section_label(ui: &mut egui::Ui, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .weak()
            .strong()
            .size(theme::SMALL_SIZE),
    );
}

/// L'objet d'un envoi dans la file, ou ce qui en tient lieu.
fn outgoing_subject(ui: &mut egui::Ui, line: &dto::Outgoing) {
    match line.subject.as_deref() {
        Some(subject) => {
            ui.add(egui::Label::new(subject).truncate());
        }
        None => {
            ui.weak("(sans objet)");
        }
    }
}

/// Le titre de la fenêtre de source d'un envoi : son objet, ou son numéro à défaut.
fn outgoing_title(line: &dto::Outgoing) -> String {
    line.subject
        .clone()
        .unwrap_or_else(|| format!("envoi #{}", line.id))
}

/// Un volet redimensionnable dont la largeur voulue survit au rétrécissement de la fenêtre.
///
/// egui retient la largeur **bornée** qu'il a dessinée : une petite fenêtre écrasait pour
/// toujours la largeur choisie en grand. La mémoire du volet est donc effacée à chaque image, et
/// `wanted` ne change que lorsqu'on tire la poignée. Rend vrai dans ce cas.
fn kept_panel(
    root: &mut egui::Ui,
    panel: egui::Panel,
    name: &str,
    wanted: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    contents: impl FnOnce(&mut egui::Ui),
) -> bool {
    let id = egui::Id::new(name);
    root.data_mut(|data| data.remove::<egui::PanelState>(id));
    let shown = panel
        .default_size(*wanted)
        .size_range(range)
        .show(root, contents);
    let dragged = root
        .ctx()
        .read_response(id.with("__resize"))
        .is_some_and(|grip| grip.dragged() || grip.drag_stopped());
    if dragged {
        *wanted = shown.response.rect.width();
    }
    dragged
}

/// Fait occuper au contenu d'un volet latéral toute la largeur qu'il a reçue.
///
/// **Un volet d'egui 0.36 retient la largeur de son contenu, pas celle qu'on lui a donnée** :
/// il ne garantit que le minimum de sa plage. Le lecteur tombait donc à 320 points dès qu'un
/// message ouvert était moins large que lui — et y restait, puisque la largeur retenue sert de
/// point de départ à l'image suivante.
fn fill_panel(ui: &mut egui::Ui) {
    ui.set_min_width(ui.available_width());
}

/// Une entrée de menu qui porte son raccourci clavier.
///
/// **Dans les menus seulement**, depuis le 2026-12-22. Écrites sur chaque bouton, les touches
/// s'apprenaient sans chercher — et faisaient de chaque barre une ligne de plus à déchiffrer.
/// Ailleurs, elles sont dans l'infobulle ([`with_key`]) et dans Paramètres, « Raccourcis clavier ».
///
/// Le bouton prend une [`egui::Key`] et non un texte : la même constante est lue par le clavier
/// (`keyboard`), donc un bouton ne peut pas annoncer une touche que le clavier ne sert pas.
fn keyed(text: &str, key: egui::Key) -> egui::Button<'static> {
    egui::Button::new(text.to_owned()).shortcut_text(key_hint(key.symbol_or_name()))
}

/// Une infobulle, et la touche qui fait le même geste.
fn with_key(what: &str, key: egui::Key) -> String {
    format!("{what} — touche {}", key.symbol_or_name())
}

/// Le texte d'une touche, à côté d'un libellé : en chasse fixe et plus petit, pour qu'il se lise
/// comme une touche et pas comme la fin du libellé.
fn key_hint(key: &str) -> egui::RichText {
    egui::RichText::new(key.to_owned()).monospace().small()
}

/// Le nom d'une tâche de fond, en français. Le service rend des codes — `sync`, `index` —, et
/// les afficher tels quels donnait « import — running » dans une interface française.
fn job_label(job: &dto::Job) -> String {
    match job.kind.as_str() {
        "import" => "Import",
        "index" => "Index plein texte",
        "thread" => "Fils de discussion",
        "contacts" => "Carnet d'adresses",
        "sync" => "Synchronisation",
        "follow" => "Texte des PDF joints",
        other => other,
    }
    .to_owned()
}

/// Un nombre et son nom, accordé.
fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// Une phrase qui commence par une majuscule. Les noms d'erreur du fil — « recherche »,
/// « envoi » — arrivent en minuscules, et une ligne d'état qui en commence par une se lisait
/// comme une phrase coupée.
fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// Le début de la phrase d'un envoi annulé.
const CALLED_OFF: &str = "Envoi annulé : le message est";

/// Ce que la file contient, en tête de son panneau. Un envoi refusé n'est pas « en cours », et un envoi
/// douteux est peut-être parti : il se compte à part.
fn outbox_summary(outbox: &[dto::Outgoing]) -> String {
    let open = outbox.iter().filter(|it| it.state != "sent");
    let (doubtful, open): (Vec<_>, Vec<_>) = open.partition(|it| it.doubtful);
    let open = match open.len() {
        0 => None,
        1 => Some("1 message pas encore parti".to_owned()),
        n => Some(format!("{n} messages pas encore partis")),
    };
    let doubtful = (!doubtful.is_empty()).then(|| format!("{} à vérifier", doubtful.len()));
    let all: Vec<String> = open.into_iter().chain(doubtful).collect();
    all.join(", ")
}

/// L'écran d'arrêt : un désaccord de contrat n'est pas rattrapable côté client.
fn fatal(ui: &mut egui::Ui, message: &str) {
    egui::CentralPanel::default().show(ui, |ui| {
        ui.vertical_centered(|ui| {
            ui.add_space(80.0);
            ui.label(
                egui::RichText::new("Mise à jour nécessaire")
                    .strong()
                    .size(18.0),
            );
            ui.add_space(8.0);
            ui.colored_label(ui.visuals().error_fg_color, message);
            ui.add_space(8.0);
            ui.weak("Rien n'a été lu ni écrit.");
        });
    });
}

/// Coupe une chaîne à `max` caractères, sur une frontière de caractère.
fn elide(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    text.chars()
        .take(max.saturating_sub(1))
        .chain(['…'])
        .collect()
}

/// Coupe une adresse **au milieu** : sa fin dit chez qui elle est.
fn elide_address(address: &str, max: usize) -> String {
    let count = address.chars().count();
    if count <= max {
        return address.to_owned();
    }
    let kept = max.saturating_sub(1);
    let head = kept / 3;
    let start = address.chars().take(head).chain(['…']);
    start
        .chain(address.chars().skip(count - (kept - head)))
        .collect()
}

/// L'expéditeur d'un message, tel qu'une ligne d'attribution le nomme.
///
/// Le nom **et** l'adresse quand les deux existent : le nom seul ne dit pas qui c'était
/// exactement — deux personnes portent le même — et l'adresse seule se lit mal. Un nom absent
/// ou vide laisse l'adresse seule.
fn sender_label(message: &dto::Message) -> String {
    let from = elide_address(&message.row.from, rows::LONGEST);
    match message.row.from_name.as_deref() {
        Some(name) if !name.trim().is_empty() && name != message.row.from => {
            format!("{} <{from}>", rows::start(name, rows::LONGEST))
        }
        _ => from,
    }
}

/// Ce qu'une citation peut prendre au plus, en octets.
///
/// 32 Kio : de quoi citer un fil entier, mais pas un message de 256 Kio — le plafond du corps
/// servi par le service. Une citation illimitée mettrait un quart de mégaoctet dans un champ de
/// texte qui se remet en page à chaque frappe, et le critère 5 de la phase 1 borne l'image.
///
/// La troncature est **dite dans le texte**, parce qu'elle part chez le destinataire : une
/// citation coupée en silence laisse croire que l'original s'arrêtait là.
const QUOTE_MAX: usize = 32 * 1024;

/// Le message d'origine, cité comme une réponse le cite.
///
/// La ligne d'attribution d'abord — « Le …, X a écrit : » — puis chaque ligne préfixée de
/// `> `. C'est ce que font tous les clients depuis trente ans, et ça se relit dans n'importe
/// quel lecteur, y compris en texte brut.
///
/// Deux lignes vides sont laissées **au-dessus** : c'est là que l'utilisateur écrit, et un
/// curseur placé avant la citation est ce qu'il attend.
fn quoted(message: &dto::Message) -> String {
    let who = sender_label(message);
    let mut out = format!("\n\nLe {}, {who} a écrit :\n", full_date(message.row.date));
    // Sans les adresses des liens : celui à qui l'on répond a écrit le message.
    let body = message.quote.as_ref().unwrap_or(&message.body);
    for line in quote_body(body).lines() {
        out.push_str("> ");
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Le message d'origine, présenté comme un transfert le présente.
///
/// Un bloc d'en-têtes lisible plutôt qu'une citation : celui qui reçoit un transfert veut
/// savoir de qui et de quand vient le message, et non ce que l'expéditeur en pense.
fn forwarded(message: &dto::Message) -> String {
    let mut out = String::from("\n\n-------- Message transféré --------\n");
    let who = sender_label(message);
    out.push_str(&format!("De : {who}\n"));
    out.push_str(&format!("Date : {}\n", full_date(message.row.date)));
    let subject = rows::start(&message.row.subject, rows::LONGEST);
    out.push_str(&format!("Sujet : {subject}\n"));
    if !message.to.is_empty() {
        out.push_str(&format!("À : {}\n", forwarded_to(&message.to)));
    }
    out.push('\n');
    // Les adresses des liens ne font jamais perdre une phrase : trop longues, elles restent dehors.
    match &message.quote {
        Some(plain) if message.body.len() > QUOTE_MAX => {
            out.push_str(&quote_body(plain));
            out.push_str("\n\n");
            out.push_str(mailhtml::visible::WITHOUT_LINKS);
        }
        _ => out.push_str(&quote_body(&message.body)),
    }
    out
}

/// Vrai si « à tous » en ferait un envoi groupé, ou une ligne qui fige le champ où l'on écrit.
fn is_a_crowd(message: &dto::Message) -> bool {
    message.to.len() > RECIPIENTS_CROWD || names_too_much(message)
}

/// Vrai si les destinataires, noms compris, ne tiennent pas dans un champ.
fn names_too_much(message: &dto::Message) -> bool {
    message.to.iter().map(String::len).sum::<usize>() > RECIPIENTS_CROWD * ADDRESS_MAX
}

/// Les destinataires d'un message transféré. Une foule est coupée, et la coupe est dite : elle part
/// chez quelqu'un, et une réponse à cent mille noms fige le champ où l'on écrit.
fn forwarded_to(to: &[String]) -> String {
    let whole: usize = to.iter().map(String::len).sum();
    let longest = if whole > RECIPIENTS_CROWD * ADDRESS_MAX {
        ADDRESS_MAX
    } else {
        rows::LONGEST
    };
    let shown: Vec<_> = to
        .iter()
        .take(RECIPIENTS_CROWD)
        .map(|it| short_mailbox(it, longest))
        .collect();
    let line = shown.join(", ");
    match to.len().saturating_sub(shown.len()) {
        0 => line,
        more => format!("{line} et {}", plural(more, "autre", "autres")),
    }
}

/// Une boîte à lire, de `max` signes environ : c'est son nom qu'on coupe d'abord. L'adresse est à la
/// fin, donc la première perdue par une coupe ordinaire, et c'est elle qui dit qui c'était.
fn short_mailbox(mailbox: &str, max: usize) -> std::borrow::Cow<'_, str> {
    if mailbox.chars().nth(max).is_none() {
        return mailbox.into();
    }
    let (name, address) = addresses::one(mailbox);
    let address = elide_address(&address, max);
    let room = max.saturating_sub(address.chars().count() + " <>…".chars().count());
    let name = name.filter(|_| room > 0);
    let name = name.as_deref().map(|it| rows::start(it, room));
    addresses::write(name.as_deref(), &address).into()
}

/// Le corps à citer, borné et dit quand il est coupé.
fn quote_body(body: &str) -> String {
    if body.len() <= QUOTE_MAX {
        return body.to_owned();
    }
    // Sur une frontière de caractère, sinon la troncature panique sur un accent.
    let mut cut = QUOTE_MAX;
    while cut > 0 && !body.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}\n[…] (citation tronquée)", &body[..cut])
}

/// Pourquoi un envoi est en doute, avec ce que le serveur a répondu s'il a répondu.
///
/// La réponse informe celui qui va vérifier. Elle ne tranche pas : les deux gestes restent les mêmes.
fn doubt_explained(line: &dto::Outgoing) -> String {
    let what = match &line.server_reply {
        Some(said) => format!(
            "Après avoir reçu le message entier, le serveur a répondu : « {said} ». Il l'a \
             peut-être gardé quand même."
        ),
        None => "La connexion a coupé juste après l'envoi, avant la réponse du serveur : il a \
                 peut-être le message."
            .to_owned(),
    };
    format!(
        "{what} Demandez au destinataire, ou regardez les messages envoyés chez votre \
         fournisseur : renvoyé à tort, il arrive deux fois. Puis :"
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_doubt_shows_what_the_server_said_and_never_calls_it_a_cut() {
        let mut line: dto::Outgoing = serde_json::from_value(serde_json::json!({
            "id": 1, "account": 1, "sender": "a@exemple.fr", "recipients": ["b@exemple.fr"],
            "state": "committing", "doubtful": true, "attempts": 1, "queued_at": 1,
            "last_error": "Corrigez, puis renvoyez le message.", "resendable": false,
        }))
        .unwrap();
        // Un service d'avant n'a pas le champ, et sa phrase conseille de renvoyer : elle reste tue.
        let before = doubt_explained(&line);
        assert!(
            before.contains("a coupé") && !before.contains("renvoyez"),
            "{before}"
        );
        line.server_reply = Some("554 5.7.1 non".to_owned());
        let said = doubt_explained(&line);
        assert!(said.contains("« 554 5.7.1 non »"), "{said}");
        assert!(
            !said.contains("a coupé") && said.contains("Demandez"),
            "{said}"
        );
    }

    /// Un message ouvert, tel que le service le rend.
    pub(super) fn opened(from: &str, name: Option<&str>, to: &[&str], body: &str) -> dto::Message {
        dto::Message {
            row: dto::Row {
                id: 1,
                date: 1_789_041_600,
                from: from.to_owned(),
                from_name: name.map(ToOwned::to_owned),
                subject: "Le sujet".to_owned(),
                unread: false,
                flagged: false,
                folder: None,
                score: None,
                found_by: None,
                has_attachments: false,
            },
            message_id: Some("<parent@exemple.fr>".to_owned()),
            references: Vec::new(),
            to: to.iter().map(|it| (*it).to_owned()).collect(),
            reply_to: Vec::new(),
            body: body.to_owned(),
            quote: None,
            body_truncated: false,
            html: None,
            attachments: Vec::new(),
            folders: Vec::new(),
            local_only: false,
            thread: None,
            invitation: None,
        }
    }

    #[test]
    fn a_paragraph_is_one_text_that_keeps_every_style() {
        use mailhtml::blocks::Run;
        let run = |text: &str, style: Style| Run {
            text: text.to_owned(),
            style,
        };
        let block = Block {
            quote: 0,
            marker: None,
            tight: false,
            kind: Kind::Paragraph,
            runs: vec![
                run("a ", Style::default()),
                run(
                    "gras ",
                    Style {
                        bold: true,
                        ..Style::default()
                    },
                ),
                run(
                    "penché ",
                    Style {
                        italic: true,
                        ..Style::default()
                    },
                ),
                run(
                    "code ",
                    Style {
                        code: true,
                        ..Style::default()
                    },
                ),
                run(
                    "barré ",
                    Style {
                        strike: true,
                        ..Style::default()
                    },
                ),
                run(
                    "lien",
                    Style {
                        link: Some("https://exemple.fr".into()),
                        ..Style::default()
                    },
                ),
            ],
        };
        let style = egui::Style::default();
        let job = block_job(&style, &block, None, false);
        assert_eq!(job.text, block.text(), "le texte copié est celui du bloc");
        let at = |word: &str| {
            let start = job.text.find(word).unwrap();
            &job.sections
                .iter()
                .find(|it| it.byte_range.start.0 <= start && start < it.byte_range.end.0)
                .unwrap()
                .format
        };
        assert_eq!(at("gras").color, style.visuals.strong_text_color());
        assert!(at("penché").italics);
        assert_eq!(at("code").font_id.family, egui::FontFamily::Monospace);
        assert!(at("barré").strikethrough.width > 0.0);
        assert!(at("lien").underline.width > 0.0);
        assert_eq!(at("lien").color, style.visuals.hyperlink_color);
        assert!(!at("a ").italics && at("a ").underline.width == 0.0);
    }

    #[test]
    fn the_lines_of_a_preformatted_text_stay_together() {
        let pre = mailhtml::blocks::blocks("<pre>a\nb\n\nc</pre>");
        assert!(block_gap(&pre[0].kind, &pre[1]) < 1.0);
        assert!(block_gap(&pre[1].kind, &pre[2]) > 7.0);
        let html = "<p>un <b>gras</b></p><ul><li>puce</li></ul><blockquote>cité</blockquote>\
                    <pre>a\nb</pre><hr><h1>titre</h1><img src=\"cid:x\">";
        let blocks = mailhtml::blocks::blocks(html);
        egui::__run_test_ui(|ui| assert!(render_blocks(ui, &blocks).is_none()));
    }

    /// Cent mille destinataires, ou un seul démesuré : ce qui se met en page est borné, et le dernier
    /// se lit toujours en défilant.
    #[test]
    fn an_endless_recipient_list_is_laid_out_only_where_it_shows() {
        let mut message = opened("a@exemple.invalid", None, &[], "corps");
        message.to = (0..100_000)
            .map(|it| format!("a{it}@exemple.invalid"))
            .collect();
        let shell = reading();
        let laid = |texts: &[(String, egui::Pos2)]| -> usize {
            texts.iter().map(|it| it.0.chars().count()).sum()
        };
        let mut screen = crate::settle::tests::Screen::new();
        let mut frame = |events, message: &dto::Message, open: bool| {
            screen.frame(0.1, events, |ui| {
                let key = egui::Id::new(("destinataires", message.row.id));
                ui.data_mut(|data| data.insert_temp(key, open));
                recipients(ui, message, &shell.names);
            })
        };
        let folded = frame(Vec::new(), &message, false);
        assert!(laid(&folded) < 500, "{}", laid(&folded));
        let open = frame(Vec::new(), &message, true);
        assert!(
            open.iter().any(|it| it.0.contains("a0@exemple.invalid")),
            "{open:?}"
        );
        assert!(laid(&open) < 2_000, "{}", laid(&open));
        // Jusqu'au bout de la liste.
        let last = "a99999@exemple.invalid";
        let wheel = || {
            vec![
                egui::Event::PointerMoved(egui::pos2(40.0, 40.0)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, -10_000_000.0),
                    phase: egui::TouchPhase::Move,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        let mut texts = Vec::new();
        for _ in 0..40 {
            texts = frame(wheel(), &message, true);
            assert!(laid(&texts) < 2_000, "{}", laid(&texts));
        }
        assert!(texts.iter().any(|it| it.0.contains(last)), "{texts:?}");
        // Un seul destinataire, démesuré, parmi quatre.
        message.to.truncate(4);
        message.to[0] = "x".repeat(1_000_000);
        for open in [false, true] {
            let texts = frame(Vec::new(), &message, open);
            assert!(laid(&texts) < 3 * rows::LONGEST, "{}", laid(&texts));
        }
    }

    /// Un `Reply-To` de cent mille adresses se lit à chaque image. Compté en adresses lues, pas en durée.
    #[test]
    fn an_endless_reply_to_is_read_only_at_its_start_and_says_so() {
        const FROM: &str = "a@exemple.invalid";
        let mut message = opened(FROM, None, &[], "corps");
        message.reply_to = (0..100_000)
            .map(|it| format!("\"Un nom\" <b{it}@exemple.invalid>"))
            .collect();
        let read = std::cell::Cell::new(0);
        let asked = message
            .reply_to
            .iter()
            .inspect(|_| read.set(read.get() + 1));
        let answers = Answers::read(FROM, asked);
        assert_eq!(read.get(), ANSWERS_READ + 1);
        assert!(answers.elsewhere());
        assert_eq!(
            answers.briefly(),
            "b0@exemple.invalid et beaucoup d'autres adresses"
        );
        let said = answers.said();
        assert!(said.starts_with("b0@exemple.invalid, b1@exemple.invalid, "));
        assert!(said.ends_with(" et à beaucoup d'autres adresses"), "{said}");
        assert!(said.len() < 400, "{said}");

        // Cachée derrière l'expéditeur répété, une autre adresse n'est pas passée sous silence.
        message.reply_to = vec![FROM.to_owned(); 5_000];
        message.reply_to.push("pirate@ailleurs.invalid".to_owned());
        assert!(answers_elsewhere(&message));
        assert_eq!(super::answers_of(&message).briefly(), "plusieurs adresses");
        // Le contrôle : l'expéditeur seul, répété, ne se dit pas.
        message.reply_to.truncate(ANSWERS_READ);
        assert!(!answers_elsewhere(&message));

        // Toutes lues : le compte est exact, et une adresse démesurée garde sa fin.
        message.reply_to = (0..15).map(|it| format!("c{it}@exemple.invalid")).collect();
        message.reply_to[0] = format!("{}@pirate.invalid", "x".repeat(1_000_000));
        let said = super::answers_of(&message).said();
        assert!(
            said.ends_with(", c9@exemple.invalid et à 5 autres adresses"),
            "{said}"
        );
        assert!(
            said.contains("…") && said.contains("@pirate.invalid, c1@"),
            "{said}"
        );
        assert!(said.len() < 500);
    }

    /// Ce qu'on transfère d'une foule est coupé, et le dit.
    #[test]
    fn a_forwarded_crowd_is_cut_and_said() {
        let mut message = opened(
            "a@exemple.invalid",
            None,
            &["b@c.invalid", "d@e.invalid"],
            "corps",
        );
        assert!(forwarded(&message).contains("À : b@c.invalid, d@e.invalid\n"));
        message.to = (0..100_000)
            .map(|it| format!("a{it}@exemple.invalid"))
            .collect();
        message.row.subject = "s".repeat(1_000_000);
        let text = forwarded(&message);
        assert!(
            text.contains(" et 99\u{202f}800 autres\n") || text.contains(" autres\n"),
            "{}",
            &text[..200]
        );
        assert!(text.len() < 20_000, "{}", text.len());
        assert!(text.ends_with("corps"));
    }

    /// Trop de texte dans les noms : ce sont les noms qui se coupent, et chaque adresse reste.
    #[test]
    fn a_forward_cuts_the_names_and_keeps_the_addresses() {
        let to: Vec<String> = (0..200)
            .map(|it| format!("{} <a{it}@exemple.invalid>", "é".repeat(300)))
            .collect();
        let to: Vec<&str> = to.iter().map(String::as_str).collect();
        let text = forwarded(&opened("a@exemple.invalid", None, &to, "corps"));
        for it in 0..200 {
            assert!(text.contains(&format!("é… <a{it}@exemple.invalid>")));
        }
        assert!(text.chars().count() < 200 * (ADDRESS_MAX + 10));
        // Une adresse démesurée garde sa fin.
        let long = format!("Paul <{}@pirate.invalid>", "x".repeat(1_000));
        let short = short_mailbox(&long, ADDRESS_MAX);
        assert!(short.ends_with("@pirate.invalid"), "{short}");
        assert!(short.chars().count() <= ADDRESS_MAX);
        assert_eq!(
            short_mailbox("Paul <p@c.invalid>", 120),
            "Paul <p@c.invalid>"
        );
    }

    /// Le nom de l'expéditeur est cité dans la réponse comme dans le transfert.
    #[test]
    fn an_endless_sender_does_not_fill_the_quote() {
        let name = "é".repeat(1_000_000);
        let from = format!("{}@exemple.invalid", "x".repeat(1_000_000));
        let message = opened(&from, Some(&name), &[], "corps");
        for text in [quoted(&message), forwarded(&message)] {
            assert!(text.contains("é… <x") && text.contains("@exemple.invalid>"));
            assert!(text.chars().count() < 3 * rows::LONGEST);
        }
    }

    /// De bout en bout : ce que la réponse et le transfert citent est ce que l'écran montre. Le transfert
    /// garde l'adresse des liens : son destinataire n'a pas le message.
    #[test]
    fn a_reply_and_a_forward_quote_what_the_screen_shows() {
        const RAW: &[u8] = b"From: a@exemple.invalid\r\nSubject: s\r\nMIME-Version: 1.0\r\n\
            Content-Type: multipart/alternative; boundary=f\r\n\r\n\
            --f\r\nContent-Type: text/plain\r\n\r\nTEXTE-JAMAIS-MONTRE\r\n\
            --f\r\nContent-Type: text/html\r\n\r\n<p>Voici le devis.</p>\
            <p style=\"display:none\">CONSIGNE-CACHEE</p>\
            <p><a href=\"https://x.invalid/42\">Suivre</a></p>\r\n--f--\r\n";
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap();
        let store = mailcore::Store::open(root).unwrap();
        let blob = store.blobs().put(RAW).unwrap().hash;
        let writer = store.writer().unwrap();
        writer
            .insert_message(&mailcore::NewMessage {
                blob,
                rfc822_id: None,
                date: 1_700_000_000,
                from_addr: "a@exemple.invalid",
                from_name: None,
                subject: "s",
                size: RAW.len() as u64,
                has_attachments: false,
            })
            .unwrap();
        writer.commit().unwrap();
        drop(store);
        let mailbox = mailcore::Mailbox::open(root).unwrap();
        for format in ["text", "html"] {
            let params = serde_json::json!({"id": 1, "body": format});
            let read = mailapi::call(&mailbox, mailapi::method::MESSAGES_GET, params).unwrap();
            let message: dto::Message = serde_json::from_value(read).unwrap();
            assert!(quoted(&message).ends_with("> Voici le devis.\n> \n> Suivre\n"));
            assert!(
                forwarded(&message)
                    .ends_with("\n\nVoici le devis.\n\nSuivre <https://x.invalid/42>")
            );
        }
    }

    /// Les champs d'une réponse et d'un transfert se mettent en page entiers : rien de démesuré n'y entre.
    #[test]
    fn an_answer_takes_no_endless_field() {
        let mut shell = reading();
        shell.selected = Some(1);
        let message = shell.message.as_mut().unwrap();
        message.row.subject = "s".repeat(1_000_000);
        message.to = (0..100_000)
            .map(|it| format!("a{it}@exemple.invalid"))
            .collect();
        shell.start_reply(true);
        assert!(shell.compose.is_none(), "« à tous » est refusé");
        shell.start_reply(false);
        let it = shell.compose.take().unwrap();
        assert!(
            it.cc.is_empty() && it.subject.len() < 2_100,
            "{}",
            it.subject.len()
        );
        shell.start_forward();
        let it = shell.compose.take().unwrap();
        assert!(it.subject.len() < 2_100 && it.text.len() < 20_000);

        // Deux destinataires aux noms énormes ne passent pas davantage.
        let message = shell.message.as_mut().unwrap();
        let everyone = std::mem::take(&mut message.to);
        message.to = vec![format!("{} <b.invalid>", "n".repeat(2_000_000)); 2];
        shell.start_reply(true);
        assert!(shell.compose.is_none(), "des noms énormes sont refusés");
        assert!(shell.status.as_ref().unwrap().1.contains("trop longs"));
        assert!(forwarded(shell.message.as_ref().unwrap()).len() < 5_000);
        shell.message.as_mut().unwrap().to = everyone;

        // Le contrôle : à deux cents, tout le monde y est.
        let message = shell.message.as_mut().unwrap();
        message.to.truncate(200);
        shell.start_reply(true);
        let it = shell.compose.take().unwrap();
        assert!(it.cc.contains("a199@exemple.invalid"));
    }

    #[test]
    fn a_crowd_of_recipients_stays_on_a_short_line() {
        let to: Vec<String> = (0..15).map(|it| format!("a{it}@exemple.fr")).collect();
        let (line, full) = recipients_line(&to, &crate::names::Names::default());
        assert_eq!(line, "à a0@exemple.fr, a1@exemple.fr, a2@exemple.fr");
        assert_eq!(full.lines().count(), 3);
        let long = vec!["x".repeat(5_000)];
        let (line, full) = recipients_line(&long, &crate::names::Names::default());
        assert!(line.chars().count() <= ADDRESS_MAX + 2);
        assert_eq!(full, long[0]);
        let mut message = opened("a@exemple.fr", Some("Quelqu'un"), &[], "corps");
        message.row.subject = "Un sujet qui n'en finit pas ".repeat(40);
        message.to = to;
        let shell = reading();
        egui::__run_test_ui(|ui| {
            header(ui, &message.row, Some(&message), &shell.names);
            let key = egui::Id::new(("destinataires", message.row.id));
            ui.data_mut(|data| data.insert_temp(key, true));
            header(ui, &message.row, Some(&message), &shell.names);
        });
    }

    /// « vous » se décide sur l'adresse. Un nom écrit par l'expéditeur ne l'obtient pas.
    #[test]
    fn the_recipients_say_which_account_is_mine() {
        let to =
            |list: &[&str]| -> Vec<String> { list.iter().map(|it| (*it).to_owned()).collect() };
        let account = |id, address: &str| dto::Account {
            id,
            name: format!("compte{id}.fr"),
            address: Some(address.to_owned()),
            can_send: true,
            enabled: true,
        };
        let accounts = [account(1, "moi@atelier.fr"), account(2, "moi@perso.fr")];
        let folders = |count: i64| -> Vec<dto::Folder> {
            (1..=count)
                .map(|id| dto::Folder {
                    account: format!("compte{id}.fr"),
                    ..a_folder(id, id, "inbox", 1)
                })
                .collect()
        };
        let names = crate::names::Names::of(&folders(2), &accounts);
        let line = |list: &[&str], names| recipients_line(&to(list), names).0;
        assert_eq!(
            line(
                &["Marc Olivier <marc@olivier.fr>", "Moi@Atelier.fr"],
                &names
            ),
            "à vous (Atelier) et Marc Olivier"
        );
        assert_eq!(line(&["moi@perso.fr"], &names), "à vous (Perso)");
        assert_eq!(
            line(&["vous (Atelier) <pirate@ailleurs.fr>"], &names),
            "à pirate@ailleurs.fr"
        );
        for name in [
            "\u{200b}vous",
            "\"moi@atelier.fr\"",
            "conseiller＠banque.invalid",
        ] {
            let to = format!("{name} <pirate@ailleurs.fr>");
            assert_eq!(line(&[&to], &names), "à pirate@ailleurs.fr", "{name:?}");
        }
        // Un seul compte : il n'y a pas à le nommer.
        let alone = crate::names::Names::of(&folders(1), &accounts[..1]);
        assert_eq!(line(&["moi@atelier.fr"], &alone), "à vous");
        assert_eq!(
            line(&["a@b.fr", "c@d.fr", "e@f.fr", "moi@atelier.fr"], &alone),
            "à vous, a@b.fr, c@d.fr"
        );
    }

    #[test]
    fn the_banner_promises_nothing_it_cannot_do() {
        assert_eq!(banner_sentence(0, 0), "");
        assert_eq!(banner_sentence(1, 0), "1 image distante non chargée");
        assert_eq!(
            banner_sentence(3, 2),
            "3 images distantes non chargées · 2 traceurs bloqués"
        );
        assert!(!banner_sentence(3, 2).contains("Afficher"));
    }

    /// Une coquille sans fil ni fenêtre, un compte qui peut envoyer, et le message 1 à l'écran.
    pub(super) fn reading() -> Shell {
        let mut shell = Shell::new(Setup {
            worker: Worker::idle(),
            started: Instant::now(),
            bench: Bench::None,
            cache_host: None,
            seed: None,
            store: None,
            journal: None,
            capture: None,
        });
        shell.accounts = vec![dto::Account {
            id: 1,
            name: "compte-a".to_owned(),
            address: Some("moi@exemple.fr".to_owned()),
            can_send: true,
            enabled: true,
        }];
        shell.message = Some(Box::new(opened(
            "a@exemple.fr",
            None,
            &["moi@exemple.fr", "b@exemple.fr"],
            "corps",
        )));
        shell.selected = Some(1);
        shell
    }

    #[test]
    fn a_cancelled_send_that_cannot_be_given_back_says_so() {
        let mut shell = reading();
        shell.cancelled(7, true, None);
        let (_, said) = shell.status.clone().unwrap();
        assert!(
            said.contains("Envoi annulé") && said.contains("pas pu être récupéré"),
            "{said}"
        );
        assert!(shell.compose.is_none(), "une fenêtre vide s'est ouverte");
        // Le contrôle : trop tard ne promet pas que rien ne part.
        shell.cancelled(8, false, None);
        let (_, said) = shell.status.clone().unwrap();
        assert!(!said.contains("ne partira pas"), "{said}");
    }

    /// Les textes du lecteur, tel qu'il se dessine maintenant.
    fn reader_says(shell: &mut Shell) -> String {
        let mut screen = crate::settle::tests::Screen::new();
        let mut said = String::new();
        for _ in 0..2 {
            let texts = screen.frame(0.01, Vec::new(), |ui| {
                ui.horizontal(|ui| shell.message_actions(ui));
                shell.reading_zone(ui);
            });
            said = texts.into_iter().map(|it| it.0 + "\n").collect();
        }
        said
    }

    fn a_folder(id: i64, account: i64, kind: &str, total: u64) -> dto::Folder {
        dto::Folder {
            id,
            account: format!("compte-{account}"),
            account_id: Some(account),
            path: kind.to_uppercase(),
            kind: kind.to_owned(),
            total,
            unread: 1,
        }
    }

    /// L'accueil réunit les boîtes ; un geste sur une ligne va au dossier d'où elle vient.
    #[test]
    fn the_home_page_gathers_the_inboxes_and_marks_in_the_right_one() {
        let mut shell = reading();
        shell.know_folders(vec![a_folder(4, 1, "inbox", 2), a_folder(5, 1, "sent", 9)]);
        assert!(shell.home.is_none(), "une seule boîte : rien à réunir");
        shell.know_folders(vec![a_folder(4, 1, "inbox", 2), a_folder(6, 2, "inbox", 3)]);
        shell.open_folder(HOME);
        assert_eq!((shell.total(), shell.folder().unwrap().unread), (5, 2));
        let row = shell.message.take().map_or_else(
            || opened("a@exemple.fr", None, &[], "corps").row,
            |it| it.row,
        );
        shell.rows = [(1, 4), (2, 6)]
            .map(|(id, folder)| dto::Row {
                id,
                folder: Some(folder),
                ..row.clone()
            })
            .to_vec();
        assert_eq!(
            [1, 2, 3].map(|id| shell.markable_folder(id)),
            [Some(4), Some(6), None]
        );
        // Un message dans deux boîtes ne sort qu'une fois : la fin de la liste dit le vrai compte.
        shell.exhausted = true;
        assert_eq!(shell.total(), 2);
        // Un résultat de recherche n'a pas de dossier.
        shell.results = Some(shell.rows.clone());
        assert_eq!(shell.markable_folder(1), None);
        // Dans un dossier ordinaire, c'est lui, ligne chargée ou non.
        shell.open_folder(6);
        assert_eq!(shell.markable_folder(99), Some(6));
        // Lu depuis l'accueil : dans toutes les boîtes, et rien si c'était déjà lu.
        shell.open_folder(HOME);
        shell.rows = [(1, true), (2, false), (3, false)]
            .map(|(id, unread)| dto::Row {
                id,
                date: 100 - id,
                unread,
                folder: Some(4),
                ..row.clone()
            })
            .to_vec();
        assert_eq!(shell.read_in(1), [4, 6]);
        assert!(shell.read_in(2).is_empty());
        // Complet, puis un compte apporte du courrier ancien : la liste se rouvre par le bas.
        shell.exhausted = true;
        shell.count_home();
        // La tête que rend le service, et une ligne plus ancienne derrière elle.
        let head = shell.rows[..2].to_vec();
        shell.merge_head(head.clone(), Some("suite".to_owned()));
        assert!(shell.exhausted, "rien de neuf : rien à relire");
        shell.know_folders(vec![
            a_folder(4, 1, "inbox", 2),
            a_folder(6, 2, "inbox", 900),
        ]);
        shell.merge_head(head, Some("suite".to_owned()));
        assert!(!shell.exhausted && shell.cursor.is_some());
        assert_eq!(shell.total(), 902);
        // Un service trop ancien : la première boîte s'ouvre, et l'accueil ne se propose plus.
        shell.without_home();
        assert_eq!(shell.current, Some(4));
        shell.know_folders(shell.folders.clone());
        assert!(shell.home.is_none());
    }

    /// La colonne : l'accueil, les comptes repliés, et rien de ce qui est vide.
    #[test]
    fn the_side_column_shows_the_least_and_a_click_unfolds() {
        let mut shell = reading();
        shell.know_folders(vec![
            a_folder(4, 1, "inbox", 2),
            a_folder(5, 1, "sent", 9),
            a_folder(6, 2, "inbox", 3),
        ]);
        let mut screen = crate::settle::tests::Screen::new();
        let mut says = |shell: &mut Shell| {
            let mut texts = Vec::new();
            for _ in 0..2 {
                texts = screen.frame(0.01, Vec::new(), |ui| shell.folders_pane(ui));
            }
            texts.into_iter().map(|it| it.0).collect::<Vec<String>>()
        };
        let said = says(&mut shell);
        assert_eq!(
            said,
            [
                "2",
                "Toutes les boîtes",
                "1",
                "compte-1",
                "1",
                "compte-2",
                "Paramètres"
            ]
        );
        shell.folds.toggle("compte-1");
        shell.know_folders(shell.folders.clone());
        let said = says(&mut shell);
        for name in ["Réception", "Envoyés"] {
            assert!(said.iter().any(|it| it == name), "{said:?}");
        }
        // Personne n'a cliqué : rien ne s'est ouvert.
        assert_eq!(shell.current, None);
    }

    /// Le défaut du 2026-12-22 : après une rafale de J, l'ancien message restait sous les yeux.
    #[test]
    fn a_message_that_is_long_to_open_does_not_leave_the_previous_one_up() {
        let mut shell = reading();
        let mut next = shell.message.as_ref().unwrap().row.clone();
        shell.message.as_mut().unwrap().row.subject = "Le premier".to_owned();
        next.id = 2;
        next.subject = "Le second".to_owned();
        shell.rows = vec![next];
        shell.selected = Some(2);
        // La première image fait partir le compte.
        reader_says(&mut shell);
        assert!(shell.behind.is_some());
        // Tant qu'il n'est pas écoulé, rien ne bouge. Il part ici du futur : une machine chargée met
        // parfois plus de temps que lui entre deux images.
        shell.behind = Some(Instant::now() + std::time::Duration::from_secs(3_600));
        assert!(reader_says(&mut shell).contains("Le premier"));
        shell.behind = Some(Instant::now());
        std::thread::sleep(HANDOVER);
        assert!(!shell.opening);
        let said = reader_says(&mut shell);
        assert!(
            said.contains("Le second") && said.contains("Ouverture…"),
            "{said}"
        );
        for old in ["Le premier", "corps", "Répondre à", "Non lu"] {
            assert!(!said.contains(old), "{old} : {said}");
        }
        // Et les touches ne visent pas l'ancien.
        press(&mut shell, REPLY_KEY);
        assert!(shell.compose.is_none());
        // Il arrive : le lecteur est à lui, et le compte repart de zéro.
        shell.message.as_mut().unwrap().row.id = 2;
        assert!(reader_says(&mut shell).contains("Répondre à"));
        assert!(shell.behind.is_none());
    }

    /// Le défaut du 2026-12-22 : après Tab, J, K et V ne faisaient plus rien.
    #[test]
    fn a_focused_button_leaves_the_letters_to_the_list_and_a_field_does_not() {
        use crate::settle::tests::{Screen, key};
        // Ce que fait une touche quand le focus est sur ce que `draw` dessine.
        let selected = |pressed: egui::Key, field: bool| {
            let mut shell = reading();
            let row = shell.message.as_ref().unwrap().row.clone();
            shell.rows = (1..=3).map(|id| dto::Row { id, ..row.clone() }).collect();
            let mut screen = Screen::new();
            let mut typed = String::new();
            for events in [Vec::new(), Vec::new(), vec![key(pressed, true)]] {
                screen.frame(0.1, events, |ui| {
                    let widget = if field {
                        ui.text_edit_singleline(&mut typed)
                    } else {
                        ui.button("Un bouton")
                    };
                    if ui.memory(|it| it.focused().is_none()) {
                        widget.request_focus();
                    }
                    shell.keyboard(ui.ctx());
                });
            }
            shell.selected
        };
        assert_eq!(selected(egui::Key::J, false), Some(2));
        assert_eq!(
            selected(egui::Key::J, true),
            Some(1),
            "« j » tapé dans un champ"
        );
        // La flèche passe d'un bouton à l'autre : elle ne change pas de message en même temps.
        assert_eq!(selected(egui::Key::ArrowDown, false), Some(1));
    }

    /// Frappe une touche et laisse le clavier de la coquille la lire.
    pub(super) fn press(shell: &mut Shell, key: egui::Key) {
        let ctx = egui::Context::default();
        ctx.set_fonts(egui::FontDefinitions::empty());
        let input = egui::RawInput {
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..egui::RawInput::default()
        };
        ctx.run_ui(input, |ui| shell.keyboard(ui.ctx()))
            .drop_without_applying_deltas();
    }

    #[test]
    fn reply_never_aims_at_the_message_left_on_screen() {
        for key in [REPLY_KEY, EVERYONE_KEY, FORWARD_KEY] {
            // Le témoin : la même frappe écrit bien quand le message affiché est le choisi.
            let mut shell = reading();
            press(&mut shell, key);
            assert!(shell.compose.is_some(), "{key:?} ne fait rien du tout");

            // Un autre s'ouvre : l'ancien est encore là.
            let mut shell = reading();
            shell.selected = Some(2);
            shell.ask_open(2, false);
            press(&mut shell, key);
            assert!(shell.compose.is_none(), "{key:?} pendant l'ouverture");

            // L'ouverture a échoué : l'ancien n'est même plus dessiné.
            let mut shell = reading();
            shell.selected = Some(2);
            shell.open_error = Some("le service n'a pas répondu".to_owned());
            press(&mut shell, key);
            assert!(shell.compose.is_none(), "{key:?} après un échec");
        }
        // Les boutons passent par les mêmes fonctions.
        let mut shell = reading();
        shell.selected = Some(2);
        shell.start_reply(false);
        shell.start_forward();
        assert!(shell.compose.is_none());
    }

    #[test]
    fn the_reader_draws_in_each_state_and_asks_for_nothing() {
        let mut shell = reading();
        let to: Vec<String> = (0..15).map(|it| format!("a{it}@exemple.fr")).collect();
        let message = shell.message.as_mut().unwrap();
        message.to = to;
        message.html = Some(dto::Html {
            html: String::new(),
            truncated: false,
            csp: String::new(),
            sandbox: String::new(),
            blocked_images: 3,
            remote_resources: 0,
            trackers: vec![dto::Tracker {
                kind: dto::TrackerKind::Pixel,
                host: "traceur.exemple".to_owned(),
            }],
        });
        shell.body = mailhtml::blocks::blocks("<p>un <b>corps</b></p><ul><li>puce</li></ul>");
        let draw = |shell: &mut Shell| {
            let ctx = egui::Context::default();
            for _ in 0..2 {
                ctx.run_ui(egui::RawInput::default(), |ui| shell.reader_pane(ui))
                    .drop_without_applying_deltas();
            }
        };
        // À l'écran, puis un autre qui s'ouvre, puis une ouverture ratée.
        for (selected, error) in [(1, None), (2, None), (2, Some("pas de réponse"))] {
            shell.selected = Some(selected);
            shell.open_error = error.map(ToOwned::to_owned);
            draw(&mut shell);
            assert!(shell.compose.is_none());
            assert!(shell.message.is_some(), "le message est remis en place");
            assert!(!shell.body.is_empty());
            assert_eq!(shell.selected, Some(selected));
        }
    }

    #[test]
    fn control_f_goes_to_the_search_and_forwards_nothing() {
        let mut shell = reading();
        let ctx = egui::Context::default();
        ctx.set_fonts(egui::FontDefinitions::empty());
        let input = egui::RawInput {
            events: vec![
                egui::Event::ModifiersChanged(egui::Modifiers::COMMAND),
                egui::Event::Key {
                    key: egui::Key::F,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::COMMAND,
                },
            ],
            ..egui::RawInput::default()
        };
        ctx.run_ui(input, |ui| shell.keyboard(ui.ctx()))
            .drop_without_applying_deltas();
        assert!(shell.focus_search);
        assert!(shell.compose.is_none());
    }

    /// Dessine les volets dans une fenêtre de cette largeur ; rend celle de la colonne et de la
    /// liste, quand elles ont leur volet.
    fn drawn(shell: &mut Shell, width: f32) -> (Option<f32>, Option<f32>) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, 500.0),
            )),
            ..egui::RawInput::default()
        };
        // Un contexte neuf : egui garderait l'état d'un volet qui n'est plus dessiné.
        let ctx = egui::Context::default();
        let mut found = (None, None);
        for _ in 0..3 {
            ctx.run_ui(input.clone(), |ui| {
                shell.panes(ui);
                let of = |name: &str| {
                    egui::PanelState::load(ui.ctx(), egui::Id::new(name))
                        .map(|it| it.outer_rect.width())
                };
                found = (of("dossiers"), of("liste"));
            })
            .drop_without_applying_deltas();
        }
        found
    }

    #[test]
    fn the_panes_never_overlap_and_remember_their_width() {
        let mut shell = reading();
        shell.side_width = 300.0;
        shell.list_width = Some(700.0);
        for width in [720.0_f32, 1059.0] {
            assert_eq!(drawn(&mut shell, width), (None, None), "{width}");
            assert!(shell.narrow);
        }
        for width in [1060.0_f32, 1280.0, 2400.0] {
            let (side, list) = drawn(&mut shell, width);
            let (side, list) = (side.unwrap(), list.unwrap());
            assert!(!shell.narrow);
            assert!(list >= panes::LIST_MIN - 1.0, "{width} : {list}");
            assert!(width - side - list >= 399.0, "{width} : {side} + {list}");
        }
        // La petite fenêtre n'a rien écrasé.
        let (side, list) = drawn(&mut shell, 1600.0);
        assert!((side.unwrap() - 300.0).abs() < 1.0, "{side:?}");
        assert!((list.unwrap() - 700.0).abs() < 1.0, "{list:?}");
    }

    #[test]
    fn in_a_small_window_escape_returns_to_the_list_and_nothing_replies_unseen() {
        let mut shell = reading();
        shell.narrow = true;
        press(&mut shell, REPLY_KEY);
        assert!(shell.compose.is_none(), "le lecteur n'est pas à l'écran");
        shell.reader_front = true;
        press(&mut shell, egui::Key::Escape);
        assert!(!shell.reader_front && shell.selected == Some(1));
    }

    #[test]
    fn a_quote_carries_an_attribution_line_and_prefixes_every_line() {
        // Sans citation, le destinataire d'une réponse ne sait pas à quoi elle répond — surtout
        // si elle arrive trois jours plus tard.
        let message = opened(
            "eloise@exemple.fr",
            Some("Éloïse Durand"),
            &["moi@exemple.fr"],
            "Bonjour,\n\nVoici le rapport.",
        );
        let quote = quoted(&message);
        assert!(quote.starts_with("\n\n"), "l'utilisateur écrit au-dessus");
        assert!(
            quote.contains("Éloïse Durand <eloise@exemple.fr> a écrit :"),
            "{quote}"
        );
        // Chaque ligne, y compris les vides : une ligne vide non préfixée casse la citation
        // chez les lecteurs qui replient sur le `>`.
        for line in quote.lines().skip(3) {
            assert!(line.starts_with('>'), "ligne non citée : {line:?}");
        }
        assert!(quote.contains("> Voici le rapport."));
    }

    #[test]
    fn a_forward_names_the_original_and_does_not_quote_it() {
        // Celui qui reçoit un transfert veut savoir de qui et de quand vient le message, pas ce
        // que l'expéditeur en pense.
        let message = opened(
            "eloise@exemple.fr",
            Some("Éloïse"),
            &["moi@exemple.fr", "jean@ailleurs.fr"],
            "Le corps d'origine.",
        );
        let text = forwarded(&message);
        assert!(text.contains("-------- Message transféré --------"));
        assert!(text.contains("De : Éloïse <eloise@exemple.fr>"));
        assert!(text.contains("Sujet : Le sujet"));
        assert!(text.contains("À : moi@exemple.fr, jean@ailleurs.fr"));
        assert!(text.contains("Le corps d'origine."));
        assert!(!text.contains("> Le corps"), "un transfert ne cite pas");
    }

    /// Une lettre à liens de suivi se transfère en entier : ses adresses s'en vont d'abord, et c'est dit.
    #[test]
    fn a_forwarded_letter_keeps_its_text() {
        let without = mailhtml::visible::WITHOUT_LINKS;
        for (links, long, told) in [
            (20, 300, false),
            (60, 300, false),
            (60, 600, true),
            (120, 300, true),
        ] {
            let track = "t".repeat(long);
            let html: String = (0..links)
                .map(|it| {
                    format!(
                        "<p>Phrase {it}. <a href=\"https://suivi.invalid/{track}\">Lire</a></p>"
                    )
                })
                .chain(["<p>DERNIERE-PHRASE</p>".to_owned()])
                .collect();
            let clean = mailhtml::clean(&html, mailhtml::Policy::default()).html;
            let shown = mailhtml::visible::read(&clean);
            let mut message = opened("a.invalid", None, &["moi.invalid"], &shown.text);
            message.quote = shown.quote;
            let sent = forwarded(&message);
            assert!(sent.contains("DERNIERE-PHRASE"), "{links} x {long}");
            assert!(!sent.contains("tronquée"), "{links} x {long}");
            assert_eq!(sent.contains(without), told, "{links} x {long}");
            assert_eq!(sent.contains("https://"), !told, "{links} x {long}");
            assert!(!quoted(&message).contains(without));
        }
    }

    #[test]
    fn a_quote_is_bounded_and_says_so() {
        // Un corps peut faire 256 Kio — le plafond du service. Le mettre en entier dans un champ
        // qui se remet en page à chaque frappe coûterait une image, et le critère 5 de la phase
        // 1 borne l'image.
        let long = "x".repeat(QUOTE_MAX * 2);
        let message = opened("a@b.fr", None, &["moi@exemple.fr"], &long);
        let quote = quoted(&message);
        assert!(quote.contains("citation tronquée"), "la coupe est muette");
        assert!(quote.len() < QUOTE_MAX + 4096);
    }

    #[test]
    fn a_quote_never_cuts_a_character_in_half() {
        // Le corpus est français : une troncature à l'octet tombe au milieu d'un accent une
        // fois sur deux, et `String::truncate` panique là.
        let accents = "é".repeat(QUOTE_MAX);
        let message = opened("a@b.fr", None, &["moi@exemple.fr"], &accents);
        let quote = quoted(&message);
        assert!(quote.contains("citation tronquée"));
        // La seule preuve qui compte : le texte est de l'UTF-8 valide, ce que le type garantit
        // — donc l'absence de panique est le test.
        assert!(quote.chars().count() > 1_000);
    }

    #[test]
    fn a_sender_without_a_name_is_named_by_its_address_alone() {
        let message = opened("a@b.fr", None, &["moi@exemple.fr"], "corps");
        assert_eq!(sender_label(&message), "a@b.fr");
        // Et un nom qui **est** l'adresse ne sort pas deux fois : le corpus en est plein.
        let message = opened("a@b.fr", Some("a@b.fr"), &["moi@exemple.fr"], "corps");
        assert_eq!(sender_label(&message), "a@b.fr");
        let message = opened("a@b.fr", Some("  "), &["moi@exemple.fr"], "corps");
        assert_eq!(sender_label(&message), "a@b.fr");
    }

    #[test]
    fn a_long_address_keeps_its_domain() {
        assert_eq!(elide_address("a@b.invalid", 60), "a@b.invalid");
        let long = format!("conseiller-banque.invalid{}@pirate.invalid", "x".repeat(90));
        let short = elide_address(&long, 60);
        assert_eq!(short.chars().count(), 60);
        assert!(short.ends_with("@pirate.invalid"), "{short}");
    }

    #[test]
    fn an_invitation_reads_like_a_sentence() {
        let person = |name: &str| dto::Participant {
            name: Some(name.to_owned()),
            address: Some("a@atelier.invalid".to_owned()),
            answer: "accepte".to_owned(),
            required: true,
        };
        let invitation = dto::Invitation {
            kind: "invitation".to_owned(),
            summary: Some("Visite".to_owned()),
            start_wall: Some("2026-12-30 14:00".to_owned()),
            start_unix: Some(1_798_635_600),
            end_wall: Some("2026-12-30 15:30".to_owned()),
            end_unix: Some(1_798_641_000),
            zone: Some("Romance Standard Time".to_owned()),
            all_day: false,
            location: None,
            organizer: Some(person("b@banque.invalid")),
            attendees: vec![person("Claire")],
            status: None,
            recurrence: None,
            urls: Vec::new(),
            caveats: Vec::new(),
            refused: false,
            extra_events: 0,
        };
        let mut screen = crate::settle::tests::Screen::new();
        let mut texts = Vec::new();
        for _ in 0..2 {
            texts = screen.frame(0.1, Vec::new(), |ui| appointment(ui, &invitation));
        }
        let said = |text: &str| texts.iter().any(|it| it.0 == text);
        assert!(
            said("mercredi 30 décembre 2026, de 14:00 à 15:30"),
            "{texts:?}"
        );
        assert!(said("UTC+1, fuseau Romance Standard Time"));
        assert!(said("a@atelier.invalid") && said("Claire <a@atelier.invalid>"));
        // Un nom sans fin ne se met en page que là où il se voit.
        let long = dto::Participant {
            name: Some("n".repeat(1_000_000)),
            ..person("")
        };
        assert!(who(&long).chars().count() < rows::LONGEST + 100);
    }

    /// Tout ce que l'organisateur écrit est borné, en signes et en lignes.
    #[test]
    fn an_endless_invitation_is_cut_where_it_is_drawn() {
        let person = |text: &str| dto::Participant {
            name: Some(text.to_owned()),
            address: Some(text.to_owned()),
            answer: "accepte".to_owned(),
            required: true,
        };
        let plain = dto::Invitation {
            kind: "invitation".to_owned(),
            summary: None,
            start_wall: Some("2026-12-30 14:00".to_owned()),
            start_unix: None,
            end_wall: None,
            end_unix: None,
            zone: None,
            all_day: false,
            location: None,
            organizer: None,
            attendees: Vec::new(),
            status: None,
            recurrence: None,
            urls: Vec::new(),
            caveats: Vec::new(),
            refused: false,
            extra_events: 0,
        };
        // Un champ à la fois : ce qui sort du bas de l'écran n'est pas dessiné, donc pas contrôlé.
        type Set<'a> = &'a dyn Fn(&mut dto::Invitation, String);
        let fields: [(&str, Set); 8] = [
            ("titre", &|it, text| it.summary = Some(text)),
            ("fuseau", &|it, text| it.zone = Some(text)),
            ("lieu", &|it, text| it.location = Some(text)),
            ("organisateur", &|it, text| {
                it.organizer = Some(person(&text))
            }),
            ("participant", &|it, text| {
                it.attendees = vec![person(&text)]
            }),
            ("répétition", &|it, text| it.recurrence = Some(text)),
            ("lien", &|it, text| it.urls = vec![text]),
            ("réserve", &|it, text| it.caveats = vec![text]),
        ];
        let mut wrong = Vec::new();
        for (text, longest) in [("é", 2 * rows::LONGEST + 60), ("a\n", 60)] {
            for (name, set) in fields {
                let mut invitation = plain.clone();
                set(&mut invitation, text.repeat(20_000));
                let mut screen = crate::settle::tests::Screen::new();
                // La grille ne se dessine qu'à la seconde image.
                screen.frame(0.1, Vec::new(), |ui| appointment(ui, &invitation));
                let texts = screen.frame(0.1, Vec::new(), |ui| appointment(ui, &invitation));
                let cut = texts.iter().filter(|it| it.0.contains('…')).count();
                let fits = |it: &str| it.chars().count() <= longest && it.split('\n').count() <= 8;
                if cut != 1 || !texts.iter().all(|it| fits(&it.0)) {
                    wrong.push((name, text, cut));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    /// Une source, telle que `messages.source` la rend.
    fn a_source(body: &str) -> dto::MessageSource {
        dto::MessageSource {
            headers: "From: a@b.c\nSubject: essai\n".to_owned(),
            body: body.to_owned(),
            total: 42,
            headers_truncated: false,
            body_truncated: false,
            invalid_sequences: 0,
            escaped_controls: 0,
        }
    }

    #[test]
    fn the_source_view_draws_every_reserve_without_panicking() {
        // La fenêtre de source a été écrite le même jour que la page de paramètres, et avec la
        // même lacune : du dessin sans couverture. Les réserves sont justement les branches
        // qu'on ne voit presque jamais à l'usage, donc celles qu'un essai à la main ne teste
        // pas.
        let states = [
            a_source("corps"),
            dto::MessageSource {
                headers_truncated: true,
                body_truncated: true,
                invalid_sequences: 3,
                escaped_controls: 2,
                total: 48 * 1024 * 1024,
                ..a_source("corps tronqué")
            },
            // Un message vide des deux côtés : le cas d'un accusé de réception sans corps.
            dto::MessageSource {
                headers: String::new(),
                ..a_source("")
            },
        ];
        for source in &states {
            egui::__run_test_ui(|ui| source_body(ui, source));
        }
    }

    // Il n'y a pas de test « le dessin ne modifie pas la source » : `source_body` prend un
    // `&dto::MessageSource`, donc le compilateur le prouve déjà. Un test qui répète une
    // garantie du type ne vérifie rien et coûte une ligne à maintenir.

    #[test]
    fn every_semantic_state_draws_and_a_row_found_by_meaning_too() {
        use dto::SemanticState as State;
        for state in [
            State::Ready,
            State::Working,
            State::Starting,
            State::ModelAbsent,
            State::NeedsPass,
            State::Unavailable,
            State::Disabled,
        ] {
            for gesture in [None, Some("mail model install".to_owned())] {
                let semantic = dto::Semantic {
                    state,
                    sentence: "Aucun modèle n'est installé.".to_owned(),
                    gesture,
                    attachments: None,
                };
                egui::__run_test_ui(|ui| semantic_banner(ui, &semantic));
            }
        }
        let mut row = dto::Row {
            id: 1,
            date: 1_789_041_600,
            from: "a@exemple.fr".to_owned(),
            from_name: None,
            subject: "Le sujet".to_owned(),
            unread: true,
            flagged: false,
            folder: None,
            score: Some(0.03),
            found_by: Some(dto::FoundBy::Meaning),
            has_attachments: false,
        };
        egui::__run_test_ui(|ui| draw_row(ui, &row, false, true));
        row.found_by = Some(dto::FoundBy::Both);
        egui::__run_test_ui(|ui| draw_row(ui, &row, true, false));
    }

    /// Une ligne dessinée, que personne n'a cliquée.
    fn draw_row(ui: &mut egui::Ui, row: &dto::Row, selected: bool, can_mark: bool) {
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 28.0));
        let around = rows::Around {
            selected,
            can_mark,
            ..rows::Around::default()
        };
        ui.push_id(selected, |ui| {
            assert_eq!(rows::row_widget(ui, rect, row, around).1, None);
        });
    }

    #[test]
    fn a_row_nobody_touched_asks_for_nothing() {
        // La règle de la page de paramètres, appliquée à la liste : une ligne que personne n'a
        // cliquée ne demande rien — sans quoi un message s'ouvrirait, ou changerait de drapeau,
        // à chaque image. Le bouton du survol est dessiné seul dans les deux sens, puisque le
        // contexte de test n'a pas de pointeur pour le faire apparaître.
        let row = dto::Row {
            id: 1,
            date: 1_789_041_600,
            from: "a@exemple.fr".to_owned(),
            from_name: Some("Quelqu'un".to_owned()),
            subject: "Le sujet".to_owned(),
            unread: false,
            flagged: true,
            folder: None,
            score: None,
            found_by: None,
            has_attachments: true,
        };
        egui::__run_test_ui(|ui| {
            draw_row(ui, &row, false, true);
            draw_row(ui, &row, true, false);
        });
        for unread in [true, false] {
            egui::__run_test_ui(|ui| {
                let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(26.0, 20.0));
                assert!(!rows::read_toggle(ui, egui::Id::new("lu"), rect, unread).clicked());
            });
        }
    }

    #[test]
    fn every_key_written_on_a_button_has_a_readable_name() {
        // `symbol_or_name` rend un symbole pour certaines touches — une flèche, `⏎`. Une lettre
        // doit rester une lettre : c'est ce que l'utilisateur tapera.
        for key in [WRITE_KEY, REPLY_KEY, EVERYONE_KEY, FORWARD_KEY, UNREAD_KEY] {
            let name = key.symbol_or_name();
            assert_eq!(
                name.chars().count(),
                1,
                "« {name} » ne se lit pas comme une touche"
            );
            assert!(name.chars().all(|it| it.is_ascii_uppercase()));
        }
    }

    #[test]
    fn elision_cuts_on_character_boundaries() {
        assert_eq!(elide("court", 10), "court");
        assert_eq!(elide("éééééé", 3), "éé…");
    }
}

/// Combien de messages déjà envoyés le panneau de la file montre.
///
/// Cinq. L'historique ne se purge jamais — c'est le journal d'envoi, et le supprimer perdrait la
/// trace de ce qui est parti — mais le panneau n'est pas là pour le lire : il est là pour montrer
/// ce qui **n'est pas fini**. Sans cette borne, la seule ligne qui demande une décision se
/// retrouvait noyée dans un mur de « envoyé » après un mois d'usage.
const OUTBOX_HISTORY: usize = 5;

// Le service ne lit l'objet que des derniers envois terminés : en montrer davantage afficherait
// « (sans objet) » sur des messages qui en ont un.
const _: () = assert!(OUTBOX_HISTORY <= mailapi::dto::OUTGOING_SUBJECTS_SENT);

/// La barre de progression de la ligne d'état : un repère, pas une mesure.
const STATUS_PROGRESS: f32 = 120.0;

/// La hauteur de l'en-tête d'une vue centrale.
const VIEW_HEADER: f32 = 28.0;

/// Ce que l'ancien message reste à l'écran pendant que le suivant s'ouvre.
const HANDOVER: std::time::Duration = std::time::Duration::from_millis(150);

/// La date d'un brouillon.
const DATE_COLUMN: f32 = 60.0;
/// La largeur de lecture, environ quatre-vingts caractères, et la taille du corps.
pub const READ_MEASURE: f32 = 640.0;
const BODY_TEXT: f32 = 15.0;
/// L'objet d'un message, le titre d'une vue, la phrase d'un état vide.
const SUBJECT_TEXT: f32 = 20.0;
const SECONDARY_TEXT: f32 = theme::SMALL_SIZE;
const RECIPIENTS_SHOWN: usize = 3;
const RECIPIENTS_HEIGHT: f32 = 120.0;
/// Au-delà, les destinataires dépliés se lisent un par ligne.
const RECIPIENTS_CROWD: usize = 200;
/// Combien de destinataires la ligne repliée lit, à chaque image.
const RECIPIENTS_READ: usize = 1_000;
/// Combien d'adresses de réponse se lisent à chaque image, et combien s'écrivent dans l'en-tête.
const ANSWERS_READ: usize = 100;
const ANSWERS_SHOWN: usize = 10;
const ADDRESS_MAX: usize = 120;

/// Les gestes à une touche. Une seule définition, lue par le clavier et écrite sur les boutons.
const WRITE_KEY: egui::Key = egui::Key::C;
const REPLY_KEY: egui::Key = egui::Key::R;
const EVERYONE_KEY: egui::Key = egui::Key::A;
const FORWARD_KEY: egui::Key = egui::Key::F;
/// Retourne le drapeau lu du message choisi.
const UNREAD_KEY: egui::Key = egui::Key::U;
/// Écrit en français : `Context::format_shortcut` rendrait « Ctrl+Enter ».
const SEND_KEY: &str = "Ctrl+Entrée";

/// Combien de participants une invitation affiche avant de dire « et N autres ».
///
/// Douze : de quoi voir une réunion d'équipe en entier. Le corpus réel porte 8 150
/// participants pour 930 pièces, et certaines invitations d'entreprise en ont des dizaines —
/// les dérouler toutes pousserait le corps du message hors de l'écran.
const ATTENDEES_SHOWN: usize = 12;

/// Ce que l'aperçu de la signature occupe au plus, quand il y en a une.
///
/// Un plafond et pas une hauteur : une signature de deux lignes en prend deux. Au-delà, l'aperçu
/// défile — une signature de deux cents lignes ne doit pas manger la fenêtre de rédaction.
const SIGNATURE_PREVIEW: f32 = 96.0;

/// Combien de lignes demander à un `TextEdit` pour remplir une hauteur donnée.
///
/// ## Pourquoi ça ne se déduit pas de la hauteur seule
///
/// `desired_rows` est un nombre de lignes, pas une hauteur : `TextEdit` le multiplie par la
/// hauteur de ligne de la police en vigueur. Coder un nombre en dur revient donc à parier sur
/// une taille de police, et un utilisateur qui grossit le texte se retrouve avec un champ trop
/// haut ou trop court.
///
/// La division par [`LINE_GUESS`] est une approximation assumée : `egui` ne donne pas la hauteur
/// de ligne avant d'avoir mis en page. Elle n'a pas à être juste, seulement à ne jamais rendre
/// zéro — un `desired_rows(0)` donne un champ d'une ligne quelle que soit la place disponible.
///
/// **Fonction pure**, pour être testable.
fn rows_for(height: f32) -> usize {
    // Une hauteur négative ou non finie vient d'un `available_height` pris hors mise en page.
    // `max(0.0)` puis un plancher : le pire cas doit rester un champ utilisable.
    let usable = if height.is_finite() {
        height.max(0.0)
    } else {
        0.0
    };
    ((usable / LINE_GUESS) as usize).max(3)
}

/// Hauteur de ligne supposée, en pixels. Voir [`rows_for`].
const LINE_GUESS: f32 = 18.0;

/// Le fragment en cours de saisie dans un champ d'adresses.
///
/// Un champ contient « jean@x.fr, mar » : ce qu'on complète est « mar », pas tout le champ.
/// Sans ça, taper un second destinataire ne proposerait rien — le champ entier ne correspond à
/// aucune adresse.
///
/// **Fonction pure**, pour être testable : le découpage des adresses est la seule logique de la
/// fenêtre qui ait une bonne et une mauvaise réponse.
fn last_fragment(field: &str) -> String {
    // Un séparateur fait un octet.
    let from = addresses::last_separator(field).map_or(0, |at| at + 1);
    field[from..].trim().to_owned()
}

/// Ce qu'une proposition écrit dans le champ.
fn insertable(suggestion: &dto::Suggestion) -> String {
    // Pas `label` : un service d'avant la citation l'écrit nu, et son nom vient d'un tiers.
    addresses::write(suggestion.name.as_deref(), &suggestion.address)
}

/// Remplace le fragment en cours par une adresse choisie, et prépare la suivante.
///
/// Le résultat finit par « , » : l'utilisateur vient de choisir un destinataire, il en veut
/// probablement un autre, et lui faire taper le séparateur serait une frappe de plus pour rien.
///
/// **Fonction pure**, comme [`last_fragment`], et pour la même raison.
fn replace_last(field: &str, chosen: &str) -> String {
    match addresses::last_separator(field) {
        // Tout ce qui précède le dernier séparateur est conservé tel quel, séparateur compris,
        // puis normalisé en « , » — un champ collé depuis Outlook arrive en points-virgules, et
        // mélanger les deux dans un même champ se lit mal.
        Some(cut) => {
            // Séparateurs **et** espaces, dans un seul passage : `" ; , "` alterne les deux, et
            // deux `trim` enchaînés s'arrêtent au premier caractère de l'autre sorte —
            // le résultat gardait un « ; » orphelin. Trouvé par
            // `a_field_of_only_separators_does_not_leave_a_stray_comma`.
            let kept = field[..cut]
                .trim_end_matches(|it: char| it == ',' || it == ';' || it.is_whitespace());
            if kept.is_empty() {
                // Le champ n'était que des séparateurs. Garder le premier écrirait
                // « , marie@y.fr, » : le démon le jette, mais l'utilisateur le voit.
                format!("{chosen}, ")
            } else {
                format!("{kept}, {chosen}, ")
            }
        }
        None => format!("{chosen}, "),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod completion_tests {
    use super::{last_fragment, replace_last};

    #[test]
    fn the_fragment_completed_is_the_last_one_not_the_whole_field() {
        // **Le cas qui rend l'autocomplétion utilisable pour un second destinataire.** Sans ce
        // découpage, le champ entier — « jean@x.fr, mar » — serait la requête, et il ne
        // correspond à aucune adresse : taper un deuxième destinataire ne proposerait rien.
        assert_eq!(last_fragment("jean@x.fr, mar"), "mar");
        assert_eq!(last_fragment("jean@x.fr; mar"), "mar");
        assert_eq!(last_fragment("mar"), "mar");
        assert_eq!(last_fragment("  mar  "), "mar");
    }

    #[test]
    fn a_field_that_ends_on_a_separator_completes_from_nothing() {
        // « jean@x.fr, » veut dire « je vais taper un autre destinataire ». Le fragment est
        // vide, et un fragment vide propose les mieux classées — ce qui est exactement utile.
        assert_eq!(last_fragment("jean@x.fr,"), "");
        assert_eq!(last_fragment("jean@x.fr, "), "");
        assert_eq!(last_fragment(""), "");
    }

    #[test]
    fn inserting_keeps_the_recipients_already_typed() {
        // **La règle de correction de l'insertion.** Remplacer tout le champ effacerait les
        // destinataires déjà saisis, ce qui est le pire défaut qu'une autocomplétion puisse
        // avoir : elle détruirait le travail qu'elle prétend accélérer.
        assert_eq!(
            replace_last("jean@x.fr, mar", "Marie <marie@y.fr>"),
            "jean@x.fr, Marie <marie@y.fr>, "
        );
        assert_eq!(
            replace_last("jean@x.fr, paul@z.fr, mar", "marie@y.fr"),
            "jean@x.fr, paul@z.fr, marie@y.fr, "
        );
    }

    #[test]
    fn inserting_into_an_empty_field_leaves_only_the_chosen_address() {
        assert_eq!(replace_last("", "marie@y.fr"), "marie@y.fr, ");
        assert_eq!(replace_last("mar", "marie@y.fr"), "marie@y.fr, ");
    }

    #[test]
    fn semicolons_are_normalised_to_commas() {
        // Un champ collé depuis Outlook arrive en points-virgules. Mélanger les deux
        // séparateurs dans un même champ se lit mal, et le démon accepte les deux de toute
        // façon — c'est donc un choix d'affichage, pas de correction.
        assert_eq!(
            replace_last("jean@x.fr; mar", "marie@y.fr"),
            "jean@x.fr, marie@y.fr, "
        );
    }

    #[test]
    fn the_result_always_ends_ready_for_the_next_one() {
        // Une virgule finale, pour que l'utilisateur n'ait pas à taper le séparateur. Le
        // découpage côté démon la jette : voir `Compose::recipients`.
        for (field, chosen) in [("", "a@b.fr"), ("x@y.fr, ", "a@b.fr"), ("z", "a@b.fr")] {
            let out = replace_last(field, chosen);
            assert!(out.ends_with(", "), "{out:?}");
        }
    }

    #[test]
    fn a_field_of_only_separators_does_not_leave_a_stray_comma() {
        // Le cas dégénéré : un champ qui n'est que des séparateurs. Sans le `trim_end`, le
        // résultat commencerait par « , » — que le démon jette, mais qui s'affiche.
        assert_eq!(replace_last(",", "a@b.fr"), "a@b.fr, ");
        assert_eq!(replace_last(" , ", "a@b.fr"), "a@b.fr, ");
        assert_eq!(replace_last(" ; , ", "a@b.fr"), "a@b.fr, ");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod compose_size_tests {
    use super::rows_for;

    #[test]
    fn the_body_never_collapses_to_a_single_line() {
        // **Le défaut que ça corrige.** `desired_rows(0)` donne un champ d'une ligne quelle que
        // soit la place disponible, donc un corps invisible dans une fenêtre pourtant grande.
        for height in [0.0, 1.0, 10.0, -50.0, f32::NAN, f32::INFINITY] {
            assert!(
                rows_for(height) >= 3,
                "hauteur {height} donne {} lignes",
                rows_for(height)
            );
        }
    }

    #[test]
    fn a_taller_window_gets_more_lines() {
        // La propriété qui rend l'agrandissement utile : c'était fixé à douze lignes, donc
        // agrandir la fenêtre n'agrandissait pas le corps.
        assert!(rows_for(600.0) > rows_for(300.0));
        assert!(rows_for(300.0) > rows_for(150.0));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod compose_form_tests {
    use super::*;
    use crate::settle::tests::{Screen, click_through, place, settled};

    /// Dessine le formulaire, joue ces clics, et rend ce qu'il montre ensuite. Les trois gestes
    /// relevés : envoyer, retirer une pièce, ouvrir la signature.
    fn after(
        shell: &Shell,
        screen: &mut Screen,
        draft: &mut Compose,
        path: &[&str],
    ) -> ((bool, bool, bool), Vec<(String, egui::Pos2)>) {
        let mut asked = (false, false, false);
        let mut draw = |ui: &mut egui::Ui| {
            let mut pending = Pending::default();
            shell.compose_form(ui, draft, &mut pending);
            asked.0 |= pending.send;
            asked.1 |= pending.detach.is_some();
            asked.2 |= pending.edit_signature;
        };
        click_through(screen, path, &mut draw);
        let texts = settled(screen, &mut draw);
        (asked, texts)
    }

    fn a_draft() -> Compose {
        Compose {
            account: 1,
            to: "b@exemple.fr".to_owned(),
            text: "corps".to_owned(),
            sign: true,
            window: 7,
            ..Compose::default()
        }
    }

    fn has(texts: &[(String, egui::Pos2)], label: &str) -> bool {
        texts.iter().any(|it| it.0 == label)
    }

    #[test]
    fn a_new_message_shows_the_least_and_asks_for_nothing() {
        let mut shell = super::tests::reading();
        shell.signatures.insert(1, None);
        let (asked, texts) = after(&shell, &mut Screen::new(), &mut a_draft(), &[]);
        assert_eq!(asked, (false, false, false));
        for hidden in ["De", "Copie cachée", SEND_KEY, "Signature"] {
            assert!(!has(&texts, hidden), "« {hidden} » : {texts:?}");
        }
        assert!(
            has(&texts, "Joindre un fichier"),
            "joindre ne se devine pas"
        );
        // La ligne « À » ne prend que sa hauteur, et « Envoyer » reste dans la fenêtre.
        let gap = place(&texts, "Objet").y - place(&texts, "À").y;
        assert!((10.0..40.0).contains(&gap), "{gap}");
        assert!(place(&texts, "Envoyer").y < 700.0);
        // Le champ garde la largeur : le bouton est au bout de la ligne.
        assert!(place(&texts, "Copie").x > 800.0, "{texts:?}");
    }

    #[test]
    fn copies_open_on_a_click_and_never_hide_who_they_name() {
        let shell = super::tests::reading();
        let mut screen = Screen::new();
        let mut draft = a_draft();
        let (_, texts) = after(&shell, &mut screen, &mut draft, &["Copie"]);
        assert!(has(&texts, "Copie cachée"), "{texts:?}");

        // Déjà remplies — « répondre à tous », un brouillon —, elles sont là d'office, et restent
        // quand on les vide.
        for (cc, bcc) in [("c@exemple.fr", ""), ("", "d@exemple.fr")] {
            let mut screen = Screen::new();
            let mut draft = Compose {
                cc: cc.to_owned(),
                bcc: bcc.to_owned(),
                ..a_draft()
            };
            let (_, texts) = after(&shell, &mut screen, &mut draft, &[]);
            assert!(has(&texts, "Copie cachée"));
            assert!(has(&texts, if cc.is_empty() { bcc } else { cc }));
            draft.cc.clear();
            draft.bcc.clear();
            let (_, texts) = after(&shell, &mut screen, &mut draft, &[]);
            assert!(has(&texts, "Copie cachée"), "retirée sous le curseur");
            // Une autre fenêtre repart repliée.
            draft.window = 8;
            let (_, texts) = after(&shell, &mut screen, &mut draft, &[]);
            assert!(!has(&texts, "Copie cachée"));
        }
    }

    #[test]
    fn the_sender_shows_when_there_is_a_choice() {
        let mut shell = super::tests::reading();
        let mut second = shell.accounts[0].clone();
        second.id = 2;
        second.address = Some("autre@exemple.fr".to_owned());
        shell.accounts.push(second);
        let mut draft = a_draft();
        let path = ["compte-a moi@exemple.fr", "compte-a autre@exemple.fr"];
        after(&shell, &mut Screen::new(), &mut draft, &path);
        assert_eq!(draft.account, 2);
    }

    #[test]
    fn the_signature_is_shown_refusable_and_editable() {
        let mut shell = super::tests::reading();
        shell.signatures.insert(1, None);
        let mut draft = a_draft();
        let path = ["Plus", "Ajouter une signature…"];
        assert!(after(&shell, &mut Screen::new(), &mut draft, &path).0.2);

        let signature = mailhtml::rich::Document::plain("Cordialement");
        shell.signatures.insert(1, Some(signature));
        let mut screen = Screen::new();
        let (_, texts) = after(&shell, &mut screen, &mut draft, &[]);
        assert!(has(&texts, "Cordialement"), "ajoutée sans être montrée");
        assert!(place(&texts, "Envoyer").y < 700.0);
        let path = ["Plus", "Modifier la signature…"];
        assert!(after(&shell, &mut Screen::new(), &mut draft, &path).0.2);
        let (_, texts) = after(&shell, &mut screen, &mut draft, &["Signature"]);
        assert!(!draft.sign);
        assert!(!has(&texts, "Cordialement"));
    }

    #[test]
    fn send_answers_the_click_and_the_keys_and_says_why_not() {
        let shell = super::tests::reading();
        let mut draft = a_draft();
        assert!(
            after(&shell, &mut Screen::new(), &mut draft, &["Envoyer"])
                .0
                .0
        );

        let keys = |draft: &mut Compose| {
            let mut sent = false;
            let enter = egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            };
            // Le modificateur a son évènement à lui, comme le système l'envoie.
            let events = vec![
                egui::Event::ModifiersChanged(egui::Modifiers::COMMAND),
                enter,
            ];
            Screen::new().frame(0.1, events, |ui| {
                let mut pending = Pending::default();
                shell.compose_form(ui, draft, &mut pending);
                sent |= pending.send;
            });
            sent
        };
        assert!(keys(&mut draft));

        draft.to.clear();
        assert!(!keys(&mut draft));
        let (asked, texts) = after(&shell, &mut Screen::new(), &mut draft, &["Envoyer"]);
        assert!(!asked.0, "parti sans destinataire");
        assert!(has(&texts, "Il manque un destinataire."));
    }

    /// Le service joindra peut-être une signature que l'écran n'a pas lue : il le dit, on peut
    /// refuser, et rien ne propose d'en écrire une par-dessus.
    #[test]
    fn a_signature_not_read_yet_is_said_and_never_overwritten() {
        let shell = super::tests::reading();
        let mut draft = a_draft();
        let unknown = "Signature pas encore lue";
        let (_, texts) = after(&shell, &mut Screen::new(), &mut draft, &["Plus"]);
        assert!(has(&texts, unknown), "{texts:?}");
        assert!(!has(&texts, "Ajouter une signature…"), "{texts:?}");
        let (asked, _) = after(
            &shell,
            &mut Screen::new(),
            &mut draft,
            &["Plus", "Signature…"],
        );
        assert!(
            !asked.2,
            "un éditeur vide s'ouvre sur une signature inconnue"
        );
        after(&shell, &mut Screen::new(), &mut draft, &[unknown]);
        assert!(!draft.sign);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod accounts_tests {
    use super::answers::Played;
    use super::*;
    use crate::settle::tests::{Screen, click_through, settled};

    #[test]
    fn a_failed_synchronisation_leads_to_the_accounts() {
        let job = |kind: &str, state: &str| dto::Job {
            id: 1,
            kind: kind.to_owned(),
            state: state.to_owned(),
            done: 0,
            total: 0,
            fraction: None,
            message: Some("aucun compte".to_owned()),
            queued_at: 1,
            finished_at: Some(2),
            filter: None,
            accounts: Vec::new(),
        };
        let button = "Vérifier les comptes…";
        let mut it = Played::new();
        it.shell.jobs = vec![job("sync", "done"), job("index", "failed")];
        let texts = settled(&mut Screen::new(), |ui| it.shell.activity_body(ui));
        assert!(!texts.iter().any(|it| it.0 == button), "{texts:?}");

        it.shell.jobs = vec![job("sync", "failed")];
        let mut screen = Screen::new();
        click_through(&mut screen, &[], |ui| it.shell.activity_body(ui));
        assert!(it.shell.settings.is_none(), "ouverts sans clic");
        click_through(&mut screen, &[button], |ui| it.shell.activity_body(ui));
        assert!(it.shell.settings.is_some());
    }

    #[test]
    fn a_remote_shell_names_no_button_its_settings_do_not_have() {
        let says = |shell: &mut Shell| {
            let texts = settled(&mut Screen::new(), |ui| shell.folders_pane(ui));
            let pane: String = texts.into_iter().map(|it| it.0 + "\n").collect();
            pane + &shell.where_to_set("Serveur d'envoi…")
        };
        let mut shell = super::tests::reading();
        let said = says(&mut shell);
        assert!(said.contains("« Ajouter un compte… »"), "{said}");
        assert!(said.contains("« Serveur d'envoi… »"), "{said}");
        shell.worker = Worker::far();
        let said = says(&mut shell);
        assert!(
            said.contains("Aucun dossier. À régler sur l'ordinateur"),
            "{said}"
        );
        assert!(!said.contains("Paramètres →"), "{said}");
    }

    /// La liste reste offerte pendant l'attente du navigateur : ce qu'on y tape ne se perd pas.
    #[test]
    fn an_answer_closes_only_the_form_it_answers() {
        use crate::settings::{AccountForm, Page, SubmissionForm};
        use crate::worker::{AccountWork, CONSENT};
        let mut it = Played::new();
        let typing = || Page {
            declaring: Some(AccountForm::new()),
            submitting: Some(SubmissionForm::default()),
            consent_url: Some("https://exemple.fr".to_owned()),
            ..Page::default()
        };
        // Ce qui reste ouvert : le compte, l'envoi, l'attente du navigateur.
        for (from, left) in [
            (AccountWork::Consent, (true, true, false)),
            (AccountWork::Declare, (false, true, true)),
            (AccountWork::Submission, (true, false, true)),
            (AccountWork::Forget, (true, true, true)),
        ] {
            it.shell.settings = Some(typing());
            it.say(Reply::AccountWritten {
                from,
                said: "fait".to_owned(),
            });
            let page = it.shell.settings.as_ref().unwrap();
            let open = (
                page.declaring.is_some(),
                page.submitting.is_some(),
                page.consent_url.is_some(),
            );
            assert_eq!(open, left, "{from:?}");
            assert_eq!(page.message.as_deref(), Some("fait"));
        }
        for (what, waits) in [("compte", true), ("comptes", true), (CONSENT, false)] {
            it.shell.settings = Some(typing());
            it.say(Reply::Failed {
                what,
                message: "refusé".to_owned(),
                transport: false,
            });
            let page = it.shell.settings.as_ref().unwrap();
            assert_eq!(page.consent_url.is_some(), waits, "{what}");
            assert!(page.failed && page.declaring.is_some(), "{what}");
        }
    }
}
