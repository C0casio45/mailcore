//! IMAP → store. **La moisson lit ; seuls deux gestes de l'utilisateur écrivent chez le serveur.**
//!
//! ## Ce que ce crate écrit côté serveur, et ce qu'il n'écrira jamais
//!
//! La phase 2 l'interdisait entièrement — `docs/PHASE-2.md` :
//!
//! > Lire, oui ; écrire dans la boîte d'un fournisseur, non. Un bug de sync qui supprime du
//! > courrier chez Gmail n'est pas rattrapable, et cette phase est précisément celle où les
//! > bugs de sync se trouvent.
//!
//! Deux exceptions sont venues depuis, chacune avec sa file d'intentions dans le store, sa
//! vérification de `UIDVALIDITY` avant toute écriture, et ses tests contre `mailfake` :
//!
//! - **le drapeau `\Seen`** (2026-09-09) — [`sync::push_seen`] ;
//! - **le déplacement d'un message** (`docs/design-deplacement.md`) — [`moves`] : `UID MOVE`, ou
//!   `UID COPY` puis `\Deleted` et `UID EXPUNGE` sur nos seuls UID, et `CREATE` pour un dossier
//!   que l'utilisateur a demandé de créer.
//!
//! **Il ne supprime rien.** Ni `EXPUNGE`, ni `CLOSE` — qui purgent tout ce qu'un autre client a
//! marqué supprimé —, ni `DELETE` de boîte : le client n'a aucune méthode pour les envoyer, et un
//! test lit le journal du faux serveur pour s'en assurer. « Supprimer », pour l'utilisateur, c'est
//! déplacer vers la corbeille.
//!
//! La conséquence technique reste [`Client::examine`] pour la moisson : la boîte est ouverte en
//! lecture seule, ce qui rend l'écriture impossible au niveau du protocole et non au niveau de
//! notre discipline. Une boîte n'est rouverte en `SELECT` que si elle a une poussée en attente,
//! au dernier moment et pour elle seule.
//!
//! ## Ce que la moisson garantit
//!
//! **Idempotence.** Passer deux fois sur le même dossier n'écrit rien la seconde fois. Ce
//! n'est pas un mécanisme ajouté : l'adressage par contenu de `mailcore` fait qu'un blob déjà
//! présent n'est pas réécrit, et `remote_uids` a une clé primaire.
//!
//! **Aucune perte sur coupure.** L'écriture se fait par lots transactionnels. Une coupure au
//! milieu perd le lot en cours, jamais ceux d'avant, et la reprise repart de ce qui est validé
//! — pas du début.
//!
//! **Rien d'indexé par numéro de séquence.** Un numéro de séquence change dès qu'un message
//! est purgé. Seul l'UID est stable, et `mailfake` a une panne exprès pour qu'un client qui
//! l'oublierait échoue en test.
//!
//! ## Les deux chemins de moisson
//!
//! | Ce que le serveur offre | Comment on moissonne |
//! |---|---|
//! | `CONDSTORE` activé, `HIGHESTMODSEQ` connu | `UID FETCH 1:* (FLAGS) (CHANGEDSINCE n)` — seuls les changements |
//! | rien de tout ça | `UID FETCH <derniers>:*` pour le neuf, plus une comparaison des UID connus |
//!
//! Le deuxième chemin **doit être exercé en test**, et c'est pour ça que `mailfake` sait
//! annoncer `CONDSTORE` puis le refuser : un repli qu'on n'exécute jamais n'existe pas, et
//! celui-là ne s'exécuterait qu'un jour de panne.

#![forbid(unsafe_code)]

pub mod client;
pub mod error;
pub mod headers;
pub mod moves;
pub mod mutf7;
mod refused;
pub mod sasl;
pub mod sent;
pub mod sync;
pub mod tls;

pub use client::{
    Client, Fetched, LINE_LIMIT, MESSAGE_LIMIT, MailboxStatus, Resynced, Selected, Timed,
};
pub use error::{Error, Result, Unreached};
pub use moves::{MovesReport, push_account};
pub use sync::{
    AccountReport, Credential, Discovered, Enabled, Plan, Report, discover, enable, harvest,
    harvest_watched, sync_account, sync_account_over,
};
pub use tls::connect;
