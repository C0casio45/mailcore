//! Le jeu gelé de `measure-souvenir` : retrouver un ancien message avec ce dont on se souvient.
//! **Écrit avant le moteur ; ne se retouche pas.** Une correction fait un jeu neuf, daté, et annule
//! les relevés de celui-ci : son empreinte est dans `docs/design-recherche-souvenir.md`.
//!
//! Tout est inventé. « Aujourd'hui » vaut le mardi 29 décembre 2026.

/// Une personne : nom affiché, adresse.
pub(crate) type Who = (&'static str, &'static str);

pub(crate) const ME: Who = ("Camille Perrin", "camille@perso.invalid");
const PAUL: Who = ("Paul Durand", "paul.durand@exemple.invalid");
const PAUL_L: Who = ("Paul Lemoine", "p.lemoine@atelier.invalid");
const PAUL_AVRIL: Who = ("Paul Avril", "p.avril@notaires.invalid");
const JEAN_PAUL: Who = ("Jean-Paul Aubry", "jp.aubry@exemple.invalid");
const MARTINE: Who = ("Martine Petit", "mpetit@famille.invalid");
const MARTINE_R: Who = ("Martine Roux", "roux@mairie-valbrune.invalid");
const MARTIN: Who = ("Martin Caron", "martin.caron@exemple.invalid");
const ELOISE: Who = ("Éloïse Garnier", "e.garnier@exemple.invalid");
const CLAIRE: Who = ("Claire Fontaine", "claire@fontaine.invalid");
const CLAIRE_D: Who = ("Claire Dubois", "cdubois@lycee.invalid");
const NADIA: Who = ("Nadia Benali", "nadia.benali@exemple.invalid");
const THOMAS: Who = ("Thomas Valois", "t.valois@bureau.invalid");
const KARIM: Who = ("Karim Haddad", "karim@haddad.invalid");
const SARAH: Who = ("Sarah Whitfield", "sarah.whitfield@office.invalid");
const JAMES: Who = ("James Archer", "james.archer@office.invalid");
const MAY: Who = ("May Collins", "may.collins@office.invalid");
const MAMAN: Who = ("Maman", "josiane.perrin@famille.invalid");
const BANQUE: Who = ("Banque de l'Ouest", "conseiller@banque-ouest.invalid");
const PLOMBIER: Who = ("Marc Tessier", "contact@tessier-chauffage.invalid");
const RAIL: Who = ("Rail Voyages", "billets@rail-voyages.invalid");
const VOLTA: Who = ("Volta Énergie", "factures@volta.invalid");
const SYNDIC: Who = ("Syndic des Tilleuls", "gestion@tilleuls.invalid");
const MEDECIN: Who = ("Cabinet Faure", "secretariat@cabinet-faure.invalid");
const ECOLE: Who = ("École des Ormes", "ecole@ormes.invalid");
const MARS: Who = ("Mars Confiserie", "clients@mars-confiserie.invalid");
const LISTE: Who = ("Liste Jardins", "jardins@listes.invalid");
const ASSUREUR: Who = ("Mutuelle du Lac", "sinistres@mutuelle-lac.invalid");

/// Tous, pour le courrier ordinaire et les leurres.
pub(crate) const PEOPLE: [Who; 26] = [
    PAUL, PAUL_L, PAUL_AVRIL, JEAN_PAUL, MARTINE, MARTINE_R, MARTIN, ELOISE, CLAIRE, CLAIRE_D,
    NADIA, THOMAS, KARIM, SARAH, JAMES, MAY, MAMAN, BANQUE, PLOMBIER, RAIL, VOLTA, SYNDIC, MEDECIN,
    ECOLE, MARS, ASSUREUR,
];
pub(crate) const LIST: Who = LISTE;

/// Une pièce jointe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Piece {
    Pdf,
    Image,
    Sheet,
}

/// Un message du jeu.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Mail {
    pub from: Who,
    pub to: Who,
    /// `AAAA-MM-JJ`.
    pub date: &'static str,
    pub subject: &'static str,
    pub body: &'static str,
    pub piece: Option<Piece>,
}

/// Le côté où la personne doit être.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Side {
    From,
    To,
    /// L'un ou l'autre.
    With,
}

/// Ce que la requête veut dire : ce que l'interprétation doit rendre, et ce qui distingue la cible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Meaning {
    /// La personne, telle que tapée et repliée.
    pub who: Option<(Side, &'static str)>,
    /// La période : premier jour, et lendemain du dernier. Une chaîne vide n'est pas bornée.
    pub when: Option<(&'static str, &'static str)>,
    /// `Some(None)` : une pièce, sans dire laquelle.
    pub piece: Option<Option<Piece>>,
    /// Vrai pour « envoyé par moi », faux pour « reçu ».
    pub sent: Option<bool>,
}

/// Ce que la requête éprouve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Period,
    Person,
    Attachment,
    Direction,
    Mixed,
    English,
    /// Les mots se lisent à la lettre : la cible est celle des mots seuls.
    Trap,
    /// Guillemets, champs, opérateurs : la réponse doit être la même, à l'identique.
    Exact,
}

impl Kind {
    pub(crate) const ALL: [Self; 8] = [
        Self::Period,
        Self::Person,
        Self::Attachment,
        Self::Direction,
        Self::Mixed,
        Self::English,
        Self::Trap,
        Self::Exact,
    ];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Period => "période",
            Self::Person => "personne",
            Self::Attachment => "pièce jointe",
            Self::Direction => "envoyé, reçu",
            Self::Mixed => "plusieurs à la fois",
            Self::English => "anglais",
            Self::Trap => "piège",
            Self::Exact => "exacte",
        }
    }

    /// Les requêtes où l'interprétation doit gagner.
    #[cfg(test)]
    pub(crate) const fn gains(self) -> bool {
        !matches!(self, Self::Trap | Self::Exact)
    }
}

/// Une requête, sa cible, et ce qu'elle veut dire.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Query {
    pub kind: Kind,
    pub text: &'static str,
    pub target: Mail,
    /// Pour un piège, ce qui ne doit **pas** être compris est ce qui est `None`.
    pub means: Meaning,
}

const NONE: Meaning = Meaning {
    who: None,
    when: None,
    piece: None,
    sent: None,
};

const fn when(from: &'static str, to: &'static str) -> Meaning {
    Meaning {
        when: Some((from, to)),
        ..NONE
    }
}

const fn who(side: Side, name: &'static str) -> Meaning {
    Meaning {
        who: Some((side, name)),
        ..NONE
    }
}

const fn piece(what: Option<Piece>) -> Meaning {
    Meaning {
        piece: Some(what),
        ..NONE
    }
}

impl Meaning {
    const fn on(self, from: &'static str, to: &'static str) -> Self {
        Self {
            when: Some((from, to)),
            ..self
        }
    }
    const fn with(self, what: Option<Piece>) -> Self {
        Self {
            piece: Some(what),
            ..self
        }
    }
    const fn sent(self, sent: bool) -> Self {
        Self {
            sent: Some(sent),
            ..self
        }
    }
}

const fn got(from: Who, date: &'static str, text: (&'static str, &'static str)) -> Mail {
    Mail {
        from,
        to: ME,
        date,
        subject: text.0,
        body: text.1,
        piece: None,
    }
}

const fn sent(to: Who, date: &'static str, text: (&'static str, &'static str)) -> Mail {
    Mail {
        from: ME,
        to,
        ..got(ME, date, text)
    }
}

const fn holding(mail: Mail, piece: Piece) -> Mail {
    Mail {
        piece: Some(piece),
        ..mail
    }
}

const fn q(kind: Kind, text: &'static str, target: Mail, means: Meaning) -> Query {
    Query {
        kind,
        text,
        target,
        means,
    }
}

use Kind::{Attachment, Direction, English, Exact, Mixed, Period, Person, Trap};
use Side::{From, To, With};

/// Le jeu de réglage : lisible autant qu'on veut, il sert à écrire le moteur.
#[rustfmt::skip]
pub(crate) static QUERIES: [Query; 98] = [
    // --------------------------------------------------------------------- période (18)
    q(Period, "devis toiture l'an dernier",
      got(KARIM, "2025-05-14", ("Toiture", "Voici le devis de la toiture, tuiles comprises.")),
      when("2025-01-01", "2026-01-01")),
    q(Period, "relevé en mars",
      got(BANQUE, "2026-03-09", ("Votre relevé", "Le relevé de vos comptes est disponible.")),
      when("2026-03-01", "2026-04-01")),
    q(Period, "billet de train 2024",
      got(RAIL, "2024-04-18", ("Votre voyage", "Le billet de train pour Nantes est confirmé.")),
      when("2024-01-01", "2025-01-01")),
    q(Period, "réservation gîte cet été",
      got(NADIA, "2026-07-11", ("Le gîte", "La réservation du gîte est faite pour nous six.")),
      when("2026-06-01", "2026-09-23")),
    q(Period, "ordonnance la semaine dernière",
      got(MEDECIN, "2026-12-23", ("Votre passage", "L'ordonnance est prête au secrétariat.")),
      when("2026-12-21", "2026-12-28")),
    q(Period, "convocation il y a deux ans",
      got(ECOLE, "2024-10-07", ("Conseil", "Voici la convocation au conseil de classe.")),
      when("2024-01-01", "2025-06-29")),
    q(Period, "assurance vélo en février 2023",
      got(ASSUREUR, "2023-02-20", ("Votre contrat", "L'assurance du vélo est en place.")),
      when("2023-02-01", "2023-03-01")),
    q(Period, "charges copropriété le mois dernier",
      got(SYNDIC, "2026-11-17", ("Appel de fonds", "Les charges de copropriété du trimestre.")),
      when("2026-11-01", "2026-12-01")),
    q(Period, "inscription piscine automne 2022",
      got(ECOLE, "2022-10-03", ("Sports", "L'inscription à la piscine est ouverte.")),
      when("2022-09-01", "2022-12-22")),
    q(Period, "colis perdu hiver dernier",
      got(THOMAS, "2026-01-22", ("Toujours rien", "Le colis est perdu, je relance.")),
      when("2025-12-01", "2026-03-21")),
    q(Period, "recette tarte aout 2021",
      got(MAMAN, "2021-08-08", ("Pour dimanche", "La recette de la tarte aux mirabelles.")),
      when("2021-08-01", "2021-09-01")),
    q(Period, "code portail hier",
      got(SYNDIC, "2026-12-28", ("Accès", "Le code du portail change ce soir.")),
      when("2026-12-28", "2026-12-29")),
    q(Period, "bilan sanguin depuis septembre",
      got(MEDECIN, "2026-10-15", ("Résultats", "Le bilan sanguin est normal.")),
      when("2026-09-01", "")),
    q(Period, "carte grise avant 2019",
      got(ASSUREUR, "2018-03-12", ("Véhicule", "Merci d'envoyer la carte grise.")),
      when("", "2019-01-01")),
    q(Period, "vaccin du chat au printemps",
      got(NADIA, "2026-04-21", ("Minou", "Le vaccin du chat est fait.")),
      when("2026-03-01", "2026-06-22")),
    q(Period, "mail sur le parking l'année dernière",
      got(THOMAS, "2025-09-30", ("Badge", "Le parking du sous-sol rouvre lundi.")),
      when("2025-01-01", "2026-01-01")),
    q(Period, "ramonage il y a trois mois",
      got(PLOMBIER, "2026-09-24", ("Certificat", "Le ramonage a été fait ce matin.")),
      when("2026-09-01", "2026-10-15")),
    q(Period, "loyer entre mars et mai 2022",
      got(SYNDIC, "2022-04-05", ("Quittance", "Le loyer est bien reçu.")),
      when("2022-03-01", "2022-06-01")),
    // -------------------------------------------------------------------- personne (16)
    q(Person, "facture menuisier de Paul",
      got(PAUL, "2022-06-13", ("Réglé ?", "Je te joins la facture du menuisier.")),
      who(From, "paul")),
    q(Person, "photos d'Éloïse",
      holding(got(ELOISE, "2021-07-19", ("La mer", "Les photos de la plage, enfin triées.")), Piece::Image),
      who(From, "eloise").with(Some(Piece::Image))),
    q(Person, "photos d'eloise",
      holding(got(ELOISE, "2019-05-02", ("Le baptême", "Quelques photos du baptême.")), Piece::Image),
      who(From, "eloise").with(Some(Piece::Image))),
    q(Person, "message de Martine Roux sur le stationnement",
      got(MARTINE_R, "2023-03-28", ("Votre demande", "Le stationnement devient payant rue Basse.")),
      who(From, "martine roux")),
    q(Person, "adresse du garage thomas",
      got(THOMAS, "2020-02-11", ("Voiture", "L'adresse du garage : 4 rue des Forges.")),
      who(With, "thomas")),
    q(Person, "prêt banque de l'ouest",
      got(BANQUE, "2019-11-05", ("Votre projet", "Le prêt est accordé à deux pour cent.")),
      who(With, "banque ouest")),
    q(Person, "sinistre mutuelle du lac",
      got(ASSUREUR, "2020-09-14", ("Dossier ouvert", "Votre sinistre est enregistré.")),
      who(With, "mutuelle lac")),
    q(Person, "la recette des bugnes de maman",
      got(MAMAN, "2018-12-20", ("Les bugnes", "La recette, comme promis.")),
      who(From, "maman")),
    q(Person, "horaires de Nadia",
      got(NADIA, "2023-01-16", ("Mon planning", "Mes horaires pour le trimestre.")),
      who(From, "nadia")),
    q(Person, "compromis Paul Avril",
      got(PAUL_AVRIL, "2021-04-22", ("Signature", "Le compromis est prêt à signer.")),
      who(With, "paul avril")),
    q(Person, "devoirs claire dubois",
      got(CLAIRE_D, "2022-11-08", ("Terminale B", "Les devoirs pour lundi sont en ligne.")),
      who(With, "claire dubois")),
    q(Person, "note de frais avec Thomas",
      sent(THOMAS, "2024-06-25", ("Mission de juin", "Ma note de frais, train et hôtel.")),
      who(With, "thomas")),
    q(Person, "mail du cabinet faure sur la radio",
      got(MEDECIN, "2021-01-28", ("Examen", "La radio est à faire avant jeudi.")),
      who(From, "cabinet faure")),
    q(Person, "échafaudage par Karim",
      got(KARIM, "2024-09-02", ("Chantier", "L'échafaudage arrive mardi.")),
      who(From, "karim")),
    q(Person, "covoiturage paul.durand@exemple.invalid",
      got(PAUL, "2025-02-03", ("Demain", "Covoiturage possible à sept heures.")),
      who(With, "paul.durand@exemple.invalid")),
    q(Person, "abonnement volta énergie",
      got(VOLTA, "2018-05-31", ("Bienvenue", "Votre abonnement commence demain.")),
      who(With, "volta energie")),
    // ---------------------------------------------------------------- pièce jointe (10)
    q(Attachment, "le pdf du plombier",
      holding(got(PLOMBIER, "2023-10-19", ("Suite à ma visite", "Voici le chiffrage.\r\nMarc Tessier, plombier chauffagiste")), Piece::Pdf),
      piece(Some(Piece::Pdf))),
    q(Attachment, "règlement intérieur en pièce jointe",
      holding(got(SYNDIC, "2020-01-14", ("Rappel", "Le règlement intérieur s'applique à tous.")), Piece::Pdf),
      piece(None)),
    q(Attachment, "plan du jardin avec une pj",
      holding(got(NADIA, "2022-02-26", ("Potager", "Le plan du jardin, à discuter.")), Piece::Image),
      piece(None)),
    q(Attachment, "attestation pdf",
      holding(got(ASSUREUR, "2021-06-10", ("Votre demande", "Votre attestation de responsabilité civile.")), Piece::Pdf),
      piece(Some(Piece::Pdf))),
    q(Attachment, "budget vacances excel",
      holding(got(THOMAS, "2019-04-03", ("Les comptes", "Le budget des vacances, par personne.")), Piece::Sheet),
      piece(Some(Piece::Sheet))),
    q(Attachment, "photo de la fuite",
      holding(got(NADIA, "2024-01-09", ("Cuisine", "Regarde la fuite sous l'évier.")), Piece::Image),
      piece(Some(Piece::Image))),
    q(Attachment, "bulletin scolaire fichier joint",
      holding(got(ECOLE, "2023-07-04", ("Fin d'année", "Le bulletin scolaire du troisième trimestre.")), Piece::Pdf),
      piece(None)),
    q(Attachment, "contrat de location en pdf",
      holding(got(SYNDIC, "2017-08-29", ("Emménagement", "Le contrat de location signé.")), Piece::Pdf),
      piece(Some(Piece::Pdf))),
    q(Attachment, "tableur des présences",
      holding(got(ECOLE, "2018-11-12", ("Cantine", "Les présences de la semaine.")), Piece::Sheet),
      piece(Some(Piece::Sheet))),
    q(Attachment, "faire-part en image",
      holding(got(ELOISE, "2020-06-06", ("Il est né", "Le faire-part de Gaspard.")), Piece::Image),
      piece(Some(Piece::Image))),
    // ---------------------------------------------------------------- envoyé, reçu (9)
    q(Direction, "ce que j'ai envoyé à Martine sur le terrain",
      sent(MARTINE, "2022-05-17", ("Ta question", "Le terrain fait huit cents mètres.")),
      who(To, "martine").sent(true)),
    q(Direction, "lettre de motivation que j'ai envoyée",
      sent(SARAH, "2019-09-10", ("Candidature", "Ma lettre de motivation pour le poste.")),
      NONE.sent(true)),
    q(Direction, "ma réponse à Karim pour l'acompte",
      sent(KARIM, "2024-03-05", ("Re: Travaux", "D'accord pour l'acompte de trente pour cent.")),
      who(To, "karim").sent(true)),
    q(Direction, "mail reçu de Claire Fontaine pour le violon",
      got(CLAIRE, "2020-10-21", ("Cours", "Le violon est accordé, tu peux passer.")),
      who(From, "claire fontaine").sent(false)),
    q(Direction, "ce que Thomas m'a envoyé sur le logiciel",
      got(THOMAS, "2023-05-23", ("Licence", "Le logiciel est installé sur ton poste.")),
      who(From, "thomas").sent(false)),
    q(Direction, "résiliation envoyée à volta",
      sent(VOLTA, "2021-12-01", ("Départ", "Je demande la résiliation de mon abonnement.")),
      who(To, "volta").sent(true)),
    q(Direction, "message à maman pour le train",
      sent(MAMAN, "2025-04-10", ("J'arrive", "Mon train entre en gare à midi.")),
      who(To, "maman")),
    q(Direction, "réclamation que j'ai écrite au syndic",
      sent(SYNDIC, "2023-08-16", ("Ascenseur", "Une réclamation : l'ascenseur est en panne.")),
      who(To, "syndic").sent(true)),
    q(Direction, "mes envois au notaire paul avril",
      sent(PAUL_AVRIL, "2021-05-06", ("Pièces", "Les diagnostics pour le notaire.")),
      who(With, "paul avril").sent(true)),
    // --------------------------------------------------------- plusieurs à la fois (17)
    q(Mixed, "facture de Paul l'an dernier",
      got(PAUL, "2025-10-08", ("Garage", "La facture du garage, à partager.")),
      who(From, "paul").on("2025-01-01", "2026-01-01")),
    q(Mixed, "mail de la banque en mars",
      got(BANQUE, "2026-03-24", ("Votre conseiller", "Je vous propose un rendez-vous.")),
      who(From, "banque").on("2026-03-01", "2026-04-01")),
    q(Mixed, "ce que j'ai envoyé à Martine cet été",
      sent(MARTINE, "2026-08-03", ("Nouvelles", "Tout va bien ici, les enfants nagent.")),
      who(To, "martine").on("2026-06-01", "2026-09-23").sent(true)),
    q(Mixed, "devis de karim en pdf 2023",
      holding(got(KARIM, "2023-06-20", ("Terrasse", "Le devis pour la terrasse.")), Piece::Pdf),
      who(From, "karim").on("2023-01-01", "2024-01-01").with(Some(Piece::Pdf))),
    q(Mixed, "photos de Nadia l'été dernier",
      holding(got(NADIA, "2026-08-19", ("Corse", "Les photos de la randonnée.")), Piece::Image),
      who(From, "nadia").on("2026-06-01", "2026-09-23").with(Some(Piece::Image))),
    q(Mixed, "quittance du syndic janvier 2022",
      got(SYNDIC, "2022-01-06", ("Janvier", "Votre quittance est disponible.")),
      who(From, "syndic").on("2022-01-01", "2022-02-01")),
    q(Mixed, "échange avec Thomas en 2020 sur le bureau",
      got(THOMAS, "2020-11-19", ("Déménagement", "Le bureau change d'étage.")),
      who(With, "thomas").on("2020-01-01", "2021-01-01")),
    q(Mixed, "convocation école octobre dernier",
      got(ECOLE, "2026-10-12", ("Réunion", "Une convocation pour les parents.")),
      who(With, "ecole").on("2026-10-01", "2026-11-01")),
    q(Mixed, "tout ce que Paul Lemoine m'a envoyé en 2019",
      got(PAUL_L, "2019-06-18", ("Cadres", "Les cadres sont encollés.")),
      who(From, "paul lemoine").on("2019-01-01", "2020-01-01").sent(false)),
    q(Mixed, "pièce jointe de maman noël 2023",
      holding(got(MAMAN, "2023-12-22", ("La liste", "Noël approche, voici les idées.")), Piece::Image),
      who(From, "maman").on("2023-12-01", "2024-01-07").with(None)),
    q(Mixed, "virement à Karim il y a deux mois",
      sent(KARIM, "2026-10-26", ("C'est parti", "Le virement est fait ce matin.")),
      who(To, "karim").on("2026-10-01", "2026-11-14")),
    q(Mixed, "facture volta 2021 pdf",
      holding(got(VOLTA, "2021-02-15", ("Votre facture", "La facture est jointe.")), Piece::Pdf),
      who(With, "volta").on("2021-01-01", "2022-01-01").with(Some(Piece::Pdf))),
    q(Mixed, "ordonnance renouvelée du cabinet faure avant l'été 2024",
      got(MEDECIN, "2024-02-12", ("Renouvellement", "L'ordonnance est renouvelée.")),
      who(From, "cabinet faure").on("", "2024-06-01")),
    q(Mixed, "billet de rail voyages pour lyon en juin 2025",
      got(RAIL, "2025-06-03", ("Départ", "Votre billet pour Lyon.")),
      who(From, "rail voyages").on("2025-06-01", "2025-07-01")),
    q(Mixed, "mail de claire la semaine derniere",
      got(CLAIRE, "2026-12-22", ("Répétition", "On répète samedi.")),
      who(From, "claire").on("2026-12-21", "2026-12-28")),
    q(Mixed, "ma candidature envoyée à sarah en septembre 2018",
      sent(SARAH, "2018-09-25", ("Poste", "Ma candidature pour le remplacement.")),
      who(To, "sarah").on("2018-09-01", "2018-10-01").sent(true)),
    q(Mixed, "constat mutuelle du lac 12 avril 2022",
      got(ASSUREUR, "2022-04-12", ("Accident", "Le constat est bien reçu.")),
      who(With, "mutuelle lac").on("2022-04-12", "2022-04-13")),
    // --------------------------------------------------------------------- anglais (6)
    q(English, "invoice from James last year",
      got(JAMES, "2025-03-11", ("Printing", "The invoice for the posters.")),
      who(From, "james").on("2025-01-01", "2026-01-01")),
    q(English, "contract sent to Sarah in march 2022",
      sent(SARAH, "2022-03-15", ("Signed", "The contract, signed on both pages.")),
      who(To, "sarah").on("2022-03-01", "2022-04-01").sent(true)),
    q(English, "slides from sarah last month",
      got(SARAH, "2026-11-10", ("Board", "The slides for the board.")),
      who(From, "sarah").on("2026-11-01", "2026-12-01")),
    q(English, "roadmap attachment summer 2024",
      holding(got(JAMES, "2024-07-08", ("Next steps", "The roadmap, final version.")), Piece::Pdf),
      when("2024-06-01", "2024-09-23").with(None)),
    q(English, "badge request yesterday",
      got(JAMES, "2026-12-28", ("Access", "Your badge request is approved.")),
      when("2026-12-28", "2026-12-29")),
    q(English, "notes from May Collins",
      got(MAY, "2020-05-20", ("Workshop", "My notes, sorry for the delay.")),
      who(From, "may collins")),
    // ---------------------------------------------------------------------- pièges (16)
    q(Trap, "commande barres mars",
      got(MARS, "2019-10-02", ("Votre commande", "Trois cartons de barres Mars, commande partie.")),
      NONE),
    q(Trap, "promis mais pas livré",
      got(KARIM, "2018-02-07", ("Désolé", "C'était promis mais le bois est pas livré.")),
      NONE),
    q(Trap, "le chèque a été encaissé",
      got(BANQUE, "2017-11-20", ("Opération", "Le chèque a été encaissé ce jour.")),
      NONE),
    q(Trap, "dossier 2024-118",
      got(ASSUREUR, "2022-08-30", ("Suivi", "Le dossier 2024-118 est clos.")),
      NONE),
    q(Trap, "référence 2024 du catalogue",
      got(LISTE, "2019-02-13", ("Outils", "La référence 2024 du catalogue est un sécateur.")),
      NONE),
    q(Trap, "carte de visite",
      got(THOMAS, "2020-03-10", ("Imprimeur", "La carte de visite est prête.")),
      NONE),
    q(Trap, "contrat de travail",
      got(SARAH, "2019-10-01", ("Embauche", "Votre contrat de travail à relire.")),
      NONE),
    q(Trap, "la facture de mars",
      got(VOLTA, "2023-04-03", ("Votre facture de mars", "La facture de mars est arrivée.")),
      NONE),
    q(Trap, "nos étés sont des étés chauds",
      got(MAMAN, "2017-03-15", ("Souvenirs", "Nos étés sont des étés chauds, disait papi.")),
      NONE),
    q(Trap, "place de mai",
      got(NADIA, "2022-10-10", ("Buenos Aires", "La place de Mai est magnifique.")),
      NONE),
    q(Trap, "sans pièce de rechange",
      got(PLOMBIER, "2021-09-09", ("Pompe", "Je suis sans pièce de rechange.")),
      NONE),
    q(Trap, "martin pêcheur",
      got(LISTE, "2020-04-14", ("Au bord de l'eau", "Un martin pêcheur niche ici.")),
      NONE),
    q(Trap, "rue Paul Bert",
      got(SYNDIC, "2018-06-21", ("Visite", "L'appartement est rue Paul Bert.")),
      NONE),
    q(Trap, "you may enter",
      got(JAMES, "2018-01-18", ("Gate", "You may enter by the back door.")),
      NONE),
    q(Trap, "il a envoyé sa fille",
      got(MAMAN, "2019-08-22", ("La fête", "Il a envoyé sa fille chercher le pain.")),
      NONE),
    q(Trap, "été comme hiver",
      got(LISTE, "2018-11-28", ("Vivaces", "Une vivace verte, été comme hiver.")),
      NONE),
    // --------------------------------------------------------------------- exactes (6)
    q(Exact, "\"l'an dernier\"",
      got(MARTINE, "2017-01-12", ("Bonne année", "Comme l'an dernier, on fêtera ça.")),
      NONE),
    q(Exact, "from:paul facture",
      got(PAUL, "2020-01-20", ("Compte", "Une facture de plus.")),
      NONE),
    q(Exact, "relevé AND mars",
      got(BANQUE, "2018-04-02", ("Archives", "Le relevé de mars est archivé.")),
      NONE),
    q(Exact, "photos -nadia",
      got(CLAIRE, "2018-07-30", ("Concert", "Les photos du concert.")),
      NONE),
    q(Exact, "subject:\"en mars\"",
      got(ECOLE, "2020-03-02", ("Sortie en mars", "La sortie est reportée.")),
      NONE),
    q(Exact, "+pdf +2023",
      got(THOMAS, "2023-02-02", ("Export", "Un pdf de 2023.")),
      NONE),
];

/// Le jeu **de réserve** : lu une fois, quand le moteur est fini, et rien n'est réglé dessus.
#[rustfmt::skip]
pub(crate) const RESERVE: [Query; 40] = [
    q(Period, "abonnement salle de sport l'année passée",
      got(THOMAS, "2025-01-21", ("Résolution", "Mon abonnement à la salle de sport.")),
      when("2025-01-01", "2026-01-01")),
    q(Period, "panne chaudière en janvier",
      got(PLOMBIER, "2026-01-13", ("Urgence", "La panne de la chaudière est réparée.")),
      when("2026-01-01", "2026-02-01")),
    q(Period, "carte de séjour en 2017",
      got(SARAH, "2017-05-16", ("Préfecture", "Ma carte de séjour est arrivée.")),
      when("2017-01-01", "2018-01-01")),
    q(Period, "travaux ascenseur ce mois-ci",
      got(SYNDIC, "2026-12-04", ("Information", "Les travaux de l'ascenseur commencent.")),
      when("2026-12-01", "2027-01-01")),
    q(Period, "mail à propos du permis en fevrier 2020",
      got(KARIM, "2020-02-19", ("Mairie", "Le permis est accordé.")),
      when("2020-02-01", "2020-03-01")),
    q(Period, "vélo volé il y a un an",
      got(NADIA, "2025-11-25", ("Dégoûtée", "Mon vélo est volé, je porte plainte.")),
      when("2025-01-01", "2026-06-29")),
    q(Period, "stage après 2023",
      got(ECOLE, "2024-02-05", ("Orientation", "Le stage de troisième se prépare.")),
      when("2024-01-01", "")),
    q(Period, "rendez-vous dentiste avant-hier",
      got(MEDECIN, "2026-12-27", ("Rappel", "Votre rendez-vous chez le dentiste.")),
      when("2026-12-27", "2026-12-28")),
    q(Person, "ordonnance de Claire Fontaine",
      got(CLAIRE, "2019-12-09", ("Lunettes", "Mon ordonnance, pour les verres.")),
      who(From, "claire fontaine")),
    q(Person, "le mot de passe de Karim",
      got(KARIM, "2021-10-27", ("Wifi", "Le mot de passe est sous la box.")),
      who(From, "karim")),
    q(Person, "anniversaire jean-paul",
      got(JEAN_PAUL, "2022-09-05", ("Soixante ans", "Mon anniversaire sera à la ferme.")),
      who(With, "jean paul")),
    q(Person, "dossier de James Archer",
      got(JAMES, "2021-03-18", ("Handover", "Le dossier est sur le partage.")),
      who(From, "james archer")),
    q(Person, "sortie scolaire école des ormes",
      got(ECOLE, "2019-05-24", ("Musée", "La sortie scolaire est maintenue.")),
      who(With, "ecole ormes")),
    q(Person, "travaux chez paul lemoine",
      got(PAUL_L, "2024-10-30", ("Atelier", "Les travaux de l'atelier avancent.")),
      who(With, "paul lemoine")),
    q(Attachment, "mode d'emploi pdf",
      holding(got(PLOMBIER, "2020-12-08", ("Thermostat", "Le mode d'emploi du thermostat.")), Piece::Pdf),
      piece(Some(Piece::Pdf))),
    q(Attachment, "inventaire des biens avec pièce jointe",
      holding(got(ASSUREUR, "2019-03-07", ("Dégât des eaux", "L'inventaire des biens.")), Piece::Sheet),
      piece(None)),
    q(Attachment, "les images du salon",
      holding(got(CLAIRE, "2023-11-14", ("Canapé", "Le salon, vu de la porte.")), Piece::Image),
      piece(Some(Piece::Image))),
    q(Attachment, "classeur excel des stocks",
      holding(got(THOMAS, "2022-07-12", ("Inventaire", "Les stocks au premier juillet.")), Piece::Sheet),
      piece(Some(Piece::Sheet))),
    q(Direction, "excuses que j'ai envoyées à Éloïse",
      sent(ELOISE, "2023-09-19", ("Pardon", "Toutes mes excuses pour hier.")),
      who(To, "eloise").sent(true)),
    q(Direction, "ce que j'ai écrit à la banque sur le découvert",
      sent(BANQUE, "2020-08-25", ("Frais", "Le découvert vient de votre erreur.")),
      who(To, "banque").sent(true)),
    q(Direction, "invitation reçue de Nadia",
      got(NADIA, "2018-10-16", ("Samedi", "Une invitation à la maison.")),
      who(From, "nadia").sent(false)),
    q(Direction, "mail envoyé au cabinet faure pour les analyses",
      sent(MEDECIN, "2022-12-14", ("Question", "Les analyses sont-elles utiles ?")),
      who(To, "cabinet faure").sent(true)),
    q(Mixed, "photo de maman en août 2022",
      holding(got(MAMAN, "2022-08-15", ("Au lac", "La petite sur le ponton.")), Piece::Image),
      who(From, "maman").on("2022-08-01", "2022-09-01").with(Some(Piece::Image))),
    q(Mixed, "relevé de la banque pdf l'an passé",
      holding(got(BANQUE, "2025-07-02", ("Second trimestre", "Votre relevé trimestriel.")), Piece::Pdf),
      who(From, "banque").on("2025-01-01", "2026-01-01").with(Some(Piece::Pdf))),
    q(Mixed, "réponse de Thomas sur le budget au printemps 2021",
      got(THOMAS, "2021-05-11", ("Re: Chiffres", "Le budget passe de justesse.")),
      who(From, "thomas").on("2021-03-01", "2021-06-22")),
    q(Mixed, "ce que m'a envoyé Paul Avril le 3 mai 2021",
      got(PAUL_AVRIL, "2021-05-03", ("Acte", "Le projet, pour relecture.")),
      who(From, "paul avril").on("2021-05-03", "2021-05-04").sent(false)),
    q(Mixed, "avoir volta énergie fin 2024",
      got(VOLTA, "2024-11-29", ("Trop-perçu", "Un avoir est porté à votre compte.")),
      who(With, "volta energie").on("2024-09-01", "2025-01-01")),
    q(Mixed, "mes messages à sarah l'automne dernier",
      sent(SARAH, "2026-10-06", ("Planning", "Je serai là jeudi.")),
      who(To, "sarah").on("2026-09-01", "2026-12-22").sent(true)),
    q(English, "receipt from May Collins 2023",
      got(MAY, "2023-06-07", ("Taxi", "The receipt for the taxi.")),
      who(From, "may collins").on("2023-01-01", "2024-01-01")),
    q(English, "budget spreadsheet sent to James",
      holding(sent(JAMES, "2021-08-31", ("Numbers", "The budget by quarter.")), Piece::Sheet),
      who(To, "james").with(Some(Piece::Sheet)).sent(true)),
    q(Trap, "mars attacks",
      got(LISTE, "2021-10-29", ("Ciné-club", "Mars Attacks passe vendredi.")),
      NONE),
    q(Trap, "tout a été réglé",
      got(ASSUREUR, "2019-07-17", ("Clôture", "Tout a été réglé.")),
      NONE),
    q(Trap, "billet de 2000 lires",
      got(LISTE, "2022-01-26", ("Collection", "Un billet de 2000 lires.")),
      NONE),
    q(Trap, "gardé en photo",
      got(CLAIRE, "2017-09-27", ("Affiche", "Je l'ai gardé en photo dans ma tête.")),
      NONE),
    q(Trap, "machine de guerre",
      got(LISTE, "2019-06-12", ("Lecture", "La machine de guerre antique.")),
      NONE),
    q(Trap, "claire comme de l'eau",
      got(PLOMBIER, "2022-03-23", ("Circuit", "Claire comme de l'eau de roche.")),
      NONE),
    q(Trap, "envoyé spécial",
      got(LISTE, "2018-09-13", ("Ce soir", "Envoyé spécial parle des serres.")),
      NONE),
    q(Trap, "la dernière année du bail",
      got(SYNDIC, "2024-05-15", ("Échéance", "C'est la dernière année du bail.")),
      NONE),
    q(Exact, "\"pièce jointe\"",
      got(NADIA, "2017-10-04", ("Oups", "J'ai oublié la pièce jointe.")),
      NONE),
    q(Exact, "to:martine terrain",
      sent(MARTINE, "2018-05-29", ("Clôture", "Le terrain est clos.")),
      NONE),
];
