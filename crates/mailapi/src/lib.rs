//! # mailapi
//!
//! Le contrat entre le démon et ses clients qui ne parlent pas MCP : l'UI, la CLI, et tout
//! ce qui viendra. **Ce crate est le contrat, pas le serveur** — il ne connaît aucun
//! transport et n'ouvre aucune socket. `maild` le monte sur stdio et sur HTTP
//! (`docs/ARCHITECTURE.md`).
//!
//! ## Pourquoi un crate à part de `mailmcp`
//!
//! Les deux exposent le même cœur, à deux publics qui ne veulent pas les mêmes données —
//! voir le tableau de [`dto`]. Les fusionner ferait payer à un client chaque changement
//! demandé par l'autre. Le protocole, en revanche, est le même : JSON-RPC 2.0, une seule
//! couche de sérialisation à maintenir.
//!
//! Ce crate est aussi la dépendance que les clients tirent : les mêmes types servent à
//! écrire les réponses côté démon et à les relire côté UI, ce qui fait qu'un champ renommé
//! casse à la compilation plutôt qu'à l'exécution.
//!
//! ## Lecture seule, sauf les tâches de fond
//!
//! **Aucune méthode ne touche au courrier.** Répondre, envoyer, supprimer : phase 3, et
//! toujours derrière une confirmation explicite de l'utilisateur.
//!
//! Une exception s'est ajoutée et il faut la nommer plutôt que de la laisser passer :
//! `jobs.start` **écrit**, parce qu'importer et indexer sont des écritures. Sans elle, la
//! première action de tout utilisateur — importer son profil — exigerait un shell sur la
//! machine du démon, ce qui rendrait le déploiement de référence inutilisable.
//!
//! La surface nouvelle est bornée par construction :
//!
//! - un client ne nomme **jamais** un chemin, il choisit un rang dans `jobs.sources` ;
//! - cette liste est déclarée par l'opérateur au démarrage du démon, et **vide par
//!   défaut** — sans `--profile`, aucun import n'est possible ;
//! - une tâche ne peut ni supprimer ni modifier un message : elle ajoute des contenus
//!   adressés par leur hash, reconstruit un index dérivé, ou reconstruit des fils dérivés.
//!
//! Sans le premier point, quiconque détient le jeton pourrait faire lire n'importe quel
//! fichier de la machine du démon, le ranger dans le store, puis le relire par
//! `search.query` — une lecture de fichiers arbitraires déguisée en fonctionnalité d'import.
//!
//! ## Le point d'entrée
//!
//! ```ignore
//! let response = match mailapi::jsonrpc::parse(line) {
//!     Ok(request) => match mailapi::call(&mailbox, &request.method, request.params) {
//!         Ok(result) => Response::success(id, result),
//!         Err(error) => Response::failure(id, error),
//!     },
//!     Err(error) => Response::failure(Value::Null, error),
//! };
//! ```

#![forbid(unsafe_code)]

pub mod client;
pub mod dispatch;
pub mod dto;
pub mod filename;
pub mod human;
pub mod jsonrpc;

#[cfg(feature = "token-store")]
pub mod token;

pub use dispatch::{call, method};

/// La version du contrat exposé par ce crate.
///
/// Rendue par `server.hello` pour qu'un client sache s'il peut parler à ce démon **avant**
/// d'interpréter des réponses. Elle augmente à chaque changement incompatible — un champ
/// retiré, un type modifié, une sémantique déplacée. Ajouter un champ optionnel ou une
/// méthode ne la change pas : un ancien client continue de fonctionner.
pub const PROTOCOL: u32 = 1;

/// Où un client distant dépose les octets d'une pièce jointe, avant de la désigner par son
/// contenu dans `outbox.send` ou `drafts.save`.
///
/// **Hors du JSON-RPC, et c'est le point** : une pièce de 25 Mo y ferait 34 Mo de base64, tenus en
/// mémoire des deux côtés. Ici, le corps de la requête **est** le fichier, et il coule de disque à
/// disque. Ce qui traverse est un contenu, jamais un chemin : voir [`dto::Attached`].
pub const ATTACHMENTS_PATH: &str = "/attachments";

/// La plus grosse pièce acceptée, en octets.
///
/// 100 Mio : quatre fois ce que la plupart des fournisseurs laissent passer, donc jamais ce qui
/// empêche un envoi. La borne est là pour qu'une seule requête ne remplisse pas le disque du démon.
pub const MAX_ATTACHMENT: u64 = 100 * 1024 * 1024;

/// Où un client lit les octets d'une pièce jointe d'un message reçu.
///
/// Le rang est celui de la liste que `messages.get` rend, à partir de zéro. Hors du JSON-RPC pour
/// la même raison que [`ATTACHMENTS_PATH`] : la réponse **est** le fichier.
#[must_use]
pub fn part_path(message: i64, part: usize) -> String {
    format!("/messages/{message}/attachments/{part}")
}

/// L'en-tête que le démon pose sur **toute** réponse de [`part_path`], refus compris.
///
/// Sans lui, un démon plus ancien ne se reconnaît pas : il répond `404` — comme une pièce absente
/// —, et s'il sert un front, il répond `200` avec la page d'accueil, qu'un client enregistrerait à
/// la place de la pièce.
pub const PART_HEADER: &str = "x-mailcore-attachment";
