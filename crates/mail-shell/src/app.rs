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
use mailcore::addresses;
use mailhtml::blocks::{Block, Kind, Source, Style};

use crate::theme::{self, ROW_HEIGHT};
use crate::worker::{Compose, HOME, Reply, Request, Worker};
use crate::{Bench, MARK};
use mailapi::human;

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

const COMPOSE_WINDOW: &str = "mailcore-compose";
const SETTINGS_WINDOW: &str = "mailcore-settings";
const FILTERS_WINDOW: &str = "mailcore-filters";

/// Les touches, telles que le menu les montre.
const SHORTCUTS: [(&str, &str); 15] = [
    ("J  K  ou  ↓  ↑", "Message suivant, précédent"),
    ("Page préc., suiv.", "Faire défiler le message"),
    ("Entrée", "Ouvrir le message choisi"),
    ("/", "Rechercher"),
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

/// Ce qu'une ligne de la colonne de gauche a reçu.
struct SideDone {
    open: bool,
    fold: bool,
}

/// Une ligne de la colonne de gauche : toute sa largeur se clique, sa flèche la déplie.
fn side_line(ui: &mut egui::Ui, line: &crate::side::Line, here: Option<i64>) -> SideDone {
    let size = egui::vec2(ui.available_width(), ROW_HEIGHT);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &line.label));
    #[allow(clippy::cast_precision_loss)]
    let left = rect.left() + 4.0 + line.depth as f32 * 12.0;
    let arrow = egui::Rect::from_min_size(
        egui::pos2(left, rect.top()),
        egui::vec2(SIDE_ARROW, ROW_HEIGHT),
    );
    let fold = line.open.map(|open| {
        let arrow = ui
            .interact(arrow, response.id.with("plier"), egui::Sense::click())
            .on_hover_text(if open { "Replier" } else { "Déplier" });
        let label = if open { "Replier" } else { "Déplier" };
        arrow.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
        (arrow, open)
    });
    // Un compte déplié montre sa boîte de réception dessous : c'est elle qui est choisie.
    let selected =
        here.is_some() && line.folder == here && !(line.account && line.open == Some(true));
    let hovered = ui.rect_contains_pointer(rect);
    if selected || hovered {
        let fill = if selected {
            ui.visuals().selection.bg_fill
        } else {
            ui.visuals().widgets.hovered.weak_bg_fill
        };
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::ZERO, fill);
    }
    if let Some((arrow, open)) = &fold {
        let small = egui::Rect::from_center_size(arrow.rect.center(), egui::Vec2::splat(10.0));
        let icon = arrow.clone().with_new_rect(small);
        let openness = if *open { 1.0 } else { 0.0 };
        egui::collapsing_header::paint_default_icon(ui, openness, &icon);
    }
    let mut right = rect.right() - 6.0;
    // Déplié, le compte laisse sa boîte de réception porter le nombre.
    if line.unread > 0 && !(line.account && line.open == Some(true)) {
        let count = egui::RichText::new(line.unread.to_string())
            .strong()
            .color(theme::accent(ui.ctx()));
        right = cell_from_right(ui, rect, right, count, None);
    }
    let text = egui::RichText::new(&line.label);
    let text = if line.unread > 0 || line.account {
        text.strong()
    } else {
        text
    };
    let start = left + SIDE_ARROW + 2.0;
    cell(ui, rect, start, (right - start).max(0.0), text);
    let folded = fold.is_some_and(|(arrow, _)| arrow.clicked());
    // Un compte sans boîte de réception n'a rien à ouvrir : son nom le déplie.
    let nothing = line.folder.is_none();
    let clicked = response.clicked() && !folded;
    SideDone {
        open: clicked && !nothing,
        fold: folded || (clicked && nothing),
    }
}

/// La place de la flèche.
const SIDE_ARROW: f32 = 14.0;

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
    /// Les imports, l'index, le cache et les tâches de fond.
    Activity,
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
    /// Les pages dont le lecteur doit défiler à la prochaine image.
    reader_scroll: f32,

    selected: Option<i64>,
    message: Option<Box<dto::Message>>,
    /// Le corps découpé en blocs, calculé une fois par message et non à chaque image.
    body: Vec<Block>,
    /// Combien de blocs du corps sont affichés. Voir [`BODY_STEP`].
    body_shown: usize,
    opening: bool,
    /// Depuis quand le lecteur montre autre chose que le message choisi.
    behind: Option<Instant>,
    open_error: Option<String>,
    /// Toujours faux aujourd'hui : aucun geste ne demande les images, faute d'un rendu qui les charge.
    images_shown: bool,
    /// Sous la largeur des trois volets : la liste et le lecteur se remplacent au lieu de se
    /// côtoyer. Recalculé à chaque image.
    narrow: bool,
    /// Dans ce cas, c'est le lecteur qui est devant.
    reader_front: bool,
    /// Les largeurs voulues des volets : ce que l'utilisateur a tiré, pas ce que la fenêtre du
    /// moment permet. `None` tant que le lecteur n'a pas été tiré.
    side_width: f32,
    reader_width: Option<f32>,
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

    /// La panne de transport en cours, s'il y en a une.
    ///
    /// **Critère 9** : ce qui est déjà chargé reste consultable, et l'état dégradé est visible
    /// plutôt que deviné. Rien n'est effacé — une liste qui se vide parce que le réseau a
    /// hoqueté est exactement ce que le critère interdit.
    offline: Option<String>,

    /// L'hôte du démon, en mode distant : la clé du cache de lecture. `None` en embarqué.
    cache_host: Option<String>,
    /// Le store et l.outil de cette machine, en mode embarqué : ce qui rend exécutable un geste
    /// proposé par le service. Voir [`crate::gesture`].
    local: Option<crate::gesture::Local>,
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
    /// La file d'envoi, telle que le démon la voit.
    outbox: Vec<dto::Outgoing>,
    /// Le brouillon en cours, quand la fenêtre de rédaction est ouverte.
    ///
    /// Fermer sa fenêtre, ou l'application, le range dans les brouillons du service. Il n'est
    /// écrit nulle part avant.
    compose: Option<Compose>,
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

    /// Ce qui est déplié dans la colonne de gauche.
    folds: crate::side::Folds,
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
    /// Le store de cette machine, en mode embarqué — voir [`crate::gesture`].
    pub local: Option<crate::gesture::Local>,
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
            local,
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
        let folds = crate::side::Folds::load(
            cache_host
                .as_deref()
                .or_else(|| local.as_ref().map(|it| it.store.as_str()))
                .filter(|_| capture.is_none() && bench == Bench::None)
                .and_then(crate::cache::folds),
        );

        Self {
            side: crate::side::lines(&folders, &folds),
            counted: 0,
            folds,
            home: home_of(&folders),
            home_unknown: false,
            worker,
            started,
            bench,
            cache_host,
            local,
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
            reader_scroll: 0.0,
            selected: None,
            message: None,
            body: Vec::new(),
            body_shown: BODY_STEP,
            opening: false,
            behind: None,
            open_error: None,
            images_shown: false,
            narrow: false,
            reader_front: false,
            side_width: SIDE_DEFAULT,
            reader_width: None,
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
            offline: None,
            rows_announced: false,
            bench_state: BenchState::default(),
            probe: Probe::default(),
            capturing: capture.is_some(),
            capture,
            accounts: Vec::new(),
            outbox: Vec::new(),
            compose: None,
            flight: crate::drafting::InFlight::default(),
            sending: None,
            last_sent: None,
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

    /// Met une phrase dans la barre d'état, avec ce qu'elle veut dire.
    ///
    /// Une nouvelle phrase retire le bouton « Annuler l'envoi » de la précédente : il portait
    /// sur **celle-là**, et le laisser sous une autre phrase ferait annuler un envoi dont on ne
    /// parle plus.
    fn say(&mut self, tone: theme::Tone, text: impl Into<String>) {
        self.status = Some((tone, text.into()));
        self.cancellable = None;
    }

    /// Le dossier courant, s'il est connu.
    fn folder(&self) -> Option<&dto::Folder> {
        let id = self.current?;
        if id == HOME {
            return self.home.as_ref();
        }
        self.folders.iter().find(|it| it.id == id)
    }

    /// Le service ne sait pas réunir les boîtes : on ouvre la première, et on n'en parle plus.
    fn without_home(&mut self) {
        self.home_unknown = true;
        self.home = None;
        if let Some(id) = self.first_folder() {
            self.open_folder(id);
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
        self.side = crate::side::lines(&folders, &self.folds);
        self.folders = folders;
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
        self.rows.clear();
        self.cursor = None;
        self.exhausted = false;
        self.selected = None;
        self.message = None;
        self.reading_closed();
        self.body.clear();
        self.thread.clear();
        self.open_error = None;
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
        if self.loading_page || self.exhausted || self.results.is_some() {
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

    /// Ouvre un message.
    fn open_message(&mut self, id: i64, with_images: bool) {
        self.selected = Some(id);
        self.reader_front = true;
        self.opening = true;
        self.open_error = None;
        self.images_shown = with_images;
        self.worker.ask(Request::Open {
            id,
            remote_images: with_images,
        });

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
        self.ask_search(query);
    }

    /// Demande une recherche, sans rien changer à ce qu'on regarde.
    fn ask_search(&mut self, query: String) {
        self.searching = Some(query.clone());
        self.worker.ask(Request::Search {
            query,
            limit: RESULTS,
        });
    }

    /// Traite les réponses arrivées depuis la dernière image.
    fn absorb(&mut self) {
        // Relu **une fois**, quel que soit le nombre de changements annoncés : fenêtre réduite, ils
        // s'accumulent, et passeraient tous devant le prochain clic.
        let mut changed = false;
        for reply in self.worker.drain() {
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
                    self.home_unknown = folder != HOME && crate::worker::inboxes(&folders) > 1;
                    let empty = folders.is_empty();
                    self.know_folders(folders);
                    self.bootstrapped = true;
                    // Un dossier choisi entre-temps, sur la liste du cache, est ce qu'on veut voir.
                    if self.chosen {
                        continue;
                    }
                    self.refreshing_head = false;
                    // Aucun dossier : `Reply::Folders` ouvrira le premier qui viendra.
                    self.current = (!empty).then_some(folder);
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
                    } else {
                        self.fatal = Some(format!(
                            "cette coquille parle le protocole {}, le service parle {}. \
                             Mettre les deux à jour ensemble.",
                            mailapi::PROTOCOL,
                            hello.protocol
                        ));
                    }
                }
                Reply::Folders(folders) => {
                    self.know_folders(folders);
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
                    page,
                } => {
                    // Une page de rafraîchissement de tête : `after` est vide et on l'avait
                    // demandée. Elle ne suit pas le curseur, donc elle se fusionne au lieu de
                    // s'ajouter.
                    if self.refreshing_head && after.is_none() && self.current == Some(folder) {
                        self.refreshing_head = false;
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
                        // Une première page est le haut de la liste, jamais sa suite.
                        if after.is_none() {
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
                Reply::Open(message) => {
                    self.opening = false;
                    if self.bench_state.phase == Phase::Probing {
                        self.probe.open = Some("servi");
                    }
                    match *message {
                        Some(opened) => {
                            if self.bench == Bench::Open {
                                self.bench_state.open_served.push(opened.served_ms);
                            }
                            // L'échec d'un autre, ouvert juste avant, ne cache pas celui-ci.
                            if self.selected == Some(opened.message.row.id) {
                                self.open_error = None;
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
                    if let Some(page) = &mut self.settings {
                        page.accounts = found;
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
                Reply::Search { query, results } => {
                    // On est passé à autre chose : un dossier, ou une autre recherche.
                    if self.searching.take_if(|it| *it == query).is_none() {
                        continue;
                    }
                    if self.bench_state.phase == Phase::Probing {
                        self.probe.search = Some("servi");
                    }
                    let results = *results;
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
                    self.searched = query;
                    self.semantic = results.semantic;
                    if results.search_available {
                        self.results = Some(results.rows);
                    } else {
                        self.results = Some(Vec::new());
                        self.say(
                            theme::Tone::Attention,
                            "L'index plein texte est absent ou illisible : « Reconstruire \
                             l'index », dans Activité, le refait.",
                        );
                    }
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
                    match crate::drafting::addressed(&mut self.compose, window) {
                        Some(draft) => {
                            // Déposée de nouveau après un échec : elle ne manque plus.
                            draft.missing.retain(|it| !it.contains(&attached.filename));
                            draft.attachments.push(*attached);
                        }
                        None => self.say(
                            theme::Tone::Attention,
                            format!(
                                "« {} » est arrivé après la fermeture de son message : il n'y est \
                                 pas joint.",
                                attached.filename
                            ),
                        ),
                    }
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
                    if let Some(open) = crate::drafting::addressed(&mut self.compose, window) {
                        open.missing.push(message.clone());
                    }
                    self.say(theme::Tone::Failed, format!("Pièce non jointe — {message}"));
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
                Reply::Outbox(outbox) => self.outbox = outbox,
                Reply::Drafts { opening, found } => {
                    self.drafts = found;
                    if let Some(wanted) = self
                        .reopening
                        .take_if(|it| opening.is_some() && it.id == opening)
                    {
                        let fresh = self.drafts.iter().find(|it| it.id == wanted.id).cloned();
                        match fresh {
                            Some(draft) => self.replace_compose(draft),
                            None => self.say(
                                theme::Tone::Attention,
                                "Ce brouillon n'existe plus : il a été envoyé ou jeté ailleurs.",
                            ),
                        }
                    }
                }
                Reply::Saved { window, id } => {
                    self.flight.saved(window);
                    self.closing.stored(window);
                    if self.flight.was_sent(window) {
                        // Rangé pendant que l'envoi voyageait, et l'envoi est passé : le laisser
                        // ferait réapparaître dans les brouillons un message qui est parti.
                        if let Some(id) = id {
                            self.worker.ask(Request::DeleteDraft { id });
                        }
                    } else if let Some(compose) =
                        crate::drafting::addressed(&mut self.compose, window)
                    {
                        // L'identifiant revient dans **son** brouillon, s'il est encore ouvert :
                        // sans lui, l'enregistrement suivant créerait une deuxième ligne. Donné à
                        // une autre fenêtre, il lui ferait écraser celui-ci.
                        compose.draft = id;
                    }
                    self.worker.ask(Request::Drafts { opening: None });
                }
                Reply::SaveFailed {
                    draft,
                    message,
                    transport,
                } => {
                    self.flight.saved(draft.window);
                    self.closing.not_stored(&draft, &message);
                    if transport {
                        self.offline = Some(message.clone());
                    }
                    if crate::drafting::addressed(&mut self.compose, draft.window).is_some() {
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
                            self.compose = Some(*draft);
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
                    // Le brouillon de ce message n'a plus de raison d'être : il est en file, et
                    // le laisser ferait réapparaître dans les brouillons un message qui est
                    // parti. Supprimé **après** la mise en file et jamais avant : si l'envoi
                    // avait été refusé, c'est le brouillon qui aurait sauvé la frappe.
                    let draft = closed
                        .and_then(|it| it.draft)
                        .or(sent.and_then(|(_, draft)| draft));
                    if let Some(id) = draft {
                        self.worker.ask(Request::DeleteDraft { id });
                    }
                    // **Le délai vient du service, jamais d'une constante d'ici.** Écrire
                    // « 10 secondes » dans la phrase ferait mentir l'interface le jour où le
                    // maintien change, et un client distant peut parler à un démon d'une autre
                    // version que la sienne.
                    let when = if queued.hold > 0 {
                        format!(" dans {} s", queued.hold)
                    } else {
                        String::new()
                    };
                    let said = format!(
                        "Message en file d'envoi ({} destinataire(s), {}). Il partira{when}, {}.",
                        queued.recipients.len(),
                        human::bytes(queued.size),
                        self.sent_while(),
                    );
                    self.say(theme::Tone::Done, said);
                    self.cancellable = (queued.hold > 0).then_some(queued.id);
                    self.last_sent = self.sending.take().map(|it| (queued.id, it));
                    self.worker.ask(Request::Outbox);
                    self.worker.ask(Request::Drafts { opening: None });
                }
                Reply::Cancelled {
                    id,
                    cancelled,
                    draft,
                } => self.cancelled(id, cancelled, draft.map(|it| *it)),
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
                Reply::Online => {
                    self.offline = None;
                    self.page_retry = None;
                    self.ask_what_never_came();
                    // Ce que la panne a empêché de ranger, et ce qu'elle a empêché de savoir.
                    self.save_the_unsaved();
                    self.signatures_asked.clear();
                    self.worker.ask(Request::Outbox);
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
                    if self.bench_state.phase == Phase::Probing {
                        match what {
                            "message" => self.probe.open = Some(Probe::verdict(transport)),
                            "recherche" => self.probe.search = Some(Probe::verdict(transport)),
                            _ => {}
                        }
                    }
                    if what == "page" {
                        self.loading_page = false;
                        self.refreshing_head = false;
                        self.head_stale = false;
                        if transport {
                            // Le service revenu la redemande ; ce délai couvre une coupure que
                            // personne d'autre n'aurait vue finir.
                            self.page_retry = Some(Instant::now() + PAGE_RETRY);
                        } else {
                            // Refusée, elle le serait encore : la redemander à chaque image serait
                            // une boucle. Rouvrir le dossier la redemande.
                            self.exhausted = true;
                            if self.current == Some(HOME) {
                                self.without_home();
                                continue;
                            }
                        }
                    }
                    if what == "message" {
                        self.opening = false;
                        self.open_error = Some(message.clone());
                    }
                    if what == "recherche" {
                        self.searching = None;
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
                            Some(at) => self.reopen_unsaved(at),
                            None => self.replace_compose(wanted),
                        }
                    }
                    if what == "annulation" {
                        self.flight.cancelled();
                        if transport {
                            // Le bandeau dirait « service injoignable », et pas que le message
                            // part peut-être quand même.
                            self.say(
                                theme::Tone::Failed,
                                "Le service s'est coupé pendant l'annulation : le message part \
                                 peut-être quand même. Regardez « File d'envoi ».",
                            );
                        }
                    }
                    if what == "envoi" {
                        self.sending = None;
                        self.closing.not_sent(&message, transport);
                        // **Le brouillon n'est pas fermé.** Un refus veut dire que le message
                        // n'est pas en file — une adresse mal écrite, un compte sans serveur
                        // d'envoi — et jeter ce que l'utilisateur vient d'écrire serait le
                        // punir d'une faute de frappe.
                        self.flight.refused();
                        // **Une coupure n'est pas un refus** : le service a pu mettre le message en
                        // file et ne pas pouvoir le dire. « Renvoyez » ferait un doublon chez le
                        // destinataire ; la file, elle, sait.
                        if transport {
                            self.say(
                                theme::Tone::Failed,
                                "Le service s'est coupé pendant « Envoyer » : ce message est \
                                 peut-être déjà en file. Regardez « File d'envoi » avant de le \
                                 renvoyer.",
                            );
                            self.worker.ask(Request::Outbox);
                        }
                    }
                    // **Une panne de transport n'entre pas dans la barre d'état** : le bandeau
                    // « Service injoignable » la dit déjà, et il disparaît au retour du service.
                    // La barre, elle, gardait « abonnement : … » en rouge après la reprise —
                    // un échec affiché pour une situation déjà réparée.
                    if !transport {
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

    /// Jusqu'à quand la file se vide : le facteur est chez le démon, ou **dans cette application**.
    fn sent_while(&self) -> &'static str {
        if self.worker.is_remote() {
            "même si vous fermez mailcore"
        } else {
            "tant que mailcore est ouvert"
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
        if !cancelled {
            // Un « trop tard » est un cas normal de la fenêtre de rétractation : le facteur avait
            // déjà la ligne. Pas un échec de l'interface, d'où l'ambre.
            self.say(
                theme::Tone::Attention,
                "Trop tard : le message était déjà en cours de remise.",
            );
            return;
        }
        let known = draft.is_some();
        let back = draft
            .map(|it| self.reopened(it))
            .or_else(|| kept.map(|(_, it)| it));
        let Some(mut back) = back else {
            self.say(
                theme::Tone::Attention,
                "Envoi annulé : le message ne partira pas. Son contenu n'a pas pu être relu.",
            );
            return;
        };
        self.worker.ask(Request::Drafts { opening: None });
        // Une fenêtre neuve : l'ancienne compte comme envoyée, et ses enregistrements s'effacent.
        back.window = self.flight.open();
        if !known {
            back.draft = None;
        }
        if self.compose.is_none() {
            self.compose = Some(back);
            self.say(theme::Tone::Done, "Envoi annulé : le message est rouvert.");
            return;
        }
        if !known {
            self.save_draft(back);
        }
        self.say(
            theme::Tone::Done,
            "Envoi annulé : le message est dans les brouillons.",
        );
    }

    /// La fenêtre de rédaction d'un brouillon rangé.
    fn reopened(&mut self, draft: dto::Draft) -> Compose {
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
            missing: Vec::new(),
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
        // Et le sens : une moisson apporte du courrier à vectoriser, et la passe de fond pose ses
        // drapeaux dans le store. C'est ce qui fait voir un rattrapage qui commence ; la relève des
        // tâches le suit ensuite jusqu'au bout.
        if !self.background_unsupported {
            self.worker.ask(Request::SemanticStatus);
        }
        // Et la présentation, tant que l'index s'ouvrait quand elle a été donnée : la fin de
        // l'ouverture est un changement, et c'est elle qui dit si l'index répond.
        if self.hello.as_ref().is_some_and(|it| it.search_opening) {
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
        if !active && !self.catching_up() && self.view != View::Activity {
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

    /// Le mot de l'insigne « Activité » pendant un rattrapage : ce qui travaille, PDF d'abord —
    /// c'est la lecture des PDF qui passe avant chaque passage des vecteurs.
    fn background_label(&self) -> &'static str {
        let reading = self
            .background
            .as_ref()
            .and_then(|said| said.attachments.as_ref())
            .is_some_and(|pdf| pdf.state == dto::AttachmentsState::Working);
        if reading { "PDF" } else { "sens" }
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

        if let Some(message) = self.fatal.clone() {
            fatal(root, &message);
        } else {
            self.panes(root);
            // Après les panneaux : une fenêtre egui se dessine au-dessus, et l'ordre d'appel
            // décide de qui reçoit le clic.
            self.compose_window(&ctx);
            self.signature_window(&ctx);
            self.source_window(&ctx);
            self.settings_window(&ctx);
            self.filters_window(&ctx);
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
    /// Les panneaux : la barre, la ligne d'état, les dossiers, la vue centrale et le lecteur.
    ///
    /// **Les colonnes se redimensionnent**, depuis la refonte du 2026-10-09 : elles étaient fixes
    /// — 260 points et 45 % —, et un écran étroit coupait les sujets pendant qu'un écran large
    /// laissait un lecteur de 900 points pour des lignes de 70 caractères.
    fn panes(&mut self, root: &mut egui::Ui) {
        egui::Panel::top("barre").show(root, |ui| self.top_bar(ui));
        // **La ligne d'état est en bas, toujours là, et d'une ligne.** Elle était sous la barre
        // du haut, n'apparaissait qu'avec un message et poussait les trois colonnes vers le bas
        // à chaque fois : la liste sautait de vingt points sous la souris au moment précis où
        // l'utilisateur venait d'agir.
        // Seulement quand elle a quelque chose à dire. En bas, elle raccourcit la liste sans décaler
        // aucune ligne.
        if self.has_status() {
            egui::Panel::bottom("etat")
                .resizable(false)
                .show(root, |ui| self.status_bar(ui));
        }
        // **Les largeurs se bornent à la place réelle.** Sous la somme des trois minima, la
        // liste et le lecteur ne tiennent pas côte à côte : un seul des deux est dessiné.
        let width = root.available_width();
        self.narrow = width < SIDE_MIN + LIST_MIN + READER_MIN;
        let reader_beside = self.view == View::Messages && !self.narrow;
        let beside = LIST_MIN + if reader_beside { READER_MIN } else { 0.0 };
        let side_max = (width - beside).clamp(SIDE_MIN, SIDE_MAX);
        let mut side = self.side_width;
        kept_panel(
            root,
            egui::Panel::left("dossiers"),
            "dossiers",
            &mut side,
            SIDE_MIN..=side_max,
            |ui| self.folders_pane(ui),
        );
        self.side_width = side;
        // Le lecteur n'a de sens qu'à côté d'une liste de messages : la file, les brouillons et
        // l'activité prennent toute la largeur.
        if reader_beside {
            let room = root.available_width();
            let mut reader = self
                .reader_width
                .unwrap_or((width * 0.45).min(READER_DEFAULT));
            let frame = egui::Frame::side_top_panel(root.style()).inner_margin(READER_MARGIN);
            let dragged = kept_panel(
                root,
                egui::Panel::right("lecture").frame(frame),
                "lecture",
                &mut reader,
                READER_MIN..=(room - LIST_MIN).clamp(READER_MIN, READER_MAX),
                |ui| self.reader_pane(ui),
            );
            if dragged {
                self.reader_width = Some(reader);
            }
        }
        if self.view == View::Messages && self.narrow && self.reader_front {
            let frame = egui::Frame::central_panel(root.style()).inner_margin(READER_MARGIN);
            egui::CentralPanel::default().frame(frame).show(root, |ui| {
                // L'aperçu d'une pièce a son propre retour, et Échap le prend d'abord.
                if !self.parts.is_previewing() {
                    if ui.add(egui::Button::new("← Liste")).clicked() {
                        self.reader_front = false;
                    }
                    ui.add_space(8.0);
                }
                self.reader_pane(ui);
            });
            return;
        }
        egui::CentralPanel::default().show(root, |ui| match self.view {
            View::Messages => self.list_pane(ui),
            View::Outbox => self.outbox_view(ui),
            View::Drafts => self.drafts_view(ui),
            View::Activity => self.activity_view(ui),
        });
    }

    /// Le message ouvert est à l'écran : à côté de la liste, ou à sa place dans une petite
    /// fenêtre.
    fn reader_visible(&self) -> bool {
        !self.narrow || self.reader_front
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
            View::Activity => {
                self.worker.ask(Request::Sources);
                self.jobs_polled = None;
                self.worker.ask(Request::Jobs);
            }
        }
    }

    /// La barre du haut : chercher, écrire, les paramètres. Rien d'autre.
    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.set_height(30.0);

            let field = ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .desired_width(SEARCH_WIDTH)
                    .hint_text("Rechercher"),
            );
            let field = field.on_hover_text(
                "Des mots, \"une phrase exacte\", ou from:nom pour un expéditeur. Touche / ou Ctrl+F.",
            );
            if std::mem::take(&mut self.focus_search) {
                field.request_focus();
            }
            // La touche est prise ici : le clavier de la liste, lu plus loin dans la même image, y
            // verrait sinon « ouvrir le message choisi ».
            let enter = |input: &mut egui::InputState| {
                input.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
            };
            if field.lost_focus() && ui.input_mut(enter) {
                self.run_search();
            }
            if self.results.is_some()
                && ui
                    .add(egui::Button::new("Effacer"))
                    .on_hover_text("Revenir au dossier")
                    .clicked()
            {
                self.clear_search();
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                self.main_menu(ui);
                // « Écrire » est le seul bouton plein de l'interface : c'est l'action, le reste
                // se consulte. Désactivé quand aucun compte ne peut envoyer, plutôt qu'ouvrant
                // un formulaire dont le bouton refuserait sans dire pourquoi — critère 8.
                let can_send = self.default_sender().is_some();
                if ui
                    .add_enabled(
                        can_send,
                        primary(ui, "✉ Écrire", ""),
                    )
                    .on_hover_text(with_key("Nouveau message", WRITE_KEY))
                    .on_disabled_hover_text(
                        format!(
                            "Aucun compte n'a de serveur d'envoi. {}",
                            self.where_to_set("Serveur d'envoi…")
                        ),
                    )
                    .clicked()
                {
                    self.start_compose();
                }
                // Seulement ce qui change ce qu'on peut faire : la recherche ne répond pas.
                if let Some(hello) = &self.hello {
                    if hello.search_opening {
                        ui.weak("La recherche se prépare…");
                    } else if !hello.search_available {
                        ui.weak("Recherche indisponible");
                    }
                }
                if self.searching.is_some() || self.loading_page || self.opening {
                    ui.spinner();
                }
            });
        });

        // **Le bandeau du critère 9.** Il dit ce qui marche encore et ce qui ne marche plus :
        // « rien ne gèle et rien ne ment ». Il ne propose pas de réessayer, parce que
        // l'abonnement le fait déjà tout seul, toutes les deux secondes. Il reste en haut, et
        // c'est le seul : une panne de service change ce que tout l'écran veut dire.
        if let Some(reason) = self.offline.clone() {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(theme::warn(ui.ctx()), "⚠ Service injoignable.");
                ui.label(
                    "La liste déjà chargée reste consultable ; ouvrir un message et chercher \
                     ne fonctionneront pas.",
                );
                ui.weak(reason);
            });
        }
    }

    /// Ce qu'on règle ou qu'on consulte rarement, derrière un seul bouton.
    fn main_menu(&mut self, ui: &mut egui::Ui) {
        ui.menu_button("⚙", |ui| {
            ui.set_min_width(180.0);
            if ui.button("Paramètres").clicked() {
                self.show_settings(ui.ctx());
                ui.close();
            }
            if ui
                .button("Filtres")
                .on_hover_text("Ranger le courrier qui arrive dans des dossiers")
                .clicked()
            {
                if self.filters.is_some() {
                    crate::window::raise(ui.ctx(), FILTERS_WINDOW);
                } else {
                    self.open_filters();
                }
                ui.close();
            }
            ui.separator();
            for (view, name) in [
                (View::Outbox, "File d'envoi"),
                (View::Drafts, "Brouillons de cet ordinateur"),
                (View::Activity, "Activité"),
            ] {
                if ui.button(name).clicked() {
                    self.show_view(view);
                    ui.close();
                }
            }
            ui.separator();
            ui.menu_button("Raccourcis clavier", |ui| {
                egui::Grid::new("raccourcis").num_columns(2).show(ui, |ui| {
                    for (key, what) in SHORTCUTS {
                        ui.label(key_hint(key));
                        ui.label(what);
                        ui.end_row();
                    }
                });
            });
        })
        .response
        .on_hover_text("Paramètres, filtres, envois, activité");
    }

    /// Quitte la recherche et revient au dossier.
    fn clear_search(&mut self) {
        self.results = None;
        self.searching = None;
        self.semantic = None;
        self.semantic_retry = None;
        self.query.clear();
    }

    /// La ligne d'état : la dernière phrase, dans la couleur de ce qu'elle dit, et à droite la
    /// tâche de fond en cours.
    /// Vrai si la barre du bas a quelque chose à dire. Vide, elle ne se dessine pas.
    fn has_status(&self) -> bool {
        self.status.is_some()
            || self.parts.saving() > 0
            || self.jobs.iter().any(|job| job.state == "running")
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.set_height(ROW_HEIGHT);
            if let Some((tone, text)) = self.status.clone() {
                let mark = match tone {
                    theme::Tone::Done => "✔ ",
                    theme::Tone::Failed => "✖ ",
                    theme::Tone::Attention => "⚠ ",
                    theme::Tone::Info => "",
                };
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!("{mark}{text}")).color(tone.color(ui.ctx())),
                    )
                    .truncate(),
                )
                .on_hover_text(&text);
                if let Some(id) = self.cancellable
                    && ui
                        .small_button("Annuler l'envoi")
                        .on_hover_text(
                            "Retire le message de la file. Ne marche que tant que le facteur \
                             ne l'a pas pris.",
                        )
                        .clicked()
                {
                    // La ligne ne décide de rien : elle demande, et c'est le store qui tranche.
                    // Le bouton disparaît tout de suite pour qu'un second clic ne parte pas
                    // pendant que le premier voyage.
                    self.cancellable = None;
                    self.flight.cancel();
                    self.worker.ask(Request::Cancel { id });
                }
                if ui
                    .small_button("×")
                    .on_hover_text("Effacer ce message")
                    .clicked()
                {
                    self.status = None;
                    self.cancellable = None;
                }
            }

            let mut to_activity = false;
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // La tâche en cours, en une ligne : de quoi savoir qu'une synchronisation
                // avance sans ouvrir l'activité. Un clic l'ouvre.
                let running = self.jobs.iter().find(|job| job.state == "running");
                if let Some(job) = running {
                    // De droite à gauche : la barre d'abord, donc à droite, puis le nom.
                    match job.fraction {
                        Some(fraction) => {
                            ui.add(
                                egui::ProgressBar::new(fraction)
                                    .desired_width(STATUS_PROGRESS)
                                    .show_percentage(),
                            );
                        }
                        None => {
                            ui.spinner();
                        }
                    }
                    to_activity = ui
                        .add(
                            egui::Label::new(egui::RichText::new(job_label(job)).weak())
                                .sense(egui::Sense::click()),
                        )
                        .on_hover_text("Voir l'activité")
                        .clicked();
                }
                // Ici et pas seulement sur le bouton de la pièce : on a pu quitter son message.
                match self.parts.saving() {
                    0 => {}
                    1 => {
                        ui.weak("Enregistrement…");
                    }
                    many => {
                        ui.weak(format!("Enregistrement de {many} pièces…"));
                    }
                }
            });
            if to_activity {
                self.show_view(View::Activity);
            }
        });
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
        ui.weak(
            "Enregistrés à la fermeture de la fenêtre de rédaction, et jamais envoyés d'eux-mêmes.",
        );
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
                        if ui
                            .link(elide(&draft.label, 90))
                            .on_hover_text("Rouvrir ce brouillon")
                            .clicked()
                        {
                            to_open = Some(draft.clone());
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .small_button("Jeter")
                                .on_hover_text("Supprime ce brouillon. Rien n'est envoyé.")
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
                crate::window::raise(ui.ctx(), COMPOSE_WINDOW);
            } else {
                // La liste date peut-être d'avant le dernier enregistrement : on ouvre ce que le
                // service rendra, jamais cette copie — la refermer l'écrirait par-dessus.
                self.worker.ask(Request::Drafts { opening: draft.id });
                self.reopening = Some(draft);
            }
        }
        if let Some(id) = to_delete {
            // Si c'est celui qui est ouvert, la fenêtre perd son identifiant : sa fermeture
            // écrira alors une ligne neuve plutôt que de ressusciter celle qu'on vient de
            // jeter.
            if let Some(compose) = self.compose.as_mut()
                && compose.draft == Some(id)
            {
                compose.draft = None;
            }
            self.worker.ask(Request::DeleteDraft { id });
            self.worker.ask(Request::Drafts { opening: None });
        }
    }

    /// Ouvre ce brouillon, et range ce qui était en cours d'écriture.
    fn replace_compose(&mut self, draft: dto::Draft) {
        if self.compose.as_ref().is_some_and(|it| it.draft == draft.id) {
            return;
        }
        let next = self.reopened(draft);
        self.park_compose();
        self.compose = Some(next);
    }

    /// Rouvre un brouillon que le service n'a pas pris.
    fn reopen_unsaved(&mut self, at: usize) {
        if at >= self.unsaved.len() {
            return;
        }
        let mut next = self.unsaved.remove(at);
        next.window = self.flight.open();
        self.park_compose();
        self.compose = Some(next);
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
            format!("⚙ → Paramètres → « {button} ».")
        }
    }

    /// Ouvre la fenêtre de rédaction, vide.
    fn start_compose(&mut self) {
        let Some(account) = self.default_sender() else {
            self.say(
                theme::Tone::Attention,
                format!(
                    "Aucun compte ne peut envoyer. {}",
                    self.where_to_set("Serveur d'envoi…")
                ),
            );
            return;
        };
        self.park_compose();
        self.compose = Some(Compose {
            account,
            window: self.flight.open(),
            ..Compose::default()
        });
    }

    /// Range le message en cours d'écriture parmi les brouillons, avant de le remplacer.
    ///
    /// « Écrire », « Répondre » et « Transférer » remplaçaient la fenêtre ouverte **sans rien
    /// garder** : un clic de trop perdait un message à moitié écrit. Les raccourcis d'une
    /// touche rendaient la chose bien plus facile — « R » tapé dans la fenêtre principale —, d'où
    /// la règle, au seul endroit qui remplace. Un brouillon vide n'écrit rien : le service le
    /// sait.
    ///
    /// Le transfert demande ses pièces jointes **avant** d'appeler cette fonction : elles
    /// arrivent par `Reply::Attached`, qui n'est lu qu'au début d'une image suivante — quand la
    /// nouvelle fenêtre est déjà en place.
    fn park_compose(&mut self) {
        self.signatures_asked.clear();
        if let Some(current) = self.compose.take() {
            self.save_draft(current);
        }
    }

    /// Demande au service de ranger ce message. **Le seul endroit qui le demande** : la fermeture de
    /// l'application attend tout ce qui passe par ici.
    fn save_draft(&mut self, draft: Compose) {
        self.flight.save(draft.window);
        self.worker.ask(Request::SaveDraft(Box::new(draft)));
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
            self.say(theme::Tone::Attention, "Aucun compte ne peut envoyer.");
            return;
        };

        // **La règle de fil vit dans `mailsmtp::compose`**, pas ici. Elle était écrite dans
        // cette fonction, donc invérifiable ailleurs : le banc du critère 1 la vérifie
        // maintenant sur les vrais fils du corpus, et il appelle la même fonction que cette
        // fenêtre. Deux copies auraient fini par ne plus dire la même chose, et un fil cassé
        // ne se voit que chez le destinataire.
        let threading =
            mailsmtp::compose::reply_threading(message.message_id.as_deref(), &message.references);
        let subject = mailsmtp::compose::reply_subject(&message.row.subject);

        // Les destinataires d'origine, moins soi et moins l'expéditeur — qui est déjà dans
        // « À ». Sans le second filtre, l'expéditeur reçoit la réponse deux fois.
        //
        // On compare des **adresses entières** : `anne@x.fr` n'est pas `marianne@x.fr`. Et chaque
        // ligne de `to` est une boîte, quoi que dise le nom que l'expéditeur y a mis.
        let elsewhere = answers_elsewhere(message);
        let to = if elsewhere {
            message.reply_to.clone()
        } else {
            vec![message.row.from.clone()]
        };
        let cc = if everyone {
            let known: Vec<String> = to
                .iter()
                .map(|it| addresses::one(it).1.to_lowercase())
                .chain(self.accounts.iter().filter_map(own_address))
                .chain([message.row.from.to_lowercase()])
                .collect();
            let others: Vec<String> = message
                .to
                .iter()
                .map(|it| addresses::one(it))
                .filter(|(_, address)| !known.contains(&address.to_lowercase()))
                .map(|(name, address)| addresses::write(name.as_deref(), &address))
                .collect();
            others.join(", ")
        } else {
            String::new()
        };

        let next = Compose {
            account,
            to: to.join(", "),
            cc,
            notice: elsewhere.then(|| {
                format!(
                    "Ce message demande que la réponse aille à cette adresse, qui n'est pas celle \
                     de son expéditeur ({}).",
                    message.row.from
                )
            }),
            subject,
            text: quoted(message),
            in_reply_to: threading.in_reply_to,
            references: threading.references,
            window: self.flight.open(),
            ..Compose::default()
        };
        self.park_compose();
        self.compose = Some(next);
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
            self.say(theme::Tone::Attention, "Aucun compte ne peut envoyer.");
            return;
        };

        let subject = if message.row.subject.to_lowercase().starts_with("tr:") {
            message.row.subject.clone()
        } else {
            format!("Tr: {}", message.row.subject)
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
                format!("Transfert : reprise de {pieces} pièce(s) jointe(s) en cours…"),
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

        self.park_compose();
        self.compose = Some(next);
    }
    /// La fenêtre de rédaction.
    ///
    /// ## Une fenêtre, pas un panneau
    ///
    /// Elle se déplace et se redimensionne, et surtout elle **ne remplace pas la liste** : on
    /// écrit en regardant le message auquel on répond. C'est la première chose qui manque dans
    /// les clients qui ouvrent la rédaction en plein écran.
    ///
    /// ## Ce qu'elle ne valide pas
    ///
    /// Les adresses. La validation est chez le démon, qui écrit la commande SMTP ; une copie
    /// ici serait une deuxième règle à tenir d'accord avec la première. Ce que la fenêtre fait
    /// est **montrer** le refus, et ne pas jeter le brouillon quand il arrive.
    /// La fenêtre de l'éditeur de signature.
    ///
    /// ## Une fenêtre du système, pour la même raison que la rédaction
    ///
    /// Elle s'ouvre **depuis** la fenêtre de rédaction, qui est déjà un viewport du système :
    /// un `egui::Window` vivrait dans la fenêtre principale, donc derrière celle de rédaction,
    /// et le bouton qui l'ouvre semblerait ne rien faire.
    ///
    /// ## Elle n'attend rien du réseau
    ///
    /// Enregistrer écrit une ligne dans le store par le service, et la fenêtre ne se ferme
    /// qu'à la réponse — quelques millisecondes sur une écriture locale. Rien ici ne parle à un
    /// serveur : une signature ne quitte la machine qu'à l'intérieur d'un message.
    fn signature_window(&mut self, ctx: &egui::Context) {
        // Sortie de l'état pendant le dessin : le layouter emprunte le document, donc `self`
        // ne peut pas être emprunté en écriture au même moment. Le même motif que le brouillon.
        let Some(mut editor) = self.editor.take() else {
            return;
        };
        let mut open = true;
        let mut outcome = crate::signature::Outcome::Idle;

        crate::window::show(
            ctx,
            "mailcore-signature",
            "Signature",
            [560.0, 420.0],
            [420.0, 320.0],
            |window| {
                let closing = window.input(|it| it.viewport().close_requested());
                egui::CentralPanel::default().show(window, |ui| {
                    let unsaved = editor.unsaved();
                    if editor.leaving.settle(ui, closing, unsaved) {
                        open = false;
                    }
                    let account = self
                        .accounts
                        .iter()
                        .find(|it| it.id == editor.account)
                        .and_then(|it| it.address.clone().or_else(|| Some(it.name.clone())))
                        .unwrap_or_else(|| "—".to_owned());
                    ui.horizontal(|ui| {
                        ui.weak("Signature de");
                        ui.label(&account);
                    });
                    ui.separator();
                    outcome = editor.show(ui);
                });
            },
        );

        match outcome {
            crate::signature::Outcome::Save => {
                let document = editor.document().clone();
                editor.saving = true;
                self.worker.ask(Request::SetSignature {
                    account: editor.account,
                    signature: Some(document),
                });
                self.editor = Some(editor);
            }
            // Annuler jette ce qui a été tapé sans rien écrire : la signature rangée n'a pas
            // bougé, et c'est ce que la fenêtre de rédaction affichera toujours.
            crate::signature::Outcome::Cancel => {}
            crate::signature::Outcome::Idle => {
                self.editor = if open { Some(editor) } else { None };
            }
        }
    }

    /// La fenêtre de paramètres : les comptes, et par où ils lisent et envoient.
    ///
    /// ## Elle ne parle pas à l'API, et c'est tout le point
    ///
    /// Déclarer un compte écrit un secret. La demande part donc vers `Link`, qui l'exécute
    /// localement — voir `crate::settings` pour le raisonnement complet, et `Link::stage` pour
    /// le précédent.
    fn settings_window(&mut self, ctx: &egui::Context) {
        let Some(mut page) = self.settings.take() else {
            return;
        };
        let mut open = true;
        let mut outcome = crate::settings::Outcome::Idle;

        crate::window::show(
            ctx,
            SETTINGS_WINDOW,
            "Paramètres",
            [720.0, 620.0],
            [460.0, 360.0],
            |window| {
                let closing = window.input(|it| it.viewport().close_requested());
                egui::CentralPanel::default().show(window, |ui| {
                    let unsaved = page.unsaved();
                    if page.leaving.settle(ui, closing, unsaved) {
                        open = false;
                    }
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            outcome = page.show(ui);
                        });
                });
            },
        );

        match outcome {
            crate::settings::Outcome::Declare(form) => {
                self.worker.ask(Request::DeclareAccount(form));
            }
            crate::settings::Outcome::Submission(form) => {
                self.worker.ask(Request::SetSubmission(form));
            }
            crate::settings::Outcome::Forget(id) => {
                self.worker.ask(Request::ForgetAccount { id });
            }
            crate::settings::Outcome::Consent(form) => {
                self.worker.ask(Request::Consent(form));
            }
            crate::settings::Outcome::Sync(account) => {
                self.worker.ask(Request::StartSync { account });
                self.worker.ask(Request::Jobs);
                // L'activité s'ouvre toute seule : une moisson lancée sans rien à regarder
                // ressemble à un bouton qui n'a rien fait, et l'utilisateur reclique.
                self.show_view(View::Activity);
                page.message = Some(format!(
                    "Synchronisation du compte #{account} lancée. Sa progression s'affiche \
                     dans « Activité », à gauche de la fenêtre principale."
                ));
                page.failed = false;
            }
            crate::settings::Outcome::Idle => {}
        }

        self.settings = if open { Some(page) } else { None };
    }

    /// La fenêtre des filtres. Elle passe par l'API, contrairement aux paramètres : une règle ne
    /// porte aucun secret, et c'est le démon — distant ou non — qui l'applique.
    fn filters_window(&mut self, ctx: &egui::Context) {
        let Some(mut page) = self.filters.take() else {
            return;
        };
        let mut open = true;
        let mut outcome = crate::filters::Outcome::Idle;
        crate::window::show(
            ctx,
            FILTERS_WINDOW,
            "Filtres",
            [760.0, 620.0],
            [480.0, 360.0],
            |window| {
                let closing = window.input(|it| it.viewport().close_requested());
                egui::CentralPanel::default().show(window, |ui| {
                    let unsaved = page.unsaved();
                    if page.leaving.settle(ui, closing, unsaved) {
                        open = false;
                    }
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            outcome = page.show(ui, &self.accounts, &self.folders);
                        });
                });
            },
        );
        match outcome {
            crate::filters::Outcome::Idle => {}
            crate::filters::Outcome::Load(account) => {
                self.worker.ask(Request::Filters { account });
            }
            crate::filters::Outcome::Save(form) => {
                self.worker.ask(Request::SaveFilter(form));
            }
            crate::filters::Outcome::Delete(id) => {
                if let Some(account) = page.account {
                    self.worker.ask(Request::DeleteFilter { account, id });
                }
            }
            crate::filters::Outcome::Reorder { account, ids } => {
                self.worker.ask(Request::ReorderFilters { account, ids });
            }
            crate::filters::Outcome::Try(id) => {
                self.worker.ask(Request::ApplyFilter { id, dry_run: true });
            }
            crate::filters::Outcome::Apply(id) => {
                self.worker.ask(Request::ApplyFilter { id, dry_run: false });
            }
        }
        self.filters = if open { Some(page) } else { None };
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

    /// Montre les paramètres. Déjà ouverte, la fenêtre revient devant : la refaire effacerait ce
    /// qu'on y a tapé.
    fn show_settings(&mut self, ctx: &egui::Context) {
        if self.settings.is_some() {
            crate::window::raise(ctx, SETTINGS_WINDOW);
        } else {
            self.open_settings();
        }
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

    /// Demande la signature de ce compte, une seule fois — puis de nouveau à la fenêtre suivante, ou
    /// au retour du service, si elle n'a pas pu être lue.
    fn know_signature(&mut self, account: i64) {
        if !self.signatures.contains_key(&account) && self.signatures_asked.insert(account) {
            self.worker.ask(Request::Signature { account });
        }
    }

    fn compose_window(&mut self, ctx: &egui::Context) {
        let Some(mut draft) = self.compose.clone() else {
            return;
        };
        self.know_signature(draft.account);
        let mut open = true;
        // Ce que le formulaire relève pendant le dessin, et que cette fonction consomme après.
        let mut pending = Pending::default();
        // Les fichiers déposés sur la fenêtre, à ranger dans le magasin.
        let mut dropped: Vec<camino::Utf8PathBuf> = Vec::new();
        // Vrai pendant qu'un fichier survole la fenêtre.
        let mut hovering = false;

        let title = if draft.in_reply_to.is_some() {
            "Répondre"
        } else {
            "Nouveau message"
        };

        // **Une vraie fenêtre du système, pas un panneau flottant.** C'était un
        // `egui::Window`, qui vit *à l'intérieur* de la fenêtre principale : impossible de le
        // déplacer sur un autre écran, absent de la barre des tâches et d'Alt-Tab, et coupé par
        // les bords de la fenêtre parente. Écrire un message en regardant le message auquel on
        // répond était l'intention, et elle n'était pas tenable.
        //
        // Un viewport **immédiat** et non différé : le rappel d'un viewport différé doit être
        // `Send + Sync + 'static`, donc il ne peut pas toucher le brouillon local — il faudrait
        // mettre tout l'état de la rédaction derrière un `Arc<Mutex<…>>`. L'immédiat s'exécute
        // dans l'image courante et emprunte ce qu'il veut.
        //
        // Le prix de l'immédiat : la fenêtre parente redessine quand l'enfant redessine. Pour
        // une fenêtre de rédaction ouverte quelques minutes, c'est sans conséquence.
        //
        // Sur un système sans multi-fenêtre, `egui` retombe sur un panneau intégré
        // (`ViewportClass::Embedded`) : dégradé, pas cassé.
        crate::window::show(
            ctx,
            COMPOSE_WINDOW,
            title,
            [620.0, 560.0],
            // Le minimum est posé sur la **fenêtre du système** : c'est lui qui empêche de la
            // réduire jusqu'à ce que les étiquettes ne tiennent plus à côté de leurs champs.
            [COMPOSE_MIN_WIDTH, COMPOSE_MIN_HEIGHT],
            |window| {
                // La croix de la fenêtre : c'est le système qui la demande, et sans ce relevé
                // elle ne fermerait rien.
                if window.input(|it| it.viewport().close_requested()) {
                    open = false;
                }
                // **Le glisser-déposer, et pas un sélecteur de fichiers.** Un sélecteur
                // demanderait une dépendance de plus — `egui` n'en a pas — et le geste naturel
                // pour joindre un fichier est de le déposer sur la fenêtre. Ce que la
                // plate-forme donne ici est un **chemin**, qui ne quitte pas ce processus :
                // voir `worker::Link::stage`.
                //
                // Les chemins sont relevés dans la fermeture et consommés après : demander le
                // rangement d'ici demanderait `&mut self` alors que le dessin le tient.
                dropped.extend(
                    window
                        .input(|it| it.raw.dropped_files.clone())
                        .iter()
                        .map(|file| file.path().to_path_buf())
                        .filter_map(|path| camino::Utf8PathBuf::from_path_buf(path).ok()),
                );
                hovering = window.input(|it| !it.raw.hovered_files.is_empty());

                egui::CentralPanel::default().show(window, |ui| {
                    self.compose_form(ui, &mut draft, &mut pending);
                    if hovering {
                        // Un retour pendant le survol : sans lui, l'utilisateur ne sait pas
                        // que la fenêtre accepte ce qu'il tient.
                        ui.separator();
                        ui.colored_label(
                            ui.visuals().warn_fg_color,
                            "Déposer pour joindre le fichier.",
                        );
                    }
                });
            },
        );

        if let Some(index) = pending.detach
            && index < draft.attachments.len()
        {
            // Retirée du brouillon seulement : son blob reste dans le magasin et devient
            // orphelin, ce que `mail doctor` compte. Le supprimer ici demanderait de savoir
            // qu'aucun autre brouillon ne l'utilise.
            draft.attachments.remove(index);
        }
        // Un fichier déposé dans l'image même du clic : le bouton ne le savait pas encore en route.
        let sending = pending.send && dropped.is_empty();
        for path in dropped {
            // Le rangement est un aller-retour par le fil du service : il lit le fichier et
            // le compresse, ce qui pour 25 Mo prend le temps qu'il prend. L'interface ne
            // l'attend pas — règle 3 — et la pièce apparaîtra à la réponse.
            self.say(
                theme::Tone::Info,
                format!("{} : rangement en cours…", path.as_str()),
            );
            self.flight.attach(draft.window);
            self.worker.ask(Request::Attach {
                path,
                window: draft.window,
            });
        }
        if pending.edit_signature && self.editor.is_none() {
            self.editor = Some(crate::signature::Editor::new(
                draft.account,
                self.signatures.get(&draft.account).cloned().flatten(),
            ));
        }
        if sending {
            self.flight.send(draft.window, draft.draft);
            self.sending = Some(draft.clone());
            // **La coquille demande la signature, elle ne la compose pas.** Le brouillon porte
            // `sign`, et c'est le démon qui l'ajoute par `Draft::sign_with` — la même fonction
            // que `mail send --signature`. Une deuxième implémentation ici enverrait un jour à
            // quelqu'un une signature en double.
            self.worker.ask(Request::Send(Box::new(draft.clone())));
        }
        self.settle_completion(&mut draft, pending.active, pending.insert);
        // Le brouillon modifié est **toujours** réécrit en mémoire, y compris quand on ferme :
        // c'est ce qui fait qu'une frappe n'est pas perdue à l'image suivante.
        if open {
            self.compose = Some(draft);
        } else {
            // **Fermer enregistre.** C'était la seule chose qui jetait le brouillon, et
            // fermer la fenêtre par mégarde perdait tout ce qui n'était pas parti. Un
            // brouillon vide n'écrit rien — le service le sait — donc ouvrir puis refermer
            // sans rien taper ne laisse pas de trace.
            //
            // Rien n'est attendu : la fenêtre se ferme tout de suite, et l'écriture arrive
            // par `Reply::Saved`. Règle 3 du `CLAUDE.md`.
            //
            // Même dans l'image du clic « Envoyer » : si l'envoi est refusé, c'est ce brouillon qui
            // reste ; s'il passe, `Reply::Saved` l'efface.
            self.save_draft(draft);
            self.compose = None;
        }
    }

    /// Le formulaire de rédaction, dans le `Ui` qu'on lui donne.
    ///
    /// Séparé de [`Shell::compose_window`] parce que le premier décide **où** dessiner — une
    /// fenêtre du système — et celui-ci **quoi**. La séparation n'est pas cosmétique : elle est
    /// ce qui a permis de changer de contenant sans toucher au formulaire.
    fn compose_form(&self, ui: &mut egui::Ui, draft: &mut Compose, pending: &mut Pending) {
        // Il part tel qu'il est : ce qu'on y ajouterait maintenant serait jeté avec la fenêtre.
        if self.flight.sends(draft.window) {
            ui.disable();
        }
        // Ctrl+Entrée envoie, comme dans tous les clients. **Consommé avant le corps** : le
        // champ multiligne dessiné plus bas y verrait sinon une Entrée, et le message partirait
        // avec un saut de ligne de plus. Même porte que le bouton, donc même garde, appliquée
        // au pied du formulaire : rien sans destinataire, rien pendant qu'un envoi voyage.
        let shortcut =
            ui.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter));
        // Le champ de destinataires qui a le focus, pour y ancrer la liste des propositions.
        // Relevé dans la grille et consommé après : la liste doit flotter **au-dessus** du
        // formulaire, donc elle se dessine hors de la cellule qui l'a produite.
        let mut focused: Option<egui::Response> = None;
        // Les copies ne se montrent qu'au clic, ou dès qu'elles portent quelqu'un. Une fois là,
        // elles restent : vider le champ ne doit pas le retirer sous le curseur. Retenu par
        // fenêtre, et dans la mémoire d'egui : le brouillon part au service, pas ceci.
        let remembered = egui::Id::new(("compose-copies", draft.window));
        let mut copies = !draft.cc.is_empty()
            || !draft.bcc.is_empty()
            || ui.data(|data| data.get_temp(remembered)).unwrap_or(false);

        egui::Grid::new("compose-entetes")
            .num_columns(2)
            .spacing([8.0, 4.0])
            .show(ui, |ui| {
                // Un seul compte, et c'est lui : rien à choisir, donc rien à montrer.
                let alone = matches!(&self.accounts[..], [it] if it.id == draft.account);
                if !alone {
                    ui.label("De");
                    // **La liste montre tous les comptes, pas seulement ceux qui peuvent envoyer.**
                    //
                    // Elle ne montrait que les seconds, et disparaissait quand il n'y en avait
                    // qu'un : sur un profil où un seul compte a un serveur de soumission, il n'y
                    // avait donc *rien* à cliquer et rien qui explique pourquoi. « On ne peut pas
                    // choisir l'adresse d'envoi ? » était la question, et la réponse était dans un
                    // fichier de configuration.
                    //
                    // Les comptes sans serveur d'envoi apparaissent maintenant, **grisés**, avec au
                    // survol le geste qui les rend utilisables. Un choix absent qu'on explique
                    // vaut mieux qu'un choix absent.
                    let current = self
                        .accounts
                        .iter()
                        .find(|it| it.id == draft.account)
                        .map_or("—", |it| it.address.as_deref().unwrap_or(&it.name));
                    if self.accounts.len() <= 1 {
                        ui.label(current);
                    } else {
                        egui::ComboBox::from_id_salt("compose-de")
                            .selected_text(current)
                            .show_ui(ui, |ui| {
                                for account in &self.accounts {
                                    let label = account.address.as_deref().unwrap_or(&account.name);
                                    if account.can_send && account.enabled {
                                        ui.selectable_value(&mut draft.account, account.id, label);
                                    } else {
                                        // Grisé, et jamais sélectionnable : le choisir mettrait en
                                        // file un message que personne ne peut remettre, et le
                                        // démon le refuserait de toute façon. Un compte en pause
                                        // — « Oublier… » — passait : il garde son serveur d'envoi.
                                        let why = if account.enabled {
                                            format!(
                                                "Pas de serveur d'envoi. {}",
                                                self.where_to_set("Serveur d'envoi…")
                                            )
                                        } else if self.worker.is_remote() {
                                            format!("Compte en pause. {}", self.where_to_set(""))
                                        } else {
                                            "Compte en pause : reconnectez-le dans Paramètres pour                                              envoyer avec lui."
                                                .to_owned()
                                        };
                                        ui.add_enabled(
                                            false,
                                            egui::Button::selectable(false, label),
                                        )
                                        .on_disabled_hover_text(why);
                                    }
                                }
                            });
                    }
                    ui.end_row();
                }

                ui.label("À");
                // Une hauteur donnée : sans elle, la ligne prendrait toute celle de la fenêtre.
                let line = egui::vec2(ui.available_width(), ui.spacing().interact_size.y);
                let to = ui
                    .allocate_ui_with_layout(
                        line,
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            if !copies
                                && ui
                                    .small_button("Copie")
                                    .on_hover_text("Mettre quelqu'un en copie, visible ou cachée")
                                    .clicked()
                            {
                                copies = true;
                            }
                            ui.add(
                                egui::TextEdit::singleline(&mut draft.to)
                                    .desired_width(f32::INFINITY)
                                    .hint_text("jean@exemple.fr, marie@exemple.fr"),
                            )
                        },
                    )
                    .inner;
                if to.has_focus() {
                    pending.active = Some((Field::To, draft.to.clone()));
                    focused = Some(to);
                }
                ui.end_row();

                if copies {
                    ui.label("Copie");
                    let cc = ui.add(
                        egui::TextEdit::singleline(&mut draft.cc).desired_width(f32::INFINITY),
                    );
                    if cc.has_focus() {
                        pending.active = Some((Field::Cc, draft.cc.clone()));
                        focused = Some(cc);
                    }
                    ui.end_row();

                    ui.label("Copie cachée");
                    let bcc = ui.add(
                        egui::TextEdit::singleline(&mut draft.bcc)
                            .desired_width(f32::INFINITY)
                            .hint_text("invisible pour les autres destinataires"),
                    );
                    if bcc.has_focus() {
                        pending.active = Some((Field::Bcc, draft.bcc.clone()));
                        focused = Some(bcc);
                    }
                    ui.end_row();
                }

                ui.label("Sujet");
                ui.add(egui::TextEdit::singleline(&mut draft.subject).desired_width(f32::INFINITY));
                ui.end_row();
            });
        ui.data_mut(|data| data.insert_temp(remembered, copies));

        if let Some(notice) = &draft.notice {
            ui.colored_label(theme::warn(ui.ctx()), notice);
        }

        // **Les propositions sont une liste déroulante sous le champ**, et non plus une rangée
        // de pastilles sous le formulaire.
        //
        // La rangée avait deux défauts, et le second était le vrai : elle était laide, et elle
        // ne disait pas à quel champ elle appartenait. Une liste ancrée **sous le champ qui a
        // le focus** répond aux deux — c'est ce que fait n'importe quel champ d'adresses — et
        // elle flotte, donc elle ne pousse plus rien à chaque frappe.
        if let Some((field, _)) = pending.active.as_ref()
            && self.suggesting == Some(*field)
            && !self.suggestions.is_empty()
            && let Some(anchor) = focused.as_ref()
        {
            egui::Popup::from_response(anchor)
                // Ouverte tant qu'il y a des propositions : ce n'est pas un menu qu'on
                // déplie, c'est le retour d'une frappe.
                .open(true)
                // Aussi large que le champ : une liste d'adresses plus étroite que son champ
                // tronque les longues, et c'est la fin qui distingue deux adresses proches.
                .width(anchor.rect.width())
                .gap(2.0)
                .layout(egui::Layout::top_down_justified(egui::Align::Min))
                // La fermeture est décidée par les propositions elles-mêmes : elles
                // disparaissent quand le champ change ou quand le focus s'en va. Un clic
                // dehors ne doit pas la fermer « pour de bon », sinon la frappe suivante ne la
                // ramènerait pas.
                .close_behavior(egui::PopupCloseBehavior::IgnoreClicks)
                .show(|ui| {
                    for suggestion in &self.suggestions {
                        // Le nom **et** l'adresse quand les deux existent : une liste de noms
                        // seuls ne permet pas de choisir entre deux homonymes, et c'est
                        // exactement ce que le carnet dérivé du corpus produit.
                        let response = ui.selectable_label(false, &suggestion.label);
                        // Le nombre d'échanges au survol, pas dans la ligne : c'est ce qui
                        // explique l'ordre sans encombrer la liste.
                        let response = response.on_hover_text(format!(
                            "{} envoyé(s), {} reçu(s)",
                            suggestion.seen_to, suggestion.seen_from
                        ));
                        if response.clicked() {
                            pending.insert = Some((*field, insertable(suggestion)));
                        }
                    }
                });
        }

        // **Les pièces jointes, avec leur taille encodée.** Le tiers de plus que fait le base64
        // est ce qui décide si un message passe la limite du serveur, et le cacher ferait
        // découvrir le refus après le transfert.
        if !draft.attachments.is_empty() {
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                ui.weak("Pièces jointes :");
                for (index, attachment) in draft.attachments.iter().enumerate() {
                    // Quatre caractères pour trois octets, arrondi au supérieur. Les sauts de
                    // ligne du repliage sont négligés ici : c'est un ordre de grandeur affiché,
                    // pas la valeur annoncée au serveur — celle-là est calculée par
                    // `Attachment::encoded_len`, côté service.
                    let encoded = attachment.size.saturating_mul(4).div_ceil(3);
                    if ui
                        .small_button(format!(
                            "{} ({}) ×",
                            attachment.filename,
                            human::bytes(attachment.size)
                        ))
                        .on_hover_text(format!(
                            "{} une fois encodée — cliquer pour retirer",
                            human::bytes(encoded)
                        ))
                        .clicked()
                    {
                        pending.detach = Some(index);
                    }
                }
            });
        }
        if !draft.missing.is_empty() {
            ui.separator();
            for missing in &draft.missing {
                let text = format!("Pièce non jointe : {missing}");
                let text = egui::RichText::new(text).color(theme::error(ui.ctx()));
                ui.add(egui::Label::new(text).wrap());
            }
            if ui.button("Continuer sans").clicked() {
                draft.missing.clear();
            }
        }
        ui.separator();
        // **Le corps prend la place qui reste, pour de bon.** Il avait une hauteur figée de
        // 320 px, et le commentaire d'à côté prétendait le contraire : agrandir la fenêtre
        // verticalement n'agrandissait donc rien, ce qui est la seule direction de
        // redimensionnement qui serve.
        //
        // Ce qui suit est réservé : un séparateur et la ligne du bouton. Sans cette
        // soustraction, le corps prendrait tout et pousserait le bouton hors de la fenêtre.
        // Ce que la signature occupe est réservé **avec** le pied : sa case quand le compte en a
        // une, et son aperçu quand elle est jointe. Sans cette réserve, la signature repousse
        // « Envoyer » hors de la fenêtre, c'est-à-dire exactement le défaut que `COMPOSE_FOOTER`
        // a été écrit pour corriger.
        let known = self.signatures.get(&draft.account);
        let signature = known.and_then(Option::as_ref);
        let reserved = COMPOSE_FOOTER
            + ATTACH_LINE
            + match known {
                Some(Some(_)) if draft.sign => SIGNATURE_LINE + SIGNATURE_PREVIEW,
                Some(Some(_)) | None => SIGNATURE_LINE,
                Some(None) => 0.0,
            };
        let body_height = (ui.available_height() - reserved).max(COMPOSE_MIN_BODY);
        egui::ScrollArea::vertical()
            .max_height(body_height)
            .show(ui, |ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut draft.text)
                        .desired_width(f32::INFINITY)
                        // Assez de lignes pour remplir la place disponible : en dessous,
                        // `TextEdit` laisserait du vide sous le curseur et le clic dans ce
                        // vide ne placerait pas le curseur.
                        .desired_rows(rows_for(body_height))
                        .hint_text("Votre message"),
                );
            });

        // Il n'y a pas de bouton pour joindre : le geste se dit, toujours.
        ui.weak(ATTACH_HINT);

        // **La signature est montrée, pas seulement ajoutée.** `docs/PHASE-3.md` : « rien de ce
        // qu'on ajoute au message n'est invisible à l'utilisateur ». Elle n'est pas collée dans
        // le champ du corps — un champ de texte brut perdrait ses styles — donc elle s'affiche
        // ici, telle qu'elle partira, avec ses puces et ses liens.
        //
        // **La case est ce qui rend l'ajout refusable.** La montrer ne suffit pas s'il n'y a aucun
        // moyen de dire non pour ce message-ci. L'écrire ou la changer est rare : c'est dans
        // « Plus ». Un compte dont on **sait** qu'il n'en a pas n'a rien à montrer ; tant qu'on ne sait
        // pas, le service en joindra peut-être une, et l'écran le dit.
        if signature.is_some() {
            ui.checkbox(&mut draft.sign, "Signature");
        } else if known.is_none() {
            ui.checkbox(
                &mut draft.sign,
                "Signature pas encore lue : jointe si ce compte en a une.",
            );
        }
        if let Some(signature) = signature.filter(|_| draft.sign) {
            // Elle est bornée en hauteur : une signature de deux cents lignes ne doit pas
            // pousser le bouton « Envoyer » hors de la fenêtre.
            egui::ScrollArea::vertical()
                .id_salt("compose-signature")
                .max_height(SIGNATURE_PREVIEW)
                .show(ui, |ui| signature_preview(ui, signature));
        }

        ui.separator();
        ui.horizontal(|ui| {
            // **Rien ne part tant qu'une pièce voyage** : le message arriverait sans elle, et
            // personne ne le verrait avant le destinataire.
            let awaited = self.flight.awaited(draft.window);
            let ready = draft.is_sendable()
                && !self.flight.is_sending()
                && awaited == 0
                && draft.missing.is_empty();
            if ui
                .add_enabled(ready, primary(ui, "Envoyer", ""))
                .on_hover_text(format!(
                    "Le message partira {} — {SEND_KEY}",
                    self.sent_while()
                ))
                .clicked()
                || (ready && shortcut)
            {
                pending.send = true;
            }
            ui.menu_button("Plus", |ui| {
                ui.set_min_width(180.0);
                let label = match known {
                    Some(None) => "Ajouter une signature…",
                    Some(Some(_)) => "Modifier la signature…",
                    None => "Signature…",
                };
                if ui
                    .add_enabled(known.is_some(), egui::Button::new(label))
                    .on_disabled_hover_text(
                        "La signature de ce compte n'a pas encore pu être lue : en écrire une \
                         remplacerait la vraie.",
                    )
                    .clicked()
                {
                    pending.edit_signature = true;
                    ui.close();
                }
            });
            if self.flight.is_sending() {
                ui.spinner();
                ui.weak("Préparation de l'envoi…");
            } else if awaited > 0 {
                ui.spinner();
                ui.weak(format!(
                    "{awaited} pièce(s) jointe(s) en route : l'envoi les attend."
                ));
            } else if !draft.missing.is_empty() {
                ui.weak("Une pièce manque : la déposer de nouveau, ou continuer sans.");
            } else if !draft.is_sendable() {
                ui.weak("Au moins un destinataire.");
            }
        });
    }

    /// Consomme ce que le formulaire a relevé : une proposition cliquée, ou un champ actif.
    ///
    /// ## Pourquoi ce n'est pas dans le formulaire
    ///
    /// Le formulaire prend `&self` — il dessine, il ne décide pas — et ces trois branches
    /// écrivent dans l'état. La séparation n'est donc pas un rangement : c'est ce qui rend
    /// impossible de demander une complétion depuis une fermeture qui tient déjà `ui`.
    fn settle_completion(
        &mut self,
        draft: &mut Compose,
        active: Option<(Field, String)>,
        insert: Option<(Field, String)>,
    ) {
        if let Some((field, text)) = insert {
            // **Remplacer le dernier fragment, pas tout le champ.** L'utilisateur a peut-être
            // déjà trois destinataires ; insérer par-dessus les effacerait.
            let target = match field {
                Field::To => &mut draft.to,
                Field::Cc => &mut draft.cc,
                Field::Bcc => &mut draft.bcc,
            };
            *target = replace_last(target, &text);
            // Les propositions disparaissent après l'insertion : elles portaient sur le
            // fragment qu'on vient de remplacer.
            self.suggestions.clear();
            self.suggesting = None;
            self.suggest_for.clear();
        } else if let Some((field, text)) = active {
            let fragment = last_fragment(&text);
            // **Ne redemander que si le fragment a changé.** `egui` redessine soixante fois par
            // seconde ; une demande par image serait soixante appels par seconde pour un texte
            // immobile, et le fil du service est sériel.
            if self.suggesting != Some(field) || self.suggest_for != fragment {
                self.suggesting = Some(field);
                self.suggest_for = fragment.clone();
                self.suggest_token = self.suggest_token.wrapping_add(1);
                self.worker.ask(Request::Complete {
                    prefix: fragment,
                    token: self.suggest_token,
                });
            }
        } else {
            // Aucun champ de destinataire n'a le focus : la liste n'a plus de sens.
            self.suggestions.clear();
            self.suggesting = None;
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
        let open_count = self.outbox.iter().filter(|it| it.state != "sent").count();
        view_header(
            ui,
            "File d'envoi",
            &match open_count {
                0 => String::new(),
                1 => "1 envoi en cours".to_owned(),
                n => format!("{n} envois en cours"),
            },
        );
        ui.separator();
        if self.outbox.is_empty() {
            empty_state(
                ui,
                "La file d'envoi est vide.",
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
                    ("ÉTAT INCERTAIN", theme::warn(ui.ctx()))
                } else if line.in_flight {
                    // `committing` pendant tout le transfert du corps, et pas douteuse pour
                    // autant : son remettant est vivant. Voir `dto::Outgoing::in_flight`.
                    ("ENVOI EN COURS", ui.visuals().weak_text_color())
                } else {
                    match line.state.as_str() {
                        "queued" => ("EN ATTENTE", ui.visuals().weak_text_color()),
                        "sending" => ("EN COURS", ui.visuals().weak_text_color()),
                        "failed" => ("REFUSÉ", theme::error(ui.ctx())),
                        other => (other, ui.visuals().weak_text_color()),
                    }
                };
                ui.label(egui::RichText::new(state).color(color).strong().size(11.0));
                // L'objet d'abord : c'est par lui qu'on reconnaît un message, pas par ses
                // destinataires — trois envois au même correspondant se lisaient pareil.
                outgoing_subject(ui, line);
                ui.weak(format!("→ {}", line.recipients.join(", ")));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if source_button(ui).clicked() {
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
                    if ui
                        .small_button("Annuler l'envoi")
                        .on_hover_text(
                            "Retire le message de la file. Sans effet si le facteur l'a pris \
                             entre-temps.",
                        )
                        .clicked()
                    {
                        cancel = Some(line.id);
                    }
                });
            }

            // Le geste que la phrase demande, à portée de clic. Sans bouton, « renvoyez le
            // message » n'a qu'une seule réalisation possible dans la coquille : tout
            // réécrire.
            if line.resendable {
                ui.horizontal_wrapped(|ui| {
                    ui.add_space(12.0);
                    if ui
                        .button("Renvoyer tel quel")
                        .on_hover_text(
                            "Le serveur a refusé sans prendre le message : le renvoyer ne peut \
                             pas faire de doublon. Il repart en file, le compteur de tentatives \
                             remis à zéro.",
                        )
                        .clicked()
                    {
                        resend = Some(line.id);
                    }
                });
            }

            if line.doubtful {
                // **Les deux issues du doute.** Le panneau disait « rien ne sera renvoyé
                // automatiquement » et n'offrait aucun moyen de décider : un avertissement
                // qu'on ne peut pas lever finit par ne plus être lu, y compris le jour où il
                // compte. Le protocole ne peut pas trancher ; l'utilisateur peut aller
                // regarder ses messages envoyés chez son fournisseur.
                ui.horizontal_wrapped(|ui| {
                    ui.add_space(12.0);
                    ui.weak(
                        "La coupure est tombée entre la fin de l'envoi et la réponse du \
                         serveur : il a peut-être le message. Vérifier dans les messages \
                         envoyés du fournisseur, puis :",
                    );
                });
                ui.horizontal_wrapped(|ui| {
                    ui.add_space(12.0);
                    if ui
                        .button("Il n'est pas arrivé — renvoyer")
                        .on_hover_text(
                            "Le remet en file. À ne faire qu'après avoir vérifié : sinon le \
                             destinataire le reçoit deux fois.",
                        )
                        .clicked()
                    {
                        decision = Some((line.id, "resend"));
                    }
                    if ui
                        .button("Il est arrivé — clore")
                        .on_hover_text("Le marque envoyé, sans rien envoyer. Aucun octet ne part.")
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
                    .size(11.0),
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
                ui.weak(format!(
                    "… et {} autres envoyés",
                    done.len().saturating_sub(shown)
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
    /// C'était le panneau « Importer… », qui portait en réalité quatre choses — imports, index,
    /// purge du cache, synchronisations — sous le nom d'une seule. Le nom suit maintenant ce
    /// qu'il y a dedans.
    ///
    /// **Un rang, jamais un chemin** : la coquille choisit dans la liste que le service rend,
    /// exactement comme un client distant (`mailapi`, documentation de `jobs.start`).
    fn activity_view(&mut self, ui: &mut egui::Ui) {
        let running = self
            .jobs
            .iter()
            .filter(|job| job.state == "running")
            .count();
        view_header(
            ui,
            "Activité",
            &match running {
                0 => String::new(),
                1 => "1 tâche en cours".to_owned(),
                n => format!("{n} tâches en cours"),
            },
        );
        ui.separator();
        egui::ScrollArea::vertical()
            .id_salt("activite")
            .auto_shrink([false, false])
            .show(ui, |ui| self.activity_body(ui));
    }

    /// Le contenu de l'activité, section par section.
    fn activity_body(&mut self, ui: &mut egui::Ui) {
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
            self.show_settings(ui.ctx());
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
                _ => semantic_banner(ui, said, self.local.as_ref(), self.cache_host.is_some()),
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

    /// Le panneau des dossiers, groupés par compte.
    ///
    /// 96 dossiers sur 11 comptes, et `INBOX` existe dans presque chacun : une liste plate de
    /// chemins complets donne des entrées indiscernables. Le compte en intitulé, le dernier
    /// segment indenté selon la profondeur.
    fn folders_pane(&mut self, ui: &mut egui::Ui) {
        fill_panel(ui);
        let mut to_open = None;
        let mut to_show = None;
        let mut to_fold = None;
        let in_messages = self.view == View::Messages;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.folders.is_empty() {
                    ui.add_space(6.0);
                    ui.weak(format!(
                        "Aucun dossier. {}",
                        self.where_to_set("Ajouter un compte…")
                    ));
                }
                let here = self
                    .current
                    .filter(|_| in_messages && self.results.is_none());
                if let Some(home) = &self.home {
                    let line = crate::side::Line {
                        key: String::new(),
                        label: home.path.clone(),
                        folder: Some(HOME),
                        unread: home.unread,
                        total: home.total,
                        depth: 0,
                        open: None,
                        account: false,
                    };
                    if side_line(ui, &line, here).open {
                        to_open = Some(HOME);
                    }
                    ui.add_space(8.0);
                }
                for line in &self.side {
                    let done = side_line(ui, line, here);
                    if done.open {
                        to_open = line.folder;
                    }
                    if done.fold {
                        to_fold = Some(line.key.clone());
                    }
                }

                // **Ce qui n'est pas encore parti**, et seulement quand il y en a : le reste se
                // consulte par le menu. Une ligne vide en permanence est une ligne à lire.
                let waiting = self
                    .outbox
                    .iter()
                    .filter(|it| {
                        it.state == "queued"
                            || it.state == "sending"
                            || it.state == "failed"
                            || it.in_flight
                    })
                    .count();
                let doubtful = self.outbox.iter().filter(|it| it.doubtful).count();
                let running = self
                    .jobs
                    .iter()
                    .filter(|job| job.state == "running")
                    .count();
                let entries = [
                    (
                        View::Outbox,
                        "File d'envoi",
                        // Le doute passe devant le compte en attente : c'est le seul état qui
                        // demande une décision, et il ne doit pas se noyer dans un nombre.
                        match (waiting, doubtful) {
                            (_, 1..) => Some((format!("⚠ {doubtful}"), theme::warn(ui.ctx()))),
                            (0, 0) => None,
                            (n, 0) => Some((n.to_string(), ui.visuals().weak_text_color())),
                        },
                    ),
                    (
                        View::Drafts,
                        "Brouillons en cours",
                        (!self.drafts.is_empty()).then(|| {
                            (
                                self.drafts.len().to_string(),
                                ui.visuals().weak_text_color(),
                            )
                        }),
                    ),
                    (
                        View::Activity,
                        "Activité",
                        if running > 0 {
                            Some((
                                format!("{running} en cours"),
                                ui.visuals().weak_text_color(),
                            ))
                        } else if self.catching_up() {
                            // Pas une tâche — rien à annuler —, mais du travail de fond qu'on
                            // doit pouvoir voir sans chercher : la vue dit lequel.
                            Some((
                                self.background_label().to_owned(),
                                ui.visuals().weak_text_color(),
                            ))
                        } else {
                            None
                        },
                    ),
                ];
                let entries = entries
                    .into_iter()
                    .filter(|(view, _, badge)| self.view == *view || badge.is_some());
                for (index, (view, name, badge)) in entries.enumerate() {
                    if index == 0 {
                        ui.add_space(8.0);
                    }
                    ui.horizontal(|ui| {
                        ui.set_height(ROW_HEIGHT);
                        if ui.selectable_label(self.view == view, name).clicked() {
                            to_show = Some(view);
                        }
                        if let Some((text, color)) = badge {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.colored_label(color, egui::RichText::new(text).strong());
                                },
                            );
                        }
                    });
                }
            });
        if let Some(key) = to_fold {
            self.folds.toggle(&key);
            self.side = crate::side::lines(&self.folders, &self.folds);
        }
        if let Some(id) = to_open {
            self.open_folder(id);
        }
        if let Some(view) = to_show {
            self.show_view(view);
        }
    }

    /// La liste, virtualisée par le toolkit.
    fn list_pane(&mut self, ui: &mut egui::Ui) {
        let total = self.total();
        let loaded = self.visible().len();
        // Le compteur est écrit en clair : « 100 / 9702 » ne dit pas de quoi on parle.
        let count = if loaded < total {
            format!("{loaded} chargés sur {total}")
        } else {
            plural(total, "message", "messages")
        };
        if self.results.is_some() {
            // Classés par pertinence, et le titre le dit : une liste de résultats ressemble à
            // un dossier, et sans ça on y cherche un ordre de dates qui n'existe pas.
            view_header(ui, "Résultats", &format!("{count} · par pertinence"));
            ui.weak(format!("« {} »", self.searched));
        } else {
            let (title, account) = self.folder().map_or_else(
                || ("—".to_owned(), String::new()),
                |it| (crate::side::label(it, &self.folders), it.account.clone()),
            );
            let unread = self.folder().map_or(0, |it| it.unread);
            let meta = match unread {
                0 => String::new(),
                n => plural(
                    usize::try_from(n).unwrap_or(usize::MAX),
                    "non lu",
                    "non lus",
                ),
            };
            view_header(ui, &title, &meta);
            if !account.is_empty() {
                ui.weak(account);
            }
        }
        if self.results.is_some()
            && let Some(semantic) = &self.semantic
        {
            semantic_banner(ui, semantic, self.local.as_ref(), self.cache_host.is_some());
        }
        ui.separator();

        // **Un état vide qui dit quelque chose.** Une recherche sans résultat laissait une zone
        // blanche et « 0 messages » en gris dans un coin : impossible de distinguer « rien
        // trouvé » de « pas encore répondu ».
        if total == 0 && self.searching.is_none() && !self.loading_page {
            if self.results.is_some() {
                empty_state(
                    ui,
                    &format!("Aucun message ne correspond à « {} ».", self.searched),
                    "Moins de mots, ou from: pour un expéditeur. Échap revient au dossier.",
                );
            } else if self.current.is_some() {
                empty_state(ui, "Ce dossier est vide.", "");
            }
            return;
        }

        let mut to_open = None;
        let mut to_toggle = None;
        let mut need_more = false;
        let can_mark = self.results.is_none() && self.current.is_some();
        let mut area = egui::ScrollArea::vertical().auto_shrink([false, false]);
        if self.bench_state.phase == Phase::Scrolling {
            area = area.vertical_scroll_offset(self.bench_state.offset);
        }
        area.show_rows(ui, ROW_HEIGHT, total, |ui, range| {
            if range.end > self.visible().len() {
                need_more = true;
            }
            for index in range {
                let Some(row) = self.visible().get(index) else {
                    // Ligne pas encore chargée : un vide de la bonne hauteur, pour que la
                    // barre de défilement reste juste.
                    ui.allocate_space(egui::vec2(ui.available_width(), ROW_HEIGHT));
                    continue;
                };
                match row_widget(ui, row, self.selected == Some(row.id), can_mark) {
                    Some(RowAction::Open) => to_open = Some(row.id),
                    Some(RowAction::ToggleRead) => to_toggle = Some(row.id),
                    None => {}
                }
            }
        });

        if need_more {
            self.request_page();
            if let Some(at) = self.page_retry {
                let wait = at.saturating_duration_since(Instant::now());
                ui.ctx().request_repaint_after(wait);
            }
        }
        if let Some(id) = to_open {
            self.open_message(id, false);
        }
        if let Some(id) = to_toggle {
            self.toggle_read(id);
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
            } else {
                empty_state(ui, "Aucun message ouvert.", "");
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
        let mut reply: Option<Answer> = None;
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
                    header(ui, &message.row, Some(message));
                    ui.add_space(8.0);
                    // Les actions d'écriture du lecteur, et elles sont ici plutôt que dans la
                    // barre du haut : elles portent sur **ce** message, et une action
                    // contextuelle placée loin de son objet se cherche.
                    ui.horizontal_wrapped(|ui| {
                        if frozen {
                            ui.disable();
                        }
                        let can_send = self.default_sender().is_some();
                        // Un bouton gelé ne doit pas accuser le compte d'envoi.
                        let refus = if frozen {
                            "Un autre message est en cours d'ouverture."
                        } else {
                            "Aucun compte n'a de serveur d'envoi configuré."
                        };
                        if ui
                            .add_enabled(can_send, egui::Button::new("↩ Répondre"))
                            .on_hover_text(with_key("Répond à l'expéditeur", REPLY_KEY))
                            .on_disabled_hover_text(refus)
                            .clicked()
                        {
                            reply = Some(Answer::Sender);
                        }
                        // « À tous » n'a de sens que s'il y a quelqu'un d'autre : sur un
                        // message qui n'a qu'un destinataire, le bouton ferait exactement ce
                        // que fait le précédent.
                        let others = message.to.len() > 1;
                        if others
                            && ui
                                .add_enabled(can_send, egui::Button::new("↩↩ À tous"))
                                .on_disabled_hover_text(refus)
                                .on_hover_text(with_key(
                                    "Répond à l'expéditeur, avec les autres en copie",
                                    EVERYONE_KEY,
                                ))
                                .clicked()
                        {
                            reply = Some(Answer::Everyone);
                        }
                        // L'infobulle disait « les pièces jointes ne suivent pas » : elles
                        // suivent depuis `start_forward`, qui les reprend une à une.
                        if ui
                            .add_enabled(can_send, egui::Button::new("→ Transférer"))
                            .on_disabled_hover_text(refus)
                            .on_hover_text(with_key(
                                "Nouveau message, hors du fil, avec les pièces jointes",
                                FORWARD_KEY,
                            ))
                            .clicked()
                        {
                            reply = Some(Answer::Forward);
                        }
                        // Lu ou non lu, selon ce que la ligne affiche. Le message ouvert vient
                        // d'être marqué lu : le cas courant est « le garder pour plus tard ».
                        let unread = self
                            .visible()
                            .iter()
                            .find(|row| row.id == message.row.id)
                            .map(|row| row.unread);
                        let unread =
                            unread.filter(|_| self.markable_folder(message.row.id).is_some());
                        // Le reste derrière un seul mot : on s'en sert un message sur cent.
                        ui.menu_button("Plus", |ui| {
                            ui.set_min_width(180.0);
                            if let Some(unread) = unread {
                                let label = if unread {
                                    "Marquer comme lu"
                                } else {
                                    "Marquer comme non lu"
                                };
                                if ui.add(keyed(label, UNREAD_KEY)).clicked() {
                                    reply = Some(Answer::ToggleRead);
                                    ui.close();
                                }
                            }
                            if self.layout_choice(ui) {
                                ui.close();
                            }
                            if ui
                                .button("Voir la source")
                                .on_hover_text("Les octets du message, tels qu'ils sont")
                                .clicked()
                            {
                                reply = Some(Answer::Source);
                                ui.close();
                            }
                        });
                    });
                    ui.separator();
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
                                ui.label(egui::RichText::new(&message.body).size(BODY_TEXT));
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
                    to_open = self.thread_pane(ui, message.row.id);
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

        // Après avoir remis le message en place : les trois fonctions le lisent.
        match reply {
            Some(Answer::Sender) => self.start_reply(false),
            Some(Answer::Everyone) => self.start_reply(true),
            Some(Answer::Forward) => self.start_forward(),
            Some(Answer::Source) => {
                if let Some(message) = &self.message {
                    let id = message.row.id;
                    let title = elide(&message.row.subject, 48);
                    self.open_source(crate::worker::SourceOf::Message(id), title);
                }
            }
            Some(Answer::ToggleRead) => {
                if let Some(id) = self.message.as_ref().map(|it| it.row.id) {
                    self.toggle_read(id);
                }
            }
            None => {}
        }
        if let Some(id) = to_open {
            self.open_message(id, false);
        }
    }

    /// Le fil de discussion du message ouvert, quand il en a un.
    ///
    /// Rendu **après** le corps et non avant : ce qu'on vient d'ouvrir est ce qu'on veut lire,
    /// et le fil est un moyen de naviguer, pas l'objet de la page.
    fn thread_pane(&self, ui: &mut egui::Ui, current: i64) -> Option<i64> {
        // Un fil d'un seul message est le message : l'afficher n'apprendrait rien.
        if self.thread.len() < 2 {
            return None;
        }
        let mut to_open = None;
        ui.add_space(10.0);
        ui.separator();
        ui.label(
            egui::RichText::new(format!("Fil — {} messages", self.thread.len()))
                .strong()
                .size(12.0),
        );
        for row in &self.thread {
            ui.horizontal(|ui| {
                ui.set_height(ROW_HEIGHT);
                let label = format!("{}  {}", list_date(row.date), elide(&row.subject, 44));
                let label = if row.id == current {
                    egui::RichText::new(label).strong()
                } else {
                    egui::RichText::new(label)
                };
                if ui.selectable_label(row.id == current, label).clicked() {
                    to_open = Some(row.id);
                }
            });
        }
        to_open
    }

    /// Pendant qu'un message s'ouvre : le sien, dès que ça dure (DESIGN §3.8). Rend vrai si le
    /// volet est à lui.
    ///
    /// L'ancien reste [`HANDOVER`] à l'écran, sans actions : le retirer tout de suite ferait
    /// clignoter le volet à chaque J. Au-delà, on croirait lire celui qu'on a choisi.
    ///
    /// On compare ce qui est **choisi** à ce qui est montré, et pas `opening` : dans une rafale, la
    /// réponse d'un message déjà quitté le remet à faux.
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
            header(ui, row, None);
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
        // Rien quand une **saisie** a le focus : sinon taper « j » dans la recherche déplacerait
        // la sélection. Un bouton atteint par Tab, lui, ne prend que ses touches (`on_widget`).
        // Un menu ouvert prend les touches : Échap le ferme, lui et rien d'autre.
        if ctx.text_edit_focused()
            || egui::Popup::is_any_open(ctx)
            || self.is_closing()
            || self.reading_keys(ctx)
        {
            return;
        }
        let on_widget = on_widget(ctx);

        let (down, up, open, search, escape, page) = ctx.input(|input| {
            (
                input.key_pressed(egui::Key::J)
                    || (!on_widget && input.key_pressed(egui::Key::ArrowDown)),
                input.key_pressed(egui::Key::K)
                    || (!on_widget && input.key_pressed(egui::Key::ArrowUp)),
                !on_widget && input.key_pressed(egui::Key::Enter),
                // « / » demande Maj sur un clavier AZERTY, d'où le second chemin.
                input.key_pressed(egui::Key::Slash)
                    || (input.modifiers.command && input.key_pressed(egui::Key::F)),
                input.key_pressed(egui::Key::Escape),
                f32::from(i8::from(input.key_pressed(egui::Key::PageDown)))
                    - f32::from(i8::from(input.key_pressed(egui::Key::PageUp))),
            )
        });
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

        if search {
            self.focus_search = true;
        }
        if escape {
            // Échap remonte d'un cran : d'une vue de la colonne de gauche vers la liste, de la
            // recherche vers le dossier.
            if self.view != View::Messages {
                self.view = View::Messages;
            } else if self.narrow && self.reader_front {
                self.reader_front = false;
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

        let delta = i32::from(down) - i32::from(up);
        if delta != 0 {
            let rows = self.visible();
            let position = self
                .selected
                .and_then(|id| rows.iter().position(|row| row.id == id));
            let next = match position {
                Some(at) => i64::try_from(at).unwrap_or(0) + i64::from(delta),
                // Sans sélection, une flèche vers le bas prend la première ligne.
                None => 0,
            };
            let next = usize::try_from(next.max(0)).unwrap_or(0);
            if let Some(row) = rows.get(next) {
                let id = row.id;
                self.open_message(id, false);
            } else if next >= rows.len() {
                // Le clavier a dépassé ce qui est chargé : demander la suite plutôt que de
                // bloquer la sélection à la dernière ligne connue.
                self.request_page();
            }
        }
        if open && let Some(id) = self.selected {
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
                #[allow(clippy::cast_precision_loss)]
                let distance = self.total() as f32 * ROW_HEIGHT;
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
                        self.worker.ask(Request::Open {
                            id,
                            remote_images: false,
                        });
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
                #[allow(clippy::cast_precision_loss)]
                let distance = self.rows.len() as f32 * ROW_HEIGHT;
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

/// Une ligne de liste. Rend vrai si elle vient d'être activée.
///
/// ## Des colonnes posées à la main, et le fond peint après
///
/// La version précédente était une rangée de widgets : la date en `selectable_label`, le reste en
/// étiquettes. Deux défauts en sortaient. **Seule la date se surlignait** quand la ligne était
/// choisie — un rectangle d'accent de quarante points au bout d'une ligne de huit cents. Et le
/// sujet, coupé à la largeur disponible, prenait toute la place : les marques de droite étaient
/// dessinées au-delà, par-dessus rien.
///
/// Les colonnes sont maintenant des rectangles calculés, de droite à gauche pour les marques et
/// de gauche à droite pour le reste, et le sujet prend **ce qui reste entre les deux**. Le fond
/// est réservé d'abord et peint ensuite (`Shape::Noop` puis `set`), parce qu'il dépend du survol,
/// qui ne se sait qu'une fois la ligne enregistrée — et qu'il doit être dessiné sous le texte.
///
/// ## La ligne entière est cliquable
///
/// Signalé le 2026-09-08 à la première utilisation réelle : seule la date recevait les clics.
/// `interact` sur le rectangle entier, **après** les cellules, le met au-dessus d'elles ; les
/// étiquettes ne sont pas sélectionnables et ne prennent pas le clic.
///
/// ## Un geste au survol, et un seul
///
/// Quand la ligne est survolée, un bouton apparaît à droite : marquer lu ou non lu, sans ouvrir.
/// Seulement des gestes qui ne touchent que le drapeau `\Seen` — rien d'autre ne s'écrit côté
/// serveur. Et seulement quand la liste est un dossier (`can_mark`) : un résultat de recherche
/// n'a pas de dossier, et deviner lequel serait choisir à la place de l'utilisateur, la règle
/// de `open_message`.
///
/// Le bouton est enregistré **après** la ligne, donc au-dessus d'elle pour les clics ; sa place
/// est réservée **avant** les cellules, pour que le sujet ne passe pas dessous. Le survol se lit
/// sur le rectangle et pas sur la réponse de la ligne : quand le pointeur est sur le bouton, la
/// ligne n'est plus « survolée » au sens d'egui, et le bouton disparaîtrait sous la souris.
fn row_widget(
    ui: &mut egui::Ui,
    row: &dto::Row,
    selected: bool,
    can_mark: bool,
) -> Option<RowAction> {
    let (id, rect) = ui.allocate_space(egui::vec2(ui.available_width(), ROW_HEIGHT));
    if !ui.is_rect_visible(rect) {
        return None;
    }
    let background = ui.painter().add(egui::Shape::Noop);
    let hovered = ui.rect_contains_pointer(rect);
    let strong = row.unread;
    let styled = |text: String, weak: bool| {
        let text = egui::RichText::new(text);
        match (strong, weak) {
            (true, _) => text.strong(),
            (false, true) => text.weak(),
            (false, false) => text,
        }
    };

    // Les marques, de droite à gauche : elles décident de la place qui reste au sujet.
    let mut right = rect.right() - ROW_PAD;
    let action = (can_mark && hovered).then(|| {
        let action = egui::Rect::from_min_max(
            egui::pos2(right - ROW_ACTION, rect.top() + 3.0),
            egui::pos2(right, rect.bottom() - 3.0),
        );
        right = action.left() - MARK_GAP;
        action
    });
    // La date au bout, là où on la cherche. Le geste du survol prend sa place.
    if action.is_none() {
        let date = styled(list_date(row.date), !selected);
        right = cell_from_right(ui, rect, right, date, None).min(rect.right() - DATE_COLUMN);
    }
    if row.flagged {
        right = cell_from_right(ui, rect, right, egui::RichText::new("★"), None);
    }
    if row.has_attachments {
        right = cell_from_right(ui, rect, right, egui::RichText::new("📎"), None);
    }
    // Un résultat que les mots n'ont pas trouvé se signale : sans la marque, il ressemble à une
    // erreur du moteur — « pourquoi celui-là ? ».
    if row.found_by == Some(dto::FoundBy::Meaning) {
        right = cell_from_right(
            ui,
            rect,
            right,
            {
                let mark = egui::RichText::new("≈ sens").small();
                if selected { mark } else { mark.weak() }
            },
            Some("Trouvé par le sens, pas par les mots cherchés."),
        );
    }

    let mut left = rect.left() + ROW_PAD;
    // Le point du non-lu : le gras seul se lit mal sur une liste dense, et c'est ce que le thème
    // promettait à l'accent depuis la phase 1.
    if row.unread {
        let center = egui::pos2(left + UNREAD_DOT / 2.0, rect.center().y);
        ui.painter()
            .circle_filled(center, 3.0, theme::accent(ui.ctx()));
    }
    left += UNREAD_DOT + COLUMN_GAP;
    let who = row
        .from_name
        .as_deref()
        .filter(|it| !it.trim().is_empty())
        .unwrap_or(&row.from);
    let sender = sender_column(rect.width());
    left = cell(ui, rect, left, sender, styled(who.to_owned(), false));
    cell(
        ui,
        rect,
        left,
        (right - COLUMN_GAP - left).max(0.0),
        styled(row.subject.clone(), false),
    );

    let response = ui.interact(rect, id, egui::Sense::click());
    let fill = if selected {
        Some(ui.visuals().selection.bg_fill)
    } else if hovered {
        Some(ui.visuals().widgets.hovered.weak_bg_fill)
    } else {
        None
    };
    if let Some(fill) = fill {
        ui.painter().set(
            background,
            egui::Shape::rect_filled(rect, egui::CornerRadius::ZERO, fill),
        );
    }
    // Le fond de sélection se distingue peu du panneau : la barre d'accent le dit.
    if selected {
        let bar = egui::Rect::from_min_size(rect.min, egui::vec2(SELECTION_BAR, rect.height()));
        ui.painter()
            .rect_filled(bar, egui::CornerRadius::ZERO, theme::accent(ui.ctx()));
    }
    if let Some(action) = action
        && read_toggle(ui, id.with("lu"), action, row.unread).clicked()
    {
        return Some(RowAction::ToggleRead);
    }
    response.clicked().then_some(RowAction::Open)
}

/// Ce qu'une ligne de liste demande quand on clique dessus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowAction {
    /// La ligne : ouvrir le message.
    Open,
    /// Le bouton du survol : retourner le drapeau lu.
    ToggleRead,
}

/// Le bouton lu / non lu d'une ligne survolée.
///
/// **Dessiné, pas écrit.** Il montre ce que la ligne deviendra : le point plein du non-lu pour
/// une ligne lue, un cercle vide pour une ligne non lue. C'est le même point que la colonne de
/// gauche, donc on comprend le geste sans lire l'infobulle. Un glyphe de police aurait dépendu
/// de ce que la police embarquée contient.
fn read_toggle(ui: &egui::Ui, id: egui::Id, rect: egui::Rect, unread: bool) -> egui::Response {
    let response = ui.interact(rect, id, egui::Sense::click());
    let visuals = ui.style().interact(&response);
    ui.painter().rect_stroke(
        rect,
        egui::CornerRadius::ZERO,
        visuals.bg_stroke,
        egui::StrokeKind::Inside,
    );
    let accent = theme::accent(ui.ctx());
    if unread {
        ui.painter().circle_stroke(
            rect.center(),
            3.0,
            egui::Stroke::new(1.0, visuals.fg_stroke.color),
        );
    } else {
        ui.painter().circle_filled(rect.center(), 3.0, accent);
    }
    response.on_hover_text(if unread {
        format!("Marquer lu — {}", UNREAD_KEY.symbol_or_name())
    } else {
        format!("Marquer non lu — {}", UNREAD_KEY.symbol_or_name())
    })
}

/// Une cellule de ligne, posée à `left` sur `width` points, texte coupé à sa largeur. Rend
/// l'abscisse de la cellule suivante.
fn cell(ui: &mut egui::Ui, row: egui::Rect, left: f32, width: f32, text: egui::RichText) -> f32 {
    let rect = egui::Rect::from_min_size(
        egui::pos2(left, row.top()),
        egui::vec2(width.max(0.0), row.height()),
    );
    // Un enfant **qui n'avance pas le curseur** du parent : la ligne a déjà réservé sa place,
    // et `put` ou `scope_builder` la réserveraient une seconde fois.
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    child.add(egui::Label::new(text).truncate().selectable(false));
    left + width + COLUMN_GAP
}

/// Une marque posée contre `right`, à sa largeur naturelle. Rend le bord droit de la suivante.
fn cell_from_right(
    ui: &mut egui::Ui,
    row: egui::Rect,
    right: f32,
    text: egui::RichText,
    hover: Option<&str>,
) -> f32 {
    let rect = egui::Rect::from_min_max(
        egui::pos2(row.left(), row.top()),
        egui::pos2(right, row.bottom()),
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    let response = child.add(egui::Label::new(text).selectable(false));
    if let Some(hover) = hover {
        response.on_hover_text(hover);
    }
    child.min_rect().left() - MARK_GAP
}

/// La ligne qui dit pourquoi la recherche par le sens n'a pas répondu, et comment l'obtenir.
///
/// Rien quand elle a répondu : une ligne qui dirait « tout va bien » au-dessus de chaque recherche
/// serait du bruit, et le bruit apprend à ne plus lire la ligne le jour où elle compte. La phrase
/// et le geste viennent du démon ; cette fonction ne les compose pas, elle les montre.
///
/// Le geste est complété pour cette machine en mode embarqué — chemin de l'outil, `--store` —, et
/// dit où se lancer en mode distant. Voir [`crate::gesture`].
fn semantic_banner(
    ui: &mut egui::Ui,
    semantic: &dto::Semantic,
    local: Option<&crate::gesture::Local>,
    remote: bool,
) {
    use dto::SemanticState as State;
    match semantic.state {
        State::Ready | State::Disabled => {}
        State::Working | State::Starting => {
            ui.weak(&semantic.sentence);
        }
        State::ModelAbsent | State::NeedsPass | State::Unavailable => {
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(&semantic.sentence).color(ui.visuals().warn_fg_color));
                if let Some(gesture) = &semantic.gesture {
                    let gesture = crate::gesture::runnable(gesture, local);
                    ui.add(
                        egui::Label::new(egui::RichText::new(&gesture).monospace())
                            .selectable(true),
                    );
                    if ui.small_button("Copier").clicked() {
                        ui.ctx().copy_text(gesture);
                    }
                    if remote {
                        ui.weak("— sur la machine du démon.");
                    }
                }
            });
        }
    }
}

/// L'en-tête d'un message ouvert.
fn header(ui: &mut egui::Ui, row: &dto::Row, message: Option<&dto::Message>) {
    ui.add_space(4.0);
    // Deux lignes au plus, puis élidé : egui met alors le sujet entier en infobulle.
    let mut subject = egui::text::LayoutJob::default();
    egui::RichText::new(&row.subject)
        .strong()
        .size(SUBJECT_TEXT)
        .append_to(
            &mut subject,
            ui.style(),
            egui::FontSelection::Default,
            egui::Align::BOTTOM,
        );
    subject.wrap.max_rows = 2;
    ui.add(egui::Label::new(subject).wrap());
    ui.add_space(4.0);
    // Le nom en clair, l'adresse en gris, la date à droite : on lit d'abord **qui**, et
    // l'adresse sert à vérifier — c'est elle qu'un hameçonnage imite mal.
    //
    // La date est posée **d'abord**, à droite, et l'expéditeur prend ce qui reste en se
    // tronquant : posée après, elle se dessinait par-dessus une adresse longue dès que le volet
    // était étroit.
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let date = ui.label(
                egui::RichText::new(long_date(row.date))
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
                |ui| match row.from_name.as_deref().filter(|it| !it.trim().is_empty()) {
                    Some(name) if name != row.from => {
                        ui.add(egui::Label::new(egui::RichText::new(name).strong()).truncate());
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&row.from).size(SECONDARY_TEXT).weak(),
                            )
                            .truncate(),
                        )
                        .on_hover_text(&row.from);
                    }
                    _ => {
                        ui.add(
                            egui::Label::new(egui::RichText::new(&row.from).strong()).truncate(),
                        )
                        .on_hover_text(&row.from);
                    }
                },
            );
        });
    });
    if let Some(message) = message.filter(|it| !it.to.is_empty()) {
        ui.add_space(4.0);
        recipients(ui, message);
    }
    // Un expéditeur connu et une réponse qui part ailleurs : le ressort de bien des hameçonnages,
    // et le fonctionnement ordinaire d'une liste. On le dit, sans juger.
    if let Some(message) = message.filter(|it| answers_elsewhere(it)) {
        ui.add_space(4.0);
        let text = format!("Les réponses iront à {}", message.reply_to.join(", "));
        let text = egui::RichText::new(text).size(SECONDARY_TEXT);
        ui.add(egui::Label::new(text.color(theme::warn(ui.ctx()))).wrap());
    }
}

/// Le message demande une réponse ailleurs que chez son expéditeur.
fn answers_elsewhere(message: &dto::Message) -> bool {
    let from = &message.row.from;
    let other = |it: &String| !addresses::one(it).1.eq_ignore_ascii_case(from);
    message.reply_to.iter().any(other)
}

/// L'adresse d'un compte, pour s'y reconnaître.
fn own_address(account: &dto::Account) -> Option<String> {
    account.address.as_ref().map(|it| it.to_lowercase())
}

/// Les destinataires : trois, puis « +N autres » qui les déplie dans une hauteur bornée. Sans
/// ça, un envoi groupé repoussait le corps hors de l'écran.
fn recipients(ui: &mut egui::Ui, message: &dto::Message) {
    // Le dépliage vit dans la mémoire d'egui, par message : il ne décide de rien d'autre.
    let key = egui::Id::new(("destinataires", message.row.id));
    let hidden = message.to.len().saturating_sub(RECIPIENTS_SHOWN);
    let open = hidden > 0 && ui.data(|data| data.get_temp::<bool>(key).unwrap_or(false));
    let grey = |text: String| egui::RichText::new(text).size(SECONDARY_TEXT).weak();
    let toggle = |ui: &mut egui::Ui, label: String| {
        if ui
            .add(egui::Button::new(egui::RichText::new(label).size(SECONDARY_TEXT)).frame(false))
            .clicked()
        {
            ui.data_mut(|data| data.insert_temp(key, !open));
        }
    };
    if open {
        egui::ScrollArea::vertical()
            .id_salt(key)
            .max_height(RECIPIENTS_HEIGHT)
            .show(ui, |ui| {
                ui.add(egui::Label::new(grey(format!("à {}", message.to.join(", ")))).wrap());
            });
        toggle(ui, "replier".to_owned());
    } else {
        ui.horizontal_wrapped(|ui| {
            let (line, full) = recipients_line(&message.to);
            ui.add(egui::Label::new(grey(line)).wrap())
                .on_hover_text(full);
            if hidden > 0 {
                toggle(ui, format!("+{}", plural(hidden, "autre", "autres")));
            }
        });
    }
}

/// La ligne repliée, et ce que son survol montre : les mêmes adresses, entières. Une adresse
/// démesurée est coupée à l'écran, jamais au survol.
fn recipients_line(to: &[String]) -> (String, String) {
    let shown = &to[..to.len().min(RECIPIENTS_SHOWN)];
    let line: Vec<String> = shown.iter().map(|it| elide(it, ADDRESS_MAX)).collect();
    (format!("à {}", line.join(", ")), shown.join("\n"))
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
            egui::CollapsingHeader::new(text)
                .id_salt(("traceurs", message.row.id))
                .show(ui, |ui| {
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
    );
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
                    1 => 17.0,
                    2 => 15.0,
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
    let mut text = egui::RichText::new(&run.text).size(size);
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
            ui.label(egui::RichText::new(summary).strong());
        }
    });

    egui::Grid::new("rendez-vous")
        .num_columns(2)
        .spacing([10.0, 3.0])
        .show(ui, |ui| {
            if let Some(start) = &invitation.start_wall {
                ui.weak("Quand");
                ui.vertical(|ui| {
                    // L'heure de fin sur la même ligne quand il y en a une : « 14:00 → 15:00 »
                    // se lit d'un coup d'œil, deux lignes non.
                    let span = match &invitation.end_wall {
                        Some(end) => format!("{start} → {end}"),
                        None => start.clone(),
                    };
                    ui.label(span);
                    if let Some(zone) = &invitation.zone {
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
                ui.label(location);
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
                ui.label(egui::RichText::new(rule).monospace().small())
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
                egui::RichText::new(elide(url, 110))
                    .underline()
                    .color(ui.visuals().hyperlink_color),
            )
            .on_hover_text(url.as_str());
        }
    }

    if !invitation.caveats.is_empty() {
        ui.add_space(2.0);
        for caveat in &invitation.caveats {
            // En couleur d'avertissement, et jamais en erreur : le fichier n'est pas invalide,
            // il est incomplet. La nuance est ce qui permet à quelqu'un de demander la bonne
            // chose à l'organisateur.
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
    match (person.name.as_deref(), person.address.as_deref()) {
        (Some(name), Some(address)) if name != address => format!("{name} <{address}>"),
        (Some(name), _) => name.to_owned(),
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
        ui.label(egui::RichText::new(title).strong().size(14.0));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if !meta.is_empty() {
                ui.weak(meta);
            }
        });
    });
}

/// Ce qu'une vue dit quand elle n'a rien à montrer : ce qui se passe, puis quoi faire.
///
/// Une zone blanche ne distingue pas « rien » de « pas encore » ni de « en panne ». La phrase
/// le fait, et la seconde dit le geste — critère 8 de la phase 3, appliqué au vide.
fn empty_state(ui: &mut egui::Ui, what: &str, hint: &str) {
    ui.add_space(EMPTY_TOP);
    ui.vertical_centered(|ui| {
        ui.label(egui::RichText::new(what).strong());
        if !hint.is_empty() {
            ui.add_space(4.0);
            ui.weak(hint);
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
    ui.label(egui::RichText::new(text).weak().strong().size(11.0));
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

/// Le bouton de l'action principale d'un écran : plein, dans l'accent. Il n'y en a qu'un par
/// écran — « Écrire », « Envoyer » —, sinon il ne désigne plus rien.
fn primary(ui: &egui::Ui, text: &str, key: &str) -> egui::Button<'static> {
    let accent = theme::accent(ui.ctx());
    let on_accent = theme::on_accent(ui.visuals().dark_mode);
    // `right_text` et pas `shortcut_text` : ce dernier passe le texte en faible, c'est-à-dire
    // en gris — illisible sur l'accent. La touche prend la couleur du libellé, adoucie.
    let button = egui::Button::new(egui::RichText::new(text.to_owned()).color(on_accent));
    let button = if key.is_empty() {
        button
    } else {
        button.right_text(key_hint(key).color(on_accent.gamma_multiply(theme::KEY_OPACITY)))
    };
    button.fill(accent)
}

/// Une entrée de menu qui porte son raccourci clavier.
///
/// **Dans les menus seulement**, depuis le 2026-12-22. Écrites sur chaque bouton, les touches
/// s'apprenaient sans chercher — et faisaient de chaque barre une ligne de plus à déchiffrer.
/// Ailleurs, elles sont dans l'infobulle ([`with_key`]) et dans ⚙, « Raccourcis clavier ».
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

/// L'écran d'arrêt : un désaccord de contrat n'est pas rattrapable côté client.
fn fatal(ui: &mut egui::Ui, message: &str) {
    egui::CentralPanel::default().show(ui, |ui| {
        ui.vertical_centered(|ui| {
            ui.add_space(80.0);
            ui.label(egui::RichText::new("Incompatible").strong().size(18.0));
            ui.add_space(8.0);
            ui.colored_label(ui.visuals().error_fg_color, message);
            ui.add_space(8.0);
            ui.weak("Rien n'a été lu ni écrit.");
        });
    });
}

/// La colonne de l'expéditeur suit la largeur de la liste : fixe, elle ne laissait presque rien
/// au sujet dans la fenêtre la plus étroite.
fn sender_column(width: f32) -> f32 {
    (width * SENDER_SHARE).clamp(SENDER_MIN, SENDER_MAX)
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

/// Les jours de la semaine, abrégés, dimanche en tête — l'ordre de [`weekday`].
const JOURS: [&str; 7] = ["dim.", "lun.", "mar.", "mer.", "jeu.", "ven.", "sam."];

/// Les mois, abrégés pour l'en-tête d'un message.
const MOIS_COURTS: [&str; 12] = [
    "janv.", "févr.", "mars", "avr.", "mai", "juin", "juil.", "août", "sept.", "oct.", "nov.",
    "déc.",
];

/// Le jour de la semaine d'un nombre de jours depuis l'époque : 0 pour dimanche. Le
/// 1er janvier 1970 était un jeudi.
fn weekday(days: i64) -> usize {
    usize::try_from((days + 4).rem_euclid(7)).unwrap_or(0)
}

/// La date d'une ligne de liste, en heure locale.
fn list_date(unix: i64) -> String {
    list_date_at(unix, crate::clock::now(), crate::clock::offset)
}

/// [`list_date`], avec l'instant présent et le fuseau donnés — pour les tests, qui ne peuvent
/// dépendre ni de l'heure qu'il est ni du fuseau de la machine qui les lance.
///
/// Du plus proche au plus loin : l'heure pour aujourd'hui, « hier », le jour de la semaine pour
/// les six jours d'avant, puis la date — sans l'année quand c'est celle en cours. Une liste se
/// lit par proximité : « 09:42 » dit plus vite que « 09/10 » qu'un message vient d'arriver.
fn list_date_at(unix: i64, now: i64, offset: impl Fn(i64) -> i64) -> String {
    if unix <= 0 {
        // 102 messages du corpus réel n'ont pas de date exploitable dans leur en-tête. Un
        // tiret est plus honnête qu'une date inventée à partir de zéro.
        return "—".to_owned();
    }
    let local = unix + offset(unix);
    let here = now + offset(now);
    let day = local.div_euclid(86_400);
    let today = here.div_euclid(86_400);
    let (year, month, date, hour, minute) = civil(local);
    match today - day {
        0 => format!("{hour:02}:{minute:02}"),
        1 => "hier".to_owned(),
        // Six jours et pas sept : « lun. » le lundi suivant désignerait deux jours à la fois.
        2..=6 => JOURS[weekday(day)].to_owned(),
        _ if year == civil(here).0 => format!("{date:02}/{month:02}"),
        _ => format!("{date:02}/{month:02}/{:02}", year.rem_euclid(100)),
    }
}

/// Une date complète pour l'en-tête d'un message, en heure locale : « mer. 8 oct. 2026, 09:42 ».
fn long_date(unix: i64) -> String {
    long_date_at(unix, crate::clock::offset(unix))
}

/// [`long_date`], avec le décalage donné.
fn long_date_at(unix: i64, offset: i64) -> String {
    if unix <= 0 {
        return "date inconnue".to_owned();
    }
    let local = unix + offset;
    let (year, month, day, hour, minute) = civil(local);
    let mois = MOIS_COURTS
        .get(usize::try_from(month.saturating_sub(1)).unwrap_or(0))
        .copied()
        .unwrap_or("");
    format!(
        "{} {day} {mois} {year}, {hour:02}:{minute:02}",
        JOURS[weekday(local.div_euclid(86_400))]
    )
}
/// L'expéditeur d'un message, tel qu'une ligne d'attribution le nomme.
///
/// Le nom **et** l'adresse quand les deux existent : le nom seul ne dit pas qui c'était
/// exactement — deux personnes portent le même — et l'adresse seule se lit mal. Un nom absent
/// ou vide laisse l'adresse seule.
fn sender_label(message: &dto::Message) -> String {
    match message.row.from_name.as_deref() {
        Some(name) if !name.trim().is_empty() && name != message.row.from => {
            format!("{name} <{}>", message.row.from)
        }
        _ => message.row.from.clone(),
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
    for line in quote_body(&message.body).lines() {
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
    out.push_str(&format!("Sujet : {}\n", message.row.subject));
    if !message.to.is_empty() {
        out.push_str(&format!("À : {}\n", message.to.join(", ")));
    }
    out.push('\n');
    out.push_str(quote_body(&message.body).as_str());
    out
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

/// Une date lisible pour une ligne d'attribution : « 10 septembre 2026 à 14:05 ».
///
/// En français et écrite à la main, comme le reste des dates de la coquille : aucune
/// dépendance de calendrier, et [`civil`] fait déjà le calcul grégorien.
fn full_date(unix: i64) -> String {
    full_date_at(unix, crate::clock::offset(unix))
}

/// [`full_date`], avec le décalage donné. **En heure locale** : la ligne d'attribution part
/// chez le destinataire, et « à 12:00 » pour un message reçu à 14:00 heure de Paris l'aurait
/// trompé autant que l'utilisateur.
fn full_date_at(unix: i64, offset: i64) -> String {
    const MOIS: [&str; 12] = [
        "janvier",
        "février",
        "mars",
        "avril",
        "mai",
        "juin",
        "juillet",
        "août",
        "septembre",
        "octobre",
        "novembre",
        "décembre",
    ];
    if unix <= 0 {
        // 102 messages du corpus n'ont pas de date exploitable. Un tiret est plus honnête
        // qu'une date inventée à partir de zéro.
        return "—".to_owned();
    }
    let (year, month, day, hour, minute) = civil(unix + offset);
    let mois = MOIS
        .get(usize::try_from(month.saturating_sub(1)).unwrap_or(0))
        .copied()
        .unwrap_or("");
    format!("{day} {mois} {year} à {hour:02}:{minute:02}")
}

/// Convertit des secondes Unix en date civile, **sans fuseau** : l'appelant ajoute le décalage
/// local avant — voir [`crate::clock`].
///
/// Algorithme de Howard Hinnant, `days_from_civil` inversé. Le calcul reste écrit ici plutôt que
/// demandé à `jiff` : il est vérifié sur des instants connus, et le fuseau était la seule chose
/// qu'on ne pouvait pas faire à la main.
fn civil(unix: i64) -> (i64, u32, u32, u32, u32) {
    let days = unix.div_euclid(86_400);
    let seconds = unix.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = u32::try_from(doy - (153 * mp + 2) / 5 + 1).unwrap_or(1);
    let month = u32::try_from(if mp < 10 { mp + 3 } else { mp - 9 }).unwrap_or(1);
    let year = if month <= 2 { year + 1 } else { year };
    let hour = u32::try_from(seconds / 3600).unwrap_or(0);
    let minute = u32::try_from((seconds % 3600) / 60).unwrap_or(0);
    (year, month, day, hour, minute)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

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
            body_truncated: false,
            html: None,
            attachments: Vec::new(),
            folders: Vec::new(),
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

    #[test]
    fn a_crowd_of_recipients_stays_on_a_short_line() {
        let to: Vec<String> = (0..15).map(|it| format!("a{it}@exemple.fr")).collect();
        let (line, full) = recipients_line(&to);
        assert_eq!(line, "à a0@exemple.fr, a1@exemple.fr, a2@exemple.fr");
        assert_eq!(full.lines().count(), 3);
        let long = vec!["x".repeat(5_000)];
        let (line, full) = recipients_line(&long);
        assert!(line.chars().count() <= ADDRESS_MAX + 2);
        assert_eq!(full, long[0]);
        let mut message = opened("a@exemple.fr", Some("Quelqu'un"), &[], "corps");
        message.row.subject = "Un sujet qui n'en finit pas ".repeat(40);
        message.to = to;
        egui::__run_test_ui(|ui| {
            header(ui, &message.row, Some(&message));
            let key = egui::Id::new(("destinataires", message.row.id));
            ui.data_mut(|data| data.insert_temp(key, true));
            header(ui, &message.row, Some(&message));
        });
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
            local: None,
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

    /// Les textes du lecteur, tel qu'il se dessine maintenant.
    fn reader_says(shell: &mut Shell) -> String {
        let mut screen = crate::settle::tests::Screen::new();
        let mut said = String::new();
        for _ in 0..2 {
            let texts = screen.frame(0.01, Vec::new(), |ui| shell.reader_pane(ui));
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
            ["2", "Toutes les boîtes", "1", "compte-1", "1", "compte-2"]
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
        // Tout de suite : rien ne bouge.
        assert!(reader_says(&mut shell).contains("Le premier"));
        std::thread::sleep(HANDOVER);
        // `opening` est faux : la réponse d'un message déjà quitté vient d'arriver.
        assert!(!shell.opening);
        let said = reader_says(&mut shell);
        assert!(
            said.contains("Le second") && said.contains("Ouverture…"),
            "{said}"
        );
        for old in ["Le premier", "corps", "Répondre", "Non lu"] {
            assert!(!said.contains(old), "{old} : {said}");
        }
        // Et les touches ne visent pas l'ancien.
        press(&mut shell, REPLY_KEY);
        assert!(shell.compose.is_none());
        // Il arrive : le lecteur est à lui, et le compte repart de zéro.
        shell.message.as_mut().unwrap().row.id = 2;
        assert!(reader_says(&mut shell).contains("Répondre"));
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
            shell.opening = true;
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

    /// Dessine les volets dans une fenêtre de cette largeur ; rend la largeur des deux volets.
    fn drawn(shell: &mut Shell, ctx: &egui::Context, width: f32) -> (f32, Option<f32>) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, 500.0),
            )),
            ..egui::RawInput::default()
        };
        let mut found = (0.0, None);
        for _ in 0..3 {
            ctx.run_ui(input.clone(), |ui| {
                shell.panes(ui);
                let of = |name: &str| {
                    egui::PanelState::load(ui.ctx(), egui::Id::new(name))
                        .map(|it| it.outer_rect.width())
                };
                found = (of("dossiers").unwrap_or(0.0), of("lecture"));
            })
            .drop_without_applying_deltas();
        }
        found
    }

    #[test]
    fn the_panes_never_overlap_and_remember_their_width() {
        let ctx = egui::Context::default();
        let mut shell = reading();
        shell.side_width = 300.0;
        shell.reader_width = Some(600.0);
        for width in [720.0_f32, 800.0, 900.0, 1280.0, 2400.0] {
            let (side, reader) = drawn(&mut shell, &ctx, width);
            let reader = reader.unwrap_or(0.0);
            assert!(
                width - side - reader >= LIST_MIN - 1.0,
                "{width}: {side} + {reader}"
            );
            assert_eq!(shell.narrow, width < 840.0, "{width}");
        }
        // La petite fenêtre n'a rien écrasé.
        let (side, reader) = drawn(&mut shell, &ctx, 1600.0);
        assert!((side - 300.0).abs() < 1.0, "{side}");
        assert!((reader.unwrap() - 600.0).abs() < 1.0, "{reader:?}");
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
                let here = crate::gesture::Local {
                    store: camino::Utf8PathBuf::from(r"F:\store"),
                    mail: None,
                };
                for (local, remote) in [(Some(&here), false), (None, true)] {
                    egui::__run_test_ui(|ui| semantic_banner(ui, &semantic, local, remote));
                }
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
        egui::__run_test_ui(|ui| {
            row_widget(ui, &row, false, true);
        });
        row.found_by = Some(dto::FoundBy::Both);
        egui::__run_test_ui(|ui| {
            row_widget(ui, &row, true, false);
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
            assert_eq!(row_widget(ui, &row, false, true), None);
            assert_eq!(row_widget(ui, &row, true, false), None);
        });
        for unread in [true, false] {
            egui::__run_test_ui(|ui| {
                let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(26.0, 20.0));
                assert!(!read_toggle(ui, egui::Id::new("lu"), rect, unread).clicked());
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
    fn a_date_without_a_value_is_a_dash_and_not_the_epoch() {
        // 102 messages du corpus n'ont pas de date exploitable. « 1 janvier 1970 » serait une
        // date inventée.
        assert_eq!(full_date_at(0, 0), "—");
        assert_eq!(full_date_at(-1, 0), "—");
        // 2026-09-10T12:00:00Z, soit 20 706 jours depuis l'époque plus douze heures.
        assert_eq!(full_date_at(1_789_041_600, 0), "10 septembre 2026 à 12:00");
        // Le décalage d'été de Paris : la même date, deux heures plus tard.
        assert_eq!(
            full_date_at(1_789_041_600, 7_200),
            "10 septembre 2026 à 14:00"
        );
    }

    #[test]
    fn civil_dates_match_known_instants() {
        // Époque Unix.
        assert_eq!(civil(0), (1970, 1, 1, 0, 0));
        // 2026-09-02T10:38:39Z, l'instant d'un relevé de `docs/PHASE-1.md`. Valeur vérifiée
        // avec `date -u -d @…` plutôt que calculée de tête : la première écrite ici était
        // fausse d'un jour, et c'est le test qui l'a dit.
        assert_eq!(civil(1_788_345_519), (2026, 9, 2, 10, 38));
        // Le lendemain, pour verrouiller le passage de jour.
        assert_eq!(civil(1_788_431_919), (2026, 9, 3, 10, 38));
        // Une date avant l'époque : le corpus en contient, mal formées.
        assert_eq!(civil(-86_400), (1969, 12, 31, 0, 0));
    }

    #[test]
    fn a_missing_date_is_a_dash() {
        assert_eq!(list_date_at(0, 1_789_041_600, |_| 0), "—");
        assert_eq!(long_date_at(0, 0), "date inconnue");
    }

    /// Jeudi 10 septembre 2026, 12:00 UTC : l'instant « présent » des tests de date.
    const NOW: i64 = 1_789_041_600;

    #[test]
    fn a_list_date_reads_by_proximity() {
        let utc = |_: i64| 0;
        // Le jour même : l'heure.
        assert_eq!(list_date_at(NOW - 8_280, NOW, utc), "09:42");
        assert_eq!(list_date_at(NOW - 86_400, NOW, utc), "hier");
        // Trois jours avant un jeudi : lundi.
        assert_eq!(list_date_at(NOW - 3 * 86_400, NOW, utc), "lun.");
        // Sept jours : plus le jour de la semaine, qui désignerait aussi aujourd'hui.
        assert_eq!(list_date_at(NOW - 7 * 86_400, NOW, utc), "03/09");
        // Une autre année porte la sienne.
        assert_eq!(list_date_at(NOW - 400 * 86_400, NOW, utc), "06/08/25");
    }

    #[test]
    fn the_local_offset_moves_a_message_across_midnight() {
        // 23:30 UTC la veille. Sans décalage, c'est hier ; à Paris en été, c'est 01:30 le jour
        // même — le cas exact que l'affichage en UTC faisait mentir.
        let late = NOW - 45_000;
        assert_eq!(list_date_at(late, NOW, |_| 0), "hier");
        assert_eq!(list_date_at(late, NOW, |_| 7_200), "01:30");
        assert_eq!(long_date_at(NOW, 7_200), "jeu. 10 sept. 2026, 14:00");
        assert_eq!(long_date_at(NOW, 0), "jeu. 10 sept. 2026, 12:00");
    }

    #[test]
    fn the_system_zone_gives_a_plausible_offset() {
        // Pas de valeur attendue — elle dépend de la machine —, mais une borne : aucun fuseau
        // terrestre ne s'écarte de plus de quatorze heures, et un décalage aberrant viendrait
        // d'une confusion d'unités.
        let offset = crate::clock::offset(NOW);
        assert!(offset.abs() <= 14 * 3_600, "{offset}");
        // Et un instant hors de ce que la base représente ne panique pas.
        assert_eq!(crate::clock::offset(i64::MAX), 0);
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

/// La colonne de gauche : sa largeur au premier lancement, et ce qu'on peut en faire. Assez
/// large au départ pour « Boîte de réception » et un compteur à quatre chiffres ; jamais moins
/// qu'un nom de dossier court, jamais plus qu'un tiers d'écran ordinaire.
const LIST_MIN: f32 = 360.0;
const SIDE_DEFAULT: f32 = 240.0;
const SIDE_MIN: f32 = 160.0;
const SIDE_MAX: f32 = 480.0;

/// Le lecteur : au moins de quoi lire une ligne de texte, au plus de quoi ne pas écraser la
/// liste. Sa largeur de départ suit la fenêtre — 45 % —, bornée par ces deux valeurs.
const READER_MIN: f32 = 320.0;
const READER_DEFAULT: f32 = 900.0;
const READER_MAX: f32 = 1_400.0;

/// Le champ de recherche. 420 points : la requête d'exemple du texte d'aide y tient entière.
const SEARCH_WIDTH: f32 = 420.0;

/// La barre de progression de la ligne d'état : un repère, pas une mesure.
const STATUS_PROGRESS: f32 = 120.0;

/// La hauteur de l'en-tête d'une vue centrale.
const VIEW_HEADER: f32 = 28.0;

/// L'espace au-dessus d'un état vide : assez pour qu'il ne se lise pas comme un en-tête.
const EMPTY_TOP: f32 = 48.0;

/// Ce que l'ancien message reste à l'écran pendant que le suivant s'ouvre.
const HANDOVER: std::time::Duration = std::time::Duration::from_millis(150);

/// Les colonnes d'une ligne de liste. La date tient « 09/10/25 » ; l'expéditeur suit la largeur,
/// entre deux bornes.
const ROW_PAD: f32 = 8.0;
const COLUMN_GAP: f32 = 8.0;
const UNREAD_DOT: f32 = 6.0;
const DATE_COLUMN: f32 = 56.0;
/// La largeur de lecture, environ quatre-vingts caractères, et la taille du corps.
const READ_MEASURE: f32 = 640.0;
const BODY_TEXT: f32 = 14.0;
const READER_MARGIN: i8 = 12;
const SUBJECT_TEXT: f32 = 17.0;
const SECONDARY_TEXT: f32 = 12.0;
const RECIPIENTS_SHOWN: usize = 3;
const RECIPIENTS_HEIGHT: f32 = 120.0;
const ADDRESS_MAX: usize = 120;
const SENDER_MIN: f32 = 100.0;
const SENDER_MAX: f32 = 200.0;
const SENDER_SHARE: f32 = 0.28;
const SELECTION_BAR: f32 = 2.0;
const MARK_GAP: f32 = 6.0;

/// Les gestes à une touche. Une seule définition, lue par le clavier et écrite sur les boutons.
const WRITE_KEY: egui::Key = egui::Key::C;
const REPLY_KEY: egui::Key = egui::Key::R;
const EVERYONE_KEY: egui::Key = egui::Key::A;
const FORWARD_KEY: egui::Key = egui::Key::F;
/// Retourne le drapeau lu du message choisi.
const UNREAD_KEY: egui::Key = egui::Key::U;
/// La largeur du bouton lu / non lu d'une ligne survolée.
const ROW_ACTION: f32 = 26.0;
/// Écrit en français : `Context::format_shortcut` rendrait « Ctrl+Enter ».
const SEND_KEY: &str = "Ctrl+Entrée";

/// Largeur minimale de la fenêtre de rédaction.
///
/// 420 px : de quoi garder « Copie cachée » et une adresse complète sur la même ligne. En
/// dessous, l'étiquette et son champ se chevauchent et le formulaire cesse d'être lisible.
const COMPOSE_MIN_WIDTH: f32 = 420.0;

/// Hauteur minimale de la fenêtre de rédaction.
///
/// 300 px : les quatre en-têtes, quelques lignes de corps et le bouton visibles en même temps.
/// Une fenêtre où il faut défiler pour trouver « Envoyer » n'est pas une fenêtre plus petite,
/// c'est une fenêtre cassée.
const COMPOSE_MIN_HEIGHT: f32 = 300.0;

/// Ce que la rédaction réserve sous le corps : un séparateur et la ligne du bouton.
///
/// Sans cette réserve, le corps prend toute la place restante et pousse « Envoyer » hors de la
/// fenêtre — le seul bouton qui compte, et celui qu'on ne verrait plus.
const COMPOSE_FOOTER: f32 = 48.0;

/// Hauteur minimale du corps, quand la fenêtre est à sa taille minimale.
const COMPOSE_MIN_BODY: f32 = 96.0;

/// Combien de participants une invitation affiche avant de dire « et N autres ».
///
/// Douze : de quoi voir une réunion d'équipe en entier. Le corpus réel porte 8 150
/// participants pour 930 pièces, et certaines invitations d'entreprise en ont des dizaines —
/// les dérouler toutes pousserait le corps du message hors de l'écran.
const ATTENDEES_SHOWN: usize = 12;

/// Comment joindre un fichier. Toujours visible pendant la rédaction.
const ATTACH_HINT: &str = "Déposez un fichier dans cette fenêtre pour le joindre.";

/// La ligne de [`ATTACH_HINT`].
const ATTACH_LINE: f32 = 22.0;

/// La case « Signature », quand le compte en a une.
const SIGNATURE_LINE: f32 = 24.0;

/// Ce que l'aperçu de la signature occupe au plus, quand il y en a une.
///
/// Un plafond et pas une hauteur : une signature de deux lignes en prend deux. Au-delà, l'aperçu
/// défile — une signature de deux cents lignes ne doit pas manger la fenêtre de rédaction.
const SIGNATURE_PREVIEW: f32 = 96.0;

/// La cohérence des quatre constantes ci-dessus, vérifiée **à la compilation**.
///
/// Si la réserve du bas dépassait la hauteur minimale, le corps serait à son plancher dans
/// toutes les tailles et le calcul de [`rows_for`] ne servirait à rien. Un test l'aurait dit
/// aussi ; un `const` le dit avant qu'il existe un binaire pour le tester.
const _: () = assert!(
    COMPOSE_MIN_HEIGHT - COMPOSE_FOOTER - ATTACH_LINE - SIGNATURE_LINE - SIGNATURE_PREVIEW
        > COMPOSE_MIN_BODY,
    "la fenêtre de rédaction minimale ne laisse pas la place d'un corps utilisable"
);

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
        assert!(has(&texts, ATTACH_HINT), "joindre ne se devine pas");
        // La ligne « À » ne prend que sa hauteur, et « Envoyer » reste dans la fenêtre.
        let gap = place(&texts, "Sujet").y - place(&texts, "À").y;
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
        let path = ["moi@exemple.fr", "autre@exemple.fr"];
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
        assert!(has(&texts, "Au moins un destinataire."));
    }

    /// Le service joindra peut-être une signature que l'écran n'a pas lue : il le dit, on peut
    /// refuser, et rien ne propose d'en écrire une par-dessus.
    #[test]
    fn a_signature_not_read_yet_is_said_and_never_overwritten() {
        let shell = super::tests::reading();
        let mut draft = a_draft();
        let unknown = "Signature pas encore lue : jointe si ce compte en a une.";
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
        };
        let button = "Vérifier les comptes…";
        let mut it = Played::new();
        it.shell.jobs = vec![job("sync", "done"), job("index", "failed")];
        let texts = settled(&mut Screen::new(), &mut |ui| it.shell.activity_body(ui));
        assert!(!texts.iter().any(|it| it.0 == button), "{texts:?}");

        it.shell.jobs = vec![job("sync", "failed")];
        let mut screen = Screen::new();
        click_through(&mut screen, &[], &mut |ui| it.shell.activity_body(ui));
        assert!(it.shell.settings.is_none(), "ouverts sans clic");
        click_through(&mut screen, &[button], &mut |ui| it.shell.activity_body(ui));
        assert!(it.shell.settings.is_some());
    }

    #[test]
    fn a_remote_shell_names_no_button_its_settings_do_not_have() {
        let says = |shell: &mut Shell| {
            let texts = settled(&mut Screen::new(), &mut |ui| shell.folders_pane(ui));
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
        assert!(!said.contains("Paramètres"), "{said}");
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
