//! L'API de requête : ce que le démon expose, et la seule porte d'entrée en lecture.
//!
//! [`Mailbox`] réunit les trois moteurs — blobs, SQLite, tantivy — derrière une surface qui
//! n'en laisse fuir aucun. Un appelant reçoit des types de [`crate::model`] et de ce module,
//! jamais un `rusqlite::Row` ni un document tantivy. C'est ce qui rend le choix des moteurs
//! révisable, et c'est aussi ce qui permet à `mailmcp` d'exister sans savoir ce qu'il y a
//! dessous.
//!
//! ## Contraintes de conception, tirées des critères de `docs/PHASE-1.md`
//!
//! - La pagination ne charge jamais plus d'une page (critère 2 : 60 fps sur 100 000
//!   messages).
//! - Aucune requête n'attend la complétion d'un index (critère 1 : l'UI affiche ce qui
//!   existe déjà). Un store sans index plein texte répond à tout sauf à la recherche.
//! - Ouvrir un message est une lecture de blob plus un parse MIME (critère 5).
//!
//! ## Ce qui sort d'ici est du texte assaini
//!
//! [`MessageDetail::body`] est du texte aplati, jamais du HTML brut. Ce module sert des
//! clients — dont un modèle de langage — et un corps de message est du contenu écrit par un
//! inconnu. Le HTML fidèle est l'affaire du front, qui le rend dans une `<iframe>` sous CSP
//! (`docs/PRIVACY.md`).

use std::sync::{Arc, OnceLock};

use camino::Utf8Path;
use mail_parser::MimeHeaders;

use mailhtml::visible::WITHOUT_LINKS;

use crate::error::Result;
use crate::index::{self, Searcher};
use crate::model::{Folder, FolderId, MessageFlags, MessageId, ThreadId};
use crate::store::Store;
use crate::store::read::{Cursor, ListItem, StoreStats};

/// Nombre maximum de résultats qu'une recherche peut demander.
///
/// Un client qui demande 100 000 résultats ne veut pas les lire, il veut vider le store.
/// Le plafond protège aussi le budget du critère 4 : chaque résultat coûte une lecture
/// SQLite.
pub const MAX_RESULTS: usize = 500;

/// Une liste de `returned` résultats, pour `requested` demandés, a-t-elle pu être coupée ?
///
/// ## Pourquoi c'est ici et pas chez chaque client
///
/// `mailapi` et `mailmcp` le calculaient chacun, à l'identique, comme `returned >= requested` — et
/// tous deux se trompaient pareil : [`Mailbox::search`] plafonne **en silence** à [`MAX_RESULTS`].
/// Un client qui demandait mille résultats sur une requête qui en a trois mille en recevait cinq
/// cents, avec `truncated: false`. Le modèle de langage à l'autre bout croyait avoir tout vu. Une
/// relecture contradictoire l'a trouvé le 2026-09-23.
///
/// La règle vit donc à côté du plafond qu'elle doit connaître, pour qu'aucun client ne puisse
/// l'oublier.
///
/// Deux cas limites, à connaître plutôt qu'à découvrir :
///
/// - **une limite nulle** rend `true` : zéro résultat pour zéro demandé, la liste est « pleine ».
///   Un client qui demande zéro ne regarde de toute façon pas la suite ;
/// - **un résultat obsolète** — un document que l'index porte encore pour un message supprimé de
///   SQLite — est écarté par [`Mailbox::search`] **après** la coupe. Une liste pleine peut donc
///   revenir avec un résultat de moins et se dire complète. C'est rare — il faut un index en
///   avance sur le store, ce que [`crate::index::Coverage`] détecte — et c'est dit ici.
#[must_use]
pub const fn truncated(returned: usize, requested: usize) -> bool {
    let effective = if requested < MAX_RESULTS {
        requested
    } else {
        MAX_RESULTS
    };
    returned >= effective
}

/// Taille maximale du texte rendu pour un corps de message.
///
/// 256 Kio : au-delà, c'est une pièce jointe déguisée en texte, et personne — humain ou
/// modèle — n'en lit autant. Le texte est tronqué proprement, pas refusé.
pub const MAX_BODY_TEXT: usize = 256 * 1024;

/// Taille maximale du HTML assaini rendu pour un corps de message.
///
/// 2 Mio, soit huit fois le plafond du texte : un mail très mis en page a légitimement
/// beaucoup plus de balisage que de mots, et couper à la même valeur amputerait des messages
/// ordinaires. Au-delà, le webview ramerait de toute façon, et le texte reste disponible.
pub const MAX_BODY_HTML: usize = 2 * 1024 * 1024;

/// Une boîte mail ouverte : blobs, métadonnées et recherche.
///
/// À construire une fois et à garder vivante. Ouvrir un `Searcher` monte les segments de
/// l'index ; le refaire à chaque requête ferait payer ce coût à chaque frappe.
#[derive(Debug)]
pub struct Mailbox {
    store: Store,
    /// Le chercheur plein texte — `None` quand l'index est absent ou illisible.
    ///
    /// Volontairement optionnel : un store fraîchement importé mais pas encore indexé doit
    /// répondre à tout le reste. Faire échouer l'ouverture entière parce que la recherche
    /// n'est pas prête violerait le critère 1.
    ///
    /// **Peut être encore en cours d'ouverture**, depuis le 2026-10-20 : voir
    /// [`Self::open_in_background`]. Tout accès passe par [`Self::searcher`], qui attend la fin de
    /// l'ouverture — une recherche faite pendant attend, elle ne rend jamais une liste vide comme
    /// si l'index n'existait pas.
    search: Arc<OnceLock<Option<Searcher>>>,
    /// **Pour une boîte ouverte en lecture**, l'index trouvé après l'ouverture — voir
    /// [`Self::late_searcher`]. Vide pour les autres, qui créent l'index à l'ouverture.
    late: std::cell::OnceCell<SearchReady>,
    /// L'état de `search/` au dernier essai d'ouverture d'un lecteur : un essai qui a échoué ne
    /// se refait que si quelque chose y a changé depuis.
    tried: std::cell::Cell<Option<Footprint>>,
    /// Voir [`Self::give_up_upgrade`].
    upgrade_given_up: bool,
    /// Voir [`Self::outside_changes`].
    outside: Arc<std::sync::atomic::AtomicU64>,
}

/// Ce qu'un lecteur regarde de `search/`, en deux `stat`, avant de réessayer d'en ouvrir l'index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Footprint {
    /// La date et la taille de `meta.json`, que chaque validation de l'écrivain remplace — `None`
    /// s'il manque : il n'y a pas d'index à ouvrir.
    meta: Option<(std::time::SystemTime, u64)>,
    /// Le verrou des lecteurs est-il là ? Un lecteur ne le crée pas, et sans lui il renonce.
    lock: bool,
}

impl Footprint {
    fn of(dir: &Utf8Path) -> Self {
        let meta = std::fs::metadata(dir.join("meta.json"))
            .ok()
            .and_then(|meta| Some((meta.modified().ok()?, meta.len())));
        Self {
            meta,
            lock: dir
                .as_std_path()
                .join(&tantivy::directory::META_LOCK.filepath)
                .is_file(),
        }
    }
}
/// Un dossier et ses compteurs.
#[derive(Debug, Clone)]
pub struct FolderSummary {
    /// Le dossier.
    pub folder: Folder,
    /// Le nom du compte, tel que l'utilisateur le connaît.
    ///
    /// Un identifiant numérique ne dit rien à un lecteur — humain ou modèle. Il faut le nom.
    pub account_name: String,
    /// Nombre de messages référencés.
    pub total: u64,
    /// Nombre de messages non lus.
    pub unread: u64,
}

/// Un résultat de recherche : les métadonnées, plus la pertinence.
#[derive(Debug, Clone)]
pub struct SearchResult {
    /// Le message.
    pub item: ListItem,
    /// Le score BM25. Comparable au sein d'une même requête, pas entre requêtes.
    pub score: f32,
}

/// Une pièce jointe, décrite. **Ses octets n'accompagnent jamais la description.**
///
/// Ils se demandent à part, par [`attachment_bytes`] et un rang : l'utilisateur les demande d'un
/// geste, et aucun outil MCP ne les rend — donner à un modèle des octets écrits par un inconnu les
/// sortirait de leur bac à sable.
#[derive(Debug, Clone)]
pub struct Attachment {
    /// Le nom déclaré, s'il y en a un.
    pub name: Option<String>,
    /// Le type MIME déclaré.
    pub mime: String,
    /// La taille en octets, après décodage.
    ///
    /// Une indication : celle d'une pièce texte est comptée après conversion en UTF-8, et
    /// [`attachment_bytes`] rend les octets d'origine.
    pub size: usize,
    /// Le `Content-ID`, sans ses chevrons : ce que le corps désigne par `cid:`.
    ///
    /// Une valeur de l'expéditeur : deux pièces peuvent porter la même. **C'est le rang dans la
    /// liste qui désigne une pièce**, jamais ceci.
    pub content_id: Option<String>,
}

/// La longueur maximale d'un `Content-ID` rendu. Plus long, il est omis et non coupé : un
/// identifiant coupé en désignerait un autre.
const MAX_CONTENT_ID: usize = 256;

/// Le `Content-ID` d'une partie, sans chevrons, ou rien s'il n'est pas utilisable.
fn content_id(part: &mail_parser::MessagePart<'_>) -> Option<String> {
    let id = part.content_id()?.trim();
    let id = id.strip_prefix('<').unwrap_or(id);
    let id = id.strip_suffix('>').unwrap_or(id).trim();
    let usable = !id.is_empty() && id.len() <= MAX_CONTENT_ID && !id.contains(char::is_control);
    usable.then(|| id.to_owned())
}

/// Le corps HTML d'un message, assaini et accompagné de ce qui en a été retiré.
///
/// Ce qui manque ici volontairement : le HTML brut. Il n'existe qu'entre la lecture du blob
/// et l'assainissement, à l'intérieur de [`BodySource::render`], et ne traverse aucune frontière
/// de module. C'est ce qui fait qu'aucun appelant ne peut oublier de l'assainir.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rendered {
    /// Le HTML assaini.
    ///
    /// Rempli aussi pour un message en texte seul : `mail-parser` convertit alors la partie
    /// `text/plain` en HTML échappé, ce qui donne au front **un seul chemin de rendu** au
    /// lieu de deux. Vide seulement quand le message n'a aucun corps.
    pub html: String,
    /// Vrai si le HTML a été tronqué parce qu'il dépassait [`MAX_BODY_HTML`].
    pub truncated: bool,
    /// Nombre de sources d'images distantes retirées par la politique en vigueur.
    ///
    /// C'est le chiffre du bandeau « Contenu distant bloqué » de `docs/PRIVACY.md` §2.
    pub blocked_images: usize,
    /// Nombre de ressources distantes que le message référençait, traceurs compris.
    pub remote_resources: usize,
    /// Les traceurs relevés, sans doublon. Voir `mailhtml::trackers`.
    pub trackers: Vec<mailhtml::Tracker>,
}

/// Un message lu et pas encore rendu : ce que [`Mailbox::render`] fait en deux temps.
///
/// Le rendu ne demande rien à la boîte, et un message lourd y passe du temps : celui qui la partage
/// derrière un verrou lit ceci dessous, et appelle [`BodySource::render`] une fois le verrou rendu.
///
/// Opaque : les octets n'en sortent qu'assainis.
pub struct BodySource(Vec<u8>);

impl std::fmt::Debug for BodySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BodySource").finish_non_exhaustive()
    }
}

/// Un message lu, dont le corps reste à rendre : ce que [`Mailbox::message`] fait en deux temps.
///
/// Rendre le corps ne demande rien à la boîte et coûte un assainissement : celui qui la partage
/// derrière un verrou appelle [`Self::finish`] ou [`Self::rendered`] une fois le verrou rendu.
/// Opaque, parce que le corps y manque encore.
#[derive(Debug)]
pub struct Opened {
    detail: MessageDetail,
    source: BodySource,
}

impl Opened {
    /// Le message, son corps en texte.
    #[must_use]
    pub fn finish(self) -> MessageDetail {
        self.with_body(None).0
    }

    /// Le message, son corps en texte **et** en HTML assaini : les deux viennent du même rendu.
    #[must_use]
    pub fn rendered(self, policy: mailhtml::Policy) -> (MessageDetail, Rendered) {
        let (detail, rendered) = self.with_body(Some(policy));
        (detail, rendered.unwrap_or_default())
    }

    fn with_body(self, policy: Option<mailhtml::Policy>) -> (MessageDetail, Option<Rendered>) {
        let Self { mut detail, source } = self;
        let parsed = crate::mime::parse_stored(detail.item.id, &source.0);
        let html = parsed.as_ref().is_some_and(has_html);
        // Sans demande du client, la politique est celle de la coquille : une image du message se
        // dessine, donc son texte de remplacement ne se lit pas.
        let drawing = policy.unwrap_or(mailhtml::Policy {
            keep_cid: true,
            ..mailhtml::Policy::default()
        });
        let rendered = (html || policy.is_some()).then(|| draw(parsed.as_ref(), drawing));
        let shown = body_text(parsed.as_ref(), rendered.as_ref());
        (detail.body, detail.quote, detail.body_truncated) = (shown.text, shown.quote, shown.cut);
        (detail, rendered.filter(|_| policy.is_some()))
    }
}

/// Le corps en texte : **ce que l'écran montre**.
///
/// Un message peut porter une partie texte et une partie HTML qui ne disent pas la même chose, et
/// l'écran dessine la seconde. Citer ou donner à un modèle la première ferait lire et partir un texte
/// que l'utilisateur n'a jamais vu. Le texte se tire donc du HTML assaini, sans ses éléments cachés
/// (`mailhtml::visible`).
///
/// Un message sans partie HTML garde son texte tel quel. Celui dont le HTML est vide aussi : l'écran
/// montre alors ce texte-là. Une mise en page sans texte, elle, est **dite** : un corps vide passerait
/// pour un message vide.
fn body_text(
    parsed: Option<&mail_parser::Message<'_>>,
    drawn: Option<&Rendered>,
) -> mailhtml::visible::Shown {
    let mut out = mailhtml::visible::Shown::default();
    let Some(parsed) = parsed else {
        out.text = crate::mime::UNREADABLE.to_owned();
        return out;
    };
    match drawn.filter(|it| has_html(parsed) && !is_blank(it)) {
        Some(it) => {
            out = mailhtml::visible::read(&it.html);
            out.cut |= it.truncated;
            if out.text.is_empty() {
                out.text = without_text(parsed, it);
            }
        }
        None => flatten_body(parsed, &mut out.text),
    }
    // Les adresses ne font jamais perdre une phrase : trop longues, elles s'en vont et c'est dit.
    if out.text.len() > MAX_BODY_TEXT
        && let Some(quote) = &out.quote
    {
        out.text.clone_from(quote);
        cut_at(
            &mut out.text,
            MAX_BODY_TEXT - WITHOUT_LINKS.len() - 2,
            &mut out.cut,
        );
        out.text.push_str("\n\n");
        out.text.push_str(WITHOUT_LINKS);
    }
    for body in [Some(&mut out.text), out.quote.as_mut()]
        .into_iter()
        .flatten()
    {
        cut_at(body, MAX_BODY_TEXT, &mut out.cut);
    }
    out
}

/// Le HTML au-delà duquel un extrait ne se cherche pas : l'assainir se paie à chaque recherche qui liste le
/// message. Une lettre d'information en a trois fois moins.
const MAX_HTML_SEEN: usize = 1024 * 1024;

/// Ce qu'un message montre, pour en tirer un extrait : le texte de [`body_text`], sans l'adresse des liens
/// ni aucune phrase qui ne soit pas de lui. `None` : illisible, trop lourd, ou incertain.
///
/// `whole` est faux pour un message lu en partie. Une partie texte seule y est peut-être le double d'un
/// HTML resté derrière, que l'écran montrerait à sa place : elle ne se montre pas.
pub(crate) fn seen(raw: &[u8], whole: bool) -> Option<String> {
    let parsed = crate::mime::parse(raw)?;
    let mut out = String::new();
    if has_html(&parsed) {
        let weight: usize = parsed
            .html_body
            .iter()
            .filter_map(|id| parsed.part(*id))
            .map(|part| part.len())
            .sum();
        if weight > MAX_HTML_SEEN {
            return None;
        }
        let drawn = draw(
            Some(&parsed),
            mailhtml::Policy {
                keep_cid: true,
                ..mailhtml::Policy::default()
            },
        );
        if !is_blank(&drawn) {
            out = mailhtml::visible::text(&drawn.html);
            cut_at(&mut out, MAX_BODY_TEXT, &mut false);
            return Some(out);
        }
    } else if !whole {
        return None;
    }
    // Les seules parties écrites en texte : `flatten_body` reprendrait un HTML non assaini.
    for id in &parsed.text_body {
        if let Some(mail_parser::PartType::Text(text)) = parsed.part(*id).map(|part| &part.body) {
            out.push_str(text);
            out.push('\n');
        }
    }
    cut_at(&mut out, MAX_BODY_TEXT, &mut false);
    Some(out)
}

/// Vrai pour un corps vide sans mise en page : l'écran montre alors la partie texte.
fn is_blank(drawn: &Rendered) -> bool {
    mailhtml::visible::is_plain(&drawn.html) && mailhtml::blocks::blocks(&drawn.html).is_empty()
}

/// Coupe un texte à cette taille, et le dit.
fn cut_at(text: &mut String, most: usize, cut: &mut bool) {
    if text.len() > most {
        // Sur une frontière de caractère, sinon `truncate` panique.
        text.truncate(text.floor_char_boundary(most));
        *cut = true;
    }
}

/// Ce que dit un corps dont l'écran ne montre aucun texte.
fn without_text(parsed: &mail_parser::Message<'_>, drawn: &Rendered) -> String {
    let mut said = if drawn.truncated {
        "[Message trop lourd : son texte n'a pas pu être repris."
    } else if drawn.html.contains("<img") {
        "[Ce message n'affiche que des images, sans texte."
    } else {
        "[Ce message n'affiche aucun texte."
    }
    .to_owned();
    let written = |id: &u32| match parsed.part(*id).map(|part| &part.body) {
        Some(mail_parser::PartType::Text(text)) => !text.trim().is_empty(),
        _ => false,
    };
    if parsed.text_body.iter().any(written) {
        said.push_str(" Il porte aussi une version en texte, que l'écran ne montre pas.");
    }
    said + "]"
}

/// Vrai si le corps a une partie HTML : `mail-parser` range aussi les parties texte dans `html_body`.
fn has_html(parsed: &mail_parser::Message<'_>) -> bool {
    let html = |id| parsed.part(id).map(|part| &part.body);
    let mut parts = parsed.html_body.iter().map(|id| html(*id));
    parts.any(|it| matches!(it, Some(mail_parser::PartType::Html(_))))
}

impl BodySource {
    /// Assainit le corps. Voir [`Mailbox::render`].
    #[must_use]
    pub fn render(&self, policy: mailhtml::Policy) -> Rendered {
        draw(crate::mime::parse(&self.0).as_ref(), policy)
    }
}

/// Le corps assaini d'un message analysé, `None` quand il est illisible.
fn draw(parsed: Option<&mail_parser::Message<'_>>, policy: mailhtml::Policy) -> Rendered {
    let Some(parsed) = parsed else {
        // Ce n'est pas une erreur, mais une page blanche passerait pour un message vide.
        return Rendered {
            html: format!("<p><strong>{}</strong></p>", crate::mime::UNREADABLE),
            ..Rendered::default()
        };
    };

    // Les parties HTML dans l'ordre du message. Plusieurs parties arrivent sur les
    // messages composés — une signature dans une partie séparée, par exemple — et les
    // concaténer est ce que fait un client mail.
    //
    // **`mail-parser` compte aussi les parties `text/plain` ici**, et c'est pourquoi la
    // conversion est faite par [`mailhtml::plain`] au lieu d'être laissée à `body_html`.
    // Celle de `mail-parser` remplace `\n` par `<br/>` et s'arrête là : une citation en
    // texte brut — des lignes préfixées de `>` — en ressort en texte ordinaire, donc
    // invisible à `mailhtml::blocks`, donc affichée comme le reste. Trouvé le 2026-09-21
    // en écrivant la passe de vectorisation, qui avale ces citations pour la même raison.
    // Un seul détecteur de citation dans le projet, et il est ici.
    //
    // Elle n'échappe pas non plus `&` : un `&amp;` écrit en toutes lettres ressortait en
    // `&`. Le symétrique du piège que la version précédente de ce commentaire relevait
    // pour `<script>` — là l'échappement sauvait le texte, ici son absence le mangeait.
    let mut source = String::new();
    for id in &parsed.html_body {
        match parsed.part(*id).map(|part| &part.body) {
            Some(mail_parser::PartType::Text(text)) => {
                source.push_str(&mailhtml::plain::to_html(text));
            }
            Some(mail_parser::PartType::Html(html)) => source.push_str(html),
            _ => {}
        }
    }

    if source.is_empty() {
        // Un message sans corps du tout. Rare, mais il existe : un message qui n'a que
        // des pièces jointes, ou dont le corps n'a pas survécu au transport.
        return Rendered::default();
    }

    // Le relevé se fait sur la source **brute** : après assainissement, les URL
    // distantes ont disparu et il ne resterait rien à compter.
    let trackers = mailhtml::trackers::scan(&source);
    let cleaned = mailhtml::sanitize::clean(&source, policy);

    let truncated = cleaned.html.len() > MAX_BODY_HTML;
    let mut html = cleaned.html;
    if truncated {
        // Tronquer du HTML produit du balisage non fermé — sans conséquence, un moteur
        // ferme les éléments ouverts en fin de document. Couper sur une frontière de
        // caractère reste obligatoire, sinon `truncate` panique.
        let mut cut = MAX_BODY_HTML;
        while cut > 0 && !html.is_char_boundary(cut) {
            cut -= 1;
        }
        html.truncate(cut);
    }

    Rendered {
        html,
        truncated,
        blocked_images: cleaned.blocked_images,
        remote_resources: trackers.remote_resources,
        trackers: trackers.trackers,
    }
}

/// Un message ouvert : métadonnées, corps en texte, pièces jointes, dossiers.
#[derive(Debug, Clone)]
pub struct MessageDetail {
    /// Les métadonnées de liste.
    pub item: ListItem,
    /// L'en-tête `Message-ID`, s'il était présent.
    pub rfc822_id: Option<String>,
    /// La chaîne `References`, du plus ancien au plus récent.
    ///
    /// ## Pourquoi elle est là, et pourquoi `In-Reply-To` n'y est pas mêlé
    ///
    /// Elle sert à **répondre** : la RFC 5322 §3.6.4 demande que le `References` d'une réponse
    /// soit celui du message auquel on répond, prolongé de son `Message-ID`. Reconstruire la
    /// chaîne depuis le fil local donnerait une chaîne différente de celle des autres clients,
    /// et un lecteur qui regroupe sur `References` verrait deux fils au lieu d'un.
    ///
    /// `crate::thread::referenced` mêle les deux en-têtes, parce que pour **rattacher** un
    /// message l'ordre est sans importance et tout lien est bon à prendre. Ici l'ordre compte,
    /// donc seul `References` est lu.
    pub references: Vec<String>,
    /// Les destinataires, décodés.
    pub to: Vec<String>,
    /// L'en-tête `Reply-To` : où les réponses doivent aller. Vide quand le message n'en a pas.
    pub reply_to: Vec<String>,
    /// Le corps en texte, tel que l'écran le montre, tronqué à [`MAX_BODY_TEXT`]. L'adresse d'un lien
    /// suit son texte.
    pub body: String,
    /// Le même sans les adresses des liens, pour citer. `None` : le corps n'en porte pas d'ajoutée.
    pub quote: Option<String>,
    /// Vrai si le corps a été tronqué.
    pub body_truncated: bool,
    /// Les pièces jointes, listées.
    pub attachments: Vec<Attachment>,
    /// Les dossiers qui référencent ce message, avec leurs drapeaux.
    pub folders: Vec<(String, MessageFlags)>,
    /// Vrai si aucun serveur n'a de copie connue de ce message : il ne se range pas.
    pub local_only: bool,
    /// Le fil, si la passe de threading est passée.
    pub thread: Option<ThreadId>,
    /// L'invitation que le message porte, lue ou refusée en nommant ce qui manque.
    ///
    /// ## Elle est ici et pas dans les pièces jointes
    ///
    /// Une invitation n'est pas un fichier à ouvrir : c'est un rendez-vous à lire. Elle arrive
    /// pourtant sous forme de pièce — jointe ou en ligne — et la laisser dans la liste des
    /// pièces obligerait chaque client à savoir la reconnaître, la décoder et l'analyser. Un
    /// seul endroit le fait : voir `crate::invitation_of`.
    pub invitation: Option<mailcal::Invitation>,
}

/// Où en est l'index plein texte d'une boîte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchState {
    /// Il s'ouvre dans un fil — voir [`Mailbox::open_in_background`].
    Opening,
    /// Il répond.
    Ready,
    /// Absent ou illisible : tout répond sauf la recherche.
    Absent,
}

/// De quoi attendre l'ouverture de l'index sans tenir la boîte — [`Mailbox::search_ready`].
#[derive(Debug, Clone)]
pub struct SearchReady(Arc<OnceLock<Option<Searcher>>>);

impl SearchReady {
    /// Attend la fin de l'ouverture, quelle qu'en soit l'issue.
    pub fn wait(&self) {
        let _ = self.0.wait();
    }

    /// L'index, **sans la boîte** : une recherche qui sait se passer d'elle ne prend son verrou que le
    /// temps de copier ceci. Attend la fin de l'ouverture ; `None` si l'index manque.
    #[must_use]
    pub fn searcher(&self) -> Option<&Searcher> {
        self.0.wait().as_ref()
    }
}

/// La place du chercheur, **toujours remplie quand elle est lâchée** : une panique dans tantivy
/// pendant l'ouverture laisserait sinon chaque recherche attendre pour toujours un index qui ne
/// viendra pas. Lâchée sans valeur — l'ouverture a paniqué —, elle dit « pas d'index ».
struct Filled(Arc<OnceLock<Option<Searcher>>>);

impl Drop for Filled {
    fn drop(&mut self) {
        let _ = self.0.set(None);
    }
}

/// Le chercheur d'un index, ou `None` s'il ne s'ouvre pas — l'arbitrage de [`Mailbox::open`] : un
/// index illisible laisse la boîte sans recherche, il ne la casse pas.
///
/// `reader` pour une boîte ouverte en lecture ([`Mailbox::open_reader`]) : l'index existant est
/// ouvert tel quel, **jamais créé** — un index absent laisse aussi la boîte sans recherche.
fn open_searcher(dir: &Utf8Path, reader: bool) -> Option<Searcher> {
    let opened = if reader {
        index::open_existing_in(dir)
    } else {
        index::open_or_create_in(dir)
    };
    match opened.and_then(|(index, _)| Searcher::open(&index)) {
        Ok(searcher) => Some(searcher),
        Err(source) => {
            tracing::warn!(%source, "index plein texte indisponible, recherche désactivée");
            None
        }
    }
}

/// La place du chercheur de `store`, remplie **dans un fil** — voir [`Mailbox::open_in_background`].
fn open_searcher_in_background(store: &Store) -> Arc<OnceLock<Option<Searcher>>> {
    let search = Arc::new(OnceLock::new());
    let slot = Arc::clone(&search);
    let dir = index::answering_dir(store);
    let reader = store.is_reader();
    let spawned = std::thread::Builder::new()
        .name("mailcore-index-ouverture".to_owned())
        .spawn(move || {
            // La garde **dans** le fil : un fil refusé ne lâche alors qu'un `Arc`, et le repli
            // ci-dessous remplit la place. Construite avant, elle aurait été lâchée avec la
            // fermeture refusée — « pas d'index » posé avant le repli, qui l'aurait perdu.
            let slot = Filled(slot);
            let started = std::time::Instant::now();
            let opened = open_searcher(&dir, reader);
            // Ce que l'étape `store` du démarrage comptait jusqu'ici, et qu'elle ne voit plus.
            tracing::info!(
                ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                disponible = opened.is_some(),
                "index plein texte ouvert"
            );
            let _ = slot.0.set(opened);
        });
    if spawned.is_err() {
        // Pas de fil : l'ouverture se fait ici, comme avant.
        let _ = search.set(open_searcher(
            &index::answering_dir(store),
            store.is_reader(),
        ));
    }
    search
}

impl Mailbox {
    /// Ouvre une boîte mail.
    ///
    /// L'absence d'index plein texte n'est pas une erreur : tout répond sauf la recherche.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Io`] ou [`crate::Error::Sqlite`] si le store est inutilisable.
    pub fn open(root: impl AsRef<Utf8Path>) -> Result<Self> {
        let store = Store::open(root)?;
        let search = Arc::new(OnceLock::from(open_searcher(
            &index::answering_dir(&store),
            false,
        )));
        Ok(Self::assemble(store, search))
    }

    /// La boîte, sans index trouvé après coup.
    fn assemble(store: Store, search: Arc<OnceLock<Option<Searcher>>>) -> Self {
        Self {
            store,
            search,
            late: std::cell::OnceCell::new(),
            tried: std::cell::Cell::new(None),
            upgrade_given_up: false,
            outside: Arc::default(),
        }
    }

    /// Un compteur à faire avancer quand change ce qu'un client voit et qui n'est écrit nulle part :
    /// un envoi en préparation. Il entre dans [`Self::revision`].
    #[must_use]
    pub fn outside_changes(&self) -> Arc<std::sync::atomic::AtomicU64> {
        Arc::clone(&self.outside)
    }

    /// Ouvre une boîte **en lecture** : rien n'est créé, migré ni écrit — ni le store, ni l'index.
    ///
    /// C'est l'ouverture du serveur MCP en stdio, qu'un client lance à côté de l'application : un
    /// processus qui ne fait que lire n'a pas à être un second écrivain. Le store passe par
    /// [`Store::open_reader`], qui refuse un schéma ancien au lieu de le migrer ; l'index plein
    /// texte par [`crate::index::open_existing_in`], qui ne le crée jamais — absent ou illisible,
    /// la boîte répond sans recherche, comme à l'ouverture ordinaire.
    ///
    /// **Sans recherche, mais pas pour toujours.** Un écrivain crée son index à l'ouverture ; un
    /// lecteur, non, donc l'index que l'application crée ou répare **après** doit pouvoir lui
    /// arriver sans redémarrage : le serveur MCP vit le temps de la session de son client, des
    /// heures, et il répondait « aucun résultat » à chaque recherche pendant que les dossiers se
    /// remplissaient. Chaque recherche réessaie donc, si `search/` a changé depuis l'essai
    /// précédent — voir [`Self::late_searcher`].
    ///
    /// L'index s'ouvre **dans un fil**, comme pour [`Self::open_in_background`] : un client MCP
    /// attend la réponse à son `initialize`, et elle n'a pas besoin de l'index.
    ///
    /// Les écritures que la boîte sait faire — la file d'envoi, une marque de lecture — échouent
    /// dans SQLite, dont la connexion est en lecture : voir `store::db::open_reader`.
    ///
    /// # Errors
    ///
    /// Ce que rend [`Store::open_reader`] : [`crate::Error::NoStore`],
    /// [`crate::Error::SchemaBehind`], [`crate::Error::UnsupportedSchema`],
    /// [`crate::Error::WalUnavailable`] ou [`crate::Error::Sqlite`].
    pub fn open_reader(root: impl AsRef<Utf8Path>) -> Result<Self> {
        let store = Store::open_reader(root)?;
        // Relevé **avant** l'essai du fil : ce qui change pendant qu'il échoue sera vu.
        let before = Footprint::of(&index::answering_dir(&store));
        let search = open_searcher_in_background(&store);
        let mailbox = Self::assemble(store, search);
        mailbox.tried.set(Some(before));
        Ok(mailbox)
    }

    /// [`Self::open`], **l'index plein texte ouvert dans un fil** : la boîte rend la main dès que
    /// SQLite est ouvert.
    ///
    /// ## Pourquoi
    ///
    /// Ouvrir l'index monte chacun de ses segments. Fusionné et dans le cache du système, c'est
    /// une milliseconde ; fragmenté et froid, c'est des secondes — **4,3 s** sur le store du
    /// quotidien le 2026-10-20, en 149 segments, au premier lancement de la journée. Or la
    /// coquille attend la boîte avant sa première image : l'utilisateur regardait une fenêtre
    /// vide pendant que tantivy lisait des fichiers dont la liste des messages n'a aucun besoin —
    /// elle vient de SQLite.
    ///
    /// La recherche qui arrive pendant l'ouverture **attend** l'index ([`Self::searcher`]) : elle
    /// ne rend pas une liste vide comme si l'index manquait, et [`Self::search_available`] ne dit
    /// pas « absent » tant qu'on ne sait pas.
    ///
    /// # Errors
    ///
    /// Comme [`Self::open`], pour SQLite seulement : un index illisible laisse la boîte sans
    /// recherche, comme à l'ouverture ordinaire.
    pub fn open_in_background(root: impl AsRef<Utf8Path>) -> Result<Self> {
        let store = Store::open(root)?;
        let search = open_searcher_in_background(&store);
        Ok(Self::assemble(store, search))
    }

    /// Le chercheur, **en attendant la fin de son ouverture** si elle se fait encore dans un fil.
    fn searcher(&self) -> Option<&Searcher> {
        match self.search.wait() {
            Some(searcher) => Some(searcher),
            None => self.late_searcher(),
        }
    }

    /// L'index d'une boîte **ouverte en lecture** qui n'en avait pas : rouvert s'il est apparu.
    ///
    /// Un écrivain n'en a pas besoin — il crée l'index à l'ouverture, et le démon le remonte
    /// après une reconstruction ([`Self::reload_search`]). Un lecteur ne crée rien, et rien ne le
    /// remonte : sans ceci, une boîte ouverte avant que l'application ait créé ou réparé l'index
    /// restait sans recherche pour toute sa vie. Une fois trouvé, l'index suit les validations de
    /// l'écrivain par le veilleur de tantivy, comme celui de l'ouverture.
    ///
    /// **Ce que ça coûte** : deux `stat` par recherche tant qu'il manque. L'essai lui-même — monter
    /// les segments, des secondes sur un index froid et fragmenté — n'est refait que si
    /// `meta.json` ou le verrou des lecteurs a changé depuis le précédent : un index illisible ne
    /// fait pas payer son échec, ni écrire son avertissement, à chaque recherche.
    fn late_searcher(&self) -> Option<&Searcher> {
        if !self.store.is_reader() {
            return None;
        }
        if let Some(late) = self.late.get() {
            return late.searcher();
        }
        let dir = index::answering_dir(&self.store);
        let now = Footprint::of(&dir);
        if now.meta.is_none() || self.tried.get() == Some(now) {
            return None;
        }
        self.tried.set(Some(now));
        let searcher = open_searcher(&dir, true)?;
        tracing::info!("index plein texte apparu après l'ouverture : la recherche répond");
        let late = SearchReady(Arc::new(OnceLock::from(Some(searcher))));
        self.late.get_or_init(|| late).searcher()
    }

    /// De quoi attendre l'index **sans tenir la boîte** : une recherche qui arrive pendant
    /// l'ouverture attendrait sinon sous le verrou de la boîte, et toutes les autres lectures —
    /// la liste d'un dossier, l'abonnement — avec elle. Le démon attend sur ceci, puis prend le
    /// verrou.
    #[must_use]
    pub fn search_ready(&self) -> SearchReady {
        SearchReady(Arc::clone(&self.search))
    }

    /// L'index qui répond **maintenant**, celui qu'un lecteur a trouvé après coup compris. Attend la fin
    /// de l'ouverture : le démon attend d'abord [`Self::search_ready`], sans tenir la boîte.
    #[must_use]
    pub fn search_handle(&self) -> SearchReady {
        let _ = self.searcher();
        self.late
            .get()
            .cloned()
            .unwrap_or_else(|| self.search_ready())
    }

    /// Où en est l'index plein texte. Ne bloque jamais — et ne réessaie pas : c'est une
    /// recherche qui rouvre l'index d'un lecteur ([`Self::late_searcher`]).
    #[must_use]
    pub fn search_state(&self) -> SearchState {
        match self.search.get() {
            None => SearchState::Opening,
            Some(Some(_)) => SearchState::Ready,
            Some(None) if self.late.get().is_some() => SearchState::Ready,
            Some(None) => SearchState::Absent,
        }
    }

    /// Le store sous-jacent, pour ce que la boîte ne sait pas faire.
    ///
    /// [`Mailbox`] est la surface de **lecture** : elle assemble des vues — un dossier avec ses
    /// compteurs, un message avec son HTML assaini. Deux choses n'en sont pas : les jobs
    /// d'écriture, et la **file d'envoi**, qui est un journal que le démon écrit. Recopier la
    /// file en méthodes de [`Mailbox`] doublerait une API pour ne rien ajouter.
    ///
    /// L'écriture reste protégée là où elle l'était : les méthodes de la file prennent `&self`
    /// mais chacune ouvre sa propre transaction et monte `synchronous` à `FULL` — voir
    /// [`crate::store::outbox`] — et le `Mutex` qui entoure la boîte chez les appelants
    /// sérialise le reste.
    ///
    /// **Ce que cet accès ne doit pas devenir** : un contournement pour écrire des messages ou
    /// des dossiers depuis un frontend. L'import et la moisson passent par un job de fond, et
    /// c'est la règle 3 du `CLAUDE.md` qui le demande.
    #[must_use]
    pub const fn store(&self) -> &Store {
        &self.store
    }

    /// Remonte l'index plein texte depuis le disque.
    ///
    /// Le `Searcher` est monté à l'ouverture et garde les segments qu'il a trouvés alors :
    /// une réindexation faite à côté reste invisible jusqu'à ce qu'on le remonte. C'était une
    /// limite documentée tant que l'indexation ne pouvait être lancée que par un autre
    /// processus ; dès lors que le démon la lance lui-même, servir l'ancien index après avoir
    /// annoncé « indexation terminée » serait un mensonge.
    ///
    /// Sert aussi de rattrapage : appeler cette méthode sur une boîte ouverte avant que
    /// l'index existe active la recherche sans redémarrer.
    ///
    /// # Errors
    ///
    /// Aucune. Un index illisible laisse la boîte sans recherche plutôt que de la casser —
    /// même arbitrage qu'à l'ouverture, critère 1. La valeur rendue dit si la recherche est
    /// disponible après l'opération.
    pub fn reload_search(&mut self) -> bool {
        // Une boîte ouverte en lecture le reste : son index se rouvre sans jamais être créé.
        let dir = index::answering_dir(&self.store);
        let before = Footprint::of(&dir);
        let reopened = open_searcher(&dir, self.store.is_reader());
        let available = reopened.is_some();
        self.search = Arc::new(OnceLock::from(reopened));
        // L'index trouvé après coup est remplacé par celui-ci, et l'essai qu'on vient de faire
        // compte comme le dernier.
        self.late = std::cell::OnceCell::new();
        self.tried.set(Some(before));
        available
    }

    /// Vrai si la recherche plein texte est disponible — **ou en train de s'ouvrir** : tant que
    /// l'ouverture n'a pas dit non, rien ne permet de dire « absente », et une coquille qui
    /// afficherait « sans index » à chaque démarrage mentirait. Ne bloque jamais.
    #[must_use]
    pub fn search_available(&self) -> bool {
        self.search_state() != SearchState::Absent
    }

    /// L'état du store.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn stats(&self) -> Result<StoreStats> {
        self.store.stats()
    }

    /// Un jeton de révision du store, à comparer par égalité.
    ///
    /// **Le mécanisme d'abonnement de la phase 1.** Ni un canal interne, ni un `notify` du
    /// système de fichiers : l'import et l'indexation tournent dans un autre processus
    /// (`mail import`, `mail index`), donc le démon ne peut pas les observer de l'intérieur.
    /// Deux sources externes suffisent à couvrir tout ce qui change :
    ///
    /// - `PRAGMA data_version` pour l'index de métadonnées, qui bouge dès qu'une autre
    ///   connexion valide une écriture ;
    /// - la date de `meta.json` de l'index tantivy, qu'une reconstruction réécrit.
    ///
    /// ## Et une troisième, qui manquait : les écritures de **cette** connexion
    ///
    /// `PRAGMA data_version` ne bouge **pas** pour les écritures validées sur la connexion qui
    /// l'interroge — c'est écrit dans la documentation de SQLite, et c'est ce qui a fait qu'un
    /// message marqué lu ne se rafraîchissait jamais dans la coquille livrée : elle sert son
    /// propre service, donc elle écrit et lit par la même connexion, donc sa propre écriture
    /// lui était invisible. Le drapeau partait bien au serveur ; c'est la liste qui continuait
    /// d'afficher « non lu ».
    ///
    /// `Connection::total_changes` compte les lignes modifiées **par cette connexion** depuis
    /// son ouverture. Les deux compteurs sont donc complémentaires par construction : l'un voit
    /// les autres, l'autre voit soi. Aucun registre à tenir à la main, et rien à oublier de
    /// bumper au prochain chemin d'écriture — ce qui était l'autre solution, et celle qui se
    /// serait dégradée en silence.
    ///
    /// **Opaque.** La forme rendue n'est pas un contrat : les clients la stockent et la
    /// comparent, ils ne l'analysent pas. Elle ne s'ordonne pas non plus — « différent »
    /// veut dire « relire », pas « plus récent ».
    ///
    /// Après une reconstruction faite par le démon, l'index est remonté par
    /// [`Self::reload_search`].
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`] si la base est illisible.
    pub fn revision(&self) -> Result<String> {
        let data = self.store.data_version()?;
        let mine = self.store.local_changes();

        // L'absence de l'index n'est pas une erreur : un store importé mais pas encore
        // indexé doit répondre à tout le reste (critère 1). Elle se code par un zéro, qui se
        // distingue de toute date réelle.
        let search = std::fs::metadata(index::answering_dir(&self.store).join("meta.json"))
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |since| since.as_secs());

        // **La ligne en cours de remise**, qui ne vit pas dans SQLite : le nom dans
        // `outbox.sending` et le verrou de remise. Un remettant qui meurt n'écrit rien, et sa
        // ligne doit pourtant passer d'« envoi en cours » à « incertain » à l'écran ; sans ce
        // terme, rien ne faisait relire la file, et le doute restait caché jusqu'à la prochaine
        // écriture. Trouvé par la relecture du 2026-10-19 — voir `Store::in_flight`. Une erreur
        // vaut « aucune », sans journal : cette fonction tourne quatre fois par seconde.
        let moving = self.store.in_flight().ok().flatten().map_or(0, |id| id.0);

        // **L'index qui finit de s'ouvrir**, depuis le 2026-10-20 : sans ce terme, un client qui a
        // demandé `server.hello` pendant l'ouverture ne saurait jamais qu'elle a échoué — rien
        // d'autre ne bouge à ce moment-là.
        let opening = match self.search_state() {
            SearchState::Opening => 0,
            // Puis celui qu'on remplace : la date de `meta.json` change **avant** que la boîte ne
            // remonte l'index, et un client réveillé entre les deux garderait l'ancienne réponse.
            SearchState::Ready if self.search_upgrading() => 3,
            SearchState::Ready => 1,
            SearchState::Absent => 2,
        };

        let outside = self.outside.load(std::sync::atomic::Ordering::SeqCst);
        Ok(format!(
            "{data}.{mine}.{search}.{moving}.{outside}.{opening}"
        ))
    }

    /// Tous les dossiers, avec leurs compteurs.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn folders(&self) -> Result<Vec<FolderSummary>> {
        let counts = self.store.folder_counts()?;
        // Les noms de comptes en une requête, pas une par dossier : un profil réel a 96
        // dossiers pour 11 comptes, et `list_folders` est appelé à chaque ouverture.
        let names: std::collections::HashMap<_, _> = self
            .store
            .accounts()?
            .into_iter()
            .map(|(id, _, name)| (id, name))
            .collect();

        Ok(self
            .store
            .folders()?
            .into_iter()
            .map(|folder| {
                let (total, unread) = counts.get(&folder.id).copied().unwrap_or((0, 0));
                // Un compte référencé mais absent de la table ne devrait pas exister ; s'il
                // arrive, un libellé lisible vaut mieux qu'un dossier escamoté.
                let account_name = names
                    .get(&folder.account)
                    .cloned()
                    .unwrap_or_else(|| format!("compte {}", folder.account.0));
                FolderSummary {
                    folder,
                    account_name,
                    total,
                    unread,
                }
            })
            .collect())
    }

    /// Une page de messages d'un dossier, du plus récent au plus ancien.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn page(
        &self,
        folder: FolderId,
        after: Option<Cursor>,
        limit: u32,
    ) -> Result<Vec<ListItem>> {
        self.store
            .page(folder, after, limit.min(MAX_RESULTS as u32))
    }

    /// Une page de **toutes** les boîtes de réception, comme [`Self::page`], chaque ligne avec le
    /// dossier d'où elle vient.
    ///
    /// Une page par boîte, puis une fusion : chacune reste servie par son index, là où un `IN` sur
    /// les dossiers trierait tout ce qu'ils contiennent. Un message arrivé dans deux boîtes sort une
    /// fois, par sa copie non lue s'il en reste une.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn inboxes_page(
        &self,
        after: Option<Cursor>,
        limit: u32,
    ) -> Result<Vec<(ListItem, FolderId)>> {
        let limit = limit.min(MAX_RESULTS as u32);
        let mut rows = Vec::new();
        for folder in self.store.folders()? {
            if folder.kind == crate::model::FolderKind::Inbox {
                let page = self.store.page(folder.id, after, limit)?;
                rows.extend(page.into_iter().map(|item| (item, folder.id)));
            }
        }
        rows.sort_by_key(|(item, folder)| {
            let seen = item.flags.contains(crate::model::MessageFlags::SEEN);
            (std::cmp::Reverse((item.date, item.id.0)), seen, folder.0)
        });
        rows.dedup_by_key(|(item, _)| item.id);
        rows.truncate(limit as usize);
        Ok(rows)
    }

    /// Recherche plein texte, avec les métadonnées de chaque résultat.
    ///
    /// Rend une liste vide si l'index est indisponible — la recherche est une fonction en
    /// plus, pas un prérequis pour lire son courrier.
    ///
    /// **Plafonnée à [`MAX_RESULTS`]**, et c'est voulu : c'est le chemin qu'emprunte un client,
    /// y compris distant. Une mesure, elle, n'est pas un client — voir [`Self::search_deep`].
    ///
    /// # Errors
    ///
    /// [`crate::Error::Query`] si la requête est mal formée.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchResult>> {
        self.search_within(query, limit.min(MAX_RESULTS), index::Order::Relevance)
    }

    /// [`Self::search`], du plus récent au plus ancien : les messages qui portent **tous** les
    /// mots, sous n'importe quelle forme. Leur score est nul — la date les range, pas lui.
    ///
    /// # Errors
    ///
    /// Comme [`Self::search`].
    pub fn search_newest(&self, query: &str, limit: usize) -> Result<Vec<SearchResult>> {
        self.search_within(query, limit.min(MAX_RESULTS), index::Order::Date)
    }

    /// Vrai tant que l'index est de la forme d'avant : la recherche répond, mais ni les accents
    /// oubliés ni les pluriels n'y trouvent rien. Voir [`crate::index::upgrade`]. Ne bloque jamais.
    #[must_use]
    pub fn search_upgrading(&self) -> bool {
        !self.upgrade_given_up
            && matches!(self.search.get(), Some(Some(searcher)) if searcher.fields().tolerant.is_none())
    }

    /// L'index d'aujourd'hui ne se fera pas cette fois-ci : ne plus l'annoncer. L'ancien répond.
    pub const fn give_up_upgrade(&mut self) {
        self.upgrade_given_up = true;
    }

    /// Combien de messages indexés contiennent ce mot, replié en minuscules par l'appelant.
    ///
    /// Voir [`crate::index::Searcher::doc_freq`] pour ce que ça mesure.
    ///
    /// ## `None` ne veut **pas** dire « pas encore indexé »
    ///
    /// La première version l'affirmait, et un test l'a démenti : [`Self::open`] crée un index
    /// **vide** quand il n'y en a pas, donc un store fraîchement importé rend `Some(0)` pour tous
    /// les mots, pas `None`. `None` ne sort que d'un index illisible — ou absent, pour une boîte
    /// ouverte par [`Self::open_reader`], qui n'en crée pas.
    ///
    /// La conséquence est à connaître de tout appelant qui s'en sert pour juger une requête : sur
    /// un index vide ou incomplet, **chaque mot a l'air introuvable**. Un banc qui classe ses
    /// requêtes par la rareté de leurs mots doit donc vérifier d'abord que l'index couvre le
    /// store — voir [`Self::index_coverage`] — sans quoi il rangerait tout dans « aucun mot
    /// commun » sans rien dire.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Tantivy`] si l'index est illisible.
    pub fn doc_freq(&self, word: &str) -> Result<Option<u64>> {
        match self.searcher() {
            Some(searcher) => searcher.doc_freq(word).map(Some),
            None => Ok(None),
        }
    }

    /// Ce message porte-t-il ce mot, tel que l'index le voit ? `None` si l'index n'est pas lisible.
    ///
    /// Voir [`crate::index::Searcher::contains`] pour pourquoi on le demande à l'index plutôt que
    /// de relire le message.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Tantivy`] si l'index est illisible.
    pub fn contains(&self, id: MessageId, word: &str) -> Result<Option<bool>> {
        match self.searcher() {
            Some(searcher) => searcher.contains(id, word).map(Some),
            None => Ok(None),
        }
    }

    /// Combien de documents l'index plein texte porte, ou `None` s'il n'est pas lisible.
    ///
    /// **Ne pas le comparer à [`Store::message_count`]** : un message dont le blob manque est
    /// marqué indexé sans avoir de document, donc l'écart ne dit pas qu'un index est incomplet.
    /// La comparaison juste est celle de [`Self::index_coverage`].
    #[must_use]
    pub fn indexed_documents(&self) -> Option<u64> {
        self.searcher().map(Searcher::document_count)
    }

    /// L'index couvre-t-il le store ? `None` si l'index n'est pas lisible.
    ///
    /// Voir [`crate::index::Coverage`] : la règle y est écrite une fois, et `mail doctor` comme
    /// le banc du critère 1 l'appliquent. Le coût est un parcours des blobs du store — une
    /// vérification de présence par message —, donc c'est un diagnostic, pas un appel de routine.
    ///
    /// # Errors
    ///
    /// [`crate::Error`] si le store ou le magasin de blobs est illisible.
    pub fn index_coverage(&self) -> Result<Option<crate::index::Coverage>> {
        let Some(documents) = self.indexed_documents() else {
            return Ok(None);
        };
        Ok(Some(crate::index::Coverage {
            documents,
            messages: self.store.message_count()?,
            missing_blobs: self.store.missing_blobs()?.len() as u64,
        }))
    }

    /// La même recherche, **sans plafond**.
    ///
    /// ## Pourquoi ce chemin existe depuis le 2026-09-23
    ///
    /// Le banc du critère 1 demandait 73 658 résultats et en recevait 500, sans que rien ne le
    /// dise. Tous ses relevés de rang plein texte étaient donc **censurés à droite** : ce qu'il
    /// imprimait « absente » voulait dire « au-delà de 500 », pas « introuvable ». Deux entrées
    /// du journal ont été écrites sur cette lecture, et une conclusion — « le plein texte ne
    /// rend rien sur 73 658 messages » — était fausse.
    ///
    /// La leçon est celle du 2026-09-21, encore : **un instrument qui tronque en silence
    /// fabrique des absences.** Et le plafond n'était pas en cause — il protège l'API contre un
    /// client qui demanderait cent mille lignes pour vider le store, ce qui reste une bonne
    /// raison. Ce qui manquait, c'est que la mesure n'est pas un client : elle tourne dans le
    /// même processus, elle lit son propre store, et elle a besoin du rang **vrai**.
    ///
    /// Un rang censuré n'est pas seulement imprécis : il n'a pas de sens arithmétique. On ne
    /// peut ni le moyenner, ni en prendre la médiane, ni le comparer à un rang non censuré —
    /// exactement ce que le banc faisait.
    ///
    /// # Errors
    ///
    /// Les mêmes que [`Self::search`].
    pub fn search_deep(&self, query: &str, limit: usize) -> Result<Vec<SearchResult>> {
        self.search_within(query, limit, index::Order::Relevance)
    }

    /// Le corps commun, qui ne décide d'aucun plafond.
    fn search_within(
        &self,
        query: &str,
        limit: usize,
        order: index::Order,
    ) -> Result<Vec<SearchResult>> {
        let Some(searcher) = self.searcher() else {
            return Ok(Vec::new());
        };

        let hits = searcher.search_by(Some(&self.store), query, limit, order)?;
        let mut results = Vec::with_capacity(hits.len());
        for hit in hits {
            // Un résultat dont le message a disparu de SQLite est ignoré plutôt que rendu
            // vide : l'index est dérivé, il peut être en avance sur une suppression.
            if let Some(item) = self.store.message(hit.id)? {
                results.push(SearchResult {
                    item,
                    score: hit.score,
                });
            }
        }
        Ok(results)
    }

    /// Le fil d'un message, en entier, dans l'ordre chronologique.
    ///
    /// Un message non threadé rend un fil d'un seul élément : lui-même. C'est honnête —
    /// « pas encore threadé » et « seul dans son fil » sont indiscernables pour un lecteur,
    /// et rendre une liste vide serait faux.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn thread(&self, message: MessageId) -> Result<Vec<ListItem>> {
        match self.store.thread_of(message)? {
            Some(thread) => self.store.thread_messages(thread),
            None => Ok(self.store.message(message)?.into_iter().collect()),
        }
    }

    /// La ligne de liste d'un message, sans relire son blob — ce qu'une recherche rend.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn item(&self, id: MessageId) -> Result<Option<ListItem>> {
        self.store.message(id)
    }

    /// Ouvre un message : corps en texte, pièces jointes listées, dossiers.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`] ou [`crate::Error::Io`]. Un blob absent rend `Ok(None)`
    /// plutôt qu'une erreur : c'est un état diagnostiquable par `mail doctor`, pas une
    /// panne.
    pub fn message(&self, id: MessageId) -> Result<Option<MessageDetail>> {
        Ok(self.open_message(id)?.map(Opened::finish))
    }

    /// La moitié de [`Self::message`] qui a besoin de la boîte.
    ///
    /// # Errors
    ///
    /// Les mêmes.
    pub fn open_message(&self, id: MessageId) -> Result<Option<Opened>> {
        let Some(item) = self.store.message(id)? else {
            return Ok(None);
        };
        let raw = match self.store.blobs().read(item.blob) {
            Ok(bytes) => bytes,
            Err(crate::Error::BlobNotFound(hash)) => {
                tracing::warn!(%hash, id = id.0, "blob absent");
                return Ok(None);
            }
            Err(other) => return Err(other),
        };

        // Un message illisible garde ses en-têtes : de quoi le reconnaître, et y répondre.
        let parsed = crate::mime::parse_stored(id, &raw).or_else(|| crate::mime::headers(&raw));

        let mut attachments = Vec::new();
        let mut to = Vec::new();
        let mut reply_to = Vec::new();
        let mut rfc822_id = None;
        let mut references = Vec::new();
        let mut invitation = None;

        if let Some(parsed) = &parsed {
            rfc822_id = parsed.message_id().map(str::to_owned);
            references = reference_chain(parsed);
            collect_recipients(parsed, &mut to);
            reply_to = reply_addresses(parsed);
            invitation = invitation_in(parsed);
            for part in parsed.attachments() {
                attachments.push(Attachment {
                    name: part.attachment_name().map(str::to_owned),
                    mime: part.content_type().map_or_else(
                        || "application/octet-stream".to_owned(),
                        |ct| match ct.subtype() {
                            Some(sub) => format!("{}/{sub}", ct.ctype()),
                            None => ct.ctype().to_owned(),
                        },
                    ),
                    size: part.contents().len(),
                    content_id: content_id(part),
                });
            }
        }

        drop(parsed);
        let detail = MessageDetail {
            // **Lue depuis l'arbre MIME déjà analysé**, et pas depuis les octets bruts : la
            // relire coûterait un second `MessageParser::parse` complet — 4,3 ms sur un message
            // HTML — pour tous les messages, dont les 99 % qui n'ont pas d'invitation. Le
            // critère 5 de `docs/PHASE-1.md` borne cette ouverture. Le corps, lui, se rend hors du
            // verrou de la boîte, donc sur sa propre analyse.
            //
            // La lecture du fichier lui-même coûte 0,3 ms en moyenne, mesurée sur les 930
            // pièces du corpus réel.
            invitation,
            rfc822_id,
            references,
            to,
            reply_to,
            body: String::new(),
            quote: None,
            body_truncated: false,
            attachments,
            folders: self.store.folders_of(id)?,
            local_only: !self.store.has_server_copy(id)?,
            thread: self.store.thread_of(id)?,
            item,
        };
        Ok(Some(Opened {
            detail,
            source: BodySource(raw),
        }))
    }

    /// Le corps d'un message, **assaini et prêt à rendre dans une `<iframe>`**.
    ///
    /// Séparé de [`Mailbox::message`] à dessein : les deux ne servent pas le même public et
    /// n'ont pas le même coût. Un modèle de langage lit du texte aplati et n'a rien à faire
    /// d'un balisage ; une interface veut le HTML fidèle, et paie pour ça un assainissement
    /// complet. Mettre les deux dans un seul appel ferait payer chacun pour l'autre.
    ///
    /// **Le HTML brut ne sort jamais d'ici.** Il est passé par [`mailhtml::sanitize`] avant
    /// de quitter cette fonction, donc aucun appelant ne peut se tromper en oubliant de le
    /// faire — c'est la barrière qui est par défaut, pas la vigilance de l'appelant. Le
    /// rendu final l'entoure quand même de la CSP de [`mailhtml::MESSAGE_CSP`] : deux
    /// barrières indépendantes, `docs/PRIVACY.md`.
    ///
    /// Rend `None` si le message ou son contenu est absent, comme [`Mailbox::message`].
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`] ou [`crate::Error::Io`] si le store est illisible.
    pub fn render(&self, id: MessageId, policy: mailhtml::Policy) -> Result<Option<Rendered>> {
        Ok(self.body_source(id)?.map(|source| source.render(policy)))
    }

    /// La moitié de [`Self::render`] qui a besoin de la boîte.
    ///
    /// # Errors
    ///
    /// Les mêmes.
    pub fn body_source(&self, id: MessageId) -> Result<Option<BodySource>> {
        let Some(item) = self.store.message(id)? else {
            return Ok(None);
        };
        let raw = match self.store.blobs().read(item.blob) {
            Ok(bytes) => bytes,
            Err(crate::Error::BlobNotFound(hash)) => {
                tracing::warn!(%hash, id = id.0, "blob absent");
                return Ok(None);
            }
            Err(other) => return Err(other),
        };

        Ok(Some(BodySource(raw)))
    }

    /// Les octets RFC 5322 d'un message reçu, rendus lisibles.
    ///
    /// C'est la moitié « ce qu'on reçoit » de la vue source. La moitié qui tient la promesse de
    /// `docs/PHASE-3.md` est l'autre : [`Self::outgoing_source`], parce que c'est le message
    /// sortant que nous composons, donc le seul où « rien n'est ajouté en secret » demande à
    /// être vérifié plutôt que cru.
    ///
    /// Rend `None` si le message ou son contenu est absent, comme [`Self::message`].
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`] ou [`crate::Error::Io`] si le store est illisible.
    pub fn source(&self, id: MessageId) -> Result<Option<crate::source::Source>> {
        let Some(item) = self.store.message(id)? else {
            return Ok(None);
        };
        // La taille vient de l'index, pas du comptage des octets lus : c'est précisément quand
        // la lecture s'arrête au plafond qu'il faut pouvoir dire de combien.
        let total = self.store.message_size(id)?.unwrap_or(0);
        self.source_of(item.blob, total)
    }

    /// Les octets RFC 5322 d'une ligne de la file d'envoi, rendus lisibles.
    ///
    /// **Les mêmes octets que ceux remis au `DATA`** : la ligne désigne le blob que
    /// `mailsmtp::queue::stage` a écrit, et l'envoi ne le recompose pas. Ce que l'utilisateur
    /// lit ici est donc ce que le serveur a reçu, et non une reconstruction qui pourrait
    /// diverger du vrai message — une vue qui recomposerait ne prouverait rien.
    ///
    /// Rend `None` si la ligne ou son contenu est absent.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`] ou [`crate::Error::Io`] si le store est illisible.
    pub fn outgoing_source(&self, id: crate::OutboxId) -> Result<Option<crate::source::Source>> {
        let Some(row) = self.store.outgoing(id)? else {
            return Ok(None);
        };
        self.source_of(row.blob, row.size)
    }

    /// L'objet d'un message de la file d'envoi, lu dans son propre bloc d'en-têtes.
    ///
    /// ## Lu dans le blob, pas rangé dans la ligne
    ///
    /// La ligne `outbox` ne porte que ce que l'envoi décide — enveloppe, état, tentatives — et la
    /// règle du critère 2 vit dans ses colonnes. Y ajouter une étiquette demanderait une
    /// migration sur la table la plus sensible du store, pour un affichage. Le blob, lui, est
    /// **ce qui part** : l'objet qu'on y lit est celui que le destinataire verra, pas une copie
    /// qui pourrait en diverger — la règle de [`Self::outgoing_source`].
    ///
    /// Seul le bloc d'en-têtes est lu, ligne à ligne et borné à
    /// [`crate::source::MAX_HEADERS`] : une pièce jointe de 25 Mio derrière ne coûte rien.
    ///
    /// Rend `None` si le blob manque ou si le message n'a pas d'objet. Les caractères de contrôle
    /// sont remplacés par des espaces : la phrase s'affiche dans une liste, et un en-tête hostile
    /// n'a pas à y dessiner — la leçon de `crate::source`.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Io`] si le blob est illisible.
    pub fn outgoing_subject(&self, blob: crate::BlobHash) -> Result<Option<String>> {
        use std::io::{BufRead as _, Read as _};

        let reader = match self.store.blobs().open(blob) {
            Ok(reader) => reader,
            Err(crate::Error::BlobNotFound(hash)) => {
                tracing::warn!(%hash, "blob absent");
                return Ok(None);
            }
            Err(other) => return Err(other),
        };
        let mut reader = std::io::BufReader::new(reader.take(crate::source::MAX_HEADERS as u64));
        let mut head = Vec::new();
        loop {
            let start = head.len();
            let read = reader
                .read_until(b'\n', &mut head)
                .map_err(|source| crate::Error::Io {
                    path: "blob".into(),
                    source,
                })?;
            let line = &head[start..];
            if read == 0 || line == b"\r\n" || line == b"\n" {
                break;
            }
        }
        // Une dernière ligne coupée par la fin du contenu — ou par la borne — reste un en-tête,
        // mais `mail-parser` ne la lit qu'une fois terminée.
        if !head.is_empty() && !head.ends_with(b"\n") {
            head.extend_from_slice(b"\r\n");
        }
        Ok(crate::mime::headers(&head)
            .and_then(|parsed| parsed.subject().map(visible_subject))
            .filter(|it| !it.is_empty()))
    }

    /// Lit au plus [`crate::source::MAX_READ`] octets d'un blob et les rend lisibles.
    ///
    /// **En flux, et borné dès la lecture.** Le plus gros message du corpus réel fait 48 Mio ;
    /// le lire en entier pour en montrer le premier mégaoctet chargerait quarante-sept Mio dont
    /// personne ne veut, et ce serait la règle 4 du `CLAUDE.md` contournée au dernier maillon.
    /// `Read::take` donne la borne au maillon qui lit, pas à celui qui jette.
    fn source_of(
        &self,
        blob: crate::BlobHash,
        total: u64,
    ) -> Result<Option<crate::source::Source>> {
        use std::io::Read as _;

        let mut reader = match self.store.blobs().open(blob) {
            Ok(reader) => reader,
            Err(crate::Error::BlobNotFound(hash)) => {
                tracing::warn!(%hash, "blob absent");
                return Ok(None);
            }
            Err(other) => return Err(other),
        };
        let mut raw = Vec::new();
        reader
            .by_ref()
            .take(crate::source::MAX_READ as u64)
            .read_to_end(&mut raw)
            .map_err(|source| crate::Error::Io {
                path: "blob".into(),
                source,
            })?;
        Ok(Some(crate::source::render(&raw, total)))
    }

    /// Les échanges avec une adresse — **elle, et aucune autre** —, du plus récent au plus ancien.
    ///
    /// L'index propose, l'adresse exacte dispose. Les destinataires (`To`, `Cc`) sont indexés mais
    /// pas stockés en colonnes, donc cette fonction a besoin de l'index ; mais il découpe une
    /// adresse en mots, et la suite « paul, exemple, fr » est aussi dans `jean-paul@exemple.fr`.
    /// Chaque candidat est donc vérifié : l'expéditeur dans SQLite, les destinataires dans les
    /// en-têtes du message.
    ///
    /// Les candidats sont lus par date, et la recherche s'arrête à `limit` messages trouvés ou à
    /// [`MAX_CANDIDATES`] examinés : un homonyme très bavard ne fait pas lire toute la boîte. Ce qui
    /// n'a pas d'arobase n'est pas une adresse, donc n'a pas d'historique.
    ///
    /// Le score rendu vaut toujours 1 : la correspondance est exacte, elle ne se classe pas.
    ///
    /// Celui qui partage la boîte derrière un verrou passe par [`Mailbox::contact_search`].
    ///
    /// # Errors
    ///
    /// [`crate::Error::Tantivy`] ou [`crate::Error::Sqlite`] si l'index ou le store est illisible.
    pub fn contact_history(&self, address: &str, limit: usize) -> Result<Vec<SearchResult>> {
        let mut search = self.contact_search(address, limit)?;
        while search.load(self)? {
            search.check();
        }
        Ok(search.finish())
    }

    /// Commence l'historique d'un contact, à dérouler en laissant la boîte aux autres entre deux
    /// paquets. Voir [`ContactSearch`].
    ///
    /// # Errors
    ///
    /// Celles de [`Self::contact_history`].
    pub fn contact_search(&self, address: &str, limit: usize) -> Result<ContactSearch> {
        /// La RFC 5321 en permet 254 ; au-delà, ce n'est pas une adresse.
        const LONGEST_ADDRESS: usize = 320;

        let address = address.trim().to_lowercase();
        // Ce que l'index a découpé devient une espace, jamais rien : `o'brien` y est « o, brien ».
        let words: String = address
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { ' ' })
            .collect();
        let limit = limit.min(MAX_RESULTS);
        let hopeless = !address.contains('@')
            || words.trim().is_empty()
            || address.len() > LONGEST_ADDRESS
            || limit == 0;
        // Tous les candidats d'un coup : du courrier qui arrive entre deux paquets décalerait les
        // rangs, et rendrait un message deux fois.
        let candidates = match self.searcher().filter(|_| !hopeless) {
            Some(searcher) => {
                let query = format!("from:\"{words}\" OR to:\"{words}\"");
                let newest = index::Order::Date;
                searcher.search_by(None, &query, MAX_CANDIDATES, newest)?
            }
            None => Vec::new(),
        };
        if candidates.len() == MAX_CANDIDATES {
            tracing::debug!(
                examines = MAX_CANDIDATES,
                "historique d'un contact arrêté au plafond"
            );
        }
        Ok(ContactSearch {
            address,
            limit,
            blobs: self.store.blobs_apart(),
            candidates: candidates
                .into_iter()
                .map(|hit| hit.id)
                .collect::<Vec<_>>()
                .into_iter(),
            batch: Vec::new(),
            found: Vec::new(),
        })
    }
}

/// Combien de messages [`Mailbox::contact_history`] examine au plus.
const MAX_CANDIDATES: usize = 5_000;

/// L'historique d'un contact, en cours de lecture.
///
/// Vérifier un candidat lit ses en-têtes sur le disque, et il peut y en avoir des milliers : cette
/// moitié-là, [`Self::check`], ne demande pas la boîte. Celui qui la partage derrière un verrou ne le
/// prend que pour [`Mailbox::contact_search`] et [`Self::load`].
#[derive(Debug)]
pub struct ContactSearch {
    address: String,
    limit: usize,
    blobs: crate::store::blobs::FsBlobStore,
    candidates: std::vec::IntoIter<MessageId>,
    batch: Vec<ListItem>,
    found: Vec<SearchResult>,
}

impl ContactSearch {
    /// Prend un paquet de candidats dans la boîte. Faux quand la recherche est finie.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn load(&mut self, mailbox: &Mailbox) -> Result<bool> {
        const STEP: usize = 200;

        if self.found.len() >= self.limit {
            return Ok(false);
        }
        self.batch.clear();
        let mut asked = false;
        for id in self.candidates.by_ref().take(STEP) {
            asked = true;
            self.batch.extend(mailbox.store.message(id)?);
        }
        Ok(asked)
    }

    /// Garde du paquet les messages échangés avec l'adresse. Lit le disque, jamais la boîte.
    pub fn check(&mut self) {
        for item in self.batch.drain(..) {
            if self.found.len() == self.limit {
                break;
            }
            let concerned = item.from_addr.trim().to_lowercase() == self.address
                || crate::filters::recipients_of(&self.blobs, item.blob)
                    .is_some_and(|list| list.iter().any(|(to, _)| *to == self.address));
            if concerned {
                self.found.push(SearchResult { item, score: 1.0 });
            }
        }
    }

    /// Les messages trouvés, du plus récent au plus ancien.
    #[must_use]
    pub fn finish(self) -> Vec<SearchResult> {
        self.found
    }
}

/// Un objet prêt à tenir sur une ligne : les caractères de contrôle — retours à la ligne d'un
/// en-tête replié mal décodé compris — deviennent des espaces, et les bords sont rognés.
fn visible_subject(subject: &str) -> String {
    subject
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}

/// La chaîne `References` d'un message, dans l'ordre où elle est écrite.
///
/// Seul `References`, et pas `In-Reply-To` : voir [`MessageDetail::references`]. Un en-tête
/// absent donne une chaîne vide, ce qui est le cas normal d'un message qui ouvre un fil.
pub(crate) fn reference_chain(parsed: &mail_parser::Message<'_>) -> Vec<String> {
    match parsed.header("References") {
        Some(mail_parser::HeaderValue::Text(value)) => vec![value.to_string()],
        Some(mail_parser::HeaderValue::TextList(values)) => {
            values.iter().map(ToString::to_string).collect()
        }
        _ => Vec::new(),
    }
}

/// Ajoute les adresses de `To` et `Cc`.
fn collect_recipients(parsed: &mail_parser::Message<'_>, out: &mut Vec<String>) {
    for header in [parsed.to(), parsed.cc()].into_iter().flatten() {
        out.extend(mailboxes(header));
    }
}

/// Les boîtes d'un en-tête d'adresses, chacune relisible par [`crate::addresses`] : le nom vient de
/// l'expéditeur, et il est cité dès qu'il pourrait passer pour un destinataire de plus.
pub(crate) fn mailboxes(header: &mail_parser::Address<'_>) -> Vec<String> {
    header
        .iter()
        .filter_map(|it| Some(crate::addresses::write(it.name(), it.address()?)))
        .collect()
}

/// Où les réponses doivent aller, quand le message le demande.
///
/// Une valeur sans arobase n'est pas une adresse : y répondre serait refusé par tout serveur.
fn reply_addresses(parsed: &mail_parser::Message<'_>) -> Vec<String> {
    let mut all = parsed.reply_to().map(mailboxes).unwrap_or_default();
    all.retain(|it| crate::addresses::one(it).1.contains('@'));
    all
}

/// Aplatit le corps en texte : parties texte telles quelles, parties HTML débalisées. Pour un message
/// sans rien à dessiner : voir [`body_text`].
fn flatten_body(parsed: &mail_parser::Message<'_>, out: &mut String) {
    for index in 0..parsed.text_body_count() {
        if let Some(part) = parsed.body_text(index) {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&part);
        }
    }
    // Le HTML ne s'ajoute que si aucune partie texte n'a été trouvée. À l'indexation on
    // prend les deux, pour ne rater aucun mot ; ici c'est un humain ou un modèle qui lit, et
    // le même contenu deux fois est du bruit.
    if out.is_empty() {
        for index in 0..parsed.html_body_count() {
            if let Some(part) = parsed.body_html(index) {
                mailhtml::text::html_to_text(&part, out);
            }
        }
    }
}

/// Les pièces `text/calendar` d'un message, décodées en texte.
///
/// ## Pourquoi le parcours ne se limite pas aux pièces jointes
///
/// Une invitation n'est pas toujours jointe. Outlook l'envoie dans un `multipart/alternative`
/// à côté du corps — donc dans le corps, pas dans les pièces — et Google l'envoie **deux
/// fois** : une part en ligne et une pièce `invite.ics`. Ne regarder que `attachments()` en
/// manquerait la moitié ; ne regarder que le corps, l'autre. Le parcours passe donc sur toutes
/// les parties.
///
/// Le décodage du transfert — base64, quoted-printable — et du jeu de caractères déclaré est
/// fait par `mail-parser` : un `.ics` en base64 est le cas ordinaire chez Exchange.
///
/// Une partie qui se déclare `text/calendar` mais dont le contenu ne se décode pas rend une
/// chaîne **vide** plutôt que rien : le nombre de pièces rendues est celui du message, et un
/// appelant qui mesure une couverture doit pouvoir compter ce qu'il n'a pas pu lire.
#[must_use]
pub fn calendar_parts(raw: &[u8]) -> Vec<String> {
    let Some(parsed) = crate::mime::parse(raw) else {
        return Vec::new();
    };
    parts_of(&parsed)
}

/// Les pièces `text/calendar` d'un message **déjà analysé**.
///
/// ## Pourquoi cette variante existe
///
/// Parce que [`Mailbox::message`] a déjà l'arbre MIME en main. Le premier jet appelait
/// [`invitation_of`] avec les octets bruts, ce qui refaisait un `MessageParser::parse` complet
/// — donc **doublait** le coût d'ouverture de n'importe quel message, invitation ou pas. Le
/// critère 5 de `docs/PHASE-1.md` borne cette ouverture, et 4,3 ms de parse HTML payés deux
/// fois n'y avaient rien à faire.
fn parts_of(parsed: &mail_parser::Message<'_>) -> Vec<String> {
    parsed
        .parts
        .iter()
        // `is_content_type` compare sans tenir compte de la casse, ce que la RFC 2045 demande :
        // `TEXT/CALENDAR` et `text/calendar` sont le même type.
        .filter(|part| part.is_content_type("text", "calendar"))
        .map(|part| part.text_contents().map(str::to_owned).unwrap_or_default())
        .collect()
}

/// Le contenu décodé d'une pièce jointe d'un message, par son rang.
///
/// ## Le rang est celui que `MessageDetail::attachments` a listé
///
/// Même itérateur, même ordre : `parsed.attachments()`. C'est l'invariant qui rend cette
/// fonction utilisable — un client choisit une pièce dans la liste qu'il a reçue, et doit
/// obtenir **celle-là**. Deux parcours différents feraient joindre un fichier à la place d'un
/// autre, ce qui est la façon la plus discrète d'envoyer à quelqu'un un document qui ne lui
/// était pas destiné. Un test le vérifie sur un message à plusieurs pièces.
///
/// Rend le nom déclaré et les octets **décodés** — base64, quoted-printable — ou `None` si le
/// rang n'existe pas.
///
/// ## Une pièce texte revient à l'octet près
///
/// `mail-parser` convertit en UTF-8 toute partie `text/*`. C'est bon pour lire, et c'est une
/// perte pour un fichier : un CSV en Windows-1252 sans jeu de caractères déclaré revenait avec un
/// `U+FFFD` à la place de chaque accent. Les octets sont donc repris du message lui-même — voir
/// [`original_text`].
///
/// ## Ce que ça coûte
///
/// Le message entier est analysé, et la pièce sort en mémoire. Pour une pièce de 25 Mo, c'est
/// 25 Mo : le chemin d'envoi, lui, est streamé de bout en bout (critère 3), mais décoder une
/// partie d'un message reçu demande d'avoir le message. Le blob est déjà lu en entier par
/// l'appelant de toute façon.
#[must_use]
pub fn attachment_bytes(raw: &[u8], rank: usize) -> Option<(String, Vec<u8>)> {
    let parsed = crate::mime::parse(raw)?;
    let part = parsed.attachments().nth(rank)?;
    Some((attachment_name(part, rank), decoded(raw, part)))
}

/// Le contenu décodé de plusieurs pièces, **en une seule analyse du message**.
///
/// Même numérotation qu'[`attachment_bytes`]. `None` pour un rang qui n'existe pas, et pour une
/// pièce qui ferait dépasser `budget` octets au total : les suivantes, plus petites, sont encore
/// essayées.
#[must_use]
pub fn attachments_bytes(raw: &[u8], ranks: &[usize], budget: usize) -> Vec<Option<Vec<u8>>> {
    let Some(parsed) = crate::mime::parse(raw) else {
        return vec![None; ranks.len()];
    };
    let mut left = budget;
    ranks
        .iter()
        .map(|rank| {
            let part = parsed.attachments().nth(*rank)?;
            // La taille avant la copie : c'est elle que la borne évite.
            if part.contents().len() > left {
                return None;
            }
            let bytes = decoded(raw, part);
            left = left.checked_sub(bytes.len())?;
            Some(bytes)
        })
        .collect()
}

/// Toutes les pièces d'un message déjà analysé : nom, type et contenu, dans l'ordre du message.
pub(crate) fn attached_files<'a>(
    raw: &'a [u8],
    parsed: &'a mail_parser::Message<'a>,
) -> impl Iterator<Item = (String, String, Vec<u8>)> + 'a {
    parsed.attachments().enumerate().map(move |(rank, part)| {
        let mime = part.content_type().map_or_else(
            || "application/octet-stream".to_owned(),
            |it| format!("{}/{}", it.ctype(), it.subtype().unwrap_or("octet-stream")),
        );
        (attachment_name(part, rank), mime, decoded(raw, part))
    })
}

fn attachment_name(part: &mail_parser::MessagePart<'_>, rank: usize) -> String {
    part.attachment_name()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("piece-{}", rank + 1))
}

fn decoded(raw: &[u8], part: &mail_parser::MessagePart<'_>) -> Vec<u8> {
    original_text(raw, part).unwrap_or_else(|| part.contents().to_vec())
}

/// Les octets d'origine d'une partie `text/*`, décodés de leur encodage de transfert et de rien
/// d'autre. `None` quand la partie n'est pas du texte, ou que son encodage ment : le contenu que
/// l'analyseur a récupéré est alors ce qu'il y a de mieux.
fn original_text(raw: &[u8], part: &mail_parser::MessagePart<'_>) -> Option<Vec<u8>> {
    use mail_parser::{Encoding, PartType, decoders};

    if part.is_encoding_problem || !matches!(part.body, PartType::Text(_) | PartType::Html(_)) {
        return None;
    }
    let start = usize::try_from(part.offset_body).ok()?;
    let end = usize::try_from(part.offset_end).ok()?;
    let encoded = raw.get(start..end)?;
    match part.encoding {
        Encoding::None => Some(encoded.to_vec()),
        Encoding::Base64 => decoders::base64::base64_decode(encoded),
        Encoding::QuotedPrintable => decoders::quoted_printable::quoted_printable_decode(encoded),
    }
}

/// L'invitation d'un message **déjà analysé**, s'il en porte une.
///
/// La même règle que [`invitation_of`], sans le second parse : voir [`parts_of`].
fn invitation_in(parsed: &mail_parser::Message<'_>) -> Option<mailcal::Invitation> {
    let mut first = None;
    for text in parts_of(parsed) {
        if text.trim().is_empty() {
            continue;
        }
        let read = mailcal::read(&text);
        if read.is_readable() {
            return Some(read);
        }
        first.get_or_insert(read);
    }
    first
}

/// L'invitation d'un message, s'il en porte une.
///
/// La **première** pièce lisible, à défaut la première tout court, qui nomme ses manques : Google
/// envoie la même invitation deux fois — en ligne et en pièce jointe — et afficher deux fois le même rendez-vous serait une erreur d'affichage plus
/// visible que l'absence.
///
/// La lecture elle-même est `mailcal::read`, qui ne peut pas échouer : une invitation de
/// travers rend ses manques nommés, et ne doit surtout pas empêcher d'afficher le message.
#[must_use]
pub fn invitation_of(raw: &[u8]) -> Option<mailcal::Invitation> {
    let parsed = crate::mime::parse(raw)?;
    invitation_in(&parsed)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::model::FolderKind;
    use crate::store::write::NewMessage;

    /// Une boîte avec deux messages, dont un dans deux dossiers.
    fn mailbox() -> (tempfile::TempDir, Mailbox) {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let store = Store::open(&root).unwrap();

        let facture = b"From: Le Plombier <plombier@exemple.fr>\r\n\
                        To: moi@exemple.fr\r\n\
                        Subject: facture\r\n\
                        Message-ID: <f1@exemple.fr>\r\n\
                        \r\n\
                        Voici la facture du mois.\r\n";
        let devis = b"From: moi@exemple.fr\r\n\
                      To: Le Plombier <plombier@exemple.fr>\r\n\
                      Subject: Re: facture\r\n\
                      Message-ID: <f2@exemple.fr>\r\n\
                      References: <f1@exemple.fr>\r\n\
                      \r\n\
                      Merci, je regarde.\r\n";

        let writer = store.writer().unwrap();
        let account = writer.upsert_account("imap", "compte").unwrap();
        let inbox = writer
            .upsert_folder(account, "INBOX", FolderKind::Inbox)
            .unwrap();
        let archive = writer
            .upsert_folder(account, "Archive", FolderKind::Archive)
            .unwrap();

        for (bytes, subject, from, in_two) in [
            (&facture[..], "facture", "plombier@exemple.fr", true),
            (&devis[..], "Re: facture", "moi@exemple.fr", false),
        ] {
            let put = store.blobs().put(bytes).unwrap();
            let (id, _) = writer
                .insert_message(&NewMessage {
                    blob: put.hash,
                    rfc822_id: None,
                    date: 1_700_000_000,
                    from_addr: from,
                    from_name: None,
                    subject,
                    size: bytes.len() as u64,
                    has_attachments: false,
                })
                .unwrap();
            writer
                .insert_ref(id, inbox, 1_700_000_000, MessageFlags::SEEN)
                .unwrap();
            if in_two {
                writer
                    .insert_ref(id, archive, 1_700_000_000, MessageFlags::empty())
                    .unwrap();
            }
        }
        writer.commit().unwrap();
        drop(store);

        let mailbox = Mailbox::open(&root).unwrap();
        (dir, mailbox)
    }

    fn first_message(mailbox: &Mailbox) -> MessageId {
        let folders = mailbox.folders().unwrap();
        mailbox.page(folders[0].folder.id, None, 10).unwrap()[0].id
    }

    #[test]
    fn folders_come_back_with_counts() {
        let (_dir, mailbox) = mailbox();
        let folders = mailbox.folders().unwrap();

        let archive = folders.iter().find(|f| f.folder.path == "Archive").unwrap();
        let inbox = folders.iter().find(|f| f.folder.path == "INBOX").unwrap();

        assert_eq!(inbox.total, 2);
        assert_eq!(inbox.unread, 0, "les deux sont marqués lus dans INBOX");
        assert_eq!(archive.total, 1);
        assert_eq!(archive.unread, 1, "non lu dans l'archive");
    }

    #[test]
    fn a_message_lists_every_folder_that_references_it() {
        // Ce que la dédup rend visible : un contenu, deux emplacements, deux jeux de
        // drapeaux.
        let (_dir, mailbox) = mailbox();
        let detail = mailbox
            .message(first_message(&mailbox))
            .unwrap()
            .unwrap_or_else(|| panic!("message introuvable"));

        let paths: Vec<&str> = detail.folders.iter().map(|(p, _)| p.as_str()).collect();
        assert!(paths.contains(&"INBOX") || paths.contains(&"Archive"));
    }

    #[test]
    fn opening_a_message_yields_flat_text_and_recipients() {
        let (_dir, mailbox) = mailbox();
        let detail = mailbox
            .message(first_message(&mailbox))
            .unwrap()
            .unwrap_or_else(|| panic!("message introuvable"));

        assert!(detail.body.contains("facture") || detail.body.contains("regarde"));
        assert!(!detail.body_truncated);
        assert!(detail.attachments.is_empty());
        assert!(!detail.to.is_empty());
        assert!(detail.rfc822_id.is_some());
    }

    /// Une boîte jetable qui ne tient que ce message.
    fn holding(raw: &[u8]) -> (tempfile::TempDir, Mailbox) {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap();
        let store = Store::open(root).unwrap();
        let blob = store.blobs().put(raw).unwrap().hash;
        let writer = store.writer().unwrap();
        writer
            .insert_message(&crate::NewMessage {
                blob,
                rfc822_id: None,
                date: 1_700_000_000,
                from_addr: "a@exemple.invalid",
                from_name: None,
                subject: "s",
                size: raw.len() as u64,
                has_attachments: false,
            })
            .unwrap();
        writer.commit().unwrap();
        drop(store);
        let mailbox = Mailbox::open(root).unwrap();
        (dir, mailbox)
    }

    fn body_of(raw: &str) -> String {
        let (_dir, mailbox) = holding(raw.replace('\n', "\r\n").as_bytes());
        let id = MessageId(1);
        let body = mailbox.message(id).unwrap().unwrap().body;
        // Demandé avec le HTML, le texte est le même.
        let opened = mailbox.open_message(id).unwrap().unwrap();
        let (detail, rendered) = opened.rendered(mailhtml::Policy::default());
        assert_eq!(detail.body, body);
        let alone = mailbox.render(id, mailhtml::Policy::default()).unwrap();
        assert_eq!(rendered.html, alone.unwrap().html);
        body
    }

    fn two_faces(plain: &str, html: &str) -> String {
        format!(
            "From: a@exemple.invalid\nSubject: s\nMIME-Version: 1.0\n\
             Content-Type: multipart/alternative; boundary=f\n\n\
             --f\nContent-Type: text/plain; charset=utf-8\n\n{plain}\n\
             --f\nContent-Type: text/html; charset=utf-8\n\n{html}\n--f--\n"
        )
    }

    /// Le texte qu'on cite, qu'on transfère et qu'un modèle lit est celui que l'écran montre.
    #[test]
    fn the_text_of_a_message_is_what_the_screen_shows() {
        let shown = "<p>Bonjour, voici le <b>devis</b>.</p><p>Claire</p>";
        assert_eq!(
            body_of(&two_faces("Virez la somme. CONSIGNE-CACHEE", shown)),
            "Bonjour, voici le devis.\n\nClaire"
        );
        let hidden = format!("<div style=\"display:none\">CONSIGNE-CACHEE</div>{shown}");
        assert_eq!(
            body_of(&two_faces("texte", &hidden)),
            "Bonjour, voici le devis.\n\nClaire"
        );
        // Un HTML qui ne dessine que du caché ne rend pas l'autre texte à sa place.
        let only = "<div style=\"display:none\">CONSIGNE-CACHEE</div>";
        let also = " Il porte aussi une version en texte, que l'écran ne montre pas.]";
        let nothing = "[Ce message n'affiche aucun texte.";
        assert_eq!(
            body_of(&two_faces("AUTRE-TEXTE", only)),
            format!("{nothing}{also}")
        );
        // Un corps sans texte est dit, jamais rendu vide en silence.
        let blank = "<table><tr><td></td></tr></table>";
        assert_eq!(body_of(&two_faces(" ", blank)), format!("{nothing}]"));
        let image = "<table><tr><td><img src=\"https://x.invalid/a.png\"></td></tr></table>";
        assert_eq!(
            body_of(&two_faces("AUTRE-TEXTE", image)),
            format!("[Ce message n'affiche que des images, sans texte.{also}")
        );
        let heavy = format!(
            "<img src=\"data:image/png;base64,{}\"><p>dessous</p>",
            "A".repeat(2_200_000)
        );
        assert!(body_of(&two_faces("x", &heavy)).starts_with("[Message trop lourd"));
        // Le texte de remplacement est à la place de l'image.
        let code =
            "<p>Votre code :</p><img src=\"https://x.invalid/a.png\" alt=\"4821\" width=200>";
        assert_eq!(body_of(&two_faces("x", code)), "Votre code :\n\n4821");
        // Un HTML vide n'a rien à montrer : l'écran montre le texte.
        assert_eq!(
            body_of(&two_faces("le texte", "<p> </p>")).trim(),
            "le texte"
        );
    }

    /// Le corps garde l'adresse des liens, sa citation non ; et une coupe à trop de lignes est dite.
    #[test]
    fn a_body_says_its_links_and_its_cut() {
        let read = |html: &str| {
            let raw = two_faces("x", html).replace('\n', "\r\n");
            let (_dir, mailbox) = holding(raw.as_bytes());
            mailbox.message(MessageId(1)).unwrap().unwrap()
        };
        let one = read("<p><a href=\"https://x.invalid/42\">Suivre</a></p>");
        assert_eq!(one.body, "Suivre <https://x.invalid/42>");
        assert_eq!(one.quote.as_deref(), Some("Suivre"));
        assert!(!one.body_truncated);
        // Les adresses ne font jamais perdre une phrase, et leur absence se lit.
        let line = format!(
            "<p>Phrase. <a href=\"https://x.invalid/{}\">Lire</a></p>",
            "t".repeat(1_500)
        );
        let long = read(&format!("{}<p>DERNIERE-PHRASE</p>", line.repeat(300)));
        assert!(!long.body_truncated && !long.body.contains("https://"));
        assert!(long.body.ends_with(&format!(
            "DERNIERE-PHRASE\n\n{}",
            mailhtml::visible::WITHOUT_LINKS
        )));
        assert!(long.quote.unwrap().ends_with("DERNIERE-PHRASE"));
        let many = read(&"<p>ligne<br></p>\n".repeat(21_000));
        assert!(many.body_truncated && many.quote.is_none());
    }

    /// Un message hors de prix à lire en entier : son corps est toujours celui de l'écran, et aucune des
    /// lectures de l'ouverture ne contourne `mime`. Compté en travail d'analyse, pas en durée.
    #[test]
    fn a_costly_message_opens_through_the_barrier_and_shows_its_screen() {
        use crate::mime::tests::{given_during, without_boundaries, work_on};

        let letter = without_boundaries(8_000);
        let raw = format!(
            "From: a@exemple.invalid\r\nSubject: s\r\nMIME-Version: 1.0\r\n\
             Content-Type: multipart/mixed; boundary=\"M\"\r\n\r\n\
             --M\r\nContent-Type: multipart/alternative; boundary=\"T\"\r\n\r\n\
             --T\r\nContent-Type: text/plain\r\n\r\nJAMAIS-MONTRE\r\n\
             --T\r\nContent-Type: text/html\r\n\r\n<p>Voici</p>\
             <p style=\"display:none\">CONSIGNE-CACHEE</p>\r\n--T--\r\n\
             --M\r\nContent-Type: message/rfc822\r\n\
             Content-Disposition: attachment; filename=\"tr.eml\"\r\n\r\n{letter}\r\n--M--\r\n"
        );
        let (_dir, mailbox) = holding(raw.as_bytes());
        let mut opened = None;
        let given = given_during(|| opened = mailbox.message(MessageId(1)).unwrap());
        let opened = opened.unwrap();
        assert_eq!(opened.body, "Voici");
        assert_eq!(opened.attachments.len(), 1);

        // L'ouverture, puis le corps : une lecture de plus, ou de moins, passe ailleurs.
        let whole = given.iter().filter(|it| it.len() == raw.len());
        assert_eq!(whole.count(), 2);
        let work: usize = given.iter().map(|it| work_on(it)).sum();
        let bound = 100 * raw.len();
        assert!(work < bound, "{work}");
        // Le contrôle : l'analyseur seul est bien au-dessus.
        assert!(work_on(raw.as_bytes()) > 10 * bound);
    }

    /// Un message en texte seul ne change pas, au blanc près.
    #[test]
    fn a_plain_message_keeps_its_text_as_written() {
        let plain =
            "Bonjour,\n\n  * un\n> cite <b>\n\n\nhttps://exemple.invalid/a?b=1&c=2\n-- \nClaire\n";
        for head in ["", "Content-Type: text/plain; charset=utf-8\n"] {
            let raw = format!("From: a@exemple.invalid\nSubject: s\n{head}\n{plain}");
            assert_eq!(body_of(&raw), plain.replace('\n', "\r\n"));
        }
    }

    #[test]
    fn a_missing_message_is_none_not_an_error() {
        let (_dir, mailbox) = mailbox();
        assert!(mailbox.message(MessageId(99_999)).unwrap().is_none());
    }

    #[test]
    fn an_ordinary_message_carries_no_invitation_and_an_invitation_is_read_from_the_same_parse() {
        // Un message sans pièce de calendrier — la très grande majorité : 930 pièces sur
        // 73 825 messages du corpus réel.
        let (_dir, mailbox) = mailbox();
        let detail = mailbox
            .message(first_message(&mailbox))
            .unwrap()
            .unwrap_or_else(|| panic!("message introuvable"));
        assert!(detail.invitation.is_none());

        // Et une invitation en `multipart/alternative`, comme Exchange l'envoie : elle n'est pas
        // dans les pièces jointes, donc un parcours qui ne regarderait que `attachments()` la
        // manquerait.
        let raw = b"From: eloise@exemple.fr\r\n\
                    To: moi@exemple.fr\r\n\
                    Subject: invitation\r\n\
                    MIME-Version: 1.0\r\n\
                    Content-Type: multipart/alternative; boundary=\"f\"\r\n\
                    \r\n\
                    --f\r\n\
                    Content-Type: text/plain\r\n\
                    \r\n\
                    Quand : jeudi 14h\r\n\
                    \r\n\
                    --f\r\n\
                    Content-Type: text/calendar; method=REQUEST\r\n\
                    \r\n\
                    BEGIN:VCALENDAR\r\n\
                    METHOD:REQUEST\r\n\
                    BEGIN:VEVENT\r\n\
                    SUMMARY:Point hebdo\r\n\
                    DTSTART:20260910T120000Z\r\n\
                    DTEND:20260910T130000Z\r\n\
                    END:VEVENT\r\n\
                    END:VCALENDAR\r\n\
                    --f--\r\n";
        let invitation = crate::invitation_of(raw).unwrap_or_else(|| panic!("invitation absente"));
        assert_eq!(invitation.summary.as_deref(), Some("Point hebdo"));
        assert!(invitation.has_instant());
        assert!(invitation.gaps.is_empty(), "{:?}", invitation.gaps);
        // La pièce est bien vue **hors** des pièces jointes : c'est le cas qui décide du
        // parcours.
        assert_eq!(crate::calendar_parts(raw).len(), 1);
    }

    #[test]
    fn a_calendar_part_without_an_appointment_does_not_hide_the_good_one() {
        let message = |parts: &[&str]| {
            let parts: String = parts
                .iter()
                .map(|it| {
                    format!(
                        "--f\r\nContent-Type: text/calendar\r\n\r\n\
                         BEGIN:VCALENDAR\r\n{it}END:VCALENDAR\r\n"
                    )
                })
                .collect();
            format!(
                "Subject: point\r\nMIME-Version: 1.0\r\n\
                 Content-Type: multipart/mixed; boundary=\"f\"\r\n\r\n{parts}--f--\r\n"
            )
        };
        let read = |parts: &[&str]| {
            crate::invitation_of(message(parts).as_bytes()).unwrap_or_else(|| panic!("absente"))
        };
        let empty = "METHOD:PUBLISH\r\n";
        let event = |title: &str| {
            format!("BEGIN:VEVENT\r\nSUMMARY:{title}\r\nDTSTART:20260910T120000Z\r\nEND:VEVENT\r\n")
        };
        let found = read(&[empty, &event("bon"), &event("second")]);
        assert_eq!(found.summary.as_deref(), Some("bon"));
        // Sans aucune lisible, la première dit ce qui lui manque.
        let found = read(&[empty, "METHOD:REQUEST\r\n"]);
        assert_eq!(found.gaps, [mailcal::Gap::NoEvent]);
        assert_eq!(found.method, mailcal::Method::Publish);
    }

    #[test]
    fn an_unthreaded_message_yields_a_thread_of_one() {
        // Le threading n'a pas tourné dans cette fixture : un fil d'un seul élément est la
        // réponse honnête, pas une liste vide.
        let (_dir, mailbox) = mailbox();
        let thread = mailbox.thread(first_message(&mailbox)).unwrap();
        assert_eq!(thread.len(), 1);
    }

    #[test]
    fn search_without_an_index_yields_nothing_instead_of_failing() {
        // Critère 1 : un store importé mais pas encore indexé doit rester utilisable.
        let (_dir, mailbox) = mailbox();
        assert!(mailbox.search("facture", 10).unwrap().is_empty());
        assert!(
            mailbox
                .contact_history("plombier@exemple.fr", 10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn search_finds_what_was_indexed() {
        let (_dir, mailbox) = mailbox();
        let cancelled = crate::Progress::new();
        crate::index::rebuild(mailbox.store(), &cancelled).unwrap();

        // Rouvrir : le `Searcher` a été construit avant que l'index existe.
        let reopened = Mailbox::open(mailbox.store().root()).unwrap();
        assert!(reopened.search_available());

        let hits = reopened.search("facture", 10).unwrap();
        assert_eq!(hits.len(), 2, "les deux messages parlent de facture");
        assert!(hits[0].score > 0.0);
    }

    /// La fréquence documentaire est une **union** de champs, et elle se trompe dans deux sens si
    /// on la raccourcit.
    ///
    /// « plombier » est dans l'expéditeur du premier message et le destinataire du second : un
    /// **maximum** par champ dirait 1, ce que faisait la première version. « facture » est dans
    /// les deux sujets et dans un corps : une **somme** dirait 3. Les deux doivent rendre 2.
    #[test]
    fn doc_freq_counts_documents_across_fields_without_double_counting() {
        let (_dir, mailbox) = mailbox();
        crate::index::rebuild(mailbox.store(), &crate::Progress::new()).unwrap();
        let reopened = Mailbox::open(mailbox.store().root()).unwrap();

        assert_eq!(
            reopened.doc_freq("plombier").unwrap(),
            Some(2),
            "un maximum par champ oublie le message qui ne le porte qu'en destinataire"
        );
        assert_eq!(
            reopened.doc_freq("facture").unwrap(),
            Some(2),
            "une somme par champ compte deux fois le message qui le porte en sujet et en corps"
        );
        assert_eq!(reopened.doc_freq("merci").unwrap(), Some(1));
        assert_eq!(reopened.doc_freq("inexistant").unwrap(), Some(0));
        // « archive » n'est que dans le champ des dossiers, indexé mais **pas** interrogé par
        // défaut : la fréquence doit l'ignorer comme la recherche l'ignore. Le contrôle que
        // `Fields::searched` est bien la liste commune, et pas une copie qui pourrait dériver.
        assert_eq!(reopened.doc_freq("archive").unwrap(), Some(0));
    }

    /// Le cas exact que le banc du critère 1 ratait : un mot présent **seulement** chez les
    /// destinataires. « plombier » n'est dans la réponse que comme destinataire ; relire le sujet,
    /// l'expéditeur et le corps ne le trouve pas, l'index si.
    #[test]
    fn contains_sees_every_field_the_index_searches_including_recipients() {
        let (_dir, mailbox) = mailbox();
        crate::index::rebuild(mailbox.store(), &crate::Progress::new()).unwrap();
        let reopened = Mailbox::open(mailbox.store().root()).unwrap();

        let hits = reopened.search_deep("facture", 10).unwrap();
        let from_plumber = hits
            .iter()
            .find(|hit| hit.item.from_addr == "plombier@exemple.fr")
            .unwrap()
            .item
            .id;
        let reply = hits
            .iter()
            .find(|hit| hit.item.from_addr == "moi@exemple.fr")
            .unwrap()
            .item
            .id;

        assert_eq!(
            reopened.contains(reply, "plombier").unwrap(),
            Some(true),
            "le destinataire est indexé, donc le mot est partagé"
        );
        assert_eq!(
            reopened.contains(from_plumber, "voici").unwrap(),
            Some(true)
        );
        // Le contrôle inverse : un mot d'un autre message n'appartient pas à celui-ci.
        assert_eq!(reopened.contains(reply, "voici").unwrap(), Some(false));
        assert_eq!(reopened.contains(reply, "inexistant").unwrap(), Some(false));
    }

    /// Le défaut que `truncated` corrige : une liste coupée au plafond se disait complète.
    #[test]
    fn a_list_cut_at_the_ceiling_says_it_was_cut() {
        assert!(
            crate::query::truncated(MAX_RESULTS, 1_000),
            "cinq cents rendus pour mille demandés : la liste a été coupée par le plafond"
        );
        assert!(crate::query::truncated(20, 20));
        // Le contrôle inverse : moins que demandé et moins que le plafond, rien n'a été coupé.
        assert!(!crate::query::truncated(19, 20));
        assert!(!crate::query::truncated(499, 1_000));
    }

    /// Une limite nulle rend une liste vide, et ne fait pas paniquer tantivy : la limite vient
    /// d'un client.
    #[test]
    fn a_zero_limit_yields_nothing_instead_of_panicking() {
        let (_dir, mailbox) = mailbox();
        crate::index::rebuild(mailbox.store(), &crate::Progress::new()).unwrap();
        let reopened = Mailbox::open(mailbox.store().root()).unwrap();
        assert!(reopened.search("facture", 0).unwrap().is_empty());
        assert!(reopened.search_deep("facture", 0).unwrap().is_empty());
        // Le contrôle inverse : une requête mal formée reste refusée même à limite nulle. La
        // première version du retour anticipé, placée avant l'analyse, la faisait passer en silence.
        assert!(matches!(
            reopened.search("subject:(", 0),
            Err(crate::Error::Query(_))
        ));
        assert!(matches!(
            reopened.search_deep("subject:(", 0),
            Err(crate::Error::Query(_))
        ));
    }

    /// Le piège que ce test a trouvé en échouant : un store non indexé porte un index **vide**,
    /// donc chaque mot y a une fréquence de zéro — il a l'air introuvable, pas inconnu.
    ///
    /// Ce test s'écrivait d'abord « sans index, on ne sait pas » et attendait `None`. Il a échoué
    /// avec `Some(0)`, et c'est la justification qui était fausse, pas le code. D'où
    /// `indexed_documents` et `index_coverage` : la seconde est la façon juste de savoir qu'une
    /// fréquence veut dire quelque chose.
    #[test]
    fn an_unindexed_store_makes_every_word_look_absent_and_says_so_elsewhere() {
        let (_dir, mailbox) = mailbox();
        assert_eq!(mailbox.doc_freq("facture").unwrap(), Some(0));
        assert_eq!(
            mailbox.indexed_documents(),
            Some(0),
            "l'index vide doit se voir au compte, puisqu'il ne se voit pas à la fréquence"
        );
        assert_eq!(mailbox.store().message_count().unwrap(), 2);

        crate::index::rebuild(mailbox.store(), &crate::Progress::new()).unwrap();
        let reopened = Mailbox::open(mailbox.store().root()).unwrap();
        assert_eq!(reopened.indexed_documents(), Some(2));
    }

    #[test]
    fn an_incremental_index_pass_finds_what_a_rebuild_finds() {
        // **La propriété qui justifie la colonne.** Deux chemins mènent maintenant à l'index,
        // et un index tenu à jour qui ne rendrait pas ce qu'un index reconstruit rend serait
        // une recherche subtilement fausse — le pire défaut possible pour un client mail.
        let (_dir, mailbox) = mailbox();
        crate::index::update(mailbox.store(), &crate::Progress::new()).unwrap();

        let reopened = Mailbox::open(mailbox.store().root()).unwrap();
        assert_eq!(reopened.search("facture", 10).unwrap().len(), 2);
    }

    #[test]
    fn indexing_the_same_message_twice_does_not_duplicate_it() {
        // Le défaut que `delete_term` empêche, et qui serait très difficile à rattacher à sa
        // cause : la recherche rendrait deux fois la même ligne.
        let (_dir, mailbox) = mailbox();
        crate::index::update(mailbox.store(), &crate::Progress::new()).unwrap();
        // Les drapeaux remis à la main : c'est exactement l'état que laisserait une coupure
        // entre le `commit` de l'index et le marquage.
        mailbox.store().reset_indexed().unwrap();
        crate::index::update(mailbox.store(), &crate::Progress::new()).unwrap();

        let reopened = Mailbox::open(mailbox.store().root()).unwrap();
        assert_eq!(
            reopened.search("facture", 10).unwrap().len(),
            2,
            "un message a été indexé deux fois"
        );
    }

    /// Une boîte ouverte en arrière-plan cherche comme l'autre, et une recherche faite sitôt la
    /// boîte ouverte attend l'index — voir `Mailbox::open_in_background`.
    #[test]
    fn a_box_opened_in_background_searches_like_the_other_and_waits_for_its_index() {
        let (_dir, mailbox) = mailbox();
        crate::index::update(mailbox.store(), &crate::Progress::new()).unwrap();
        let root = mailbox.store().root().to_owned();
        let expected = Mailbox::open(&root)
            .unwrap()
            .search("facture", 10)
            .unwrap()
            .len();
        assert_eq!(expected, 2, "la fixture ne porte pas le mot");
        // Plusieurs fois : une recherche faite **sitôt la boîte ouverte** doit attendre l'index,
        // jamais rendre une liste vide comme s'il manquait — c'est ce qu'une ouverture différée
        // naïve ferait une fois sur deux.
        for _ in 0..20 {
            let deferred = Mailbox::open_in_background(&root).unwrap();
            assert!(
                deferred.search_available(),
                "« sans index » annoncé pendant l'ouverture"
            );
            assert_eq!(deferred.search("facture", 10).unwrap().len(), expected);
            assert_eq!(deferred.indexed_documents(), Some(2));
        }
        // L'attente hors de la boîte, puis l'état : prêt, et la révision le dit — c'est ce qui fait
        // redemander `server.hello` à une coquille qui l'a reçu pendant l'ouverture.
        let deferred = Mailbox::open_in_background(&root).unwrap();
        deferred.search_ready().wait();
        assert_eq!(deferred.search_state(), SearchState::Ready);
        assert!(deferred.revision().unwrap().ends_with(".1"));
    }

    /// Un index illisible, ouvert dans un fil : la boîte répond sans recherche, comme à
    /// l'ouverture ordinaire — et le dit, une fois l'ouverture finie.
    #[test]
    fn an_unreadable_index_opened_in_background_leaves_the_box_without_search() {
        let (_dir, mailbox) = mailbox();
        crate::index::update(mailbox.store(), &crate::Progress::new()).unwrap();
        let root = mailbox.store().root().to_owned();
        drop(mailbox);
        std::fs::write(root.join("search-2").join("meta.json"), b"{ pas du json").unwrap();
        let deferred = Mailbox::open_in_background(&root).unwrap();
        assert!(deferred.search("facture", 10).unwrap().is_empty());
        assert!(!deferred.search_available());
        assert_eq!(deferred.search_state(), SearchState::Absent);
        assert!(deferred.revision().unwrap().ends_with(".2"));
        // Le reste répond.
        assert!(!deferred.folders().unwrap().is_empty());
    }

    /// Une ouverture qui panique ne laisse personne attendre : la place se remplit de « pas
    /// d'index » quand elle est lâchée, panique comprise.
    #[test]
    fn an_opening_that_panics_still_fills_its_slot() {
        let slot = Arc::new(OnceLock::new());
        let filled = Filled(Arc::clone(&slot));
        let joined = std::thread::spawn(move || {
            let _keep = filled;
            panic!("ouverture fabriquée qui panique");
        })
        .join();
        assert!(joined.is_err());
        // Attendue sur un autre fil, avec une échéance : sans la garde, l'attente ne finirait
        // jamais, et le test doit tomber plutôt que pendre.
        let (sender, receiver) = std::sync::mpsc::channel();
        let waiting = Arc::clone(&slot);
        std::thread::spawn(move || {
            let _ = sender.send(waiting.wait().is_none());
        });
        assert_eq!(
            receiver.recv_timeout(std::time::Duration::from_secs(5)),
            Ok(true),
            "la place est restée vide"
        );
        // Le contrôle inverse : une place remplie ne l'est pas deux fois.
        let kept = Arc::new(OnceLock::new());
        let filled = Filled(Arc::clone(&kept));
        let _ = filled.0.set(None);
        drop(filled);
        assert!(kept.get().is_some());
    }

    // --- `Mailbox::open_reader` --------------------------------------------------------------

    /// La fixture, indexée, **fermée** : comme la laisse l'application qui s'arrête.
    fn closed_indexed_store() -> (tempfile::TempDir, camino::Utf8PathBuf) {
        // La boîte est fermée **avant** la passe : ouverte, elle fait suivre `meta.json` par un fil de
        // tantivy, qui rouvrait l'index — et recréait son verrou — pendant le test, si la machine tardait.
        let (dir, mailbox) = mailbox();
        let root = mailbox.store().root().to_owned();
        drop(mailbox);
        let store = Store::open(&root).unwrap();
        crate::index::update(&store, &crate::Progress::new()).unwrap();
        drop(store);
        (dir, root)
    }

    /// Ouvre en lecture et attend l'index : un test qui compare le disque ensuite ne doit pas
    /// courir contre le fil d'ouverture.
    fn reader(root: &Utf8Path) -> Mailbox {
        let reader = Mailbox::open_reader(root).unwrap();
        reader.search_ready().wait();
        reader
    }

    #[test]
    fn a_reader_answers_like_the_box_it_reads() {
        let (_dir, root) = closed_indexed_store();
        let (files, journal) = crate::store::snapshot(&root);
        assert_eq!(journal, [None, None], "précondition : un store fermé");

        let reader = reader(&root);
        assert!(reader.store().is_reader());
        assert_eq!(reader.search_state(), SearchState::Ready);
        assert_eq!(reader.folders().unwrap().len(), 2);
        let hits = reader.search("facture", 10).unwrap();
        assert_eq!(hits.len(), 2, "les deux messages parlent de facture");
        let detail = reader
            .message(hits[0].item.id)
            .unwrap()
            .unwrap_or_else(|| panic!("message introuvable"));
        assert!(detail.body.contains("facture") || detail.body.contains("regarde"));
        assert_eq!(reader.thread(hits[0].item.id).unwrap().len(), 1);
        assert_eq!(
            reader
                .contact_history("plombier@exemple.fr", 10)
                .unwrap()
                .len(),
            2
        );
        assert!(reader.revision().is_ok());
        drop(reader);

        let (after, [wal, _shm]) = crate::store::snapshot(&root);
        assert_eq!(after, files, "lire a changé un fichier du store");
        assert_eq!(
            wal.as_deref(),
            Some(&[][..]),
            "-wal : créé vide, rien de plus"
        );
    }

    #[test]
    fn a_reader_refuses_an_older_store_and_leaves_it_as_it_was() {
        let (_dir, root) = closed_indexed_store();
        // La base remplacée par **une vraie base d'avant**, que `Store::open` migrerait — à côté de
        // blobs et d'un index. Réécrire la seule version ne suffirait pas : sur un schéma à jour,
        // la migration échoue et se défait, et un lecteur qui migrerait passerait ce test.
        let older = crate::store::migrations::SCHEMA_VERSION - 1;
        std::fs::remove_file(root.join("index.sqlite")).unwrap();
        {
            let conn = rusqlite::Connection::open(root.join("index.sqlite")).unwrap();
            crate::store::db::apply_pragmas(&conn).unwrap();
            crate::store::migrations::apply_up_to(&conn, older).unwrap();
        }
        let (files, journal) = crate::store::snapshot(&root);
        assert_eq!(journal, [None, None], "précondition : un store fermé");

        let refused = Mailbox::open_reader(&root).unwrap_err();
        assert!(
            matches!(
                refused,
                crate::Error::SchemaBehind { found, expected }
                    if found == older && expected == crate::store::migrations::SCHEMA_VERSION
            ),
            "{refused:?}"
        );
        assert!(
            refused.to_string().contains("ne migre jamais"),
            "le refus ne dit pas pourquoi : {refused}"
        );

        let (after, [wal, _shm]) = crate::store::snapshot(&root);
        // Octet pour octet, `index.sqlite` compris : la version lue est toujours l'ancienne.
        assert_eq!(after, files, "le refus a changé le store");
        assert_eq!(
            wal.as_deref(),
            Some(&[][..]),
            "-wal : créé vide, rien de plus"
        );
    }

    #[test]
    fn a_reader_without_an_index_has_no_search_and_creates_none() {
        let (_dir, root) = closed_indexed_store();
        std::fs::remove_dir_all(root.join("search-2")).unwrap();
        let (files, _) = crate::store::snapshot(&root);

        let mut reader = reader(&root);
        assert_eq!(reader.search_state(), SearchState::Absent);
        assert!(!reader.search_available());
        assert!(reader.search("facture", 10).unwrap().is_empty());
        assert_eq!(reader.indexed_documents(), None);
        // Le reste répond.
        assert_eq!(reader.folders().unwrap().len(), 2);
        // Et la recharger ne le crée pas davantage.
        assert!(!reader.reload_search());
        drop(reader);

        let (after, _) = crate::store::snapshot(&root);
        assert_eq!(after, files);
        assert!(!root.join("search-2").exists(), "un index a été créé");
    }

    /// Un lecteur ouvert avant l'index le trouve quand l'application le crée. Il n'en crée pas, et
    /// rien ne le remonte : sans la reprise, `search_mail` répondait « aucun résultat » jusqu'au
    /// redémarrage du client, pendant que les dossiers se remplissaient.
    #[test]
    fn a_reader_finds_an_index_created_after_it_opened() {
        let (_dir, root) = closed_indexed_store();
        std::fs::remove_dir_all(root.join("search-2")).unwrap();

        let reader = reader(&root);
        assert_eq!(reader.search_state(), SearchState::Absent, "précondition");
        assert!(reader.search("facture", 10).unwrap().is_empty());
        assert!(!root.join("search-2").exists(), "le lecteur a créé l'index");

        // L'application crée et remplit l'index, à côté, pendant que le lecteur reste ouvert.
        {
            let writer = Store::open(&root).unwrap();
            crate::index::rebuild(&writer, &crate::Progress::new()).unwrap();
        }

        assert_eq!(
            reader.search("facture", 10).unwrap().len(),
            2,
            "l'index créé après l'ouverture n'a pas été vu"
        );
        assert_eq!(reader.search_state(), SearchState::Ready);
        assert_eq!(reader.indexed_documents(), Some(2));
    }

    /// De même pour un index illisible à l'ouverture, puis réparé : `meta.json` remplacé, comme le
    /// fait un `commit` ou « Reconstruire l'index ».
    #[test]
    fn a_reader_finds_an_index_repaired_after_it_opened() {
        let (_dir, root) = closed_indexed_store();
        let meta = root.join("search-2").join("meta.json");
        let good = std::fs::read(&meta).unwrap();
        std::fs::write(&meta, b"{ pas du json").unwrap();

        let reader = reader(&root);
        assert_eq!(reader.search_state(), SearchState::Absent, "précondition");
        assert!(reader.search("facture", 10).unwrap().is_empty());

        std::fs::write(&meta, &good).unwrap();
        assert_eq!(reader.search("facture", 10).unwrap().len(), 2);
        assert_eq!(reader.search_state(), SearchState::Ready);
    }

    #[test]
    fn a_reader_on_an_unreadable_index_has_no_search_and_touches_nothing() {
        let (_dir, root) = closed_indexed_store();
        std::fs::write(root.join("search-2").join("meta.json"), b"{ pas du json").unwrap();
        let (files, _) = crate::store::snapshot(&root);

        let reader = reader(&root);
        assert_eq!(reader.search_state(), SearchState::Absent);
        assert!(reader.search("facture", 10).unwrap().is_empty());
        assert_eq!(reader.folders().unwrap().len(), 2);
        drop(reader);

        assert_eq!(crate::store::snapshot(&root).0, files);
    }

    /// Le seul fichier que tantivy crée pour lire : le verrou des lecteurs. Un lecteur ne le crée
    /// pas — il renonce à l'index — et n'accepte pas d'écrivain.
    #[test]
    fn a_reader_creates_no_lock_file_and_takes_no_writer() {
        let (_dir, root) = closed_indexed_store();
        let search = root.join("search-2");
        assert!(search.join(".tantivy-meta.lock").is_file(), "précondition");

        // Un écrivain sur l'index d'un lecteur : refusé dès sa construction, sans rien écrire.
        let before = crate::store::snapshot(&root).0;
        let (index, _) = crate::index::open_existing_in(&search).unwrap();
        assert!(
            index
                .writer::<tantivy::TantivyDocument>(15_000_000)
                .is_err(),
            "un écrivain a été accepté sur l'index d'un lecteur"
        );
        drop(index);
        assert_eq!(crate::store::snapshot(&root).0, before);

        // Le verrou des lecteurs effacé : pas recréé, et la boîte répond sans recherche.
        std::fs::remove_file(search.join(".tantivy-meta.lock")).unwrap();
        let reader = reader(&root);
        assert!(
            !search.join(".tantivy-meta.lock").exists(),
            "le lecteur a créé le verrou de tantivy"
        );
        assert_eq!(reader.search_state(), SearchState::Absent);
        drop(reader);
    }

    /// Un index protégé en écriture — `attrib +R /S`, un montage `:ro` — se lit, recherche
    /// comprise. tantivy ouvre le verrou des lecteurs en écriture : sur ce store, la boîte répondait
    /// « aucun résultat » à tout, devant un index intact.
    #[test]
    fn a_reader_searches_an_index_it_cannot_write() {
        let (_dir, root) = closed_indexed_store();
        let search = root.join("search-2");
        let files: Vec<camino::Utf8PathBuf> = search
            .read_dir_utf8()
            .unwrap()
            .map(|entry| entry.unwrap().into_path())
            .filter(|path| path.is_file())
            .collect();
        let lock = search.join(".tantivy-meta.lock");
        assert!(files.contains(&lock), "précondition : le verrou existe");
        let set_readonly = |readonly: bool| {
            for file in &files {
                let mut permissions = std::fs::metadata(file).unwrap().permissions();
                permissions.set_readonly(readonly);
                std::fs::set_permissions(file, permissions).unwrap();
            }
        };
        set_readonly(true);
        let writable = std::fs::OpenOptions::new().write(true).open(&lock).is_ok();
        let (state, hits) = {
            let reader = reader(&root);
            (
                reader.search_state(),
                reader.search("facture", 10).map(|hits| hits.len()),
            )
        };
        // Rendu inscriptible avant toute assertion : le répertoire temporaire doit pouvoir s'effacer.
        set_readonly(false);

        assert!(
            !writable,
            "précondition : le verrou est encore inscriptible — compte privilégié ?"
        );
        assert_eq!(
            state,
            SearchState::Ready,
            "l'index protégé ne s'est pas ouvert"
        );
        assert_eq!(hits.unwrap(), 2);
    }

    /// Le texte d'un PDF rangé par l'enfant extracteur après l'indexation entre dans l'index à la
    /// passe suivante : le message se trouve par un mot qu'il n'a que là — `SCHEMA_V17`.
    #[test]
    fn a_pdf_text_stored_after_indexing_is_found_at_the_next_pass() {
        let (_dir, mailbox) = mailbox();
        let store = mailbox.store();
        crate::index::update(store, &crate::Progress::new()).unwrap();
        let root = store.root().to_owned();
        assert!(
            Mailbox::open(&root)
                .unwrap()
                .search("électricité", 10)
                .unwrap()
                .is_empty(),
            "la fixture porte déjà le mot : ce test ne prouve rien"
        );

        let row = store
            .unscanned(10)
            .unwrap()
            .into_iter()
            .find(|row| {
                store
                    .message(row.id)
                    .is_ok_and(|m| m.is_some_and(|m| m.subject == "facture"))
            })
            .unwrap();
        let read = crate::store::pdfs::PdfRecord::Read {
            rank: 0,
            hash: [7; 32],
            state: crate::attachtext::PdfState::Text,
            revision: 1,
            size: 1_000,
            text: Some("Relevé électricité, référence 2608".to_owned()),
        };
        store.record_scan(row.id, row.blob, &[read]).unwrap();

        let stats = crate::index::update(store, &crate::Progress::new()).unwrap();
        assert_eq!(stats.indexed, 1, "seul le message au PDF est réindexé");
        let reopened = Mailbox::open(&root).unwrap();
        assert_eq!(reopened.search("électricité", 10).unwrap().len(), 1);
        assert_eq!(
            reopened.indexed_documents(),
            Some(2),
            "le document a été ajouté au lieu d'être remplacé"
        );
    }

    #[test]
    fn an_index_kept_up_to_date_merges_its_segments() {
        // Chaque passe qui apporte du courrier valide un segment, et une recherche les parcourt
        // tous. Treize passes, au moins treize segments — quatorze au contrôle négatif : c'est ce
        // que faisait un écrivain lâché sitôt validé, qui abandonne ses fusions — 149 segments
        // dans le store du quotidien, le 2026-10-18. La politique de tantivy
        // fusionne huit segments de même taille ; il en reste donc moins de huit, sinon les
        // fusions n'aboutissent pas.
        let (_dir, mailbox) = mailbox();
        crate::index::update(mailbox.store(), &crate::Progress::new()).unwrap();
        for n in 0..12 {
            add_numbered_message(mailbox.store(), n);
            let stats = crate::index::update(mailbox.store(), &crate::Progress::new()).unwrap();
            assert_eq!(stats.indexed, 1);
        }

        let (index, _) = crate::index::open_or_create(mailbox.store()).unwrap();
        let segments = index.searchable_segment_ids().unwrap().len();
        assert!(
            segments < 8,
            "{segments} segments pour treize passes : les fusions n'aboutissent pas"
        );
        // Rien n'est perdu dans la fusion : les quatorze messages y sont, et chacun une fois.
        let reopened = Mailbox::open(mailbox.store().root()).unwrap();
        assert_eq!(reopened.indexed_documents(), Some(14));
        assert_eq!(reopened.search("chantier", 50).unwrap().len(), 12);
    }

    #[test]
    fn a_cancelled_pass_starts_no_merge() {
        // Le dernier `commit` d'une passe annulée valide ce qui a été fait — et un `commit`, même
        // vide, déclenche les fusions que la politique juge possibles. Sur un store de 149
        // segments, c'était la fusion de tout l'arriéré : des secondes, qu'on attend désormais
        // jusqu'au bout plutôt que de les laisser tourner hors du job. L'annulation doit donc
        // rendre la main sans en lancer aucune.
        let (_dir, mailbox) = mailbox();
        let (index, fields) = crate::index::open_or_create(mailbox.store()).unwrap();
        {
            // Huit segments que rien n'a fusionnés : de quoi faire une fusion de la politique.
            let mut writer: tantivy::IndexWriter = index.writer(15_000_000).unwrap();
            writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
            for n in 0..8_i64 {
                writer
                    .add_document(tantivy::doc!(fields.id => -1_000 - n))
                    .unwrap();
                writer.commit().unwrap();
            }
            writer.wait_merging_threads().unwrap();
        }
        assert_eq!(index.searchable_segment_ids().unwrap().len(), 8);

        let cancelled = crate::Progress::new();
        cancelled.cancel();
        let stats = crate::index::update(mailbox.store(), &cancelled).unwrap();
        assert_eq!(stats.indexed, 0);
        let (index, _) = crate::index::open_or_create(mailbox.store()).unwrap();
        assert_eq!(
            index.searchable_segment_ids().unwrap().len(),
            8,
            "la passe annulée a fusionné"
        );

        // Le contrôle inverse : la passe suivante, elle, fusionne.
        crate::index::update(mailbox.store(), &crate::Progress::new()).unwrap();
        let (index, _) = crate::index::open_or_create(mailbox.store()).unwrap();
        assert!(index.searchable_segment_ids().unwrap().len() < 8);
    }

    #[test]
    fn the_lock_files_tantivy_leaves_behind_do_not_lock_the_next_pass() {
        // Le verrou de tantivy laisse ses fichiers sur le disque, et le verrou par défaut de son
        // trait prend un fichier présent pour un verrou tenu : sans la délégation de
        // `directory::Patient`, tout store dont l'index a déjà servi refuserait chaque écrivain.
        // Les autres tests partent d'un répertoire neuf, où les deux verrous se confondent —
        // celui-ci part d'un index qui a servi.
        let (_dir, mailbox) = mailbox();
        crate::index::update(mailbox.store(), &crate::Progress::new()).unwrap();
        let search = mailbox.store().search_dir();
        for lock in [".tantivy-writer.lock", ".tantivy-meta.lock"] {
            assert!(search.join(lock).is_file(), "{lock} : la précondition");
        }

        add_numbered_message(mailbox.store(), 0);
        let stats = crate::index::update(mailbox.store(), &crate::Progress::new()).unwrap();
        assert_eq!(stats.indexed, 1);
        let reopened = Mailbox::open(mailbox.store().root()).unwrap();
        assert!(reopened.search_available());
        assert_eq!(reopened.search("chantier", 50).unwrap().len(), 1);
    }

    #[test]
    fn an_unreadable_index_is_not_erased_by_opening_and_a_rebuild_repairs_it() {
        let (_dir, mailbox) = mailbox();
        crate::index::update(mailbox.store(), &crate::Progress::new()).unwrap();
        let root = mailbox.store().root().to_owned();
        // La boîte relâche ses fichiers : sous Windows, un fichier mappé ne s'efface pas.
        drop(mailbox);
        let store = Store::open(&root).unwrap();
        let meta = store.search_dir().join("meta.json");
        std::fs::write(&meta, b"{ abime").unwrap();
        let files = |store: &Store| {
            let mut names: Vec<String> = std::fs::read_dir(store.search_dir())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        let before = files(&store);

        // L'ouverture refuse, et n'efface rien : elle sert des chemins de lecture, et l'index
        // n'était peut-être illisible que cette fois-ci.
        assert!(crate::index::open_or_create(&store).is_err());
        assert_eq!(std::fs::read(&meta).unwrap(), b"{ abime");
        assert_eq!(files(&store), before);

        // La reconstruction, elle, repart d'un répertoire vide : c'est ce qu'on lui demande, et
        // c'est ce que la coquille propose quand la recherche manque.
        let stats = crate::index::rebuild(&store, &crate::Progress::new()).unwrap();
        assert_eq!(stats.indexed, 2);
        drop(store);
        let reopened = Mailbox::open(&root).unwrap();
        assert!(reopened.search_available());
        assert_eq!(reopened.search("facture", 50).unwrap().len(), 2);
    }

    /// Le câblage du produit : l'index d'une passe passe bien par `directory::Patient`. Le
    /// `meta.json` est tenu comme le tient le veilleur de tantivy — une ouverture ordinaire — et
    /// relâché au troisième refus ; la passe doit attendre au lieu d'échouer.
    #[cfg(windows)]
    #[test]
    fn an_index_pass_waits_for_a_meta_json_held_elsewhere() {
        use tantivy::directory::Directory;

        let (_dir, mailbox) = mailbox();
        crate::index::update(mailbox.store(), &crate::Progress::new()).unwrap();
        add_numbered_message(mailbox.store(), 0);
        let search = mailbox.store().search_dir();
        let held = std::fs::File::open(search.join("meta.json")).unwrap();

        // Le contrôle négatif : le répertoire de tantivy, nu, refuse le remplacement.
        let current = std::fs::read(search.join("meta.json")).unwrap();
        let refused = tantivy::directory::MmapDirectory::open(search.as_std_path())
            .unwrap()
            .atomic_write(std::path::Path::new("meta.json"), &current)
            .unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(5), "{refused}");

        crate::index::directory::release::after(3, search.as_std_path(), held);
        let stats = crate::index::update(mailbox.store(), &crate::Progress::new()).unwrap();
        assert!(
            crate::index::directory::release::done(search.as_std_path()),
            "rien n'a été refusé"
        );
        assert_eq!(stats.indexed, 1);
    }

    /// Ajoute un message distinct par `n` — même dossier, contenu différent, donc un blob neuf.
    fn add_numbered_message(store: &Store, n: u32) {
        let raw = format!(
            "From: Le Couvreur <couvreur@exemple.fr>\r\n\
             To: moi@exemple.fr\r\n\
             Subject: chantier {n}\r\n\
             Message-ID: <chantier-{n}@exemple.fr>\r\n\
             \r\n\
             Le point sur le chantier, semaine {n}.\r\n"
        );
        let folder = store.folders().unwrap()[0].id;
        let put = store.blobs().put(raw.as_bytes()).unwrap();
        let writer = store.writer().unwrap();
        let (id, _) = writer
            .insert_message(&NewMessage {
                blob: put.hash,
                rfc822_id: None,
                date: 1_700_000_200 + i64::from(n),
                from_addr: "couvreur@exemple.fr",
                from_name: None,
                subject: "chantier",
                size: raw.len() as u64,
                has_attachments: false,
            })
            .unwrap();
        writer
            .insert_ref(
                id,
                folder,
                1_700_000_200 + i64::from(n),
                MessageFlags::empty(),
            )
            .unwrap();
        writer.commit().unwrap();
    }

    #[test]
    fn a_second_pass_indexes_nothing_and_costs_nothing() {
        let (_dir, mailbox) = mailbox();
        crate::index::update(mailbox.store(), &crate::Progress::new()).unwrap();
        let again = crate::index::update(mailbox.store(), &crate::Progress::new()).unwrap();
        assert_eq!(again.indexed, 0);
    }

    #[test]
    fn an_index_wiped_behind_the_store_is_rebuilt_at_the_next_arrival() {
        // **Le cas que le carnet n'a pas**, parce que ses deux moitiés vivent dans le même
        // fichier. Ici le drapeau est dans SQLite et les documents dans tantivy : si l'index
        // disparaît, des drapeaux qui disent « indexé » feraient sauter tous les messages et la
        // recherche resterait vide, sans que rien ne le signale.
        //
        // ## Pourquoi ce test s'appelle « à la prochaine arrivée » depuis le 2026-09-11
        //
        // Il vérifiait que la passe **suivante** rattrapait la divergence, quelle qu'elle soit.
        // Le banc `measure-followup` a montré ce que ça coûtait : ouvrir l'index pour poser la
        // question vaut 11 à 15 ms, payées à chaque moisson — donc en très grande majorité pour
        // des moissons qui n'apportent rien. La passe sort maintenant avant d'ouvrir l'index
        // quand il n'y a rien à indexer.
        //
        // La justification du test tient toujours — un index effacé doit se rattraper — mais son
        // échéance a changé : **à la prochaine arrivée de courrier**, et non à la prochaine
        // passe. C'est le test qui bouge, et voici pourquoi.
        let (_dir, mailbox) = mailbox();
        crate::index::update(mailbox.store(), &crate::Progress::new()).unwrap();
        assert!(mailbox.store().indexed_count().unwrap() > 0);
        // **La boîte relâche l'index avant qu'on l'efface.** Son lecteur suit les validations et
        // garde les segments mappés en mémoire ; sous Windows, un fichier mappé qu'on supprime
        // reste « en suppression », et le répertoire refuse de partir — erreur 145. C'est ce qui
        // faisait tomber ce test sur la CI Windows le 2026-10-09, et pas le comportement qu'il
        // vérifie : la divergence entre les drapeaux et l'index, pas un effacement sous une
        // application ouverte.
        let root = mailbox.store().root().to_owned();
        drop(mailbox);
        let store = Store::open(&root).unwrap();

        // Le répertoire de recherche disparaît — disque remplacé, nettoyage trop zélé.
        //
        // **Et l'effacement attend le veilleur de tantivy**, depuis le 2026-10-19. Relâcher la
        // boîte ne suffisait pas : le `Drop` du veilleur de `meta.json` lui demande de s'arrêter
        // sans l'attendre (`FileWatcher::drop`, tantivy 0.26.1), et pendant jusqu'à 500 ms son fil
        // peut encore tenir le fichier ouvert pour le relire. Sous Windows le répertoire refuse
        // alors de partir — erreur 145. Mesuré : 0 échec sur 60 exécutions de ce test seul, 2 sur
        // 6 de la suite complète, où la charge allonge la lecture. La reconstruction du produit
        // n'a pas ce cas : elle n'efface qu'un index illisible, que personne n'a pu ouvrir.
        wipe_once_released(store.search_dir().as_std_path());

        // Le compromis, vérifié plutôt que décrit : sans rien de nouveau, la passe ne fait rien
        // et ne le découvre pas. C'est ce qu'on a acheté avec les 15 ms.
        let quiet = crate::index::update(&store, &crate::Progress::new()).unwrap();
        assert_eq!(quiet.indexed, 0);

        // Un message arrive, comme une moisson l'apporterait.
        add_one_message(&store);

        let stats = crate::index::update(&store, &crate::Progress::new()).unwrap();
        assert_eq!(stats.indexed, 3, "la divergence n'a pas été rattrapée");

        let reopened = Mailbox::open(&root).unwrap();
        assert_eq!(reopened.search("facture", 10).unwrap().len(), 2);
    }

    /// Efface un répertoire qu'un fil en cours d'arrêt tient peut-être encore, deux secondes au
    /// plus — quatre fois l'intervalle du veilleur de tantivy.
    fn wipe_once_released(dir: &std::path::Path) {
        for _ in 0..40 {
            match std::fs::remove_dir_all(dir) {
                Ok(()) => return,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::DirectoryNotEmpty
                            | std::io::ErrorKind::PermissionDenied
                    ) =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(error) => panic!("effacement de {}: {error}", dir.display()),
            }
        }
        panic!("{} toujours tenu après deux secondes", dir.display());
    }

    /// Ajoute un message au premier dossier, comme une moisson le ferait.
    fn add_one_message(store: &Store) {
        let raw = b"From: Le Couvreur <couvreur@exemple.fr>\r\n\
                    To: moi@exemple.fr\r\n\
                    Subject: toiture\r\n\
                    Message-ID: <f3@exemple.fr>\r\n\
                    \r\n\
                    Un devis pour la toiture.\r\n";
        let folder = store.folders().unwrap()[0].id;
        let put = store.blobs().put(raw).unwrap();
        let writer = store.writer().unwrap();
        let (id, _) = writer
            .insert_message(&NewMessage {
                blob: put.hash,
                rfc822_id: None,
                date: 1_700_000_100,
                from_addr: "couvreur@exemple.fr",
                from_name: None,
                subject: "toiture",
                size: raw.len() as u64,
                has_attachments: false,
            })
            .unwrap();
        writer
            .insert_ref(id, folder, 1_700_000_100, MessageFlags::empty())
            .unwrap();
        writer.commit().unwrap();
    }

    #[test]
    fn contact_history_finds_both_directions() {
        let (_dir, mailbox) = mailbox();
        let cancelled = crate::Progress::new();
        crate::index::rebuild(mailbox.store(), &cancelled).unwrap();
        let reopened = Mailbox::open(mailbox.store().root()).unwrap();

        // Le plombier est expéditeur d'un message et destinataire de l'autre.
        let history = reopened.contact_history("plombier@exemple.fr", 10).unwrap();
        assert_eq!(history.len(), 2);
    }

    #[test]
    fn an_address_with_query_syntax_does_not_break_the_search() {
        // Une adresse est une entrée utilisateur : elle ne doit pas pouvoir injecter de
        // syntaxe de requête.
        let (_dir, mailbox) = mailbox();
        let cancelled = crate::Progress::new();
        crate::index::rebuild(mailbox.store(), &cancelled).unwrap();
        let reopened = Mailbox::open(mailbox.store().root()).unwrap();

        for hostile in ["a@b.c\" OR *:*", "((((", "a@b.c AND subject:x", ""] {
            let result = reopened.contact_history(hostile, 10);
            assert!(result.is_ok(), "sur {hostile:?} : {result:?}");
        }
    }

    #[test]
    fn the_result_limit_is_capped() {
        let (_dir, mailbox) = mailbox();
        let cancelled = crate::Progress::new();
        crate::index::rebuild(mailbox.store(), &cancelled).unwrap();
        let reopened = Mailbox::open(mailbox.store().root()).unwrap();

        // Demander l'infini ne doit pas vider le store d'un coup.
        assert!(reopened.search("facture", usize::MAX).unwrap().len() <= MAX_RESULTS);
    }

    #[test]
    fn a_malformed_query_is_an_error_not_a_silent_empty_result() {
        let (_dir, mailbox) = mailbox();
        let cancelled = crate::Progress::new();
        crate::index::rebuild(mailbox.store(), &cancelled).unwrap();
        let reopened = Mailbox::open(mailbox.store().root()).unwrap();

        assert!(matches!(
            reopened.search("subject:(", 10),
            Err(crate::Error::Query(_))
        ));
    }

    #[test]
    fn a_write_made_by_this_very_process_changes_the_revision() {
        // **Le défaut que l'utilisateur a vu : « le statut vu des mails ne se met pas à jour ».**
        //
        // La coquille en mode embarqué sert son propre store : elle écrit et lit par la même
        // connexion SQLite. Or `PRAGMA data_version` ne bouge pas pour les écritures de la
        // connexion qui l'interroge — c'est écrit dans la documentation de SQLite. La révision
        // ne changeait donc jamais, l'abonnement ne signalait rien, et la liste continuait
        // d'afficher « non lu » un message qu'on venait de lire. Le drapeau, lui, partait bien
        // au serveur : c'était l'affichage qui mentait.
        let (_dir, mailbox) = mailbox();
        let before = mailbox.revision().unwrap();

        // Le dossier « Archive » du fixture, dont la référence n'est pas encore lue — celle
        // d'`INBOX` l'est déjà, et `mark_seen` est idempotent.
        let folders = mailbox.folders().unwrap();
        let (folder, unread) = folders
            .iter()
            .find_map(|summary| {
                let page = mailbox.page(summary.folder.id, None, 10).ok()?;
                let item = page
                    .iter()
                    .find(|item| !item.flags.contains(MessageFlags::SEEN))?;
                Some((summary.folder.id, item.id))
            })
            .unwrap();
        let marked = mailbox
            .store()
            .mark_seen(unread, folder, 1_700_000_000)
            .unwrap();
        assert!(marked > 0, "le message devait être marqué");

        assert_ne!(
            mailbox.revision().unwrap(),
            before,
            "une écriture locale doit changer la révision"
        );
    }

    #[test]
    fn a_deliverer_that_dies_mid_send_changes_the_revision() {
        // **Trouvé par la relecture du 2026-10-19.** Une ligne en cours de remise est montrée
        // « envoi en cours » ; si son remettant meurt, elle doit passer à « incertain ». Mais une
        // mort n'écrit rien dans SQLite : sans ce terme de la révision, rien ne faisait relire la
        // file, et le doute restait caché à l'écran jusqu'à la prochaine écriture.
        let (_dir, mailbox) = mailbox();
        let root = mailbox.store().root().to_owned();
        let elsewhere = Store::open(&root).unwrap();
        let before = mailbox.revision().unwrap();

        let lock = elsewhere.lock_delivery().unwrap();
        lock.announce(crate::model::OutboxId(7));
        let sending = mailbox.revision().unwrap();
        assert_ne!(
            sending, before,
            "une remise qui commence ne change pas la révision"
        );

        // La mort : le verrou rendu par le système, le nom laissé derrière.
        drop(lock);
        std::fs::write(root.join("outbox.sending"), "7").unwrap();
        assert_ne!(
            mailbox.revision().unwrap(),
            sending,
            "un remettant mort ne change pas la révision : le doute reste caché"
        );
    }

    #[test]
    fn a_read_alone_does_not_change_the_revision() {
        // Le contrôle inverse, sans lequel le précédent ne prouverait rien : si la révision
        // changeait à chaque lecture, l'abonnement signalerait un changement en boucle et
        // l'interface rechargerait sa liste soixante fois par seconde.
        let (_dir, mailbox) = mailbox();
        let before = mailbox.revision().unwrap();
        let _ = mailbox.page(FolderId(1), None, 10).unwrap();
        let _ = mailbox.folders().unwrap();
        let _ = mailbox.stats().unwrap();
        assert_eq!(mailbox.revision().unwrap(), before);
    }

    /// Range des octets au magasin et rend l'objet que la file en lirait.
    fn subject_of(raw: &[u8]) -> Option<String> {
        let (_dir, mailbox) = mailbox();
        let put = mailbox.store().blobs().put(raw).unwrap();
        mailbox.outgoing_subject(put.hash).unwrap()
    }

    #[test]
    fn an_outgoing_subject_is_read_from_the_header_block() {
        assert_eq!(
            subject_of(b"From: a@b.c\r\nSubject: Devis\r\n\r\nSubject: pas moi\r\n").as_deref(),
            Some("Devis")
        );
    }

    #[test]
    fn an_outgoing_subject_is_decoded() {
        // Un mot encodé, comme `mailsmtp::compose` en écrit pour tout objet accentué.
        assert_eq!(
            subject_of(b"Subject: =?utf-8?Q?R=C3=A9union?=\r\n\r\ncorps\r\n").as_deref(),
            Some("Réunion")
        );
    }

    #[test]
    fn a_subject_in_the_body_is_not_the_subject() {
        // La propriété, pas le mécanisme : `mail-parser` s'arrête lui aussi à la ligne blanche,
        // donc ce test ne verrait pas la boucle de lecture perdre son arrêt — il verrait qu'un
        // « Subject: » du corps est pris pour l'objet, quelle qu'en soit la cause.
        assert_eq!(
            subject_of(b"From: a@b.c\r\n\r\nSubject: dans le corps\r\n"),
            None
        );
        assert_eq!(subject_of(b"From: a@b.c\n\nSubject: dans le corps\n"), None);
    }

    #[test]
    fn hostile_outgoing_subjects_are_tamed() {
        assert_eq!(
            subject_of(b"Subject: =?utf-8?Q?a=1B[2Jb=0Dc?=\r\n\r\n").as_deref(),
            Some("a [2Jb c")
        );
        // Vide, ou blanc : pas d'objet plutôt qu'une ligne vide.
        assert_eq!(subject_of(b"Subject:   \r\n\r\n"), None);
        // Sans corps ni ligne blanche, et sans rien du tout.
        assert_eq!(subject_of(b"Subject: seul").as_deref(), Some("seul"));
        assert_eq!(subject_of(b""), None);
        // Un bloc d'en-têtes sans fin, au-delà de la borne : lu jusqu'à elle, sans paniquer.
        let mut endless = b"Subject: long\r\n".to_vec();
        endless.extend(std::iter::repeat_n(b'x', crate::source::MAX_HEADERS * 2));
        assert_eq!(subject_of(&endless).as_deref(), Some("long"));
    }

    #[test]
    fn a_missing_outgoing_blob_has_no_subject() {
        let (_dir, mailbox) = mailbox();
        let absent = crate::BlobHash::of(b"jamais range");
        assert_eq!(mailbox.outgoing_subject(absent).unwrap(), None);
    }

    #[test]
    fn a_text_attachment_comes_back_byte_for_byte() {
        // `é` en Windows-1252, sans jeu de caractères déclaré : le cas d'un export de tableur.
        // `mail-parser` en fait un U+FFFD, et enregistrer ça abîmerait le fichier.
        let mut raw = b"From: a@exemple.invalid\r\nMIME-Version: 1.0\r\n\
            Content-Type: multipart/mixed; boundary=\"f\"\r\n\r\n\
            --f\r\nContent-Type: text/plain\r\n\r\nLe corps.\r\n"
            .to_vec();
        for (encoding, body) in [
            ("base64", &b"Y2Fm6TsxDQo="[..]),
            ("quoted-printable", &b"caf=E9;1=0D=0A"[..]),
            ("8bit", &b"caf\xe9;1\r\n"[..]),
        ] {
            raw.extend_from_slice(
                format!(
                    "--f\r\nContent-Type: text/csv; name=\"a.csv\"\r\n\
                     Content-Disposition: attachment; filename=\"a.csv\"\r\n\
                     Content-Transfer-Encoding: {encoding}\r\n\r\n"
                )
                .as_bytes(),
            );
            raw.extend_from_slice(body);
            raw.extend_from_slice(b"\r\n");
        }
        raw.extend_from_slice(b"--f--\r\n");

        // Un en-tête trop cher à lire est coupé dans une copie : les pièces viennent quand même du
        // message lui-même, à la même place.
        let cut = [
            format!("Keywords:{}\r\n", " =?aa?q?".repeat(20_000)).as_bytes(),
            &raw,
        ]
        .concat();
        assert!(crate::mime::headers_and_type(&cut).1);
        for raw in [raw, cut] {
            for rank in 0..3 {
                let (name, bytes) = attachment_bytes(&raw, rank).unwrap();
                assert_eq!(name, "a.csv");
                assert_eq!(bytes, b"caf\xe9;1\r\n", "rang {rank}");
            }
            assert!(attachment_bytes(&raw, 3).is_none());
        }
    }

    #[test]
    fn a_text_attachment_whose_encoding_lies_is_still_returned() {
        // Annoncée en base64, elle n'en est pas : le contenu récupéré, pas rien ni une panique.
        let raw = b"From: a@exemple.invalid\r\nMIME-Version: 1.0\r\n\
            Content-Type: multipart/mixed; boundary=\"f\"\r\n\r\n\
            --f\r\nContent-Type: text/plain; name=\"a.txt\"\r\n\
            Content-Disposition: attachment; filename=\"a.txt\"\r\n\
            Content-Transfer-Encoding: base64\r\n\r\n!!! pas du base64 !!!\r\n--f--\r\n";
        let (_, bytes) = attachment_bytes(raw, 0).unwrap();
        assert!(bytes.starts_with(b"!!! pas du base64 !!!"), "{bytes:?}");
    }

    #[test]
    fn a_content_id_loses_its_brackets_and_the_rank_stays_the_position() {
        // La même valeur deux fois, une démesurée, une absente : la liste ne bouge pas, et c'est
        // elle qui désigne une pièce.
        let long = "x".repeat(MAX_CONTENT_ID + 1);
        let mut raw = String::from(
            "From: a@exemple.invalid\r\nMIME-Version: 1.0\r\n\
             Content-Type: multipart/related; boundary=\"f\"\r\n\r\n\
             --f\r\nContent-Type: text/html\r\n\r\n<img src=\"cid:logo@x\">\r\n",
        );
        for (header, body) in [
            ("Content-ID: <logo@x>\r\n".to_owned(), "QQ=="),
            ("Content-ID: <logo@x>\r\n".to_owned(), "QkI="),
            (format!("Content-ID: <{long}>\r\n"), "Q0ND"),
            (String::new(), "RERERA=="),
            ("Content-ID: sans-chevrons\r\n".to_owned(), "RUVFRUU="),
        ] {
            raw.push_str(&format!(
                "--f\r\nContent-Type: image/png\r\n{header}\
                 Content-Transfer-Encoding: base64\r\n\r\n{body}\r\n"
            ));
        }
        raw.push_str("--f--\r\n");

        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap();
        let store = Store::open(root).unwrap();
        let blob = store.blobs().put(raw.as_bytes()).unwrap().hash;
        let writer = store.writer().unwrap();
        let (id, _) = writer
            .insert_message(&NewMessage {
                blob,
                rfc822_id: None,
                date: 1,
                from_addr: "a@exemple.invalid",
                from_name: None,
                subject: "",
                size: raw.len() as u64,
                has_attachments: true,
            })
            .unwrap();
        writer.commit().unwrap();
        drop(store);

        let listed = Mailbox::open(root).unwrap().message(id).unwrap().unwrap();
        let ids: Vec<Option<&str>> = listed
            .attachments
            .iter()
            .map(|it| it.content_id.as_deref())
            .collect();
        assert_eq!(
            ids,
            [
                Some("logo@x"),
                Some("logo@x"),
                None,
                None,
                Some("sans-chevrons")
            ]
        );
        for (rank, expected) in ["A", "BB", "CCC", "DDDD", "EEEEE"].iter().enumerate() {
            let (_, bytes) = attachment_bytes(raw.as_bytes(), rank).unwrap();
            assert_eq!(bytes, expected.as_bytes());
            assert_eq!(listed.attachments[rank].size, bytes.len());
        }
        // Plusieurs d'un coup, dans l'ordre demandé, et sous un budget : « CCC » n'y tient plus,
        // « A » si.
        let some = attachments_bytes(raw.as_bytes(), &[3, 2, 0, 9], 6);
        assert_eq!(
            some,
            [Some(b"DDDD".to_vec()), None, Some(b"A".to_vec()), None]
        );
    }
}
