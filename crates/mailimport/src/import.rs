//! Le job d'import : du profil Thunderbird vers le store.
//!
//! ## Ce qu'il garantit
//!
//! - **Aucune écriture dans le profil.** Les fichiers sont ouverts en lecture, un par un,
//!   streamés. Critère 7, vérifiable par `cargo xtask profile-diff`.
//! - **Aucun mbox entier en mémoire.** Un tampon de message réutilisé, un tampon de lecture
//!   d'un mégaoctet. Critère 3.
//! - **Un message illisible n'interrompt jamais l'import.** Un profil de 10 Gio contient du
//!   MIME cassé ; s'arrêter au premier serait la garantie de ne jamais finir. Ce qui ne se
//!   parse pas est stocké quand même, avec des métadonnées dégradées, et compté.
//! - **Reprenable.** Relancer un import sur un store déjà rempli n'ajoute rien : le blob
//!   existe, le message existe, la référence existe. Tout est idempotent par construction,
//!   parce que tout est adressé par contenu.
//!
//! ## Ce qu'il ne fait pas
//!
//! Pas de threading : `messages.thread_id` reste `NULL`, une passe séparée le remplira
//! (étape 5). Pas d'indexation plein texte : elle relira les blobs, pas le profil.
//!
//! ## Le compromis sur `has_attachments`
//!
//! L'import n'analyse que les **en-têtes** (`mime::headers_and_type`). Décoder l'arbre MIME de 10 Gio
//! pour compter des pièces jointes coûterait plusieurs fois le prix de l'import et ferait
//! peser sur le critère 3 des corps décodés dont personne n'a besoin ici. `has_attachments`
//! est donc déduit du `Content-Type` — une heuristique, corrigée à l'indexation plein texte,
//! qui elle lit vraiment les corps.

use std::io::{BufRead, BufReader, Read as _};

use mail_parser::MimeHeaders;
use mailcore::{BlobHash, FolderId, MessageFlags, NewMessage, Progress, Store};

use crate::mbox::{Mangling, MboxReader};
use crate::mozilla;
use crate::tree;
use crate::{Error, Result};

/// Tampon de lecture par fichier.
const READ_BUFFER: usize = 1024 * 1024;

/// Messages par transaction d'écriture.
///
/// La lecture du mbox, l'analyse et les blobs se font **hors** de la transaction : elle ne porte
/// que des lignes, donc quelques centièmes de seconde. Un verrou tenu pendant la lecture faisait
/// attendre tous les autres écrivains du store, et le facteur renonce au bout de cinq secondes
/// (`busy_timeout`) : un message parti restait alors affiché comme douteux.
const BATCH: usize = 500;

/// Réglages d'un import.
#[derive(Debug, Clone)]
pub struct ImportOptions {
    /// Racine du profil Thunderbird à lire.
    pub profile: std::path::PathBuf,
    /// Convention de dés-échappement. `mboxrd` est le bon défaut pour Thunderbird —
    /// vérifiable avec `cargo xtask profile-probe`.
    pub mangling: Mangling,
    /// Ne rien écrire : lit tout, compte tout, ne touche pas au store.
    pub dry_run: bool,
    /// Importer aussi les comptes de flux RSS.
    ///
    /// **Faux par défaut, et c'est un choix de périmètre.** mailcore est un client mail
    /// (`docs/VISION.md`) ; les articles d'un agrégateur ne sont pas du courrier, et sur le
    /// profil réel un seul dossier de flux porte **15 881 références** — 15,5 % de tout le
    /// store — d'articles supprimés qui noieraient la liste et l'index plein texte.
    ///
    /// Ignorer par défaut, mais jamais en silence : le bilan d'import compte ce qui a été
    /// écarté, et ce drapeau le récupère.
    pub include_feeds: bool,
    /// Importer aussi les répertoires de comptes que `prefs.js` ne déclare pas.
    ///
    /// **Faux par défaut.** Thunderbird ne supprime pas les mbox d'un compte retiré de sa
    /// configuration : ils restent sur le disque indéfiniment. Ce n'est pas du courrier
    /// vivant, ce sont les restes d'un compte que l'utilisateur a enlevé.
    ///
    /// Sur le profil de référence, deux répertoires sont dans ce cas et l'un porte **15 881
    /// messages** — 15,5 % du volume — entièrement dans une corbeille. Les importer noierait
    /// la liste et l'index avec du courrier que personne ne cherche.
    ///
    /// Sans aucune déclaration lisible, rien n'est écarté : voir `MboxFile::declared`.
    pub include_orphans: bool,
}

impl ImportOptions {
    /// Réglages par défaut pour un profil donné.
    #[must_use]
    pub fn new(profile: impl Into<std::path::PathBuf>) -> Self {
        Self {
            profile: profile.into(),
            mangling: Mangling::MboxRd,
            dry_run: false,
            include_feeds: false,
            include_orphans: false,
        }
    }
}

/// Ce qu'un import a fait, et ce qu'il a laissé derrière.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportStats {
    /// Dossiers parcourus.
    pub folders: u64,
    /// Dossiers de flux RSS écartés.
    ///
    /// Comptés pour que l'exclusion par défaut ne soit jamais silencieuse.
    pub feed_folders_skipped: u64,
    /// Dossiers de comptes orphelins écartés — non déclarés dans `prefs.js`.
    ///
    /// Comptés pour la même raison : écarter sans le dire serait une perte de données
    /// déguisée en fonctionnalité.
    pub orphan_folders_skipped: u64,
    /// Fichiers qu'on n'a pas pu ouvrir.
    pub unreadable_files: u64,
    /// Messages lus dans les mbox, tous cas confondus.
    pub messages_read: u64,
    /// Messages ignorés parce que marqués supprimés non compactés (`0x0008`).
    pub expunged: u64,
    /// Contenus stockés pour la première fois : un blob créé, une ligne `messages`.
    pub blobs_created: u64,
    /// Contenus déjà présents. **C'est la mesure de la dédup** (critère 6).
    pub duplicates: u64,
    /// Références créées — une par couple (message, dossier).
    pub refs_created: u64,
    /// Références déjà présentes : un import relancé sur le même profil.
    pub refs_existing: u64,
    /// Messages dont les en-têtes n'ont pas pu être analysés. Stockés quand même.
    pub degraded: u64,
    /// Messages dont un en-tête coûtait trop cher à analyser. Importés sur le début de ce champ et
    /// sur les autres.
    pub costly: u64,
    /// Messages sans en-tête `Date` exploitable.
    pub undated: u64,
    /// Fichiers abandonnés en cours de lecture sur une erreur du lecteur.
    pub aborted_files: u64,
    /// Messages au-delà du plafond de taille, sautés. Le reste de leur dossier est lu.
    pub oversized: u64,
    /// Répertoires, ou entrées de répertoire, que le parcours du profil n'a pas pu lire.
    pub unreadable_dirs: u64,
    /// Dossiers rangés en maildir, que l'import ne sait pas lire.
    pub maildir_folders: u64,
    /// Comptes de courrier que Thunderbird range hors du profil.
    pub accounts_elsewhere: u64,
    /// Messages laissés parce qu'ils finissaient un fichier modifié pendant sa lecture : rien ne
    /// dit qu'ils étaient entiers.
    pub unfinished: u64,
    /// Messages dont Thunderbird n'a que les en-têtes. Importés tels quels.
    pub partial: u64,
    /// Octets RFC 5322 stockés, avant compression.
    pub raw_bytes: u64,
    /// Octets réellement écrits sur le disque, après compression et dédup.
    pub stored_bytes: u64,
    /// Octets que la dédup a évité d'écrire.
    pub deduplicated_bytes: u64,
}

impl ImportStats {
    /// Part des messages qui étaient des doublons, en pourcentage.
    #[must_use]
    pub fn dedup_ratio(&self) -> f64 {
        let considered = self.blobs_created + self.duplicates;
        if considered == 0 {
            return 0.0;
        }
        (self.duplicates as f64 / considered as f64) * 100.0
    }

    /// Ce que l'import a laissé de côté, une phrase par motif. Vide quand il n'a rien laissé.
    ///
    /// Composé ici, pour que la commande et le démon disent la même chose : une exclusion
    /// silencieuse serait une perte de données déguisée en fonctionnalité.
    #[must_use]
    pub fn reserves(&self) -> Vec<String> {
        let mut said = phrases(&[
            (
                self.feed_folders_skipped,
                "dossier(s) de flux RSS écarté(s)",
            ),
            (
                self.orphan_folders_skipped,
                "dossier(s) de comptes absents de Thunderbird écarté(s)",
            ),
        ]);
        said.extend(self.shortfalls());
        said
    }

    /// La part de [`Self::reserves`] que personne n'a demandée.
    #[must_use]
    pub fn shortfalls(&self) -> Vec<String> {
        phrases(&[
            (self.unreadable_files, "dossier(s) illisible(s)"),
            (
                self.aborted_files,
                "dossier(s) abandonné(s) en cours de lecture",
            ),
            (self.oversized, "message(s) trop gros, sauté(s)"),
            (
                self.unreadable_dirs,
                "emplacement(s) du profil illisible(s)",
            ),
            (
                self.maildir_folders,
                "dossier(s) au format maildir, que mailcore ne lit pas",
            ),
            (
                self.accounts_elsewhere,
                "compte(s) rangé(s) hors du profil, non importé(s)",
            ),
            (
                self.unfinished,
                "message(s) en cours d'écriture par Thunderbird, laissé(s) : relancez l'import",
            ),
            (
                self.partial,
                "message(s) dont Thunderbird n'a que les en-têtes",
            ),
        ])
    }

    /// Vrai si du courrier que l'import devait prendre manque.
    ///
    /// Les flux et les comptes retirés n'en sont pas : les écarter est ce qui a été demandé.
    #[must_use]
    pub fn is_incomplete(&self) -> bool {
        self.unreadable_files
            + self.aborted_files
            + self.oversized
            + self.unreadable_dirs
            + self.maildir_folders
            + self.accounts_elsewhere
            + self.unfinished
            > 0
    }
}

/// Une phrase par motif dont le compte n'est pas nul, chaque « (s) » accordé au compte.
fn phrases(counts: &[(u64, &str)]) -> Vec<String> {
    counts
        .iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, what)| {
            let what = what.replace("(s)", if *count > 1 { "s" } else { "" });
            format!("{count} {what}")
        })
        .collect()
}

/// Un mbox tel qu'il était à son ouverture.
///
/// Thunderbird écrit dans ces fichiers pendant qu'on les lit. Un message à moitié écrit rangé
/// aujourd'hui aurait une autre empreinte que le même, entier, à l'import suivant : les deux
/// resteraient.
struct Opened {
    file: std::fs::File,
    size: u64,
    modified: Option<std::time::SystemTime>,
}

impl Opened {
    fn new(path: &std::path::Path) -> std::io::Result<Self> {
        let file = std::fs::File::open(path)?;
        let meta = file.metadata()?;
        Ok(Self {
            size: meta.len(),
            modified: meta.modified().ok(),
            file,
        })
    }

    /// Le contenu, jusqu'à la taille relevée.
    fn reader(&self) -> MboxReader<BufReader<std::io::Take<&std::fs::File>>> {
        MboxReader::new(BufReader::with_capacity(
            READ_BUFFER,
            (&self.file).take(self.size),
        ))
    }

    /// Vrai si le fichier a bougé depuis, ou si on ne peut pas le savoir.
    fn changed(&self) -> bool {
        self.file.metadata().map_or(true, |meta| {
            meta.len() != self.size || meta.modified().ok() != self.modified
        })
    }
}

/// Importe un profil Thunderbird dans un store.
///
/// `progress` sert deux choses : suivre l'avancement en octets lus, et demander l'arrêt.
///
/// **Une interruption ne laisse rien de cassé.** Le lot en cours est validé avant de rendre
/// la main, et relancer l'import reprend le travail sans le refaire : les blobs sont adressés
/// par leur contenu et les références sont idempotentes. Un import à moitié fait est un store
/// valide contenant la moitié des messages, pas un store abîmé — c'est ce qui autorise à
/// exposer l'annulation à un client.
///
/// # Errors
///
/// [`Error::Io`] si le profil est introuvable. Une erreur sur un fichier ou un message
/// n'interrompt pas l'import : elle est comptée et journalisée.
pub fn import_profile(
    store: &Store,
    options: &ImportOptions,
    progress: &Progress,
) -> Result<ImportStats> {
    let scan = tree::scan_profile(&options.profile)?;
    let mut stats = ImportStats {
        unreadable_dirs: scan.unreadable.len() as u64,
        maildir_folders: scan.maildir,
        accounts_elsewhere: scan.elsewhere,
        ..ImportStats::default()
    };

    // L'unité est l'octet lu, pas le message : le nombre de messages n'est connu qu'une fois
    // tout lu, alors que la taille des mbox l'est dès le parcours. Une barre qui avance
    // régulièrement vaut mieux qu'une barre exacte qui n'existe pas.
    progress.set_total(scan.total_bytes);

    tracing::info!(
        folders = scan.files.len(),
        bytes = scan.total_bytes,
        dry_run = options.dry_run,
        "début de l'import"
    );

    for file in &scan.files {
        // Les flux RSS ne sont pas du courrier. Écartés par défaut, comptés toujours : une
        // exclusion silencieuse serait une perte de données déguisée en fonctionnalité.
        if file.account_kind == tree::AccountKind::Feeds && !options.include_feeds {
            stats.feed_folders_skipped += 1;
            progress.advance(file.size);
            continue;
        }

        // Un répertoire que `prefs.js` ne déclare pas est le reste d'un compte supprimé.
        // Même règle : écarté par défaut, compté toujours.
        if !file.declared && !options.include_orphans {
            stats.orphan_folders_skipped += 1;
            progress.advance(file.size);
            continue;
        }

        stats.folders += 1;

        let opened = match Opened::new(&file.path) {
            Ok(opened) => opened,
            Err(source) => {
                // Ni le nom du dossier ni son chemin : le premier est écrit par l'utilisateur,
                // le second est sous son répertoire personnel — `docs/PRIVACY.md` §8.
                tracing::warn!(%source, "dossier illisible, ignoré");
                stats.unreadable_files += 1;
                continue;
            }
        };

        let mut reader = opened.reader().with_mangling(options.mangling);

        // Une simulation n'écrit rien, donc ni compte ni dossier.
        let folder = if options.dry_run {
            None
        } else {
            let writer = store.writer()?;
            let account = writer.upsert_account(file.account_kind.as_str(), &file.account)?;
            let folder = writer.upsert_folder(account, &file.folder, file.kind)?;
            writer.commit()?;
            Some(folder)
        };
        let changed = || opened.changed();
        if !import_folder(store, folder, &mut reader, &changed, progress, &mut stats)? {
            tracing::info!(messages = stats.messages_read, "import interrompu");
            return Ok(stats);
        }
    }

    tracing::info!(
        messages = stats.messages_read,
        uniques = stats.blobs_created,
        doublons = stats.duplicates,
        "import terminé"
    );
    Ok(stats)
}

/// Un message dont le contenu est déjà rangé, et dont les lignes restent à écrire.
struct Prepared {
    blob: BlobHash,
    headers: Headers,
    size: u64,
    flags: MessageFlags,
}

/// Importe un dossier dans `folder`, ou le lit seulement si `folder` est absent. Rend faux si
/// l'import a été interrompu ; ce qui était lu est écrit.
///
/// `changed` dit si le flux a bougé depuis son ouverture : le message qui le finit est alors laissé.
fn import_folder<R: BufRead>(
    store: &Store,
    folder: Option<FolderId>,
    reader: &mut MboxReader<R>,
    changed: &dyn Fn() -> bool,
    progress: &Progress,
    stats: &mut ImportStats,
) -> Result<bool> {
    let mut message = Vec::with_capacity(64 * 1024);
    let mut batch: Vec<Prepared> = Vec::new();
    let mut whole = true;

    loop {
        match reader.read_message_into(&mut message) {
            Ok(Some(_)) => {}
            Ok(None) => break,
            // Le lecteur reprend au message suivant.
            Err(source @ Error::MessageTooLarge { .. }) => {
                tracing::warn!(dossier = folder.map(|it| it.0), %source, "message sauté");
                stats.oversized += 1;
                if progress.is_cancelled() {
                    whole = false;
                    break;
                }
                continue;
            }
            Err(source) => {
                tracing::warn!(
                    dossier = folder.map(|it| it.0),
                    %source,
                    "lecture interrompue, le reste du dossier est ignoré"
                );
                stats.aborted_files += 1;
                break;
            }
        }
        stats.messages_read += 1;
        progress.advance(message.len() as u64);

        // Vérifié par message et non par dossier : `[Gmail]/Tous les messages` fait
        // 1,4 Gio à lui seul, et une annulation qui attendrait la fin du dossier
        // n'annulerait rien pendant plusieurs minutes.
        if progress.is_cancelled() {
            whole = false;
            break;
        }

        let mozilla = mozilla::strip_in_place(&mut message);
        if mozilla.is_expunged() {
            stats.expunged += 1;
            continue;
        }
        if reader.at_end() && changed() {
            stats.unfinished += 1;
            continue;
        }
        stats.partial += u64::from(mozilla.is_partial());

        let headers = extract(&message, stats);
        let size = message.len() as u64;
        stats.raw_bytes += size;
        let Some(folder) = folder else {
            continue;
        };

        let put = store.blobs().put(&message)?;
        stats.stored_bytes += put.stored_len;
        if !put.created {
            stats.deduplicated_bytes += size;
        }
        batch.push(Prepared {
            blob: put.hash,
            headers,
            size,
            flags: mozilla.to_flags(),
        });
        if batch.len() >= BATCH {
            write(store, folder, &batch, stats)?;
            batch.clear();
        }
    }

    if let Some(folder) = folder {
        write(store, folder, &batch, stats)?;
        tracing::debug!(
            dossier = folder.0,
            messages = stats.messages_read,
            "dossier importé"
        );
    }
    Ok(whole)
}

/// Écrit les lignes d'un lot, en une transaction.
fn write(
    store: &Store,
    folder: FolderId,
    batch: &[Prepared],
    stats: &mut ImportStats,
) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    let writer = store.writer()?;
    for it in batch {
        let (id, created) = writer.insert_message(&NewMessage {
            blob: it.blob,
            rfc822_id: it.headers.message_id.as_deref(),
            date: it.headers.date,
            from_addr: &it.headers.from_addr,
            from_name: it.headers.from_name.as_deref(),
            subject: &it.headers.subject,
            size: it.size,
            has_attachments: it.headers.has_attachments,
        })?;
        if created {
            stats.blobs_created += 1;
        } else {
            stats.duplicates += 1;
        }
        if writer.insert_ref(id, folder, it.headers.date, it.flags)? {
            stats.refs_created += 1;
        } else {
            stats.refs_existing += 1;
        }
    }
    writer.commit()?;
    Ok(())
}

/// Les métadonnées qu'on tire des en-têtes d'un message.
#[derive(Debug, Default)]
struct Headers {
    message_id: Option<String>,
    date: i64,
    from_addr: String,
    from_name: Option<String>,
    subject: String,
    has_attachments: bool,
}

/// Extrait les métadonnées, sans jamais échouer.
///
/// Un message dont les en-têtes sont illisibles est stocké quand même : les octets sont la
/// source de vérité, les métadonnées ne sont qu'un index reconstructible. Perdre un message
/// parce que son `From:` est cassé serait échanger une donnée contre une colonne.
///
/// De même quand un champ coûterait trop cher à lire : les bornes sont celles de [`mailcore::mime`]. Il
/// est coupé, et son début se lit comme les autres champs.
fn extract(raw: &[u8], stats: &mut ImportStats) -> Headers {
    let (parsed, costly) = mailcore::mime::headers_and_type(raw);
    stats.costly += u64::from(costly);
    let Some(parsed) = parsed else {
        stats.degraded += 1;
        stats.undated += 1;
        return Headers {
            subject: "(en-têtes illisibles)".to_owned(),
            ..Headers::default()
        };
    };

    let date = parsed.date().map_or_else(
        || {
            stats.undated += 1;
            0
        },
        mail_parser::DateTime::to_timestamp,
    );

    let (from_addr, from_name) = sender(&parsed);

    Headers {
        message_id: parsed.message_id().map(str::to_owned),
        date,
        from_addr,
        from_name,
        subject: parsed.subject().unwrap_or_default().to_owned(),
        has_attachments: declares_attachments(&parsed),
    }
}

/// L'expéditeur, normalisé.
///
/// L'adresse passe en minuscules parce que la casse du domaine n'a aucune signification et
/// que la recherche par contact doit trouver `Plombier@Exemple.FR` en cherchant
/// `plombier@exemple.fr`. La partie locale est théoriquement sensible à la casse ; en
/// pratique aucun serveur déployé ne s'en sert, et la traiter comme telle casserait plus de
/// recherches qu'elle n'en corrigerait.
fn sender(parsed: &mail_parser::Message<'_>) -> (String, Option<String>) {
    let Some(address) = parsed.from() else {
        return (String::new(), None);
    };
    let Some(first) = address.first() else {
        return (String::new(), None);
    };

    let addr = first
        .address()
        .map(|a| a.trim().to_lowercase())
        .unwrap_or_default();
    let name = first
        .name()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_owned);

    // **Une valeur sans arobase n'est pas une adresse.** RFC 5322 : un `addr-spec` s'écrit
    // `local@domaine`. Un `From:` mal formé — une phrase sans chevrons — fait rendre cette
    // phrase par `address()`, et la ranger comme adresse a deux conséquences : la liste affiche
    // une fausse adresse, et « Répondre » produit un destinataire que tout serveur refuse.
    //
    // Elle devient donc le **nom**, et l'adresse reste vide, ce qui est la vérité : ce message
    // ne dit pas qui l'a envoyé. Trouvé par le banc du critère 1, qui a compté 15 881 messages
    // dans ce cas sur le corpus réel — **deux** valeurs distinctes, donc un seul expéditeur
    // automatique répété quinze mille fois.
    if !addr.contains('@') {
        let phrase = name.or_else(|| Some(addr).filter(|it| !it.is_empty()));
        return (String::new(), phrase);
    }

    (addr, name)
}

/// Heuristique de pièce jointe, sur le seul en-tête `Content-Type`.
///
/// `multipart/mixed` et `multipart/related` sont les types qui portent des parties
/// non textuelles. `multipart/alternative` est du texte et du HTML pour le même contenu :
/// ce n'est pas une pièce jointe, et le compter comme tel mettrait un trombone sur la
/// moitié du corpus.
fn declares_attachments(parsed: &mail_parser::Message<'_>) -> bool {
    parsed.content_type().is_some_and(|ct| {
        ct.ctype().eq_ignore_ascii_case("multipart")
            && ct
                .subtype()
                .is_some_and(|sub| sub.eq_ignore_ascii_case("mixed"))
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use camino::Utf8Path;
    use std::path::Path;

    /// Un profil synthétique : un compte IMAP, deux dossiers, le même message dans les deux.
    fn profile_with_duplicate() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let account = dir.path().join("ImapMail").join("imap.exemple.fr");
        std::fs::create_dir_all(&account).unwrap();

        let body = "From: Le Plombier <Plombier@Exemple.FR>\r\n\
                    To: moi@exemple.fr\r\n\
                    Subject: facture\r\n\
                    Date: Tue, 14 Nov 2023 22:13:20 +0000\r\n\
                    Message-ID: <facture-1@exemple.fr>\r\n\
                    \r\n\
                    Voici la facture.\r\n";

        // Le même contenu, mais des drapeaux Thunderbird différents dans chaque dossier :
        // exactement la situation Gmail que la dédup doit absorber.
        std::fs::write(
            account.join("INBOX"),
            format!("From - Tue Nov 14 22:13:20 2023\r\nX-Mozilla-Status: 0001\r\n{body}"),
        )
        .unwrap();

        let gmail = account.join("[Gmail].sbd");
        std::fs::create_dir_all(&gmail).unwrap();
        std::fs::write(
            gmail.join("Tous les messages"),
            format!("From - Tue Nov 14 22:13:20 2023\r\nX-Mozilla-Status: 0000\r\n{body}"),
        )
        .unwrap();

        dir
    }

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let store = Store::open(&root).unwrap();
        (dir, store)
    }

    /// Un flux qui écrit dans le store par une autre connexion pendant qu'on le lit, comme le
    /// facteur pendant un import.
    struct Alongside<'a> {
        input: &'a [u8],
        other: &'a Store,
        slowest: &'a std::cell::Cell<std::time::Duration>,
        refused: &'a std::cell::Cell<u32>,
    }

    impl std::io::Read for Alongside<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let started = std::time::Instant::now();
            let written = self.other.writer().and_then(|writer| {
                writer.upsert_account("local", "facteur")?;
                writer.commit()
            });
            if written.is_err() {
                self.refused.set(self.refused.get() + 1);
                // Un refus suffit à conclure, et chacun coûte cinq secondes.
                return Ok(0);
            }
            self.slowest.set(self.slowest.get().max(started.elapsed()));
            self.input.read(buffer)
        }
    }

    #[test]
    fn another_writer_is_not_kept_waiting_while_a_folder_is_read() {
        let (dir, store) = store();
        let other = Store::open(Utf8Path::from_path(dir.path()).unwrap()).unwrap();
        let writer = store.writer().unwrap();
        let account = writer.upsert_account("local", "compte").unwrap();
        let folder = writer
            .upsert_folder(account, "INBOX", mailcore::FolderKind::Inbox)
            .unwrap();
        writer.commit().unwrap();

        let mbox: String = (0..40)
            .map(|it| format!("From - d\r\nSubject: n{it}\r\n\r\ncorps {it}\r\n\r\n"))
            .collect();
        let (slowest, refused) = (std::cell::Cell::default(), std::cell::Cell::default());
        let input = Alongside {
            input: mbox.as_bytes(),
            other: &other,
            slowest: &slowest,
            refused: &refused,
        };
        let mut reader = MboxReader::new(BufReader::with_capacity(256, input));
        let mut stats = ImportStats::default();
        let progress = Progress::new();
        assert!(
            import_folder(
                &store,
                Some(folder),
                &mut reader,
                &|| false,
                &progress,
                &mut stats
            )
            .unwrap()
        );

        assert_eq!(refused.get(), 0, "un écrivain a renoncé");
        assert!(slowest.get().as_secs() < 1, "{:?}", slowest.get());
        assert_eq!(stats.refs_created, 40);
    }

    #[test]
    fn a_message_too_big_costs_only_itself_and_is_said() {
        let (_dir, store) = store();
        let writer = store.writer().unwrap();
        let account = writer.upsert_account("local", "compte").unwrap();
        let folder = writer
            .upsert_folder(account, "INBOX", mailcore::FolderKind::Inbox)
            .unwrap();
        writer.commit().unwrap();
        let mbox = format!(
            "From - d\nSubject: un\n\na\n\nFrom - d\nSubject: gros\n\n{}\n\
             From - d\nSubject: deux\n\nb\n",
            "gros\n".repeat(1_000)
        );
        let mut reader = MboxReader::new(mbox.as_bytes()).with_limit(1024);
        let mut stats = ImportStats::default();
        let progress = Progress::new();
        assert!(
            import_folder(
                &store,
                Some(folder),
                &mut reader,
                &|| false,
                &progress,
                &mut stats
            )
            .unwrap()
        );

        assert_eq!(stats.blobs_created, 2);
        assert_eq!(stats.oversized, 1);
        assert_eq!(stats.aborted_files, 0);
        assert!(stats.is_incomplete());
        assert_eq!(stats.reserves(), ["1 message trop gros, sauté"]);
        assert!(ImportStats::default().reserves().is_empty());
    }

    fn import(store: &Store, profile: &Path) -> ImportStats {
        import_profile(store, &ImportOptions::new(profile), &Progress::new()).unwrap()
    }

    #[test]
    fn the_same_message_in_two_folders_is_stored_once_and_referenced_twice() {
        // La thèse du projet, de bout en bout : profil réel en miniature, store réel.
        let profile = profile_with_duplicate();
        let (_dir, store) = store();

        let stats = import(&store, profile.path());

        assert_eq!(stats.messages_read, 2);
        assert_eq!(stats.blobs_created, 1, "le contenu a été stocké deux fois");
        assert_eq!(stats.duplicates, 1);
        assert_eq!(stats.refs_created, 2);
        assert!((stats.dedup_ratio() - 50.0).abs() < f64::EPSILON);
    }

    #[test]
    fn flags_differ_per_folder_while_the_content_is_shared() {
        let profile = profile_with_duplicate();
        let (_dir, store) = store();
        import(&store, profile.path());

        let mut seen = std::collections::HashSet::new();
        for folder in store.folders().unwrap() {
            let page = store.page(folder.id, None, 10).unwrap();
            assert_eq!(page.len(), 1);
            seen.insert(page[0].flags.contains(MessageFlags::SEEN));
        }
        assert_eq!(seen.len(), 2, "les deux dossiers ont les mêmes drapeaux");
    }

    #[test]
    fn headers_are_decoded_and_normalised() {
        let profile = profile_with_duplicate();
        let (_dir, store) = store();
        import(&store, profile.path());

        let folders = store.folders().unwrap();
        let page = store.page(folders[0].id, None, 10).unwrap();

        assert_eq!(page[0].subject, "facture");
        assert_eq!(
            page[0].from_addr, "plombier@exemple.fr",
            "l'adresse n'a pas été normalisée en minuscules"
        );
        assert_eq!(page[0].from_name.as_deref(), Some("Le Plombier"));
        assert_eq!(page[0].date, 1_700_000_000);
    }

    #[test]
    fn importing_twice_adds_nothing() {
        // Idempotence : tout est adressé par contenu, donc rejouer un import est sans effet.
        let profile = profile_with_duplicate();
        let (_dir, store) = store();

        let first = import(&store, profile.path());
        let second = import(&store, profile.path());

        assert_eq!(first.refs_created, 2);
        assert_eq!(second.refs_created, 0, "des références ont été dupliquées");
        assert_eq!(second.refs_existing, 2);
        assert_eq!(second.blobs_created, 0);
    }

    #[test]
    fn an_expunged_message_is_skipped_and_counted() {
        let dir = tempfile::tempdir().unwrap();
        let account = dir.path().join("ImapMail").join("compte");
        std::fs::create_dir_all(&account).unwrap();
        std::fs::write(
            account.join("INBOX"),
            "From - d\r\nX-Mozilla-Status: 0009\r\nSubject: supprime\r\n\r\ncorps\r\n\r\n\
             From - d\r\nX-Mozilla-Status: 0001\r\nSubject: garde\r\n\r\ncorps\r\n",
        )
        .unwrap();

        let (_store_dir, store) = store();
        let stats = import(&store, dir.path());

        assert_eq!(stats.messages_read, 2);
        assert_eq!(stats.expunged, 1);
        assert_eq!(stats.blobs_created, 1);
    }

    #[test]
    fn a_message_still_being_written_is_left_for_the_next_import() {
        let (_dir, store) = store();
        let profile = tempfile::tempdir().unwrap();
        let path = profile.path().join("Mail").join("Local Folders");
        std::fs::create_dir_all(&path).unwrap();
        let path = path.join("Inbox");
        let whole = "From - d\nSubject: un\n\na\n\nFrom - d\nSubject: deux\n\ndebut et fin\n";
        let (written, rest) = whole.split_at(whole.len() - 7);
        std::fs::write(&path, written).unwrap();

        let writer = store.writer().unwrap();
        let account = writer.upsert_account("local", "Local Folders").unwrap();
        let folder = writer
            .upsert_folder(account, "Inbox", mailcore::FolderKind::Inbox)
            .unwrap();
        writer.commit().unwrap();

        // Thunderbird finit d'écrire après l'ouverture et avant la lecture.
        let opened = Opened::new(&path).unwrap();
        let mut end = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut end, rest.as_bytes()).unwrap();
        drop(end);
        let mut stats = ImportStats::default();
        let read = import_folder(
            &store,
            Some(folder),
            &mut opened.reader(),
            &|| opened.changed(),
            &Progress::new(),
            &mut stats,
        );
        assert!(read.unwrap());
        assert_eq!((stats.blobs_created, stats.unfinished), (1, 1));
        assert!(stats.is_incomplete());

        let again = import(&store, profile.path());
        assert_eq!((again.blobs_created, again.unfinished), (1, 0));
        assert_eq!(
            store.message_count().unwrap(),
            2,
            "un message coupé est resté"
        );
    }

    #[test]
    fn a_message_reduced_to_its_headers_is_imported_and_said() {
        let dir = tempfile::tempdir().unwrap();
        let account = dir.path().join("Mail").join("compte");
        std::fs::create_dir_all(&account).unwrap();
        std::fs::write(
            account.join("Inbox"),
            "From - d\nX-Mozilla-Status: 0400\nSubject: entetes\n\n\n\
             From - d\nX-Mozilla-Status: 0001\nSubject: entier\n\ncorps\n",
        )
        .unwrap();
        let (_dir, store) = store();
        let stats = import(&store, dir.path());
        assert_eq!((stats.partial, stats.blobs_created), (1, 2));
        assert!(!stats.is_incomplete());
        assert_eq!(
            stats.reserves(),
            ["1 message dont Thunderbird n'a que les en-têtes"]
        );
    }

    #[test]
    fn what_the_scan_could_not_take_is_said() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Mail").join("compte").join("Inbox");
        std::fs::create_dir_all(folder.join("cur")).unwrap();
        std::fs::write(folder.join("cur").join("1"), "Subject: un\n\na\n").unwrap();
        std::fs::write(
            dir.path().join("prefs.js"),
            "user_pref(\"mail.account.account1.server\", \"server1\");\n\
             user_pref(\"mail.server.server1.directory-rel\", \"[ProfD]../ailleurs\");\n\
             user_pref(\"mail.server.server1.type\", \"pop3\");\n",
        )
        .unwrap();
        let (_dir, store) = store();
        let stats = import(&store, dir.path());
        assert!(stats.is_incomplete());
        assert_eq!(
            stats.reserves(),
            [
                "1 dossier au format maildir, que mailcore ne lit pas",
                "1 compte rangé hors du profil, non importé"
            ]
        );
    }

    #[test]
    fn a_message_with_broken_headers_is_stored_not_lost() {
        // Le principe : les octets sont la vérité, les métadonnées un index reconstructible.
        let dir = tempfile::tempdir().unwrap();
        let account = dir.path().join("ImapMail").join("compte");
        std::fs::create_dir_all(&account).unwrap();
        std::fs::write(
            account.join("INBOX"),
            b"From - d\r\n\xff\xfe pas des en-tetes du tout \x00\r\n",
        )
        .unwrap();

        let (_store_dir, store) = store();
        let stats = import(&store, dir.path());

        assert_eq!(stats.messages_read, 1);
        assert_eq!(stats.blobs_created, 1, "le message a été perdu");
    }

    #[test]
    fn a_message_without_a_date_is_counted() {
        let dir = tempfile::tempdir().unwrap();
        let account = dir.path().join("ImapMail").join("compte");
        std::fs::create_dir_all(&account).unwrap();
        std::fs::write(
            account.join("INBOX"),
            "From - d\r\nSubject: sans date\r\nFrom: a@b.c\r\n\r\ncorps\r\n",
        )
        .unwrap();

        let (_store_dir, store) = store();
        let stats = import(&store, dir.path());

        assert_eq!(stats.undated, 1);
        assert_eq!(stats.blobs_created, 1);
    }

    #[test]
    fn a_dry_run_writes_nothing() {
        let profile = profile_with_duplicate();
        let (_dir, store) = store();

        let mut options = ImportOptions::new(profile.path());
        options.dry_run = true;
        let stats = import_profile(&store, &options, &Progress::new()).unwrap();

        assert_eq!(stats.messages_read, 2);
        assert_eq!(stats.blobs_created, 0);
        assert_eq!(
            store.message_count().unwrap(),
            0,
            "le dry-run a écrit dans le store"
        );
        assert!(store.accounts().unwrap().is_empty(), "un compte a été créé");
        assert!(store.folders().unwrap().is_empty(), "un dossier a été créé");
    }

    #[test]
    fn importing_never_writes_into_the_profile() {
        // Critère 7, en miniature et automatisé. Le vrai relevé porte sur le profil complet.
        let profile = profile_with_duplicate();
        let before = fingerprint(profile.path());

        let (_dir, store) = store();
        import(&store, profile.path());

        assert_eq!(
            before,
            fingerprint(profile.path()),
            "le profil a été modifié"
        );
    }

    fn fingerprint(root: &Path) -> Vec<(String, u64, std::time::SystemTime)> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let meta = entry.metadata().unwrap();
                if meta.is_dir() {
                    stack.push(entry.path());
                } else {
                    out.push((
                        entry.path().to_string_lossy().into_owned(),
                        meta.len(),
                        meta.modified().unwrap(),
                    ));
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn an_empty_profile_imports_nothing_without_failing() {
        let dir = tempfile::tempdir().unwrap();
        let (_store_dir, store) = store();
        let stats = import(&store, dir.path());
        assert_eq!(stats, ImportStats::default());
    }

    #[test]
    fn a_missing_profile_is_an_error() {
        let (_dir, store) = store();
        let absent = std::path::Path::new("F:/pas/de/profil/ici");
        assert!(matches!(
            import_profile(&store, &ImportOptions::new(absent), &Progress::new()),
            Err(Error::Io { .. })
        ));
    }

    #[test]
    fn attachment_detection_does_not_flag_alternative_parts() {
        // `multipart/alternative` est du texte et du HTML pour le même contenu. Le compter
        // comme pièce jointe mettrait un trombone sur la moitié du corpus.
        let read = |raw| mailcore::mime::headers_and_type(raw).0.unwrap();
        let alternative = b"Content-Type: multipart/alternative; boundary=x\r\n\r\ncorps\r\n";
        let mixed = b"Content-Type: multipart/mixed; boundary=x\r\n\r\ncorps\r\n";

        assert!(!declares_attachments(&read(alternative)));
        assert!(declares_attachments(&read(mixed)));
    }

    /// Un `Content-Type` en soixante mille morceaux ne retient pas l'import, et le message garde
    /// tout ce que l'import en sait — son trombone compris. Celui d'après arrive aussi.
    #[test]
    fn a_content_type_too_costly_to_parse_is_imported_all_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let account = dir.path().join("ImapMail").join("imap.exemple.fr");
        std::fs::create_dir_all(&account).unwrap();
        let pieces: String = (0..60_000).map(|i| format!(" a{i}*1=b;\r\n")).collect();
        let costly = format!(
            "From: Marie <Marie@Exemple.FR>\r\n\
             Content-Type: multipart/mixed; boundary=z;\r\n{pieces} x=y\r\n\
             Subject: devis\r\n\
             Date: Tue, 14 Nov 2023 22:13:20 +0000\r\n\
             Message-ID: <devis@exemple.fr>\r\n\r\n--z--\r\n"
        );
        let next = "From: luc@exemple.fr\r\nSubject: suite\r\n\
                    Date: Tue, 14 Nov 2023 22:14:20 +0000\r\n\r\nx\r\n";
        let from = "From - Tue Nov 14 22:13:20 2023\r\n";
        std::fs::write(
            account.join("INBOX"),
            format!("{from}{costly}\r\n{from}{next}"),
        )
        .unwrap();

        let (_dir, store) = store();
        let started = mailbound::ThreadClock::start();
        let stats = import(&store, dir.path());
        assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
        assert_eq!((stats.messages_read, stats.blobs_created), (2, 2));
        assert_eq!((stats.costly, stats.degraded, stats.undated), (1, 0, 0));

        let rows = store.all_for_indexing().unwrap();
        let row = rows.iter().find(|it| it.subject == "devis").unwrap();
        let message = store.message(row.id).unwrap().unwrap();
        assert_eq!(message.from_addr, "marie@exemple.fr");
        assert_eq!(message.from_name.as_deref(), Some("Marie"));
        assert_eq!(message.date, 1_700_000_000);
        let read = extract(costly.as_bytes(), &mut ImportStats::default());
        assert_eq!(read.message_id.as_deref(), Some("devis@exemple.fr"));
        assert!(message.has_attachments);
        assert!(rows.iter().any(|it| it.subject == "suite"));
    }

    /// Le témoin : sur des messages ordinaires ou seulement mal écrits, l'import lit ce que
    /// l'analyseur seul lisait avant la borne.
    #[test]
    fn ordinary_messages_are_read_as_before_the_bound() {
        let same = |raw: &[u8]| {
            let mut stats = ImportStats::default();
            let read = extract(raw, &mut stats);
            assert_eq!(stats.costly, 0);
            let text = String::from_utf8_lossy(raw);
            let Some(alone) = mail_parser::MessageParser::default().parse_headers(raw) else {
                assert_eq!(stats.degraded, 1, "{text}");
                return false;
            };
            assert_eq!(read.message_id.as_deref(), alone.message_id(), "{text}");
            let date = alone.date().map_or(0, |it| it.to_timestamp());
            assert_eq!(read.date, date, "{text}");
            assert_eq!((read.from_addr, read.from_name), sender(&alone), "{text}");
            assert_eq!(read.subject, alone.subject().unwrap_or_default(), "{text}");
            assert_eq!(read.has_attachments, declares_attachments(&alone), "{text}");
            read.has_attachments
        };

        let head = "From: =?utf-8?q?=C3=89lo=C3=AFse?= <Eloise@Exemple.FR>\r\n\
                    Subject: =?utf-8?b?w6l0w6k=?=\r\n suite\r\n\
                    Date: Tue, 14 Nov 2023 22:13:20 +0100\r\nMessage-ID: <un@exemple.fr>\r\n";
        let mut with = 0;
        for kind in [
            "",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "Content-Type: multipart/mixed;\r\n\tboundary=\"a;b\"\r\n",
            "content-type : MULTIPART/Mixed (oui); boundary=z\r\n",
            "Content-Type: multipart/alternative; boundary=z\r\n",
            "Content-Type: multipart/related; boundary=z\r\n",
            "Content-Type: application/pdf; name*0=a; name*1=b.pdf\r\n",
            "Content-Type: multipart/mixed; boundary=\"jamais fermé\r\n",
            "Content-Type:\r\nContent-Type: multipart/mixed; boundary=z\r\n",
        ] {
            // Un corps qui parle comme un en-tête ne change rien.
            let raw = format!("{head}{kind}\r\nContent-Type: multipart/mixed\r\n\r\nx\r\n");
            with += u32::from(same(raw.as_bytes()));
            with += u32::from(same(raw.replace("\r\n", "\n").as_bytes()));
            // Le type avant les autres champs, et un message sans corps.
            same(format!("{kind}{head}\r\n").as_bytes());
            same(format!("{head}{kind}").as_bytes());
        }
        assert!(with >= 6, "les trombones attendus manquent : {with}");
        for odd in [
            "",
            "\r\n",
            "\n\nSubject: x\n\n",
            " \r\nx",
            "pas un en-tête",
            "a\r\rb: c",
        ] {
            same(odd.as_bytes());
        }
    }
}
