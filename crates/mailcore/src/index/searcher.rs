//! Lecture de l'index plein texte.
//!
//! Ouvert en lecture concurrente, jamais bloqué par l'écrivain : tantivy travaille sur des
//! segments immuables, et un `IndexReader` continue de servir l'ancien état pendant qu'une
//! réindexation écrit le nouveau. C'est le pendant du WAL de SQLite, et la même raison —
//! l'UI ne bloque jamais.
//!
//! ## Ce que la recherche rend, et ce qu'elle ne rend pas
//!
//! Des identifiants et des scores, rien d'autre. Les métadonnées se relisent dans SQLite,
//! le corps dans le blob. L'index ne stocke pas le contenu, donc il ne peut pas le rendre —
//! et c'est voulu : une seule source de vérité par donnée.

use std::collections::HashSet;
use std::sync::{Mutex, PoisonError};

use tantivy::collector::TopDocs;
use tantivy::query::{Query, QueryParser, QueryParserError};
use tantivy::query_grammar::{self, UserInputAst, UserInputLeaf};
use tantivy::{Index, IndexReader, TantivyError};

use crate::error::Result;
use crate::index::directory::Readonly;
use crate::index::plan::{self, Analyzers, Plan, uses_operators};
use crate::index::schema::{self, Fields};
use crate::model::{FolderId, MessageId};
use crate::store::Store;

/// Ouvre l'index **existant** de `dir`, sans jamais rien y créer ni écrire.
///
/// Le pendant de [`crate::index::open_or_create_in`] pour une boîte ouverte en lecture
/// (`Mailbox::open_reader`). Celle-là crée le répertoire et un index vide quand il manque — le bon
/// geste pour un écrivain, qui va le remplir. Un lecteur, lui, n'a rien à remplir : un répertoire
/// absent ou un index illisible sont des erreurs, et la boîte répond alors sans recherche, comme
/// pour un index illisible ouvert par un écrivain. Le répertoire passe par
/// [`Readonly`](crate::index::directory::Readonly), qui refuse toute écriture et ne crée pas le
/// fichier de verrou de tantivy.
///
/// # Errors
///
/// [`crate::Error::Tantivy`] si le répertoire manque, si l'index est absent ou illisible, ou si
/// son schéma ne se résout pas.
pub fn open_existing_in(dir: &camino::Utf8Path) -> Result<(Index, Fields)> {
    let directory = Readonly::open(dir.as_std_path()).map_err(TantivyError::from)?;
    let index = Index::open(directory)?;
    super::tolerant::register(&index);
    let fields = schema::resolve(&index.schema())?;
    Ok((index, fields))
}

/// Un résultat de recherche : un message et sa pertinence.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hit {
    /// Le message trouvé.
    pub id: MessageId,
    /// Le score BM25. Comparable entre résultats d'une même requête, pas entre requêtes. Zéro
    /// quand les résultats sont rangés par date.
    pub score: f32,
}

/// Dans quel ordre rendre les résultats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Order {
    /// Du plus pertinent au moins pertinent.
    #[default]
    Relevance,
    /// Du plus récent au plus ancien, parmi les messages qui portent **tous** les mots, sous
    /// n'importe quelle forme.
    Date,
}

/// Un index ouvert en lecture.
///
/// À garder vivant : construire un `Searcher` ouvre les segments et monte les structures de
/// lecture. Le recréer à chaque requête ferait payer ce coût à chaque frappe et rendrait le
/// critère 4 inatteignable.
pub struct Searcher {
    reader: IndexReader,
    fields: Fields,
    parser: QueryParser,
    /// De quoi découper une saisie comme les documents.
    analyzers: Mutex<Analyzers>,
}

impl Searcher {
    /// Ouvre un index existant en lecture.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Tantivy`] si l'index est absent, illisible, ou d'un schéma
    /// incompatible.
    pub fn open(index: &Index) -> Result<Self> {
        let fields = schema::resolve(&index.schema())?;
        let reader = index.reader()?;

        // Champs interrogés par défaut, quand la requête ne nomme pas de champ.
        let mut parser = QueryParser::for_index(index, fields.searched().to_vec());
        parser.set_field_boost(fields.subject, plan::SUBJECT);
        parser.set_field_boost(fields.from, plan::FROM);

        // Les analyseurs tolérants existent même quand l'index n'a pas leurs champs : ils replient
        // aussi les noms du carnet (`super::recollect`).
        super::tolerant::register(index);
        let named = |name: &str| {
            index
                .tokenizers()
                .get(name)
                .ok_or_else(|| TantivyError::SchemaError(format!("analyseur {name} absent")))
        };
        let analyzers = Mutex::new(Analyzers {
            exact: index.tokenizer_for_field(fields.subject)?,
            stemmed: named(super::tolerant::STEMMED)?,
            folded: named(super::tolerant::FOLDED)?,
        });

        Ok(Self {
            reader,
            fields,
            parser,
            analyzers,
        })
    }

    /// Recherche, du plus pertinent au moins pertinent.
    ///
    /// La syntaxe est celle de tantivy : `facture`, `"phrase exacte"`, `from:plombier`,
    /// `subject:facture AND body:devis`.
    ///
    /// ## Une saisie ordinaire est tolérante, une requête à opérateurs est exacte
    ///
    /// « facture eloise » trouve aussi « factures » et « Éloïse », **derrière** les messages qui
    /// portent les deux mots tels quels — voir [`super::plan`]. Dès qu'il y a un guillemet, un champ
    /// ou un opérateur ([`uses_operators`]), la grammaire de tantivy répond, sur les seuls champs
    /// exacts.
    ///
    /// ## Une phrase française n'est pas une requête mal formée
    ///
    /// **L'apostrophe ouvre une chaîne dans la grammaire de tantivy**, donc `l'achat qui
    /// m'attend` n'a pas de fin de chaîne et se fait refuser. En français, ça vise un utilisateur
    /// sur deux : `l'équipe`, `aujourd'hui`, `qu'il`. Le banc du critère 1 de la phase 4 l'a
    /// trouvé au premier relevé, sur la deuxième requête du jeu.
    ///
    /// La règle est donc : on essaie la **grammaire** d'abord, ce qui préserve `from:` et les
    /// phrases exactes de qui les connaît ; si elle refuse **à cause d'une apostrophe**, on
    /// réessaie sans elles. Tout autre refus reste un refus.
    ///
    /// ## Pourquoi le repli est étroit, et pourquoi c'est un test qui l'a resserré
    ///
    /// Le premier jet neutralisait toute la syntaxe. `a_malformed_query_is_an_error_not_a_silent_empty_result`
    /// est alors tombé — et sa justification écrite, « une erreur, pas un silence », **couvrait**
    /// le cas : `subject:(` est une grammaire qu'on a voulue et ratée, et lui rendre les messages
    /// contenant le mot « subject » n'est pas un silence, c'est pire. Un refus se corrige ; une
    /// liste sans rapport se croit.
    ///
    /// C'est la règle du 2026-09-10 appliquée dans l'autre sens : quand un test gêne, on relit sa
    /// justification — et ici elle tenait, donc c'est le code qui a bougé.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Tantivy`] si l'index est illisible, ou si la saisie est refusée pour autre
    /// chose qu'une apostrophe.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Hit>> {
        self.search_by(None, query, limit, Order::Relevance)
    }

    /// [`Self::search`] dans l'ordre demandé, où `folder:` répond avec les dossiers
    /// **d'aujourd'hui** si le store est donné.
    ///
    /// L'index retient les dossiers du jour où le message a été indexé, et un déplacement ne le
    /// réindexe pas : `folder:INBOX` rendait un message rangé ailleurs depuis longtemps. La
    /// condition est donc remplacée, avant la recherche, par les messages que le store référence
    /// dans les dossiers qui portent ces mots.
    ///
    /// # Errors
    ///
    /// Celles de [`Self::search`], et [`crate::Error::Sqlite`].
    pub fn search_by(
        &self,
        store: Option<&Store>,
        query: &str,
        limit: usize,
        order: Order,
    ) -> Result<Vec<Hit>> {
        // Une requête vide ne remonte rien plutôt que tout : renvoyer 73 000 résultats
        // parce que l'utilisateur a effacé sa saisie serait le pire des comportements.
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }
        refuse_costly(query)?;
        let query = &without_elisions(query);
        // Une chaîne citée d'apostrophes survit aux élisions, et se veut exacte comme une autre.
        let quoted = query.matches('\'').count() >= 2;
        if let Some(tolerant) = &self.fields.tolerant
            && !quoted
            && !uses_operators(query)
        {
            let mut analyzers = self.analyzers();
            let plan = plan::plan(query, &self.fields, Some(tolerant), &mut analyzers);
            drop(analyzers);
            return match (plan, limit) {
                (None, _) | (_, 0) => Ok(Vec::new()),
                (Some(plan), _) => self.search_plan(&plan, limit, order),
            };
        }
        let parsed = self.grammar(store, query)?;
        // Zéro résultat demandé, zéro rendu. Sans ce retour, `TopDocs::with_limit(0)` **panique**
        // dans tantivy (`assert_ne!(limit, 0)`) — et la limite vient d'un client, donc d'une entrée
        // qu'on ne maîtrise pas. Trouvé par la relecture du 2026-09-23.
        //
        // **Après** l'analyse et non avant : une requête mal formée reste une erreur quelle que soit
        // la limite. La placer en tête — ce que faisait la première version — faisait taire le refus
        // de `subject:(` dès que la limite valait zéro.
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.collect(parsed.as_ref(), limit, order)
    }

    /// Une requête dont l'utilisateur a voulu la grammaire, ou un index d'avant les champs tolérants.
    pub(super) fn grammar(&self, store: Option<&Store>, query: &str) -> Result<Box<dyn Query>> {
        match self.parse(store, query) {
            Ok(parsed) => Ok(parsed),
            Err(refused @ crate::Error::Query(_)) => {
                // **Le repli est étroit, et il doit le rester.** Neutraliser toute la syntaxe
                // ferait rendre des résultats à `subject:(` — une saisie où quelqu'un a
                // *voulu* la grammaire et s'est trompé. Il y lirait des messages contenant le
                // mot « subject », ce qui est pire qu'un refus : un refus se corrige, une
                // liste sans rapport se croit.
                //
                // Seule l'apostrophe est reprise, parce qu'elle seule apparaît dans une phrase
                // que personne n'a voulue comme une requête.
                let Some(plain) = without_apostrophes(query) else {
                    return Err(refused);
                };
                // Sa longueur, pas son texte : ce qu'on cherche dit ce qu'on a reçu.
                tracing::debug!(
                    caracteres = query.chars().count(),
                    "requête relue sans ses apostrophes"
                );
                self.parse(store, &plain)
            }
            Err(other) => Err(other),
        }
    }

    pub(super) const fn reader(&self) -> &IndexReader {
        &self.reader
    }

    /// Un verrou empoisonné vient d'une panique au milieu d'un découpage, qui recommence de zéro à
    /// chaque texte.
    pub(super) fn analyzers(&self) -> std::sync::MutexGuard<'_, Analyzers> {
        self.analyzers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Analyse une requête déjà bornée et débarrassée de ses élisions.
    fn parse(&self, store: Option<&Store>, query: &str) -> Result<Box<dyn Query>> {
        refuse_lone_star(query)?;
        let Some(store) = store.filter(|_| query.contains("folder")) else {
            return Ok(self.parser.parse_query(query)?);
        };
        let mut ast = query_grammar::parse_query(query)
            .map_err(|_| QueryParserError::SyntaxError(query.to_owned()))?;
        resolve_folders(store, &mut ast)?;
        Ok(self.parser.build_query_from_user_input_ast(ast)?)
    }

    /// Les étages d'une saisie ordinaire, l'un derrière l'autre : voir [`super::plan`].
    fn search_plan(&self, plan: &Plan, limit: usize, order: Order) -> Result<Vec<Hit>> {
        if order == Order::Date {
            return self.collect(plan.all.as_ref(), limit, order);
        }
        let mut hits = self.collect(plan.exact.as_ref(), limit, order)?;
        let mut seen: HashSet<MessageId> = hits.iter().map(|hit| hit.id).collect();
        for stage in [Some(&plan.all), plan.broad.as_ref()].into_iter().flatten() {
            if hits.len() >= limit {
                break;
            }
            // `limit` suffit : au plus `hits.len()` d'entre eux sont déjà là.
            let mut rest = self.collect(stage.as_ref(), limit, order)?;
            rest.retain(|hit| !seen.contains(&hit.id));
            rest.truncate(limit - hits.len());
            seen.extend(rest.iter().map(|hit| hit.id));
            if let Some(floor) = hits.last() {
                put_under(floor.score, &mut rest);
            }
            hits.append(&mut rest);
        }
        Ok(hits)
    }

    /// Pose une requête, et rend au plus `limit` messages. `limit` vaut au moins un.
    pub(super) fn collect(
        &self,
        query: &dyn tantivy::query::Query,
        limit: usize,
        order: Order,
    ) -> Result<Vec<Hit>> {
        let searcher = self.reader.searcher();
        let top = TopDocs::with_limit(limit);
        let found: Vec<(f32, tantivy::DocAddress)> = match order {
            // Depuis tantivy 0.26, `TopDocs` est un constructeur, pas un collecteur : c'est
            // `order_by_*` qui en fait un.
            Order::Relevance => searcher.search(query, &top.order_by_score())?,
            Order::Date => {
                let newest = top.order_by_fast_field::<i64>("date", tantivy::Order::Desc);
                let found = searcher.search(query, &newest)?;
                found.into_iter().map(|(_, doc)| (0.0, doc)).collect()
            }
        };

        let mut hits = Vec::with_capacity(found.len());
        for (score, address) in found {
            let segment = searcher.segment_reader(address.segment_ord);
            let ids = segment.fast_fields().i64("id")?;
            // `first` et non une itération : `id` est mono-valué par construction du schéma.
            if let Some(id) = ids.first(address.doc_id) {
                hits.push(Hit {
                    id: MessageId(id),
                    score,
                });
            }
        }
        Ok(hits)
    }

    /// Nombre de documents dans l'index.
    ///
    /// À ne **pas** confronter au nombre de messages du store : un message dont le blob manque est
    /// marqué indexé sans document. La comparaison juste est [`crate::index::Coverage`].
    #[must_use]
    pub fn document_count(&self) -> u64 {
        self.reader.searcher().num_docs()
    }

    /// Les champs du schéma, pour les requêtes construites à la main.
    #[must_use]
    pub const fn fields(&self) -> Fields {
        self.fields
    }

    /// Combien de documents contiennent ce mot, dans les champs interrogés par défaut.
    ///
    /// ## À quoi ça sert, et pourquoi ce n'est pas une statistique de plus
    ///
    /// C'est ce qui permet de dire **si un moteur de mots peut atteindre une cible**, sans
    /// interroger aucun moteur. Une requête réduite à ce seul mot a au plus `doc_freq`
    /// candidats ; si ce nombre tient dans les dix premiers résultats, le mot suffit à
    /// remonter la cible, sinon il ne fait que la ranger dans un groupe.
    ///
    /// Le banc du critère 1 en avait besoin le 2026-09-23 : il partitionnait ses requêtes selon
    /// qu'elles **partagent** un mot avec leur cible, ce qui teste l'existence d'un mot commun
    /// et non son **pouvoir discriminant**. « club » est partagé et ne discrimine rien ;
    /// « delacroix » est partagé et discrimine à quelques dizaines près. La fréquence
    /// documentaire distingue les deux, et elle ne regarde le classement d'aucun moteur — donc
    /// elle ne peut pas rendre circulaire une comparaison entre moteurs.
    ///
    /// ## L'union des champs, ni leur somme ni leur maximum
    ///
    /// Ce qu'on veut est un **nombre de documents** : combien de messages une requête réduite à ce
    /// mot rendrait. Deux raccourcis s'offrent, et ils se trompent dans deux sens opposés :
    ///
    /// - la **somme** des fréquences par champ compte deux fois un message qui porte le mot dans
    ///   son sujet et son corps — elle fait paraître un mot plus **fréquent** qu'il n'est ;
    /// - le **maximum** oublie les messages qui ne le portent que dans un autre champ — il le fait
    ///   paraître plus **rare**, jusqu'à un facteur égal au nombre de champs.
    ///
    /// La première version prenait le maximum, avec un commentaire qui affirmait qu'il « ne fera
    /// jamais croire qu'un mot est plus rare qu'il n'est ». C'était exactement l'inverse, et une
    /// relecture l'a trouvé le 2026-09-23. L'erreur n'était pas anodine pour ce qui s'en sert :
    /// un mot sous-compté peut passer sous le seuil de dix du banc du critère 1, et ranger une
    /// requête parmi celles « qu'un mot suffit à résoudre » alors qu'il ne suffit pas.
    ///
    /// L'union se calcule donc pour de bon : une requête booléenne `OU` d'un terme par champ,
    /// comptée par le collecteur [`tantivy::collector::Count`]. C'est ce que ferait la vraie
    /// recherche, restreinte à ce mot, et elle ignore au passage les documents supprimés que
    /// `Searcher::doc_freq` de tantivy compte encore jusqu'à la prochaine fusion de segments.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Tantivy`] si l'index est illisible.
    pub fn doc_freq(&self, word: &str) -> Result<u64> {
        let found = self
            .reader
            .searcher()
            .search(&self.word_query(word), &tantivy::collector::Count)?;
        Ok(found as u64)
    }

    /// Ce document porte-t-il ce mot, dans l'un des champs interrogés par défaut ?
    ///
    /// ## Pourquoi demander à l'index plutôt que relire le message
    ///
    /// Le banc du critère 1 répondait à cette question en recomposant à la main « le texte que
    /// l'index voit » — sujet, expéditeur, corps rendu. Une relecture contradictoire a trouvé le
    /// 2026-09-23 qu'il en oubliait **quatre** sources : les destinataires, les parties HTML quand
    /// une partie texte existe, le texte des pièces jointes indexé depuis le même jour, et la fin
    /// des corps coupés à [`crate::query::MAX_BODY_TEXT`]. Une requête qui partageait un mot avec
    /// sa cible par l'une de ces voies était rangée « sans mot commun » — dans le sous-ensemble
    /// même de la comparaison que le critère 1 déclare.
    ///
    /// Recomposer le texte de l'index, c'est écrire une deuxième copie de l'indexeur, et elle
    /// dérive dès que le premier change. Demander à l'index garantit deux choses : **le même
    /// texte** — ce que l'indexeur a réellement écrit, y compris ce qu'on y ajoutera demain — et
    /// **les mêmes champs**, puisque le parseur et cette requête lisent la même liste,
    /// [`Fields::searched`].
    ///
    /// Ce qu'il ne garantit pas, et qu'il faut dire : le mot demandé arrive **déjà découpé** par
    /// l'appelant. `Term::from_field_text` ne passe pas par l'analyseur du champ, donc un
    /// découpage qui diffère de celui de tantivy — un mot de quarante octets ou plus, que
    /// l'analyseur jette ; un sigma final, que son repli en minuscules ignore — rendrait « absent »
    /// un mot qui est là. Sur du français et de l'anglais ordinaires, les deux découpages coïncident.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Tantivy`] si l'index est illisible.
    pub fn contains(&self, id: MessageId, word: &str) -> Result<bool> {
        use tantivy::query::{BooleanQuery, Occur, Query, TermQuery};
        use tantivy::schema::IndexRecordOption;

        let this_message: Box<dyn Query> = Box::new(TermQuery::new(
            tantivy::Term::from_field_i64(self.fields.id, id.0),
            IndexRecordOption::Basic,
        ));
        let this_word: Box<dyn Query> = Box::new(self.word_query(word));
        let query = BooleanQuery::new(vec![(Occur::Must, this_message), (Occur::Must, this_word)]);
        let found = self
            .reader
            .searcher()
            .search(&query, &tantivy::collector::Count)?;
        Ok(found > 0)
    }

    /// Un mot dans l'un des champs interrogés par défaut : un `OU` d'un terme par champ.
    ///
    /// Partagé par [`Self::doc_freq`] et [`Self::contains`], pour que « combien de messages
    /// portent ce mot » et « ce message porte-t-il ce mot » ne puissent pas désigner deux
    /// ensembles de champs différents.
    fn word_query(&self, word: &str) -> tantivy::query::BooleanQuery {
        use tantivy::query::{BooleanQuery, Occur, Query, TermQuery};
        use tantivy::schema::IndexRecordOption;

        let clauses: Vec<(Occur, Box<dyn Query>)> = self
            .fields
            .searched()
            .into_iter()
            .map(|field| {
                // Le terme est construit sur le mot **déjà replié en minuscules** par l'appelant :
                // `Term::from_field_text` ne passe pas par l'analyseur du champ, donc un mot capital
                // n'y trouverait rien. C'est le genre de silence qu'on préfère écrire que découvrir.
                let term = tantivy::Term::from_field_text(field, word);
                let query: Box<dyn Query> =
                    Box::new(TermQuery::new(term, IndexRecordOption::Basic));
                (Occur::Should, query)
            })
            .collect();
        BooleanQuery::new(clauses)
    }
}

/// Ramène un étage, rangé du mieux noté au moins bien, **strictement** sous le dernier score du
/// précédent : le score doit dire le même ordre que la liste.
///
/// La borne se pose après la multiplication : `top * (floor / top)` s'arrondit parfois au-dessus de
/// `floor`, et un client qui trie par score faisait repasser un message incomplet devant.
fn put_under(floor: f32, stage: &mut [Hit]) {
    let Some(top) = stage.first().map(|hit| hit.score) else {
        return;
    };
    let under = floor.next_down();
    if top > under {
        let scale = under / top;
        for hit in stage {
            hit.score = (hit.score * scale).min(under);
        }
    }
}

/// `IndexReader` et `QueryParser` de tantivy n'implémentent pas `Debug`. Le workspace exige
/// `missing_debug_implementations` : on donne une empreinte utile plutôt que de lever la
/// règle.
impl std::fmt::Debug for Searcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Searcher")
            .field("documents", &self.document_count())
            .finish_non_exhaustive()
    }
}

/// La plus longue requête analysée, en caractères.
const MAX_QUERY: usize = 1_000;

/// La plus grande imbrication de parenthèses analysée.
const MAX_NESTING: usize = 8;

/// Refuse, **avant l'analyse**, ce qu'elle ne sait pas faire en un temps raisonnable.
///
/// La grammaire de tantivy relit l'opérande de tête à chaque niveau de parenthèses : le travail
/// double à chacun. Et sa descente est récursive sans limite, donc assez de parenthèses font
/// déborder la pile, ce qui arrête le processus au lieu de rendre une erreur.
///
/// Une fermante citée ou échappée ne referme rien. Plutôt que de refaire la grammaire pour le
/// savoir, dès que la requête porte de quoi citer, plus aucune fermante ne compte.
pub(super) fn refuse_costly(query: &str) -> Result<()> {
    if query.chars().nth(MAX_QUERY).is_some() {
        return Err(QueryParserError::UnsupportedQuery(format!(
            "requête trop longue, {MAX_QUERY} caractères au plus"
        ))
        .into());
    }
    let quoting = query.contains(['"', '\'', '\\', '/']);
    let mut depth = 0usize;
    for c in query.chars() {
        match c {
            '(' => depth += 1,
            ')' if !quoting => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth > MAX_NESTING {
            return Err(QueryParserError::UnsupportedQuery(format!(
                "trop de parenthèses imbriquées, {MAX_NESTING} au plus"
            ))
            .into());
        }
    }
    Ok(())
}

/// Refuse, avant l'analyse, l'étoile qui la ferait **paniquer**.
///
/// Dans la grammaire de tantivy, `champ:*` demande les messages qui ont ce champ. Une étoile seule y
/// est lue de même quand un guillemet, un crochet ou un deux-points la suit, et l'analyseur s'arrête
/// alors faute de champ : `*"`, deux caractères tapés, arrêtait le fil qui sert la recherche.
///
/// Ne passent que l'étoile qui a son champ, celle qui finit un mot ou une phrase, et celle qui borne
/// un intervalle. Dans le doute, la requête est refusée : un refus se corrige.
fn refuse_lone_star(query: &str) -> Result<()> {
    /// Ce qui, collé derrière l'étoile, en fait une étoile seule.
    const AFTER: [char; 11] = ['^', '`', ':', '{', '}', '"', '\'', '[', ']', '(', '\\'];
    // Une étoile entre guillemets n'est qu'un caractère. Savoir si elle y est demande de refaire la
    // grammaire dès qu'autre chose peut citer.
    let plain_quotes = !query.contains(['\'', '\\', '/']);
    let mut quoted = false;
    let mut open = false;
    for (at, c) in query.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '[' | '{' => open = true,
            ']' | '}' => open = false,
            _ => {}
        }
        if c != '*' || (quoted && plain_quotes) {
            continue;
        }
        let (before, after) = (&query[..at], &query[at + 1..]);
        let next = after.chars().next();
        let previous = before.chars().next_back();
        let alone = match next {
            // `*` seule vaut « tout », sauf derrière un signe et une espace.
            None | Some(')') => signed(before),
            Some(it) if it.is_whitespace() => signed(before),
            Some(it) => AFTER.contains(&it),
        };
        // Elle finit un mot, ou suit la phrase qu'elle prolonge.
        let suffix = previous.is_some_and(|it| it.is_alphanumeric() || it == '"');
        let bounds = open && !query.contains(['"', '\'', '\\', '/']);
        if alone && !suffix && !bounds && !names_a_field(before) {
            return Err(QueryParserError::SyntaxError(
                "une étoile suit un mot ou un champ".to_owned(),
            )
            .into());
        }
    }
    Ok(())
}

/// Vrai si ce qui précède finit par un signe détaché : `+ `, `- `.
fn signed(before: &str) -> bool {
    let trimmed = before.trim_end();
    trimmed.len() < before.len() && trimmed.ends_with(['+', '-'])
}

/// Vrai si ce qui précède finit par `champ:`.
fn names_a_field(before: &str) -> bool {
    before.trim_end().strip_suffix(':').is_some_and(|it| {
        it.trim_end()
            .ends_with(|c: char| c.is_alphanumeric() || c == '_')
    })
}

/// Remplace par une espace l'apostrophe droite d'une élision — celle qui suit une lettre ou un
/// chiffre —, hors de toute chaîne citée.
///
/// Dans la grammaire, l'apostrophe ouvre une chaîne. Quand la requête en porte deux, elle est
/// **acceptée** et relue de travers : `facture d'Anna pour l'eau` cherchait la phrase
/// « Anna pour l », et plus « Anna ». Le repli de [`without_apostrophes`] ne voit que les refus.
/// Une chaîne voulue commence après une espace ou un deux-points, et reste intacte.
pub(super) fn without_elisions(query: &str) -> String {
    let mut out = String::with_capacity(query.len());
    let mut chars = query.chars();
    let mut quoted: Option<char> = None;
    let mut previous = ' ';
    while let Some(c) = chars.next() {
        match (c, quoted) {
            ('\\', _) => {
                out.push(c);
                out.extend(chars.next());
            }
            ('\'', None) if previous.is_alphanumeric() => out.push(' '),
            ('"' | '\'', None) => {
                quoted = Some(c);
                out.push(c);
            }
            _ => {
                if quoted == Some(c) {
                    quoted = None;
                }
                out.push(c);
            }
        }
        previous = c;
    }
    out
}

/// Remplace chaque condition `folder:` par les messages que ces dossiers portent.
fn resolve_folders(store: &Store, ast: &mut UserInputAst) -> Result<()> {
    let leaf = match ast {
        UserInputAst::Clause(clauses) => {
            for (_, clause) in clauses {
                resolve_folders(store, clause)?;
            }
            return Ok(());
        }
        UserInputAst::Boost(inner, _) => return resolve_folders(store, inner),
        UserInputAst::Leaf(leaf) => leaf,
    };
    let (names, prefix): (Vec<&str>, bool) = match leaf.as_ref() {
        UserInputLeaf::Literal(it) if it.field_name.as_deref() == Some("folder") => {
            (vec![&it.phrase], it.prefix)
        }
        UserInputLeaf::Set {
            field: Some(field),
            elements,
        } if field == "folder" => (elements.iter().map(String::as_str).collect(), false),
        _ => return Ok(()),
    };
    let names: Vec<Vec<String>> = names.into_iter().map(words).collect();
    let folders: Vec<FolderId> = store
        .folders()?
        .into_iter()
        .filter(|folder| {
            let path = words(&folder.path);
            names.iter().any(|name| names_folder(name, prefix, &path))
        })
        .map(|folder| folder.id)
        .collect();

    let mut elements = Vec::new();
    let mut statement = store
        .connection()
        .prepare_cached("SELECT message_id FROM refs WHERE folder_id = ?1")?;
    for folder in folders {
        for id in statement.query_map([folder.0], |row| row.get::<_, i64>(0))? {
            elements.push(id?.to_string());
        }
    }
    **leaf = UserInputLeaf::Set {
        field: Some("id".to_owned()),
        elements,
    };
    Ok(())
}

/// Les mots d'un chemin ou d'une condition, découpés comme l'index découpe son texte.
fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Vrai si ces mots se suivent dans le chemin ; le dernier peut n'être qu'un début si `prefix`.
fn names_folder(name: &[String], prefix: bool, path: &[String]) -> bool {
    let Some((last, first)) = name.split_last() else {
        return false;
    };
    path.windows(name.len()).any(|window| {
        window.split_last().is_some_and(|(end, start)| {
            start == first && (end == last || (prefix && end.starts_with(last.as_str())))
        })
    })
}

/// Remplace les apostrophes par des espaces, ou rend `None` s'il n'y en avait pas.
///
/// `None` veut dire « ce refus ne vient pas d'une apostrophe » : l'appelant garde alors
/// l'erreur d'origine, parce que la saisie était une tentative de grammaire et non une phrase.
///
/// Les deux apostrophes comptent : la droite `U+0027` et la typographique `U+2019`, que les
/// claviers et les correcteurs français produisent sans qu'on le demande. N'en traiter qu'une
/// laisserait la moitié des saisies réelles se faire refuser.
///
/// Elles deviennent des **espaces** et non rien du tout : `l'achat` donne `l achat`, ce qui est
/// déjà la façon dont le texte a été découpé à l'indexation. Les coller donnerait `lachat`, un
/// mot qui n'existe dans aucun message.
fn without_apostrophes(query: &str) -> Option<String> {
    const APOSTROPHES: [char; 2] = ['\'', '\u{2019}'];
    if !query.contains(APOSTROPHES) {
        return None;
    }
    Some(
        query
            .chars()
            .map(|c| if APOSTROPHES.contains(&c) { ' ' } else { c })
            .collect(),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{Hit, Order, Searcher, put_under, refuse_lone_star, without_apostrophes};
    use crate::model::MessageId;

    #[test]
    fn a_stage_never_scores_as_high_as_the_one_above() {
        // Beaucoup de couples : l'arrondi qui dépasse n'arrive que pour certains.
        for step in 1..2_000_u16 {
            let floor = f32::from(step) * 0.0137;
            let mut stage: Vec<Hit> = [31.7_f32, 17.3, 17.3, 0.2]
                .iter()
                .map(|score| Hit {
                    id: MessageId(1),
                    score: score + f32::from(step) * 0.0311,
                })
                .collect();
            put_under(floor, &mut stage);
            assert!(stage[0].score < floor, "{floor} / {stage:?}");
            assert!(stage.is_sorted_by(|a, b| a.score >= b.score), "{stage:?}");
        }
        // Un étage déjà plus bas garde ses scores.
        let mut low = [Hit {
            id: MessageId(1),
            score: 1.0,
        }];
        put_under(2.0, &mut low);
        assert!((low[0].score - 1.0).abs() < f32::EPSILON);
        put_under(2.0, &mut []);
    }

    /// Toutes les suites de `length` morceaux de cet alphabet.
    fn typed(pieces: &[&str], length: usize, check: &mut dyn FnMut(&str)) {
        let mut at = vec![0; length];
        loop {
            check(&at.iter().map(|&it| pieces[it]).collect::<String>());
            let Some(next) = at.iter().rposition(|&it| it + 1 < pieces.len()) else {
                return;
            };
            at[next] += 1;
            at[next + 1..].fill(0);
        }
    }

    /// Une requête à moitié tapée, dans tous les ordres : un refus, ou une recherche.
    ///
    /// Le balayage appelle la recherche entière, replis compris, et rend la main à chaque fois : une
    /// panique ferait tomber le test avec elle. Sur les deux index : celui d'avant répond encore, par la
    /// seule grammaire, pendant que l'autre se construit.
    #[test]
    fn no_half_typed_query_stops_the_search() {
        let folder = tempfile::tempdir().unwrap();
        let path = camino::Utf8Path::from_path(folder.path()).unwrap();
        let (current, _) = crate::index::open_or_create_in(&path.join("neuf")).unwrap();
        let before = path.join("avant");
        crate::index::upgrade::create_former_in(&before).unwrap();
        let (former, _) = crate::index::open_or_create_in(&before).unwrap();
        let both = [&current, &former].map(|it| Searcher::open(it).unwrap());
        assert!(both[0].fields.tolerant.is_some() && both[1].fields.tolerant.is_none());

        // Le contrôle : ce que la garde écarte arrête vraiment l'analyseur.
        let stopped = std::panic::catch_unwind(|| tantivy::query_grammar::parse_query("*\""));
        assert!(stopped.is_err(), "la garde ne sert plus");

        let pieces = [
            "a", " ", "*", "\"", "'", "/", "[", "]", "{", "(", ")", ":", "+", "-", "\\", "^",
        ];
        let mut count = 0_usize;
        for length in 1..=4 {
            typed(&pieces, length, &mut |query| {
                count += 1;
                for searcher in &both {
                    let _ = searcher.search(query, 1);
                }
            });
        }
        assert!(count > 69_000);
        for query in [
            "from:*\"",
            "from: *\"",
            "a\\: *\"",
            "NOT *\"",
            "a AND *\"b\"",
            "[a TO b] *]",
            "\"[\" *]",
            "subject:(*\"a\")",
            "a^2 *\"",
            "+ * a",
            "l'eau *'",
        ] {
            for searcher in &both {
                let _ = searcher.search(query, 1);
                let _ = searcher.search_by(None, query, 1, Order::Date);
            }
        }
    }

    /// La garde ne prend pas les étoiles que la grammaire comprend.
    #[test]
    fn a_star_with_a_meaning_is_not_refused() {
        for query in [
            "*",
            "(*)",
            "* AND a",
            "fact*",
            "from:*",
            "from:* a",
            "\"bon de comm\"*",
            "\"a * b\" c",
            "\"a *\"",
            "date:[2026-01-01T00:00:00Z TO *]",
            "date:{* TO 2026-01-01T00:00:00Z}",
        ] {
            assert!(refuse_lone_star(query).is_ok(), "{query}");
        }
        for query in ["*\"", "a *\"b\"", "*:", "*[", "*]", "+ *", "l'eau *'"] {
            assert!(refuse_lone_star(query).is_err(), "{query}");
        }
    }

    #[test]
    fn an_apostrophe_becomes_a_space_and_not_nothing() {
        // `lachat` ne serait dans aucun message : c'est la seule chose que ce remplacement ne
        // doit pas faire.
        assert_eq!(
            without_apostrophes("l'achat qui m'attend").as_deref(),
            Some("l achat qui m attend")
        );
    }

    #[test]
    fn the_typographic_apostrophe_counts_too() {
        // Celle que Word, les téléphones et la moitié des sites produisent sans prévenir.
        assert_eq!(
            without_apostrophes("aujourd\u{2019}hui").as_deref(),
            Some("aujourd hui")
        );
    }

    #[test]
    fn a_query_without_an_apostrophe_is_left_alone() {
        // **Le contrôle qui protège le refus.** `subject:(` est une grammaire ratée, pas une
        // phrase : rendre `Some` ici ferait chercher le mot « subject » à quelqu'un qui a
        // voulu filtrer sur un champ, et une liste sans rapport se croit là où un refus se
        // corrige.
        assert!(without_apostrophes("subject:(").is_none());
        assert!(without_apostrophes("facture").is_none());
    }
}
