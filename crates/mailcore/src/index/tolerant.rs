//! La forme tolérante d'un mot : sans accents, sans mots-outils, réduite à sa racine française.
//!
//! ## À côté des champs exacts, jamais à leur place
//!
//! Chaque champ interrogé a un double, écrit avec les analyseurs d'ici. L'exact reste ce qui
//! classe en premier (`super::searcher`), ce que lisent les phrases entre guillemets et les champs
//! nommés, et ce que compte le banc du critère 1.
//!
//! ## Replier **avant** de réduire
//!
//! Les règles du racineur français regardent les accents : « payée » et « payee » n'y donnent pas
//! la même racine. Replier d'abord, des deux côtés, rend « tapé sans accents » identique **par
//! construction**. Le prix : quelques terminaisons accentuées que le racineur ne reconnaît plus,
//! rattrapées par [`Trim`].
//!
//! ## Un nom de personne se replie, il ne se réduit pas
//!
//! « Martine » et « Martin » ont la même racine. L'expéditeur et les destinataires n'ont donc que
//! le repli des accents.

use tantivy::Index;
use tantivy::tokenizer::{
    AsciiFoldingFilter, Language, LowerCaser, RemoveLongFilter, SimpleTokenizer, Stemmer,
    StopWordFilter, TextAnalyzer, Token, TokenFilter, TokenStream, Tokenizer,
};

/// L'analyseur du sujet et du corps. **Le numéro fait partie du contrat** : changer une règle, ou
/// la liste des mots-outils, change ce que l'index contient, donc demande un nouveau nom — c'est à
/// lui qu'on reconnaît un index à refaire.
pub const STEMMED: &str = "mailcore-racine-1";

/// L'analyseur des personnes : le repli des accents, et rien d'autre.
pub const FOLDED: &str = "mailcore-replie-1";

/// Le plafond de l'analyseur `default` de tantivy, que les champs exacts emploient.
const LONGEST: usize = 40;

/// Les mots-outils, français et anglais, **en minuscules et avec leurs accents**.
///
/// Ils ne sont pas cherchés quand la requête a au moins un autre mot. La liste est comparée avant
/// le repli : « sûr » n'est pas « sur ». N'y entre aucun mot qui en est aussi un autre — « été »,
/// « plus », « fait » —, et c'est ce qui la sépare de celle du banc du critère 1
/// (`xtask::words`), gelée avec sa mesure.
pub const FUNCTION_WORDS: &[&str] = &[
    "à", "ai", "as", "au", "aux", "avec", "c", "ce", "ces", "cet", "cette", "d", "dans", "de",
    "des", "du", "elle", "elles", "en", "est", "et", "eux", "il", "ils", "j", "je", "l", "la",
    "le", "les", "leur", "leurs", "lui", "m", "ma", "me", "mes", "moi", "mon", "n", "ne", "nos",
    "notre", "nous", "on", "ont", "ou", "où", "par", "pas", "pour", "qu", "quand", "que", "qui",
    "quoi", "s", "sa", "se", "ses", "son", "sont", "sur", "t", "ta", "te", "tes", "toi", "ton",
    "tu", "un", "une", "vos", "votre", "vous", "y", "a", "an", "and", "are", "at", "be", "by",
    "for", "from", "i", "in", "is", "it", "my", "of", "or", "that", "the", "this", "to", "was",
    "with", "you", "your",
];

/// Vrai pour un mot-outil, donné en minuscules.
pub(super) fn is_function_word(word: &str) -> bool {
    FUNCTION_WORDS.contains(&word)
}

/// Rend les deux analyseurs disponibles à un index. **À appeler sur tout [`Index`] ouvert** : un
/// écrivain qui ne les trouve pas refuse d'indexer, un chercheur ne saurait pas réduire la requête.
pub fn register(index: &Index) {
    index.tokenizers().register(STEMMED, stemmed());
    index.tokenizers().register(FOLDED, folded());
}

fn stemmed() -> TextAnalyzer {
    TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(RemoveLongFilter::limit(LONGEST))
        .filter(LowerCaser)
        .filter(StopWordFilter::remove(
            FUNCTION_WORDS.iter().map(|word| (*word).to_owned()),
        ))
        .filter(AsciiFoldingFilter)
        .filter(Stemmer::new(Language::French))
        .filter(Trim)
        .build()
}

fn folded() -> TextAnalyzer {
    TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(RemoveLongFilter::limit(LONGEST))
        .filter(LowerCaser)
        .filter(AsciiFoldingFilter)
        .build()
}

/// Les mots que rend un analyseur.
pub(super) fn tokens(analyzer: &mut TextAnalyzer, text: &str) -> Vec<String> {
    let mut stream = analyzer.token_stream(text);
    let mut out = Vec::new();
    while stream.advance() {
        out.push(stream.token().text.clone());
    }
    out
}

/// Ce que le racineur laisse au bout d'un mot replié — voir [`trim`].
#[derive(Debug, Clone, Copy)]
struct Trim;

/// En dessous, la terminaison fait le mot : « clé », « bus », « mer ».
const SHORTEST: usize = 3;

/// Finit ce que le racineur laisse, faute d'accents ou par prudence. L'index et la saisie passent
/// tous deux par ici : un mot écourté à tort se retrouve quand même lui-même.
fn trim(word: &mut String) {
    // « payee » donne « paye », et « payer », « pai ».
    while word.len() > SHORTEST && word.ends_with('e') {
        word.pop();
    }
    // Le racineur garde l'`s` derrière une voyelle, pour « repas » ; « photos », « menus » et
    // « amis » n'y perdaient donc pas leur pluriel.
    if word.len() > SHORTEST
        && ["as", "is", "os", "us"]
            .iter()
            .any(|end| word.ends_with(end))
    {
        word.pop();
    }
    // Il ne connaît « -ère » qu'avec son accent. « boulanger » y devient « boulang », et
    // « boulangere », « boulanger ».
    if word.len() >= SHORTEST + 2 && word.ends_with("er") {
        word.truncate(word.len() - 2);
    }
    // Et il ne change l'`y` final en `i` que derrière une terminaison qu'il a reconnue.
    if word.len() >= SHORTEST && word.ends_with('y') {
        word.pop();
        word.push('i');
    }
}

impl TokenFilter for Trim {
    type Tokenizer<T: Tokenizer> = Trimmed<T>;

    fn transform<T: Tokenizer>(self, inner: T) -> Trimmed<T> {
        Trimmed(inner)
    }
}

/// Un analyseur, et [`trim`] derrière.
#[derive(Debug, Clone)]
struct Trimmed<T>(T);

impl<T: Tokenizer> Tokenizer for Trimmed<T> {
    type TokenStream<'a> = TrimmedStream<T::TokenStream<'a>>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        TrimmedStream(self.0.token_stream(text))
    }
}

#[derive(Debug)]
struct TrimmedStream<S>(S);

impl<S: TokenStream> TokenStream for TrimmedStream<S> {
    fn advance(&mut self) -> bool {
        if !self.0.advance() {
            return false;
        }
        trim(&mut self.0.token_mut().text);
        true
    }

    fn token(&self) -> &Token {
        self.0.token()
    }

    fn token_mut(&mut self) -> &mut Token {
        self.0.token_mut()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn root(word: &str) -> String {
        tokens(&mut stemmed(), word).join(" ")
    }

    #[test]
    fn a_word_typed_without_its_accents_has_the_same_root() {
        for (written, typed) in [
            ("envoyé", "envoye"),
            ("créées", "creees"),
            ("payée", "payee"),
            ("réglementaire", "reglementaire"),
            ("Noël", "noel"),
            ("élèves", "eleves"),
            ("cœur", "coeur"),
            ("mobilités", "mobilites"),
        ] {
            assert_eq!(root(written), root(typed), "{written}");
        }
    }

    #[test]
    fn the_usual_variants_share_a_root() {
        for words in [
            &["facture", "factures", "facturé", "facturer"][..],
            &["cheval", "chevaux"],
            &["payer", "payé", "payée", "payées"],
            &["envoyer", "envoyé", "envoyées", "envoi"],
            &["voisin", "voisine", "voisines"],
            &["annuler", "annulé", "annulées"],
            &["photo", "photos"],
            &["premier", "première", "premières"],
            &["boulanger", "boulangère"],
            &["bureau", "bureaux"],
            &["invoice", "invoices"],
        ] {
            let first = root(words[0]);
            assert!(!first.is_empty());
            for word in words {
                assert_eq!(root(word), first, "{word}");
            }
        }
    }

    /// Écrites le 2026-12-23 **avant d'avoir été essayées**, seuils compris : le jeu de
    /// `cargo xtask measure-tolerance` avait servi à régler le moteur.
    #[test]
    fn unseen_pairs_mostly_meet_and_unseen_strangers_mostly_do_not() {
        let kin = "demande demandes, réunion reunions, inscription inscriptions, commande commandes, \
                   livraison livraisons, école ecoles, réservation reservations, cheque chèques, \
                   impôt impots, relevé releves, médecin medecins, menu menus, vélo velos, ami amis, \
                   neveu neveux, travail travaux, hôtel hotels, hôpital hopitaux, bijou bijoux, \
                   dernier dernières, policier policière, cuisinier cuisinière, vendeur vendeuse, \
                   heureux heureuse, sportif sportive, gratuit gratuite, national nationaux, \
                   confirmer confirmé, confirmer confirmation, valider validée, payer paiement, \
                   envoyer envois, résilier résiliation, recevoir reçu, finir finissait, \
                   vendre vendu, acheter achetons, télécharger telechargez, invoice invoices, \
                   meeting meetings, order orders, payment payments, logement logements, \
                   assuré assurée";
        let strangers = "facture facteur, port porte, cour courrier, compte comte, mois moi, \
                         pays paye, mère mer, banque banquet, carte carton, train traineau, \
                         classe classique, service serviette, avion avis, vol volet, vin vingt, \
                         main maintenant, lundi lune, gare garage, conte contact, contrat contraste, \
                         cuisine cousine, dessin destin, ticket tic, loyer loi, banc banque, \
                         régime région, salle sale, port portail, note notaire, lettre lettuce, \
                         action acteur, général générateur, parent parfum, bail baignoire, \
                         commune communion, part partie, organe orange, test texte, \
                         bureau burette, vente vent, conseil consul, stage stade, maison maire, \
                         père perdre";
        let same = |pairs: &'static str, wanted: bool| -> Vec<&'static str> {
            let pairs: Vec<&str> = pairs.split(", ").map(str::trim).collect();
            assert_eq!(pairs.len(), 44);
            pairs
                .into_iter()
                .filter(|pair| {
                    let (one, other) = pair.split_once(' ').unwrap();
                    (root(one) == root(other)) == wanted
                })
                .collect()
        };
        let missed = same(kin, false);
        let confused = same(strangers, true);
        assert!(missed.len() <= 8, "manquées : {missed:?}");
        assert!(confused.len() <= 6, "confondues : {confused:?}");
    }

    #[test]
    fn different_words_keep_different_roots() {
        // Le contrôle inverse : un racineur qui réduirait tout à trois lettres passerait les deux
        // tests du dessus.
        for (one, other) in [
            ("wedding", "wednesday"),
            ("facture", "factotum"),
            ("chat", "château"),
            ("cheval", "cheveux"),
            ("livre", "libre"),
            ("clé", "clan"),
        ] {
            assert_ne!(root(one), root(other), "{one} / {other}");
        }
    }

    #[test]
    fn function_words_leave_no_token_and_their_accented_neighbours_stay() {
        assert_eq!(
            root("Le devis de la mairie est pour vous"),
            root("devis mairie")
        );
        assert!(root("sur").is_empty());
        assert!(!root("sûr").is_empty());
        assert!(!root("été").is_empty());
    }

    #[test]
    fn a_name_is_folded_and_not_reduced() {
        let mut analyzer = folded();
        assert_eq!(
            tokens(&mut analyzer, "Éloïse Martine"),
            ["eloise", "martine"]
        );
    }

    #[test]
    fn the_function_words_are_written_as_they_are_compared() {
        for word in FUNCTION_WORDS {
            assert_eq!(*word, word.to_lowercase());
        }
    }
}
