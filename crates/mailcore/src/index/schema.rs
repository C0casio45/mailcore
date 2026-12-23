//! Le schéma tantivy. Une seule définition, partagée par l'écrivain et le chercheur.
//!
//! Un désaccord entre les deux se solde par un index qui répond faux sans jamais échouer —
//! le pire mode de défaillance qui soit. D'où la définition unique et les accesseurs typés
//! plutôt que des `schema.get_field("subject")?` dispersés.
//!
//! ## Ce qui est stocké, et ce qui ne l'est pas
//!
//! Seul `id` est `STORED`. Tout le reste n'existe que sous forme de postings :
//! `docs/ARCHITECTURE.md` le dit, « on stocke les postings, pas le contenu ». Le corps se
//! relit depuis le blob, qui est la source de vérité. Dupliquer le texte dans l'index
//! doublerait l'espace disque et créerait une seconde copie à garder cohérente.

use tantivy::schema::{
    FAST, Field, FieldType, INDEXED, IndexRecordOption, STORED, Schema, SchemaBuilder, TEXT,
    TextFieldIndexing, TextOptions,
};

use super::tolerant::{FOLDED, STEMMED};

/// Les champs de l'index, résolus une fois.
#[derive(Debug, Clone, Copy)]
pub struct Fields {
    /// L'identifiant interne du message, pour retrouver ses métadonnées dans SQLite.
    pub id: tantivy::schema::Field,
    /// Le sujet, décodé.
    pub subject: tantivy::schema::Field,
    /// Le corps aplati en texte.
    pub body: tantivy::schema::Field,
    /// L'expéditeur : adresse et nom affiché.
    pub from: tantivy::schema::Field,
    /// Les destinataires : `To` et `Cc`.
    pub to: tantivy::schema::Field,
    /// Les chemins des dossiers qui référencent ce message.
    pub folder: tantivy::schema::Field,
    /// La date, en secondes Unix. `FAST` pour pouvoir trier et filtrer sans lire le document.
    pub date: tantivy::schema::Field,
    /// Les doubles tolérants, ou `None` pour un index écrit avant eux — ou par d'autres règles que
    /// les nôtres. Un tel index se lit et s'écrit comme avant : il répond, sans tolérance, jusqu'à
    /// ce que [`super::upgrade`] l'ait refait.
    pub tolerant: Option<Tolerant>,
}

/// Les champs tolérants : les quatre champs interrogés, sans accents, et réduits à leur racine pour
/// le sujet et le corps — voir [`super::tolerant`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tolerant {
    /// Le sujet.
    pub subject: Field,
    /// Le corps et le texte des pièces.
    pub body: Field,
    /// L'expéditeur, sans accents seulement.
    pub from: Field,
    /// Les destinataires, sans accents seulement.
    pub to: Field,
}

impl Tolerant {
    /// Les noms, dans l'ordre de [`Self::searched`], et l'analyseur de chacun.
    const NAMES: [(&'static str, &'static str); 4] = [
        ("subject_racine", STEMMED),
        ("body_racine", STEMMED),
        ("from_replie", FOLDED),
        ("to_replie", FOLDED),
    ];

    const fn new([subject, body, from, to]: [Field; 4]) -> Self {
        Self {
            subject,
            body,
            from,
            to,
        }
    }

    /// Les quatre, dans l'ordre de [`Fields::searched`].
    #[must_use]
    pub const fn searched(&self) -> [Field; 4] {
        [self.subject, self.body, self.from, self.to]
    }

    fn build(builder: &mut SchemaBuilder) -> Self {
        Self::new(Self::NAMES.map(|(name, analyzer)| {
            // Sans positions : aucune phrase ne s'y cherche, et elles pèsent.
            let indexing = TextFieldIndexing::default()
                .set_tokenizer(analyzer)
                .set_index_option(IndexRecordOption::WithFreqs);
            let options = TextOptions::default().set_indexing_options(indexing);
            builder.add_text_field(name, options)
        }))
    }

    /// `None` si l'un manque, ou s'il a été écrit avec un autre analyseur : des racines faites par
    /// d'autres règles ne se comparent pas aux nôtres, et l'écart ne se verrait pas.
    fn resolve(schema: &Schema) -> Option<Self> {
        let mut found = Vec::with_capacity(Self::NAMES.len());
        for (name, analyzer) in Self::NAMES {
            let field = schema.get_field(name).ok()?;
            let FieldType::Str(options) = schema.get_field_entry(field).field_type() else {
                return None;
            };
            if options.get_indexing_options()?.tokenizer() != analyzer {
                return None;
            }
            found.push(field);
        }
        found.try_into().ok().map(Self::new)
    }
}

impl Fields {
    /// Les champs qu'une requête sans champ nommé interroge : sujet, corps, expéditeur,
    /// destinataires.
    ///
    /// ## Une seule liste, et c'est ce qui la rend vraie
    ///
    /// Elle servait à deux endroits écrits séparément : le parseur de requêtes, et les questions
    /// « combien de messages portent ce mot » et « ce message porte-t-il ce mot » que pose le banc
    /// du critère 1. Tant que les deux copies disaient la même chose, le banc voyait exactement ce
    /// que la recherche voit ; le jour où un champ aurait été ajouté au parseur seulement, le banc
    /// aurait cessé de le voir sans rien dire. Une relecture contradictoire l'a relevé le
    /// 2026-09-23 — le commentaire affirmait « exact par construction », et ce n'était vrai que par
    /// coïncidence.
    #[must_use]
    pub const fn searched(&self) -> [tantivy::schema::Field; 4] {
        [self.subject, self.body, self.from, self.to]
    }
}

/// Construit le schéma et ses accesseurs.
///
/// **Les champs tolérants viennent en dernier, et tout champ futur après eux** : tantivy range un
/// champ par son numéro. Les sept premiers gardent donc le leur, et un lecteur ouvert sur l'ancien
/// index — le serveur MCP d'une session en cours — lit les segments du nouveau sans se tromper de
/// champ quand [`super::upgrade`] les met à la place.
#[must_use]
pub fn build() -> (Schema, Fields) {
    let (mut builder, mut fields) = exact();
    fields.tolerant = Some(Tolerant::build(&mut builder));
    (builder.build(), fields)
}

/// Le schéma **d'avant** les champs tolérants : pour fabriquer l'index qu'un store porte encore, et
/// le bras « avant » du banc.
#[doc(hidden)]
#[must_use]
pub fn build_former() -> (Schema, Fields) {
    let (builder, fields) = exact();
    (builder.build(), fields)
}

fn exact() -> (SchemaBuilder, Fields) {
    let mut builder = Schema::builder();

    // `id` est le seul champ stocké : c'est la clé de retour vers SQLite. `FAST` en plus de
    // `STORED` pour que la collecte n'ait pas à désérialiser un document par résultat.
    let id = builder.add_i64_field("id", INDEXED | STORED | FAST);
    let subject = builder.add_text_field("subject", TEXT);
    let body = builder.add_text_field("body", TEXT);
    let from = builder.add_text_field("from", TEXT);
    let to = builder.add_text_field("to", TEXT);
    let folder = builder.add_text_field("folder", TEXT);
    let date = builder.add_i64_field("date", INDEXED | FAST);

    (
        builder,
        Fields {
            id,
            subject,
            body,
            from,
            to,
            folder,
            date,
            tolerant: None,
        },
    )
}

/// Retrouve les accesseurs dans un schéma déjà ouvert sur le disque.
///
/// # Errors
///
/// [`crate::Error::Tantivy`] si l'index sur le disque a été écrit par une version dont le
/// schéma diffère. Refuser plutôt que deviner : un champ manquant rendrait des résultats
/// silencieusement incomplets. Les champs tolérants font exception, parce que leur absence se voit :
/// [`Fields::tolerant`].
pub fn resolve(schema: &Schema) -> crate::Result<Fields> {
    Ok(Fields {
        id: schema.get_field("id")?,
        subject: schema.get_field("subject")?,
        body: schema.get_field("body")?,
        from: schema.get_field("from")?,
        to: schema.get_field("to")?,
        folder: schema.get_field("folder")?,
        date: schema.get_field("date")?,
        tolerant: Tolerant::resolve(schema),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn the_built_schema_resolves_to_the_same_fields() {
        // Le test qui empêche l'écrivain et le chercheur de diverger.
        let (schema, built) = build();
        let resolved = resolve(&schema).expect("le schéma qu'on vient de construire");

        assert_eq!(built.id, resolved.id);
        assert_eq!(built.subject, resolved.subject);
        assert_eq!(built.body, resolved.body);
        assert_eq!(built.from, resolved.from);
        assert_eq!(built.to, resolved.to);
        assert_eq!(built.folder, resolved.folder);
        assert_eq!(built.date, resolved.date);
        assert!(built.tolerant.is_some());
        assert_eq!(built.tolerant, resolved.tolerant);
    }

    #[test]
    fn a_former_index_resolves_without_its_tolerant_fields_and_keeps_its_numbers() {
        let (former, old) = build_former();
        let resolved = resolve(&former).expect("un index d'avant se lit encore");
        assert!(resolved.tolerant.is_none());

        // Ce qui permet à un lecteur ouvert sur l'ancien index de lire les segments du nouveau.
        let (_, new) = build();
        assert_eq!(old.searched(), new.searched());
        assert_eq!(
            [old.id, old.folder, old.date],
            [new.id, new.folder, new.date]
        );
    }

    #[test]
    fn roots_made_by_other_rules_are_not_ours() {
        let (mut builder, _) = exact();
        for (name, _) in Tolerant::NAMES {
            let indexing = TextFieldIndexing::default().set_tokenizer("mailcore-racine-99");
            builder.add_text_field(name, TextOptions::default().set_indexing_options(indexing));
        }
        assert!(resolve(&builder.build()).unwrap().tolerant.is_none());
    }

    #[test]
    fn only_the_identifier_is_stored() {
        // Si un champ texte devenait `STORED`, l'index doublerait de taille sans raison.
        let (schema, _) = build();
        for (field, entry) in schema.fields() {
            let stored = entry.is_stored();
            let is_id = entry.name() == "id";
            assert_eq!(
                stored,
                is_id,
                "champ {} ({field:?}) : stocké = {stored}",
                entry.name()
            );
        }
    }

    #[test]
    fn a_schema_missing_a_field_is_refused() {
        let mut builder = Schema::builder();
        builder.add_i64_field("id", INDEXED | STORED | FAST);
        assert!(resolve(&builder.build()).is_err());
    }
}
