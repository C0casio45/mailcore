//! Archiver, mettre à la corbeille, déplacer, et annuler.
//!
//! ## L'écran n'attend rien
//!
//! La ligne quitte la liste au clic et le message suivant s'ouvre. Elle ne reste dehors que si elle
//! est **dans le reçu** du service : un refus, une coupure, un compte sans archive la remettent à sa
//! place, avec la raison.
//!
//! ## Rien n'est renvoyé d'office
//!
//! Après une coupure, on ne sait pas si le service a écrit. La liste se relit à son retour, et c'est
//! elle qui le dit.
//!
//! ## Le message suivant n'est pas lu
//!
//! Il s'ouvre sans qu'on l'ait demandé : il n'est marqué lu qu'après [`READ_AFTER`] à l'écran, ou sur
//! un geste qui le vise. Sinon, ranger dix messages en marquerait dix autres, et un filtre « une fois
//! lu » les emporterait.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use mailapi::dto;
use mailapi::filing::{
    Attention, FileParams, Filed, Item, Origin, Place, Receipt, Refusal, Role, Target, Undecided,
    Undone,
};
use mailcore::store::filing::FILE_LIMIT;

use super::{Shell, View, dates::list_date, elide, section, with_key};
use crate::filing::{Answer, Ask};
use crate::side;
use crate::spoken::Spoken as _;
use crate::theme::{self, Tone};
use crate::worker::{HOME, Request};

pub(super) const ARCHIVE_KEY: egui::Key = egui::Key::E;
pub(super) const TRASH_KEY: egui::Key = egui::Key::Delete;
pub(super) const MOVE_KEY: egui::Key = egui::Key::D;

/// Le temps à l'écran après lequel un message ouvert d'office est lu, en secondes.
const READ_AFTER: f64 = 2.0;
/// Combien de temps une annulation se redemande quand le service ne peut pas encore trancher.
const UNDO_PATIENCE: Duration = Duration::from_secs(120);
/// Le temps au moins entre deux demandes de la même annulation. Pendant une remoisson, le service en
/// écrit une marque à chaque demande, et cette écriture nous revient comme un changement du store :
/// sans ce délai, l'application se répondrait à elle-même quatre fois par seconde.
const UNDO_PACE: Duration = Duration::from_secs(2);
/// Combien de gestes Ctrl+Z peut remonter.
const KEPT: usize = 20;

const TOO_OLD: &str = "Le service mailcore doit être mis à jour pour ranger le courrier.";

/// Où va le message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Goal {
    Archive,
    Trash,
    Inbox,
    Folder { id: i64, name: String },
    Create { account: i64, path: String },
}

impl Goal {
    fn target(&self) -> Target {
        match self {
            Self::Archive => Target::Role(Role::Archive),
            Self::Trash => Target::Role(Role::Trash),
            Self::Inbox => Target::Role(Role::Inbox),
            Self::Folder { id, .. } => Target::Folder(*id),
            Self::Create { account, path } => Target::Create {
                account: *account,
                path: path.clone(),
            },
        }
    }

    /// Ce qui a été fait, une fois que le service l'a dit.
    fn said(&self) -> String {
        match self {
            Self::Archive => "Archivé".to_owned(),
            Self::Trash => "Mis à la corbeille".to_owned(),
            Self::Inbox => "Remis dans Réception".to_owned(),
            Self::Folder { name, .. } => format!("Rangé dans {name}"),
            Self::Create { path, .. } => format!("Rangé dans {path}"),
        }
    }

    fn place(&self) -> &str {
        match self {
            Self::Archive => "l'archive",
            Self::Trash => "la corbeille",
            Self::Inbox => "Réception",
            Self::Folder { name, .. } => name,
            Self::Create { path, .. } => path,
        }
    }
}

/// La liste telle qu'elle était au moment du geste : on n'y remet une ligne que si c'est la même.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Shown {
    folder: Option<i64>,
    searched: Option<(String, mailapi::souvenir::Params)>,
}

/// Ce qu'une phrase garde d'un objet.
const SUBJECT_MAX: usize = 80;

/// Ce qu'un geste a pris, tel qu'une phrase le nomme : son objet, ou leur nombre.
fn named(taken: &[Taken]) -> String {
    match taken {
        [one] => elide(&one.subject, SUBJECT_MAX),
        many => format!("{} messages", many.len()),
    }
}

/// Au milieu d'une phrase : l'objet entre guillemets.
fn quoted(taken: &[Taken]) -> String {
    match taken {
        [one] => format!("« {} »", elide(&one.subject, SUBJECT_MAX)),
        many => named(many),
    }
}

/// Un message retiré de la liste, et de quoi l'y remettre.
#[derive(Debug, Clone)]
struct Taken {
    id: i64,
    subject: String,
    shown: Shown,
    /// Sa ligne dans le dossier, s'il y était.
    row: Option<dto::Row>,
    /// Sa ligne dans la recherche, et son rang.
    found: Option<(usize, dto::Row)>,
    /// Le message était ouvert ; s'est ouvert ensuite celui-là.
    opened: bool,
    next: Option<i64>,
}

#[derive(Debug, Clone)]
struct Gesture {
    number: u64,
    goal: Goal,
    from: Origin,
    taken: Vec<Taken>,
    /// Ils avaient été choisis, et non ouverts.
    picked: bool,
    /// Le message qu'on voyait, une fois ceux-ci partis.
    open: Option<i64>,
    receipt: Vec<Receipt>,
    /// « Annuler » a été demandé avant que le reçu n'arrive.
    undo: bool,
}

/// Pourquoi une annulation n'est pas finie.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Waits {
    /// Le premier essai voyage.
    Nothing,
    Busy,
    Unseen,
    Returning,
}

#[derive(Debug)]
struct Undoing {
    gesture: Gesture,
    /// Ce qui reste à annuler.
    left: Vec<Receipt>,
    /// Les messages déjà remis.
    back: HashSet<i64>,
    since: Instant,
    in_flight: bool,
    /// La dernière demande.
    asked: Option<Instant>,
    /// Le store a changé depuis, trop tôt pour redemander : [`Shell::follow_moves`] le fera.
    owed: bool,
    waits: Waits,
}

impl Undoing {
    /// Ce qu'il reste à attendre avant de redemander.
    fn too_soon(&self) -> Duration {
        self.asked
            .map_or(Duration::ZERO, |it| UNDO_PACE.saturating_sub(it.elapsed()))
    }
}

/// Le choix d'un dossier, sous « Déplacer ».
#[derive(Debug)]
struct Choosing {
    ids: Vec<i64>,
    from: Origin,
    query: String,
    at: usize,
    /// Pourquoi on le demande, quand ce n'est pas l'utilisateur.
    reason: Option<String>,
    /// Les dossiers proposés, et leur nom.
    places: Vec<(i64, String)>,
    /// Combien d'entre eux, en tête, sont ceux où l'on a rangé en dernier.
    recent: usize,
    /// Une archive à créer dans ce compte.
    create: Option<(i64, String)>,
}

/// Un message ouvert sans qu'on l'ait demandé, pas encore lu.
#[derive(Debug, Clone, Copy)]
struct Quiet {
    id: i64,
    since: Option<f64>,
}

/// Ce que la phrase du bas propose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Offer {
    /// Annuler ce geste ; le fournisseur n'en sait rien avant tant de secondes.
    Undo { gesture: u64, hold: i64 },
    /// Aller voir ce qui n'a pas pu être rangé.
    Attention,
    /// Aller voir pourquoi le message n'est pas parti.
    Outbox,
    /// Reprendre ce brouillon, sous ce message.
    Draft { id: i64, under: Option<i64> },
    /// Reprendre celui qu'on vient de jeter.
    Thrown,
    /// Garder celui qu'on vient de jeter dans la liste : il n'est pas encore effacé.
    Tossed,
}

/// Les gestes en cours et ce qu'il en reste.
#[derive(Debug, Default)]
pub(super) struct Moving {
    last: u64,
    /// Demandés, sans réponse.
    asked: Vec<Gesture>,
    /// Faits, le plus récent à la fin.
    done: Vec<Gesture>,
    undoing: Option<Undoing>,
    choosing: Option<Choosing>,
    /// Le choix est à montrer sans qu'on ait cliqué.
    reopen: bool,
    quiet: Option<Quiet>,
    /// Le service ne connaît pas ces gestes, et ne les connaîtra pas avant d'être mis à jour : réexaminé
    /// à son retour, par [`Self::may_know_again`].
    outdated: bool,
    /// Une coupure pendant un geste : la liste est à relire au retour du service.
    pub(super) stale: bool,
    /// Ce que le fournisseur a refusé, ou qui ne part pas.
    pub(super) attention: Vec<Attention>,
    announced: std::collections::HashSet<i64>,
}

impl Moving {
    /// Un geste en cours a retiré ce message de ce dossier : une page lue avant lui ne le ramène pas.
    pub(super) fn hides(&self, folder: Option<i64>, id: i64) -> bool {
        self.asked
            .iter()
            .flat_map(|it| &it.taken)
            .any(|it| it.id == id && (folder.is_none() || it.shown.folder == folder))
    }

    /// Le service est revenu, peut-être mis à jour. Vrai s'il ne connaissait pas ces gestes : le lui
    /// redemander dira ce qu'il en est.
    pub(super) fn may_know_again(&mut self) -> bool {
        std::mem::take(&mut self.outdated)
    }

    pub(super) fn is_choosing(&self) -> bool {
        self.choosing.is_some()
    }

    /// La phrase du bas attend une fin : elle ne s'efface pas.
    pub(super) fn is_undoing(&self) -> bool {
        self.undoing.is_some()
    }

    /// Un geste sur ce message : il est lu, ou va l'être autrement.
    pub(super) fn no_longer_quiet(&mut self) {
        self.quiet = None;
    }

    pub(super) fn opened_alone(&mut self, id: i64) {
        self.quiet = Some(Quiet { id, since: None });
    }
}

/// La phrase du service, avant qu'il ait à la dire (`mailcore::store::filing`).
const LOCAL_ONLY: &str =
    "Ce message n'existe que dans mailcore : il n'est pas chez le fournisseur.";

/// La phrase d'un refus, sans ce qui s'adresse à un terminal : une option de `mail move` ne se tape
/// nulle part ici.
fn plain(reason: &str) -> &str {
    if reason.contains("--create") {
        "Ce dossier n'existe pas chez le fournisseur."
    } else if reason.contains("--") || reason.contains("mail move") {
        "Le fournisseur n'a pas fait ce rangement."
    } else {
        reason
    }
}

/// Un dossier que Gmail calcule, et où rien ne se range : ses étiquettes ordinaires n'y sont pas.
fn is_gmail_view(folder: &dto::Folder) -> bool {
    let inside = ["[Gmail]/", "[Google Mail]/"]
        .iter()
        .any(|it| folder.path.starts_with(it));
    inside && !matches!(folder.kind.as_str(), "trash" | "junk")
}

fn is_gmail_archive(folder: &dto::Folder) -> bool {
    folder.kind == "archive" && is_gmail_view(folder)
}

fn is_at(receipt: &Receipt, places: &[Place]) -> bool {
    places
        .iter()
        .any(|it| (it.message, it.folder) == (receipt.message, receipt.folder))
}

impl Shell {
    /// Le message que les gestes visent : la ligne choisie, même si elle s'ouvre encore. Archiver
    /// trois fois de suite n'attend pas trois ouvertures.
    fn aimed(&self) -> Option<i64> {
        self.selected
            .filter(|_| self.view == View::Messages && self.reader_visible())
    }

    /// Ce que les gestes visent : ce qu'on a choisi, ou le message ouvert.
    fn aims(&self) -> Vec<i64> {
        if self.is_picking() {
            self.picked().iter().map(|it| it.id).collect()
        } else {
            self.aimed().into_iter().collect()
        }
    }

    fn folder_by_id(&self, id: i64) -> Option<&dto::Folder> {
        self.folders.iter().find(|it| it.id == id)
    }

    /// Le dossier d'où part le message, quand il se sait.
    fn home_folder_of(&self, id: i64) -> Option<&dto::Folder> {
        if self.results.is_none() && self.current != Some(HOME) {
            return self.current.and_then(|it| self.folder_by_id(it));
        }
        let row = self.visible().iter().find(|it| it.id == id);
        let folder = row
            .and_then(|it| it.folder)
            .or_else(|| self.found.folder_of(id));
        if let Some(folder) = folder {
            return self.folder_by_id(folder);
        }
        // Le message ouvert nomme ses dossiers par leur chemin : ça ne désigne un compte que si un
        // seul a ce chemin.
        let message = self.message.as_ref().filter(|it| it.row.id == id)?;
        let mut all = self
            .folders
            .iter()
            .filter(|it| message.folders.iter().any(|at| at.path == it.path));
        let first = all.next()?;
        all.all(|it| it.account_id == first.account_id)
            .then_some(first)
    }

    /// Les dossiers d'où partent ces messages de la liste, chacun une fois. `None` : on ne sait pas.
    fn homes_of(&self, ids: &[i64]) -> Vec<Option<&dto::Folder>> {
        if let [id] = ids {
            return vec![self.home_folder_of(*id)];
        }
        if self.results.is_none() && self.current != Some(HOME) {
            return vec![self.current.and_then(|it| self.folder_by_id(it))];
        }
        let ids: HashSet<i64> = ids.iter().copied().collect();
        let mut found: Vec<Option<i64>> = Vec::new();
        for row in self.visible().iter().filter(|it| ids.contains(&it.id)) {
            let folder = row.folder.or_else(|| self.found.folder_of(row.id));
            if !found.contains(&folder) {
                found.push(folder);
            }
        }
        let by_id = |it: Option<i64>| it.and_then(|it| self.folder_by_id(it));
        found.into_iter().map(by_id).collect()
    }

    /// Le rôle du dossier ouvert, quand la liste en est un : l'accueil et une recherche n'en ont pas.
    fn role_here(&self) -> &str {
        match self.current {
            Some(id) if id != HOME && self.results.is_none() => {
                self.folder_by_id(id).map_or("", |it| &it.kind)
            }
            _ => "",
        }
    }

    /// Les deux premiers boutons : ranger, ou sortir de là où c'est déjà rangé.
    pub(super) fn first_goals(&self) -> &'static [(Goal, &'static str, Option<egui::Key>)] {
        static FILE: [(Goal, &str, Option<egui::Key>); 2] = [
            (Goal::Archive, "Archiver", Some(ARCHIVE_KEY)),
            (Goal::Trash, "Corbeille", Some(TRASH_KEY)),
        ];
        static BACK: [(Goal, &str, Option<egui::Key>); 1] =
            [(Goal::Inbox, "Remettre dans Réception", None)];
        match self.role_here() {
            "trash" | "junk" | "archive" => &BACK,
            _ => &FILE,
        }
    }

    /// Pourquoi ce geste ne se fait pas d'ici, avant de le demander.
    pub(super) fn refuses(&self, goal: Option<&Goal>, id: i64) -> Option<String> {
        self.refuses_all(goal, &[id])
    }

    /// De même pour plusieurs. Un geste possible pour certains se demande pour tous : le service dit
    /// lesquels restent, et pourquoi.
    fn refuses_all(&self, goal: Option<&Goal>, ids: &[i64]) -> Option<String> {
        if self.moving.outdated {
            return Some(TOO_OLD.to_owned());
        }
        if self.offline.is_some() {
            return Some("Le service mailcore ne répond pas.".to_owned());
        }
        let [id] = ids else {
            return self.refuses_lot(goal, ids);
        };
        let open = self.message.as_ref().filter(|it| it.row.id == *id);
        if open.is_some_and(|it| it.local_only) {
            return Some(LOCAL_ONLY.to_owned());
        }
        let here = self.home_folder_of(*id);
        self.refuses_from(goal, here).map(str::to_owned)
    }

    fn refuses_lot(&self, goal: Option<&Goal>, ids: &[i64]) -> Option<String> {
        if ids.is_empty() {
            return Some("Aucun message choisi.".to_owned());
        }
        // Le service refuserait tout : le dire avant garde le choix à l'écran.
        if ids.len() > FILE_LIMIT {
            return Some(format!(
                "{FILE_LIMIT} messages au plus à la fois : vous en avez choisi {}.",
                ids.len()
            ));
        }
        let homes = self.homes_of(ids);
        if goal.is_none() {
            let mut accounts = homes
                .iter()
                .flatten()
                .map(|it| (it.account_id, &it.account));
            let first = accounts.next();
            if accounts.any(|it| Some(it) != first) {
                return Some(
                    "Ces messages sont dans plusieurs comptes. Choisissez ceux d'un seul compte."
                        .to_owned(),
                );
            }
        }
        let whys: Option<Vec<&str>> = homes
            .iter()
            .map(|it| self.refuses_from(goal, *it))
            .collect();
        whys?.first().map(|it| (*it).to_owned())
    }

    fn refuses_from(
        &self,
        goal: Option<&Goal>,
        here: Option<&dto::Folder>,
    ) -> Option<&'static str> {
        let gmail = here.is_some_and(|here| {
            self.folders
                .iter()
                .any(|it| it.account_id == here.account_id && is_gmail_archive(it))
        });
        let role = self.role_here();
        Some(match goal {
            Some(Goal::Trash) if role == "trash" => {
                "Déjà dans la corbeille. mailcore n'efface rien définitivement."
            }
            Some(Goal::Archive) if role == "archive" => "Déjà archivé.",
            Some(Goal::Archive) if gmail => "L'archivage Gmail n'est pas encore disponible.",
            Some(Goal::Trash) => return None,
            _ if role == "drafts" => "Un brouillon du fournisseur ne se range pas.",
            _ if role == "archive" && here.is_some_and(is_gmail_view) => {
                "Gmail garde tout dans ce dossier : un message n'en sort pas."
            }
            None if here.is_none() => {
                "Ouvrez ce message depuis son dossier pour choisir où le ranger."
            }
            None if self.reachable_from(&[here]).is_empty() => "Ce compte n'a pas d'autre dossier.",
            _ => return None,
        })
    }

    /// Les dossiers du même compte où ces messages peuvent aller, ceux de l'utilisateur d'abord. Celui
    /// d'où ils partent n'y est pas, quand ils partent tous du même.
    fn reachable_from(&self, homes: &[Option<&dto::Folder>]) -> Vec<&dto::Folder> {
        let Some(here) = homes.iter().flatten().next() else {
            return Vec::new();
        };
        let mut found: Vec<&dto::Folder> = self
            .folders
            .iter()
            .filter(|it| it.account_id == here.account_id && it.account == here.account)
            .filter(|it| (homes.len() > 1 || it.id != here.id) && !is_gmail_view(it))
            .filter(|it| !matches!(it.kind.as_str(), "drafts" | "sent"))
            .collect();
        found.sort_by_key(|it| (it.kind != "other", it.path.to_lowercase()));
        found
    }

    fn destinations(&self, ids: &[i64]) -> Vec<(i64, String)> {
        self.reachable_from(&self.homes_of(ids))
            .into_iter()
            .map(|it| (it.id, side::full_name(it, &self.folders)))
            .collect()
    }

    /// Les mêmes, avec en tête ceux où l'on a rangé en dernier, et leur nombre. Une liste qui se lit
    /// d'un coup d'œil garde son ordre.
    fn places(&self, ids: &[i64]) -> (Vec<(i64, String)>, usize) {
        const SHORT: usize = 5;
        let mut places = self.destinations(ids);
        let account = places.first().and_then(|it| self.folder_by_id(it.0));
        let Some(account) = account.and_then(|it| it.account_id) else {
            return (places, 0);
        };
        if places.len() <= SHORT {
            return (places, 0);
        }
        let last = self.recent.of(account);
        let rank = |id: i64| last.iter().position(|it| *it == id);
        // Un tri stable : les autres gardent leur ordre.
        places.sort_by_key(|it| rank(it.0).unwrap_or(usize::MAX));
        let recent = places.iter().filter(|it| rank(it.0).is_some()).count();
        (places, recent)
    }

    /// Un dossier choisi où le courrier est bien parti se propose en tête la fois suivante.
    fn remember_place(&mut self, gesture: &Gesture) {
        let Goal::Folder { id, .. } = gesture.goal else {
            return;
        };
        if let Some(account) = self.folder_by_id(id).and_then(|it| it.account_id) {
            self.recent.used(account, id);
        }
    }

    /// Le geste, d'un bouton ou d'une touche.
    pub(super) fn file_aimed(&mut self, goal: Goal) {
        let ids = self.aims();
        let Some(first) = ids.first() else {
            return;
        };
        if let Some(why) = self.refuses_all(Some(&goal), &ids) {
            self.say(Tone::Attention, why);
            return;
        }
        let from = self.origin_of(*first);
        self.file(&ids, from, goal);
    }

    fn origin_of(&self, id: i64) -> Origin {
        let listed = self.visible().iter().any(|it| it.id == id);
        match self.current {
            _ if self.results.is_some() || !listed => Origin::Anywhere,
            Some(HOME) => Origin::Inboxes,
            Some(folder) => Origin::Folder(folder),
            None => Origin::Anywhere,
        }
    }

    fn file(&mut self, ids: &[i64], from: Origin, goal: Goal) {
        let asked = self.moving.asked.iter().flat_map(|it| &it.taken);
        let asked: HashSet<i64> = asked.map(|it| it.id).collect();
        let ids: Vec<i64> = ids
            .iter()
            .copied()
            .filter(|it| !asked.contains(it))
            .collect();
        if ids.is_empty() {
            return;
        }
        let picked = self.is_picking();
        let taken = self.take_out(&ids);
        self.moving.last += 1;
        let number = self.moving.last;
        self.worker.ask(Request::Moves(Ask::File {
            gesture: number,
            params: FileParams {
                items: ids.iter().map(|id| Item { id: *id, from }).collect(),
                to: goal.target(),
                hold: true,
            },
        }));
        self.moving.asked.push(Gesture {
            number,
            goal,
            from,
            taken,
            picked,
            open: self.selected,
            receipt: Vec::new(),
            undo: false,
        });
    }

    pub(super) fn shown_now(&self) -> Shown {
        Shown {
            folder: self.current,
            searched: self.results.is_some().then(|| {
                let asked = self.found.said.asked.clone();
                (self.searched.clone(), asked)
            }),
        }
    }

    /// Retire les lignes. Le message ouvert cède la place au suivant ; à défaut, à celui du dessus.
    /// Après un choix de plusieurs, rien ne s'ouvre : on ne lisait pas.
    fn take_out(&mut self, ids: &[i64]) -> Vec<Taken> {
        let shown = self.shown_now();
        let picked = self.is_picking();
        let gone: HashSet<i64> = ids.iter().copied().collect();
        let opened = self.selected.filter(|it| gone.contains(it));
        // Le rang du suivant, une fois ceux-ci retirés.
        let rank = opened
            .and_then(|id| self.visible().iter().position(|it| it.id == id))
            .map(|at| {
                let before = &self.visible()[..at];
                before.iter().filter(|it| !gone.contains(&it.id)).count()
            });
        let mut subjects: HashMap<i64, String> = self
            .visible()
            .iter()
            .chain(&self.thread)
            .chain(self.message.as_ref().map(|it| &it.row))
            .filter(|it| gone.contains(&it.id))
            .map(|it| (it.id, it.subject.clone()))
            .collect();
        let mut rows: HashMap<i64, dto::Row> = HashMap::new();
        if self.rows.iter().any(|it| gone.contains(&it.id)) {
            self.spans.forget();
            let all = std::mem::take(&mut self.rows).into_iter();
            let (out, kept): (Vec<_>, Vec<_>) = all.partition(|it| gone.contains(&it.id));
            self.rows = kept;
            self.count(&out, false);
            rows.extend(out.into_iter().map(|it| (it.id, it)));
        }
        let mut found: HashMap<i64, (usize, dto::Row)> = HashMap::new();
        if let Some(all) = self.results.take() {
            let mut kept = Vec::with_capacity(all.len());
            for (at, row) in all.into_iter().enumerate() {
                if gone.contains(&row.id) {
                    found.insert(row.id, (at, row));
                } else {
                    kept.push(row);
                }
            }
            self.show_results(kept);
        }
        let mut next = None;
        if picked {
            self.stop_picking();
            if opened.is_some() {
                self.close_message();
                self.left_at = None;
            }
        } else if opened.is_some() {
            next = rank.and_then(|at| {
                let rows = self.visible();
                rows.get(at).or(rows.last()).map(|it| it.id)
            });
            self.open_after(next);
        }
        ids.iter()
            .map(|id| Taken {
                id: *id,
                subject: subjects.remove(id).unwrap_or_default(),
                shown: shown.clone(),
                row: rows.remove(id),
                found: found.remove(id),
                opened: !picked && opened == Some(*id),
                next,
            })
            .collect()
    }

    fn open_after(&mut self, next: Option<i64>) {
        match next {
            Some(next) => {
                self.reveal = Some(next);
                self.follow_focus = self.row_focused;
                self.open_quietly(next);
            }
            None => {
                self.close_message();
                self.left_at = None;
            }
        }
    }

    /// Les compteurs suivent les lignes tout de suite ; la relecture qui vient fait foi.
    fn count(&mut self, rows: &[dto::Row], back: bool) {
        let here = self.current.filter(|it| *it != HOME);
        let mut folders = std::mem::take(&mut self.folders);
        for row in rows {
            let folder = row.folder.or(here);
            let Some(it) = folders.iter_mut().find(|it| Some(it.id) == folder) else {
                continue;
            };
            let unread = u64::from(row.unread);
            if back {
                it.total += 1;
                it.unread += unread;
            } else {
                it.total = it.total.saturating_sub(1);
                it.unread = it.unread.saturating_sub(unread);
            }
        }
        self.know_folders(folders);
        // L'accueil relit tout quand il a grandi de plus que ce qui est arrivé : ce geste n'est pas
        // une arrivée.
        if self.current == Some(HOME) {
            self.count_home();
        }
    }

    /// Remet les lignes à leur place, si la liste est toujours celle d'où elles viennent. Vrai si la
    /// première y est.
    fn put_back(&mut self, taken: &[Taken]) -> bool {
        let Some(first) = taken.first() else {
            return false;
        };
        let now = self.shown_now();
        if now.folder == first.shown.folder {
            let there: HashSet<i64> = self.rows.iter().map(|it| it.id).collect();
            let back = taken.iter().filter_map(|it| it.row.as_ref());
            let back: Vec<dto::Row> = back.filter(|it| !there.contains(&it.id)).cloned().collect();
            let key = |it: &dto::Row| (it.date, it.id);
            for row in &back {
                let at = self.rows.partition_point(|it| key(it) > key(row));
                // Au-delà de ce qui est chargé, la page à venir l'apportera.
                if at < self.rows.len() || self.exhausted || self.cursor.is_none() {
                    self.spans.forget();
                    self.rows.insert(at, row.clone());
                }
            }
            if !back.is_empty() {
                self.count(&back, true);
            }
        }
        if now == first.shown
            && taken.iter().any(|it| it.found.is_some())
            && let Some(mut rows) = self.results.take()
        {
            let there: HashSet<i64> = rows.iter().map(|it| it.id).collect();
            let back = taken.iter().filter_map(|it| it.found.as_ref());
            let mut back: Vec<&(usize, dto::Row)> =
                back.filter(|it| !there.contains(&it.1.id)).collect();
            // Dans l'ordre d'avant : chaque rang compte ceux d'au-dessus.
            back.sort_by_key(|it| it.0);
            for (at, row) in back {
                rows.insert((*at).min(rows.len()), row.clone());
            }
            self.show_results(rows);
        }
        now == first.shown && self.visible().iter().any(|it| it.id == first.id)
    }

    /// Le geste n'a rien fait : la ligne revient, et le message aussi si l'on n'a rien ouvert depuis.
    fn give_back(&mut self, taken: &[Taken]) {
        let listed = self.put_back(taken);
        let Some(opened) = taken.iter().find(|it| it.opened) else {
            return;
        };
        let untouched = self.selected == opened.next && self.view == View::Messages;
        if listed && untouched && !self.is_picking() {
            self.reveal = Some(opened.id);
            self.open_quietly(opened.id);
        }
    }

    /// Le service a le dernier mot sur la liste et sur ses compteurs.
    pub(super) fn reread(&mut self) {
        self.worker.ask(Request::Folders);
        if let Some(id) = self.current {
            self.reload_folder(id);
        }
    }

    /// Le service a répondu à un geste.
    pub(super) fn absorb_moves(&mut self, answer: Answer) {
        match answer {
            Answer::Filed { gesture, filed } => self.filed(gesture, *filed),
            Answer::Undone { gesture, undone } => self.undone(gesture, *undone),
            Answer::Attention(found) => self.attend(found),
            Answer::Cancelled(it) => {
                if !it.copy_may_exist.is_empty() {
                    self.say(
                        Tone::Attention,
                        "Laissé où il était. Une copie peut rester dans l'autre dossier.",
                    );
                }
                self.ask_attention();
                self.reread();
            }
            Answer::Retried(it) => {
                // Partie entre-temps, ou retirée : la liste relue le dira.
                if !it.retried.is_empty() {
                    self.say(Tone::Info, "Le rangement est relancé.");
                }
                self.ask_attention();
            }
            Answer::Failed {
                ask,
                message,
                transport,
                unread,
                outdated,
            } => {
                self.moving.outdated |= outdated;
                if transport || unread {
                    self.maybe_moved(*ask, &message, transport);
                } else {
                    self.not_moved(*ask, &message);
                }
            }
        }
    }

    fn filed(&mut self, number: u64, filed: Filed) {
        let Some(at) = self.moving.asked.iter().position(|it| it.number == number) else {
            return;
        };
        let mut gesture = self.moving.asked.remove(at);
        let mine: HashSet<i64> = gesture.taken.iter().map(|it| it.id).collect();
        gesture.receipt = filed.receipt;
        gesture.receipt.retain(|it| mine.contains(&it.message));
        let went: HashSet<i64> = gesture.receipt.iter().map(|it| it.message).collect();
        let (went, stayed): (Vec<Taken>, Vec<Taken>) = std::mem::take(&mut gesture.taken)
            .into_iter()
            .partition(|it| went.contains(&it.id));
        // Un autre exemplaire reste où il était : la ligne aussi.
        let mut remains: HashSet<i64> = filed.elsewhere.iter().map(|it| it.message).collect();
        remains.extend(filed.refused.iter().map(|it| it.message));
        remains.extend(filed.undecided.iter().flat_map(|it| &it.messages));
        let refused = filed.refused.into_iter().next();
        let undecided = filed.undecided.into_iter().next();
        let why = refused.as_ref().map(|it| plain(&it.reason).to_owned());
        let why = why.or_else(|| undecided.as_ref().map(|it| plain(&it.reason).to_owned()));
        if went.is_empty() {
            self.give_back(&stayed);
            self.reread();
            let named = named(&stayed);
            match undecided {
                Some(it) if refused.is_none() || stayed.len() == 1 => {
                    self.say(
                        Tone::Attention,
                        format!("Pas rangé : {named}. {}", plain(&it.reason)),
                    );
                    self.ask_where(&gesture, &stayed, &it);
                }
                _ => {
                    let why = why.map(|it| format!(" {it}")).unwrap_or_default();
                    self.say(Tone::Failed, format!("Pas rangé : {named}.{why}"));
                    self.keep_picked(&gesture, &stayed);
                }
            }
            return;
        }
        let mut said = format!("{} : {}", gesture.goal.said(), named(&went));
        let mut tone = Tone::Done;
        if stayed.is_empty() && went.len() == 1 {
            let stays = filed.elsewhere.first().map(|it| {
                let account = self
                    .folder_by_id(it.folder)
                    .map_or("un autre compte", |it| {
                        self.names.short(it.account_id, &it.account)
                    });
                format!(". L'exemplaire reçu sur {account} reste")
            });
            let why = why.map(|it| format!(". Un autre exemplaire reste : {it}"));
            if let Some(more) = why.or(stays) {
                said.push_str(&more);
                tone = Tone::Attention;
            }
        } else if !stayed.is_empty() {
            let left = super::plural(stayed.len(), "n'a pas bougé", "n'ont pas bougé");
            let why = why.map(|it| format!(" : {it}")).unwrap_or_default();
            said.push_str(&format!(". {left}{why}"));
            tone = Tone::Attention;
        }
        let kept: Vec<Taken> = went
            .iter()
            .filter(|it| remains.contains(&it.id))
            .cloned()
            .collect();
        if stayed.is_empty() && went.len() > 1 && !kept.is_empty() {
            let left = super::plural(
                kept.len(),
                "reste aussi dans un autre dossier",
                "restent aussi dans un autre dossier",
            );
            said.push_str(&format!(". {left}"));
            tone = Tone::Attention;
        }
        if !kept.is_empty() || !stayed.is_empty() {
            self.put_back(&kept);
            self.put_back(&stayed);
            self.reread();
        }
        gesture.taken = went;
        self.remember_place(&gesture);
        self.say(tone, said);
        self.offer = Some(Offer::Undo {
            gesture: number,
            hold: filed.hold,
        });
        let undo = gesture.undo;
        let picked = gesture.clone();
        self.moving.done.push(gesture);
        if self.moving.done.len() > KEPT {
            self.moving.done.remove(0);
        }
        if undo {
            self.undo(Some(number));
        } else if !stayed.is_empty() {
            match undecided {
                Some(it) => self.ask_where(&picked, &stayed, &it),
                None => {
                    self.keep_picked(&picked, &stayed);
                }
            }
        }
    }

    /// Ce qui n'a pas bougé reste choisi, pour être rangé autrement d'un geste. Faux quand on est passé
    /// à autre chose.
    fn keep_picked(&mut self, gesture: &Gesture, stayed: &[Taken]) -> bool {
        let busy = self.compose.is_some() || self.editor.is_some() || self.pages.is_open();
        let same = stayed.first().map(|it| &it.shown) == Some(&self.shown_now());
        // Un message ouvert depuis : on lit.
        let reading = self.selected != gesture.open;
        if !gesture.picked
            || busy
            || !same
            || reading
            || self.is_picking()
            || self.view != View::Messages
        {
            return false;
        }
        let ids: Vec<i64> = stayed.iter().map(|it| it.id).collect();
        self.pick_again(&ids);
        true
    }

    /// Le service a dit non : rien n'a bougé.
    fn not_moved(&mut self, ask: Ask, message: &str) {
        match ask {
            Ask::File { gesture, .. } => {
                let Some(gesture) = self.came_back(gesture) else {
                    return;
                };
                self.reread();
                let subject = named(&gesture.taken);
                self.say(
                    Tone::Failed,
                    format!("Pas rangé : {subject}. {}", plain(message)),
                );
            }
            Ask::Undo { gesture, .. } => {
                if self.stop_undoing(gesture).is_none() {
                    return;
                }
                self.say(Tone::Failed, format!("Pas annulé. {}", plain(message)));
                self.offer = Some(Offer::Undo { gesture, hold: 0 });
            }
            // Demandé sans qu'on ait cliqué : le bouton grisé, ou le bandeau, le disent déjà.
            Ask::Attention => {}
            Ask::Cancel { .. } | Ask::Retry { .. } => {
                self.say(Tone::Failed, plain(message).to_owned());
            }
        }
    }

    /// Coupé, ou répondu dans une forme inconnue : le service a peut-être fait ce qu'on demandait. La
    /// liste relue le dira ; **rien n'est redemandé d'office**.
    fn maybe_moved(&mut self, ask: Ask, message: &str, cut: bool) {
        let cause = if cut {
            self.offline = Some(message.to_owned());
            self.moving.stale = true;
            "Le service s'est coupé"
        } else {
            message
        };
        let mut offer = None;
        let said = match ask {
            Ask::File { gesture, .. } => {
                let Some(gesture) = self.came_back(gesture) else {
                    return;
                };
                let (what, done) = match gesture.taken.len() {
                    1 => (quoted(&gesture.taken), "a été rangé"),
                    _ => (named(&gesture.taken), "ont été rangés"),
                };
                let see = if cut {
                    "La liste sera relue à son retour.".to_owned()
                } else {
                    format!(
                        "Regardez dans {} avant de recommencer.",
                        gesture.goal.place()
                    )
                };
                format!("{cause} : on ne sait pas si {what} {done}. {see}")
            }
            Ask::Undo { gesture, .. } => {
                let Some(what) = self.stop_undoing(gesture) else {
                    return;
                };
                let see = if cut {
                    offer = Some(Offer::Undo { gesture, hold: 0 });
                    "La liste sera relue à son retour.".to_owned()
                } else {
                    format!("Regardez si {what} est de retour avant de recommencer.")
                };
                format!("{cause} : on ne sait pas si c'est annulé. {see}")
            }
            // Demandé sans qu'on ait cliqué : rien n'a pu être fait.
            Ask::Attention => return,
            Ask::Cancel { .. } | Ask::Retry { .. } => {
                if !cut {
                    self.ask_attention();
                }
                format!(
                    "{cause} : on ne sait pas si c'est fait. Regardez dans Paramètres, « Entretien »."
                )
            }
        };
        if !cut {
            self.reread();
        }
        self.say(Tone::Failed, said);
        self.offer = offer;
    }

    /// Un geste sans reçu : ses lignes reviennent dans la liste.
    fn came_back(&mut self, number: u64) -> Option<Gesture> {
        let at = self
            .moving
            .asked
            .iter()
            .position(|it| it.number == number)?;
        let gesture = self.moving.asked.remove(at);
        self.give_back(&gesture.taken);
        Some(gesture)
    }

    /// Une annulation sans réponse : le geste reste annulable. Rend ce qu'il avait pris.
    fn stop_undoing(&mut self, number: u64) -> Option<String> {
        let undoing = self
            .moving
            .undoing
            .take_if(|it| it.gesture.number == number)?;
        let what = quoted(&undoing.gesture.taken);
        self.moving.done.push(undoing.gesture);
        Some(what)
    }

    /// Ctrl+Z : le dernier geste. Un geste sans réponse s'annulera dès qu'elle arrive.
    pub(super) fn undo_last(&mut self) {
        // Le geste que la phrase du bas propose d'annuler, pas un rangement plus ancien.
        if self.offer == Some(Offer::Tossed) {
            self.keep_tossed();
            return;
        }
        if let Some(it) = self.moving.asked.last_mut() {
            it.undo = true;
            return;
        }
        self.undo(None);
    }

    /// Annule ce geste, ou le dernier.
    pub(super) fn undo(&mut self, number: Option<u64>) {
        if self.moving.undoing.is_some() {
            return;
        }
        let done = &mut self.moving.done;
        let at = match number {
            Some(number) => done.iter().position(|it| it.number == number),
            None => done.len().checked_sub(1),
        };
        let Some(at) = at else {
            return;
        };
        let gesture = done.remove(at);
        self.moving.undoing = Some(Undoing {
            left: gesture.receipt.clone(),
            back: HashSet::new(),
            gesture,
            since: Instant::now(),
            in_flight: false,
            asked: None,
            owed: false,
            waits: Waits::Nothing,
        });
        self.say(Tone::Info, "Annulation en cours…");
        self.ask_undo();
    }

    /// Demande l'annulation, ou la redemande : le même reçu se rejoue sans danger. Pas plus d'une fois
    /// par [`UNDO_PACE`] : un changement qui tombe avant, ou pendant que la demande voyage, est retenu et
    /// non perdu — c'est peut-être le dernier.
    pub(super) fn ask_undo(&mut self) {
        let Some(undoing) = self.moving.undoing.as_mut() else {
            return;
        };
        if undoing.in_flight || !undoing.too_soon().is_zero() {
            undoing.owed = true;
            return;
        }
        undoing.in_flight = true;
        undoing.owed = false;
        undoing.asked = Some(Instant::now());
        let ask = Ask::Undo {
            gesture: undoing.gesture.number,
            receipt: undoing.left.clone(),
        };
        self.worker.ask(Request::Moves(ask));
    }

    fn undone(&mut self, number: u64, undone: Undone) {
        let Some(mut undoing) = self
            .moving
            .undoing
            .take_if(|it| it.gesture.number == number)
        else {
            return;
        };
        undoing.in_flight = false;
        let restored: HashSet<i64> = undone.restored.iter().map(|it| it.message).collect();
        let taken = undoing.gesture.taken.iter();
        let taken: Vec<Taken> = taken
            .filter(|it| restored.contains(&it.id))
            .cloned()
            .collect();
        undoing.back.extend(&restored);
        if self.put_back(&taken)
            && let [one] = undoing.gesture.taken.as_slice()
            && self.view == View::Messages
            && !self.is_picking()
        {
            let id = one.id;
            self.reveal = Some(id);
            self.open_quietly(id);
        }
        let waits = if !undone.busy.is_empty() {
            Waits::Busy
        } else if !undone.unseen.is_empty() {
            Waits::Unseen
        } else if !undone.returning.is_empty() {
            Waits::Returning
        } else {
            Waits::Nothing
        };
        if waits != Waits::Nothing {
            undoing.left.retain(|it| {
                [&undone.busy, &undone.unseen, &undone.returning]
                    .iter()
                    .any(|places| is_at(it, places))
            });
            undoing.waits = waits;
            let said = if waits == Waits::Returning {
                "Retour en cours…"
            } else {
                "Annulation en cours…"
            };
            self.say(Tone::Info, said);
            self.moving.undoing = Some(undoing);
            return;
        }
        let place = undoing.gesture.goal.place().to_owned();
        let (back, all) = (undoing.back.len(), undoing.gesture.taken.len());
        if back > 0 && back < all {
            let why = match undone.refused.first() {
                Some(it) => format!(" {}", plain(&it.reason)),
                None if !undone.superseded.is_empty() => {
                    " Un geste plus récent a déplacé les autres.".to_owned()
                }
                None => String::new(),
            };
            self.say(
                Tone::Attention,
                format!(
                    "{} sur {all} comme avant.{why}",
                    super::plural(back, "message remis", "messages remis")
                ),
            );
        } else if let Some(Refusal { reason, .. }) = undone.refused.first() {
            self.say(Tone::Failed, format!("Pas annulé. {}", plain(reason)));
        } else if !undone.superseded.is_empty() {
            self.say(
                Tone::Attention,
                "Un geste plus récent a déplacé ce qu'il fallait remettre : rien n'a été annulé.",
            );
        } else if !undone.copy_may_exist.is_empty() {
            self.say(
                Tone::Attention,
                format!("C'est remis comme avant. Une copie peut rester dans {place}."),
            );
        } else if back == 0 {
            self.say(Tone::Failed, "Pas annulé.");
        } else {
            self.say(Tone::Done, "C'est remis comme avant");
        }
    }

    /// Ce qui arrive avec le temps : une annulation qui ne se tranche pas, un message lu.
    pub(super) fn follow_moves(&mut self, ctx: &egui::Context) {
        self.read_what_is_seen(ctx);
        let Some(undoing) = &self.moving.undoing else {
            return;
        };
        let left = UNDO_PATIENCE.saturating_sub(undoing.since.elapsed());
        if !left.is_zero() || undoing.in_flight {
            let mut next = left.max(Duration::from_secs(1));
            if undoing.owed && !undoing.in_flight {
                let wait = undoing.too_soon();
                if wait.is_zero() {
                    self.ask_undo();
                } else {
                    next = next.min(wait);
                }
            }
            ctx.request_repaint_after(next);
            return;
        }
        self.give_up_undoing();
    }

    /// La phrase se compose sur la dernière réponse, jamais sur le temps écoulé.
    fn give_up_undoing(&mut self) {
        let Some(undoing) = self.moving.undoing.take() else {
            return;
        };
        let subject = quoted(&undoing.gesture.taken);
        let place = undoing.gesture.goal.place();
        let seek = match undoing.gesture.taken.len() {
            1 => "Cherchez le message.",
            _ => "Cherchez-les.",
        };
        let said = match undoing.waits {
            Waits::Returning => {
                format!(
                    "Le retour de {subject} est demandé ; le fournisseur ne l'a pas encore fait."
                )
            }
            Waits::Unseen => format!(
                "Pas annulé : la copie de {subject} n'a pas été retrouvée dans {place}. \
                 {seek}"
            ),
            Waits::Busy | Waits::Nothing => format!(
                "Pas annulé : le fournisseur n'a pas encore confirmé le rangement de {subject}."
            ),
        };
        let gesture = undoing.gesture.number;
        let again = undoing.waits != Waits::Returning;
        self.say(Tone::Attention, said);
        if again {
            self.moving.done.push(undoing.gesture);
            self.offer = Some(Offer::Undo { gesture, hold: 0 });
        }
    }

    /// Un message ouvert d'office devient lu quand on l'a eu sous les yeux.
    fn read_what_is_seen(&mut self, ctx: &egui::Context) {
        let Some(quiet) = self.moving.quiet else {
            return;
        };
        if self.selected != Some(quiet.id) {
            self.moving.quiet = None;
            return;
        }
        let (now, focused) = ctx.input(|it| (it.time, it.focused));
        let seen =
            focused && self.view == View::Messages && self.reader_visible() && self.acts_on_shown();
        let since = seen.then(|| quiet.since.unwrap_or(now));
        self.moving.quiet = Some(Quiet { since, ..quiet });
        let Some(since) = since else {
            return;
        };
        let left = READ_AFTER - (now - since);
        if left > 0.0 {
            ctx.request_repaint_after(Duration::from_secs_f64(left));
        } else {
            self.read_now();
        }
    }

    /// Le message ouvert d'office est lu : on l'a regardé, ou on lui répond.
    pub(super) fn read_now(&mut self) {
        if let Some(quiet) = self.moving.quiet.take()
            && self.selected == Some(quiet.id)
        {
            self.mark_opened(quiet.id);
        }
    }

    pub(super) fn ask_attention(&mut self) {
        if !self.moving.outdated && self.bench == crate::Bench::None {
            self.worker.ask(Request::Moves(Ask::Attention));
        }
    }

    /// Ce que le fournisseur a refusé. Annoncé une fois ; « Activité » le garde.
    fn attend(&mut self, found: Vec<Attention>) {
        let refused = |it: &&Attention| it.row.state == "refused";
        let new = found
            .iter()
            .filter(refused)
            .filter(|it| !self.moving.announced.contains(&it.row.id))
            .count();
        self.moving.announced = found.iter().filter(refused).map(|it| it.row.id).collect();
        self.moving.attention = found;
        if new == 0 {
            return;
        }
        let said = match new {
            1 => "1 message n'a pas pu être rangé.".to_owned(),
            many => format!("{many} messages n'ont pas pu être rangés."),
        };
        self.say(Tone::Attention, said);
        self.offer = Some(Offer::Attention);
    }

    /// Les rangements à revoir, en tête d'« Activité ».
    pub(super) fn attention_body(&mut self, ui: &mut egui::Ui) {
        if self.moving.attention.is_empty() {
            return;
        }
        section(ui, "Rangements à revoir");
        let mut wanted = None;
        for it in &self.moving.attention {
            let name = |id: i64| {
                self.folder_by_id(id)
                    .map_or_else(|| "?".to_owned(), |it| side::full_name(it, &self.folders))
            };
            let from = name(it.row.folder);
            let to = match (it.row.target, &it.row.create) {
                (Some(id), _) => name(id),
                (None, Some(path)) => path.clone(),
                (None, None) => "?".to_owned(),
            };
            let subject = elide(&it.subject, 80);
            ui.label(format!("{subject}, {}", list_date(it.row.asked_at)));
            ui.weak(format!("{from} → {to}"));
            match it.row.last_error.as_deref() {
                Some(why) => {
                    ui.colored_label(theme::warn(ui.ctx()), plain(why));
                }
                None => {
                    ui.weak("Attend le fournisseur.");
                }
            }
            ui.horizontal(|ui| {
                if it.row.retryable && ui.button("Réessayer").clicked() {
                    wanted = Some(Ask::Retry {
                        ids: vec![it.row.id],
                    });
                }
                if it.row.cancellable && ui.button(format!("Laisser dans {from}")).clicked() {
                    wanted = Some(Ask::Cancel {
                        ids: vec![it.row.id],
                    });
                }
            });
            ui.add_space(8.0);
        }
        if let Some(ask) = wanted {
            self.worker.ask(Request::Moves(ask));
        }
    }

    /// Archiver, Corbeille, Déplacer, en tête de la barre. Rend ce qui ne tient pas, pour « Plus » :
    /// les gestes, et si « Déplacer » est là.
    pub(super) fn filing_buttons(&mut self, ui: &mut egui::Ui, wide: f32) -> (Vec<Goal>, bool) {
        let ids = self.aims();
        if ids.is_empty() && !self.is_picking() {
            return (Vec::new(), true);
        }
        let mut left = Vec::new();
        let mut wanted = None;
        for (goal, label, key) in self.first_goals() {
            let width = if *goal == Goal::Inbox {
                2.0 * wide
            } else {
                wide
            };
            // « Plus » doit toujours tenir après.
            if ui.available_width() < width + wide {
                left.push(goal.clone());
                continue;
            }
            let why = self.refuses_all(Some(goal), &ids);
            let hint = key.map_or_else(|| (*label).to_owned(), |it| with_key(label, it));
            if tool(ui, label, width, &hint, why.as_deref()) {
                wanted = Some(goal.clone());
            }
        }
        let shown = ui.available_width() >= 2.0 * wide;
        if shown {
            let why = self.refuses_all(None, &ids);
            let hint = with_key("Choisir un dossier", MOVE_KEY);
            let clicked = {
                let was = self.moving.is_choosing();
                let button = tool_button(ui, "Déplacer", wide, &hint, why.as_deref());
                self.chooser(&button);
                once(&button) && !was
            };
            if clicked {
                self.choose_where(ui.ctx(), ids);
            }
        }
        if let Some(goal) = wanted {
            self.file_aimed(goal);
        }
        (left, shown)
    }

    /// Le service d'avant, pour une capture.
    pub(super) fn pretend_outdated(&mut self) {
        self.moving.outdated = true;
    }

    /// D, ou « Déplacer ».
    pub(super) fn move_aimed(&mut self, ctx: &egui::Context) {
        let ids = self.aims();
        if ids.is_empty() {
            return;
        }
        match self.refuses_all(None, &ids) {
            Some(why) => self.say(Tone::Attention, why),
            None => self.choose_where(ctx, ids),
        }
    }

    fn choose_where(&mut self, ctx: &egui::Context, ids: Vec<i64>) {
        let from = ids
            .first()
            .map_or(Origin::Anywhere, |it| self.origin_of(*it));
        let (places, recent) = self.places(&ids);
        self.moving.choosing = Some(Choosing {
            from,
            query: String::new(),
            at: 0,
            reason: None,
            places,
            recent,
            ids,
            create: None,
        });
        egui::Popup::open_id(ctx, chooser_id());
        ctx.request_repaint();
    }

    /// Le compte n'a pas une archive et une seule : l'utilisateur choisit, rien n'a bougé.
    fn ask_where(&mut self, gesture: &Gesture, stayed: &[Taken], undecided: &Undecided) {
        let ids: Vec<i64> = stayed.iter().map(|it| it.id).collect();
        if gesture.picked {
            // Un dossier est dans un seul compte : la question ne se pose que s'ils y sont tous.
            let theirs = ids.iter().all(|it| undecided.messages.contains(it));
            if !self.keep_picked(gesture, stayed) || !theirs {
                return;
            }
        } else if ids.is_empty() || self.selected != ids.first().copied() {
            // On est passé à autre chose : la question tomberait sur un autre message.
            return;
        }

        let mine = |it: &&dto::Folder| it.account_id == Some(undecided.account);
        let named = |it: &dto::Folder| (it.id, side::full_name(it, &self.folders));
        let mut places: Vec<(i64, String)> = undecided
            .candidates
            .iter()
            .filter_map(|id| self.folder_by_id(*id))
            .map(named)
            .collect();
        let none = places.is_empty();
        if none {
            places = self.destinations(&ids);
            if places.is_empty() {
                places = self.folders.iter().filter(mine).map(named).collect();
            }
        }
        // Certains serveurs n'acceptent un dossier que sous la boîte de réception.
        let mut others = self
            .folders
            .iter()
            .filter(mine)
            .filter(|it| it.kind != "inbox");
        let below =
            others.clone().next().is_some() && others.all(|it| it.path.starts_with("INBOX/"));
        let path = if below { "INBOX/Archive" } else { "Archive" };
        self.moving.choosing = Some(Choosing {
            ids: self.aims(),
            from: gesture.from,
            query: String::new(),
            at: 0,
            reason: Some(plain(&undecided.reason).to_owned()),
            places,
            recent: 0,
            create: (none && gesture.goal == Goal::Archive)
                .then(|| (undecided.account, path.to_owned())),
        });
        self.moving.reopen = true;
    }

    /// La liste des dossiers, sous le bouton.
    pub(super) fn chooser(&mut self, button: &egui::Response) {
        if std::mem::take(&mut self.moving.reopen) {
            egui::Popup::open_id(&button.ctx, chooser_id());
        }
        let aims = self.moving.choosing.is_some().then(|| self.aims());
        // Le message visé n'est plus celui qu'on voit : la question n'a plus d'objet.
        if self
            .moving
            .choosing
            .take_if(|it| aims.as_ref() != Some(&it.ids))
            .is_some()
        {
            egui::Popup::close_id(&button.ctx, chooser_id());
        }
        let Some(choosing) = &mut self.moving.choosing else {
            return;
        };
        let mut chosen = None;
        let shown = egui::Popup::from_response(button)
            .id(chooser_id())
            .open_memory(None)
            .gap(4.0)
            .width(CHOOSER)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| choosing.draw(ui, &mut chosen));
        let closed = shown.is_none() || !egui::Popup::is_id_open(&button.ctx, chooser_id());
        if closed
            && let Some(it) = self.moving.choosing.take()
            && let Some(goal) = chosen
        {
            self.file(&it.ids, it.from, goal);
        }
    }
}

const CHOOSER: f32 = 326.0;

pub(super) fn chooser_id() -> egui::Id {
    egui::Id::new("choix-dossier")
}

/// Un clic, et pas le second d'un double : il rangerait aussi le message suivant.
fn once(button: &egui::Response) -> bool {
    button.clicked() && !button.double_clicked() && !button.triple_clicked()
}

fn tool_button(
    ui: &mut egui::Ui,
    label: &str,
    width: f32,
    hint: &str,
    refused: Option<&str>,
) -> egui::Response {
    ui.add_enabled_ui(refused.is_none(), |ui| {
        ui.add_sized([width, super::panes::CONTROL], egui::Button::new(label))
    })
    .inner
    .on_hover_text(hint)
    .on_disabled_hover_text(refused.unwrap_or_default())
}

fn tool(ui: &mut egui::Ui, label: &str, width: f32, hint: &str, refused: Option<&str>) -> bool {
    once(&tool_button(ui, label, width, hint, refused))
}

impl Choosing {
    /// Les choix que la frappe garde.
    fn kept(&self) -> Vec<Goal> {
        let typed = self.query.trim().to_lowercase();
        let create = self.create.iter().map(|(account, path)| Goal::Create {
            account: *account,
            path: path.clone(),
        });
        let places = self.places.iter().map(|(id, name)| Goal::Folder {
            id: *id,
            name: name.clone(),
        });
        create
            .chain(places)
            .filter(|it| it.place().to_lowercase().contains(&typed))
            .collect()
    }

    fn draw(&mut self, ui: &mut egui::Ui, chosen: &mut Option<Goal>) {
        use egui::Key;
        ui.spacing_mut().interact_size.y = super::panes::CONTROL;
        ui.spacing_mut().button_padding.x = 12.0;
        if let Some(reason) = &self.reason {
            ui.add(egui::Label::new(reason).wrap());
        }
        let edit = egui::TextEdit::singleline(&mut self.query)
            .hint_text("Chercher un dossier")
            .vertical_align(egui::Align::Center)
            .margin(egui::Margin::symmetric(11, 0));
        // Avant le champ, qui prendrait les flèches et Entrée.
        let pressed =
            |ui: &mut egui::Ui, key| ui.input_mut(|it| it.consume_key(egui::Modifiers::NONE, key));
        let step = i32::from(pressed(ui, Key::ArrowDown)) - i32::from(pressed(ui, Key::ArrowUp));
        let enter = pressed(ui, Key::Enter);
        // Pris ici : la liste, plus bas dans la même image, refermerait aussi le message.
        if pressed(ui, Key::Escape) {
            egui::Popup::close_id(ui.ctx(), chooser_id());
            return;
        }
        let field = ui
            .add_sized([ui.available_width(), super::panes::CONTROL], edit)
            .named("Chercher un dossier");
        ui.painter().rect_stroke(
            field.rect,
            egui::CornerRadius::ZERO,
            egui::Stroke::new(1.0, theme::accent(ui.ctx())),
            egui::StrokeKind::Inside,
        );
        if !field.has_focus() {
            field.request_focus();
        }
        if field.changed() {
            self.at = 0;
        }
        let kept = self.kept();
        if step > 0 {
            self.at += 1;
        } else if step < 0 {
            self.at = self.at.saturating_sub(1);
        }
        self.at = self.at.min(kept.len().saturating_sub(1));
        if kept.is_empty() {
            ui.weak("Aucun dossier de ce nom.");
        }
        let mut picked = enter.then_some(self.at);
        // Une frappe cherche dans tous : le classement ne veut plus rien dire.
        let created = usize::from(self.create.is_some());
        let recent = if self.query.trim().is_empty() {
            self.recent
        } else {
            0
        };
        egui::ScrollArea::vertical()
            .max_height(300.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for (rank, goal) in kept.iter().enumerate() {
                    if recent > 0 && rank == created {
                        let title = egui::RichText::new("Derniers utilisés").small().weak();
                        ui.horizontal(|ui| {
                            ui.add_space(12.0);
                            ui.label(title);
                        });
                    }
                    if recent > 0 && rank == created + recent {
                        ui.add(egui::Separator::default().spacing(9.0));
                    }
                    let label = match goal {
                        Goal::Create { path, .. } => {
                            format!("Créer « {} »", path.rsplit('/').next().unwrap_or(path))
                        }
                        goal => goal.place().to_owned(),
                    };
                    let label = egui::RichText::new(label).color(ui.visuals().text_color());
                    let mut button = egui::Button::new(label);
                    if rank == self.at {
                        let hint = egui::RichText::new("Entrée").small().weak();
                        button = button.shortcut_text(hint);
                    }
                    button = button.frame_when_inactive(rank == self.at).truncate();
                    let line = ui
                        .with_layout(egui::Layout::top_down_justified(egui::Align::Min), |ui| {
                            theme::marked(ui, button, rank == self.at)
                        })
                        .inner;
                    if line.clicked() {
                        picked = Some(rank);
                    }
                    if step != 0 && rank == self.at {
                        line.scroll_to_me(None);
                    }
                }
            });
        if let Some(goal) = picked.and_then(|it| kept.into_iter().nth(it)) {
            *chosen = Some(goal);
            egui::Popup::close_id(ui.ctx(), chooser_id());
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(super) mod tests {
    use super::super::answers::Played;
    use super::*;
    use crate::settle::tests::{Screen, click_through, key, settled};
    use crate::worker::Reply;
    use mailapi::filing::FiledTo;

    pub fn folder(id: i64, account: i64, path: &str, kind: &str) -> dto::Folder {
        dto::Folder {
            id,
            account: format!("compte-{account}"),
            account_id: Some(account),
            path: path.to_owned(),
            kind: kind.to_owned(),
            total: 5,
            unread: 5,
        }
    }

    pub fn row(id: i64) -> dto::Row {
        dto::Row {
            id,
            date: 1_000_000 - id,
            subject: format!("Sujet {id}"),
            unread: true,
            ..super::super::tests::opened("a@exemple.fr", None, &[], "corps").row
        }
    }

    const INBOX: i64 = 4;
    const TRASH: i64 = 6;

    /// Cinq messages dans une réception, le deuxième ouvert.
    pub fn played() -> Played {
        let mut it = Played::new();
        it.shell.know_folders(vec![
            folder(INBOX, 1, "INBOX", "inbox"),
            folder(5, 1, "Archive", "archive"),
            folder(TRASH, 1, "Trash", "trash"),
            folder(7, 1, "Clients/Fontaine", "other"),
            folder(8, 1, "Factures", "other"),
            folder(9, 1, "Drafts", "drafts"),
            folder(14, 2, "INBOX", "inbox"),
            folder(15, 2, "Voyages", "other"),
        ]);
        it.shell.current = Some(INBOX);
        it.shell.rows = (1..=5).map(row).collect();
        it.shell.exhausted = true;
        it.shell.message = None;
        it.shell.open_message(2, false);
        it.take();
        it
    }

    pub fn ids(it: &Played) -> Vec<i64> {
        it.shell.rows.iter().map(|it| it.id).collect()
    }

    /// Les gestes demandés depuis la dernière fois.
    pub fn moves(it: &Played) -> Vec<Ask> {
        it.take()
            .into_iter()
            .filter_map(|it| match it {
                Request::Moves(ask) if !matches!(ask, Ask::Attention) => Some(ask),
                _ => None,
            })
            .collect()
    }

    pub fn receipt(message: i64) -> Receipt {
        Receipt {
            message,
            folder: INBOX,
            to: FiledTo::Folder(5),
            copies: 1,
        }
    }

    pub fn nothing() -> Filed {
        Filed {
            hold: 7,
            receipt: Vec::new(),
            refused: Vec::new(),
            undecided: Vec::new(),
            elsewhere: Vec::new(),
            jobs: Vec::new(),
        }
    }

    pub fn taken(message: i64) -> Filed {
        Filed {
            receipt: vec![receipt(message)],
            ..nothing()
        }
    }

    pub fn filed(gesture: u64, filed: Filed) -> Reply {
        Reply::Moves(Answer::Filed {
            gesture,
            filed: Box::new(filed),
        })
    }

    pub fn place(message: i64) -> Place {
        Place {
            message,
            folder: INBOX,
        }
    }

    /// La dernière demande d'annulation a plus de deux secondes.
    pub fn age_the_undo(shell: &mut Shell) {
        let long_ago = Instant::now().checked_sub(super::UNDO_PACE).unwrap();
        shell.moving.undoing.as_mut().unwrap().asked = Some(long_ago);
    }

    pub fn nothing_undone() -> Undone {
        Undone {
            restored: Vec::new(),
            returning: Vec::new(),
            busy: Vec::new(),
            unseen: Vec::new(),
            superseded: Vec::new(),
            copy_may_exist: Vec::new(),
            refused: Vec::new(),
            jobs: Vec::new(),
        }
    }

    pub fn undone(gesture: u64, undone: Undone) -> Reply {
        Reply::Moves(Answer::Undone {
            gesture,
            undone: Box::new(undone),
        })
    }

    pub fn failed(ask: Ask, transport: bool, outdated: bool) -> Reply {
        Reply::Moves(Answer::Failed {
            ask: Box::new(ask),
            message: "le motif".to_owned(),
            transport,
            unread: false,
            outdated,
        })
    }

    /// La réponse à cette demande, quand elle ne se lit pas.
    fn unread(ask: Ask) -> Reply {
        Reply::Moves(ask.answer(crate::worker::Outcome::Done(serde_json::json!({"neuf": 1}))))
    }

    pub fn said(it: &Played) -> String {
        it.shell
            .status
            .as_ref()
            .map_or_else(String::new, |it| it.1.clone())
    }

    fn marked(asked: &[Request]) -> bool {
        asked
            .iter()
            .any(|it| matches!(it, Request::MarkRead { .. }))
    }

    #[test]
    fn archiving_removes_the_row_at_once_and_opens_the_next_without_reading_it() {
        let mut it = played();
        it.shell.file_aimed(Goal::Archive);
        assert_eq!(ids(&it), [1, 3, 4, 5]);
        assert_eq!(it.shell.selected, Some(3));
        assert_eq!(it.shell.folder_by_id(INBOX).unwrap().total, 4);
        let asked = it.take();
        assert!(!marked(&asked), "{asked:?}");
        let filing: Vec<_> = asked
            .iter()
            .filter_map(|it| match it {
                Request::Moves(Ask::File { gesture, params }) => Some((*gesture, params)),
                _ => None,
            })
            .collect();
        let [(1, params)] = filing[..] else {
            panic!("{asked:?}")
        };
        assert_eq!(params.to, Target::Role(Role::Archive));
        assert_eq!(params.items.len(), 1);
        assert_eq!(params.items[0].id, 2);
        assert_eq!(params.items[0].from, Origin::Folder(INBOX));
        assert!(params.hold);
        // Rien n'est annoncé avant que le service ne l'ait dit.
        assert_eq!(said(&it), "");
        it.say(filed(1, taken(2)));
        assert_eq!(said(&it), "Archivé : Sujet 2");
        // Le délai affiché est celui du reçu.
        assert_eq!(
            it.shell.offer,
            Some(Offer::Undo {
                gesture: 1,
                hold: 7
            })
        );
        // Le contrôle : ouvrir de soi-même marque lu.
        it.shell.open_message(4, false);
        assert!(marked(&it.take()));
    }

    #[test]
    fn the_last_row_gives_way_to_the_one_above_and_the_only_one_to_the_list() {
        let mut it = played();
        it.shell.open_message(5, false);
        it.shell.file_aimed(Goal::Trash);
        assert_eq!(it.shell.selected, Some(4));
        it.shell.rows.truncate(1);
        it.shell.open_message(1, false);
        it.shell.file_aimed(Goal::Trash);
        assert!(it.shell.selected.is_none() && ids(&it).is_empty());
    }

    /// Grisé avec sa raison, au lieu de refuser après le clic.
    #[test]
    fn a_message_only_here_is_refused_before_the_click() {
        for local_only in [false, true] {
            let mut it = played();
            it.shell.open_message(2, false);
            let mut message = super::super::tests::reading().message.unwrap();
            message.row.id = 2;
            message.local_only = local_only;
            it.shell.message = Some(message);
            for goal in [Goal::Archive, Goal::Trash] {
                let why = it.shell.refuses(Some(&goal), 2);
                assert_eq!(why.as_deref() == Some(LOCAL_ONLY), local_only, "{goal:?}");
            }
            // Un autre message de la liste, dont on ne sait rien, n'est pas accusé.
            assert_eq!(it.shell.refuses(Some(&Goal::Trash), 3), None);
            it.take();
            it.shell.file_aimed(Goal::Trash);
            let asked = it.take();
            let filed = asked.iter().any(|it| matches!(it, Request::Moves(_)));
            assert_eq!(filed, !local_only);
        }
    }

    /// Seul le reçu fait foi : tout le reste rend la ligne, à sa place, et le message.
    #[test]
    fn only_a_receipt_keeps_a_row_out() {
        let refused = || Filed {
            refused: vec![Refusal {
                message: 2,
                folder: Some(INBOX),
                code: "local_only".to_owned(),
                reason: "Il n'est que dans mailcore.".to_owned(),
            }],
            ..nothing()
        };
        let undecided = || Filed {
            undecided: vec![Undecided {
                account: 1,
                role: Role::Archive,
                candidates: Vec::new(),
                messages: vec![2],
                reason: "Pas de dossier d'archive.".to_owned(),
            }],
            ..nothing()
        };
        let other = || taken(99);
        type Answered = Box<dyn Fn(Ask) -> Reply>;
        let cases: Vec<(&str, Answered)> = vec![
            ("Il n'est que", Box::new(move |_| filed(1, refused()))),
            ("Pas de dossier", Box::new(move |_| filed(1, undecided()))),
            ("Pas rangé", Box::new(|_| filed(1, nothing()))),
            ("Pas rangé", Box::new(move |_| filed(1, other()))),
            ("le motif", Box::new(|ask| failed(ask, false, false))),
            ("le motif", Box::new(|ask| failed(ask, false, true))),
            ("on ne sait pas", Box::new(|ask| failed(ask, true, false))),
            ("on ne sait pas", Box::new(unread)),
        ];
        for (words, reply) in cases {
            let mut it = played();
            it.shell.file_aimed(Goal::Archive);
            let ask = moves(&it).remove(0);
            it.say(reply(ask));
            assert_eq!(ids(&it), [1, 2, 3, 4, 5], "{words}");
            assert_eq!(it.shell.selected, Some(2), "{words}");
            assert_eq!(it.shell.folder_by_id(INBOX).unwrap().total, 5, "{words}");
            assert!(said(&it).contains(words), "{words} : {}", said(&it));
            assert_eq!(it.shell.offer, None, "{words}");
            // Rien n'est renvoyé, ni marqué lu.
            let asked = it.take();
            assert!(!marked(&asked), "{words}");
            assert!(
                !asked
                    .iter()
                    .any(|it| matches!(it, Request::Moves(Ask::File { .. }))),
                "{words}"
            );
        }
    }

    /// Le service a peut-être fait ce qu'on demandait : le dire, dire où regarder, ne rien refaire.
    #[test]
    fn an_unreadable_answer_says_nobody_knows_and_where_to_look() {
        let mut it = played();
        it.shell.file_aimed(Goal::Archive);
        let ask = moves(&it).remove(0);
        it.say(unread(ask));
        let told = said(&it);
        assert!(
            told.contains("on ne sait pas si « Sujet 2 » a été rangé"),
            "{told}"
        );
        assert!(told.contains("Regardez dans l'archive"), "{told}");
        assert!(!told.contains("Pas rangé"), "{told}");
        assert_eq!(it.shell.offline, None, "il a répondu");
        let asked = it.take();
        assert!(
            asked
                .iter()
                .any(|it| matches!(it, Request::Page { folder: INBOX, .. })),
            "{asked:?}"
        );
        it.say(Reply::Online);
        assert!(moves(&it).is_empty(), "redemandé d'office");

        // L'annulation aussi, sans bouton pour recommencer ; Ctrl+Z reste possible.
        let mut it = played();
        it.shell.file_aimed(Goal::Archive);
        it.say(filed(1, taken(2)));
        moves(&it);
        it.shell.undo_last();
        let ask = moves(&it).remove(0);
        it.say(unread(ask));
        let told = said(&it);
        assert!(told.contains("on ne sait pas si c'est annulé"), "{told}");
        assert_eq!(it.shell.offer, None);
        it.say(Reply::Changed);
        assert!(moves(&it).is_empty(), "redemandé d'office");
        it.shell.undo_last();
        assert_eq!(moves(&it).len(), 1);

        // Et les rangements à revoir.
        let mut it = played();
        it.say(unread(Ask::Retry { ids: vec![1] }));
        assert!(said(&it).contains("« Entretien »"), "{}", said(&it));
    }

    #[test]
    fn a_row_that_comes_back_does_not_steal_the_screen() {
        let mut it = played();
        it.shell.file_aimed(Goal::Archive);
        let ask = moves(&it).remove(0);
        it.shell.open_message(5, false);
        it.say(failed(ask, false, false));
        assert_eq!(ids(&it), [1, 2, 3, 4, 5]);
        assert_eq!(it.shell.selected, Some(5));
        // Dans un autre dossier, elle n'a rien à faire.
        let mut it = played();
        it.shell.file_aimed(Goal::Archive);
        let ask = moves(&it).remove(0);
        it.shell.open_folder(8);
        it.say(failed(ask, false, false));
        assert!(ids(&it).is_empty());
    }

    #[test]
    fn a_page_read_before_the_gesture_does_not_bring_the_row_back() {
        let page = || Reply::Page {
            folder: INBOX,
            after: None,
            page: Box::new(dto::Page {
                rows: (1..=5).map(row).collect(),
                next: None,
                revision: String::new(),
            }),
        };
        let mut it = played();
        it.shell.reload_folder(INBOX);
        it.shell.file_aimed(Goal::Archive);
        it.say(page());
        assert_eq!(ids(&it), [1, 3, 4, 5]);
        // Le contrôle : la même page, une fois le geste refusé, montre tout.
        it.say(filed(1, nothing()));
        it.say(page());
        assert_eq!(ids(&it), [1, 2, 3, 4, 5]);
    }

    #[test]
    fn the_service_back_the_list_is_read_again_and_nothing_is_sent_again() {
        let mut it = played();
        it.shell.file_aimed(Goal::Archive);
        let ask = moves(&it).remove(0);
        it.say(failed(ask, true, false));
        assert!(it.shell.offline.is_some());
        it.take();
        it.say(Reply::Online);
        let asked = it.take();
        assert!(
            asked
                .iter()
                .any(|it| matches!(it, Request::Page { folder: INBOX, .. })),
            "{asked:?}"
        );
        assert!(
            !asked
                .iter()
                .any(|it| matches!(it, Request::Moves(Ask::File { .. })))
        );
        // Une seule fois.
        it.say(Reply::Online);
        assert!(
            !it.take()
                .iter()
                .any(|it| matches!(it, Request::Page { .. }))
        );
    }

    #[test]
    fn undoing_puts_the_message_back_unread_and_reopens_it() {
        let mut it = played();
        it.shell.file_aimed(Goal::Archive);
        it.say(filed(1, taken(2)));
        it.take();
        it.shell.undo_last();
        let asked = moves(&it);
        assert!(
            matches!(&asked[..], [Ask::Undo { gesture: 1, receipt: it }] if *it == [receipt(2)]),
            "{asked:?}"
        );
        let restored = Undone {
            restored: vec![place(2)],
            ..nothing_undone()
        };
        it.say(undone(1, restored));
        assert_eq!(ids(&it), [1, 2, 3, 4, 5]);
        assert_eq!(it.shell.selected, Some(2));
        assert!(!marked(&it.take()));
        assert_eq!(said(&it), "C'est remis comme avant");
        assert_eq!(it.shell.offer, None);
        // Plus rien à annuler.
        it.shell.undo_last();
        assert!(moves(&it).is_empty());
    }

    #[test]
    fn an_undo_asked_before_the_receipt_waits_for_it() {
        let mut it = played();
        it.shell.file_aimed(Goal::Archive);
        it.take();
        it.shell.undo_last();
        assert!(moves(&it).is_empty());
        it.say(filed(1, taken(2)));
        assert!(matches!(&moves(&it)[..], [Ask::Undo { gesture: 1, .. }]));
    }

    /// `busy`, `unseen`, `returning` : redemandé à chaque changement du store, avec ce qui reste du
    /// même reçu, et pas sans fin.
    #[test]
    fn an_undo_that_cannot_be_settled_is_asked_again_and_then_given_up() {
        type Make = fn() -> Undone;
        let cases: [(Make, &str); 3] = [
            (
                || Undone {
                    busy: vec![place(2)],
                    ..nothing_undone()
                },
                "pas encore confirmé",
            ),
            (
                || Undone {
                    unseen: vec![place(2)],
                    ..nothing_undone()
                },
                "pas été retrouvée",
            ),
            (
                || Undone {
                    returning: vec![place(2)],
                    ..nothing_undone()
                },
                "est demandé",
            ),
        ];
        for (waiting, words) in cases {
            let mut it = played();
            it.shell.file_aimed(Goal::Archive);
            it.say(filed(1, taken(2)));
            it.shell.undo_last();
            it.take();
            // La demande voyage : un changement n'en ajoute pas une seconde.
            it.say(Reply::Changed);
            assert!(moves(&it).is_empty(), "{words}");
            it.say(undone(1, waiting()));
            assert!(moves(&it).is_empty(), "pas de boucle : {words}");
            assert_eq!(ids(&it), [1, 3, 4, 5], "{words}");
            age_the_undo(&mut it.shell);
            it.say(Reply::Changed);
            let asked = moves(&it);
            assert!(
                matches!(&asked[..], [Ask::Undo { gesture: 1, receipt: it }] if *it == [receipt(2)]),
                "{words} : {asked:?}"
            );
            it.say(undone(1, waiting()));
            // Le temps passe.
            let long_ago = Instant::now().checked_sub(UNDO_PATIENCE).unwrap();
            it.shell.moving.undoing.as_mut().unwrap().since = long_ago;
            it.shell.follow_moves(&egui::Context::default());
            assert!(!it.shell.moving.is_undoing(), "{words}");
            assert!(said(&it).contains(words), "{words} : {}", said(&it));
            it.say(Reply::Changed);
            assert!(moves(&it).is_empty(), "{words}");
        }
    }

    /// Pendant une remoisson, chaque demande change le store. Le changement ne fait pas repartir la
    /// demande aussitôt, et celui qu'on a retenu n'est pas oublié.
    #[test]
    fn a_pending_undo_is_not_asked_again_at_every_change() {
        let busy = || Undone {
            busy: vec![place(2)],
            ..nothing_undone()
        };
        let follow = |it: &mut Played| it.shell.follow_moves(&egui::Context::default());
        let mut it = played();
        it.shell.file_aimed(Goal::Archive);
        it.say(filed(1, taken(2)));
        it.take();
        it.shell.undo_last();
        // La première part tout de suite.
        assert_eq!(moves(&it).len(), 1);
        for round in 0..3 {
            // Le changement que la demande provoque arrive avant sa réponse, et d'autres après.
            it.say(Reply::Changed);
            it.say(undone(1, busy()));
            let mut asked = 0;
            for _ in 0..10 {
                it.say(Reply::Changed);
                follow(&mut it);
                asked += moves(&it).len();
            }
            assert_eq!(asked, 0, "tour {round}");
            // Deux secondes plus tard, sans autre changement : une, et une seule.
            age_the_undo(&mut it.shell);
            follow(&mut it);
            follow(&mut it);
            assert_eq!(moves(&it).len(), 1, "tour {round}");
        }
        // Un changement tombé pendant que la demande voyage suffit à la refaire.
        it.say(Reply::Changed);
        it.say(undone(1, busy()));
        age_the_undo(&mut it.shell);
        follow(&mut it);
        assert_eq!(moves(&it).len(), 1);
        // Le contrôle : si rien ne change, rien n'est redemandé.
        it.say(undone(1, busy()));
        age_the_undo(&mut it.shell);
        follow(&mut it);
        assert!(moves(&it).is_empty());
    }

    #[test]
    fn a_message_opened_alone_is_read_after_a_while_on_screen() {
        // `focused` et le temps de chaque image ; vrai s'il a été marqué.
        let seen = |frames: &[(f64, bool)]| {
            let mut it = played();
            it.shell.file_aimed(Goal::Archive);
            let mut message = super::super::tests::opened("a@exemple.fr", None, &[], "corps");
            message.row.id = 3;
            it.shell.message = Some(Box::new(message));
            it.take();
            let ctx = egui::Context::default();
            for (time, focused) in frames {
                let input = egui::RawInput {
                    time: Some(*time),
                    focused: *focused,
                    ..egui::RawInput::default()
                };
                ctx.run_ui(input, |ui| it.shell.follow_moves(ui.ctx()))
                    .drop_without_applying_deltas();
            }
            marked(&it.take())
        };
        assert!(!seen(&[(1.0, true), (2.5, true)]));
        assert!(seen(&[(1.0, true), (3.1, true)]));
        // Fenêtre derrière une autre : personne ne lit.
        assert!(!seen(&[(1.0, false), (9.0, false)]));
        assert!(!seen(&[(1.0, true), (2.0, false), (3.5, true)]));
    }

    #[test]
    fn answering_the_message_opened_alone_reads_it() {
        let mut it = played();
        it.shell.file_aimed(Goal::Archive);
        let mut message = super::super::tests::opened("a@exemple.fr", None, &[], "corps");
        message.row.id = 3;
        it.shell.message = Some(Box::new(message));
        it.shell.opening = false;
        it.take();
        it.shell.start_reply(false);
        assert!(it.shell.compose.is_some());
        assert!(marked(&it.take()));
    }

    #[test]
    fn nothing_leaves_the_trash_by_the_delete_key() {
        let mut it = played();
        super::super::tests::press(&mut it.shell, TRASH_KEY);
        assert_eq!(moves(&it).len(), 1, "le contrôle : ailleurs, elle range");
        let mut it = played();
        it.shell.current = Some(TRASH);
        super::super::tests::press(&mut it.shell, TRASH_KEY);
        assert!(moves(&it).is_empty());
        assert_eq!(ids(&it), [1, 2, 3, 4, 5]);
        assert!(said(&it).contains("n'efface rien"), "{}", said(&it));
        // Et le bouton n'y est pas : à sa place, celui qui en sort.
        let labels: Vec<&str> = it.shell.first_goals().iter().map(|it| it.1).collect();
        assert_eq!(labels, ["Remettre dans Réception"]);
    }

    #[test]
    fn a_held_key_files_one_message() {
        for (repeat, count) in [(false, 1), (true, 0)] {
            let mut it = played();
            let mut event = key(TRASH_KEY, true);
            if let egui::Event::Key { repeat: it, .. } = &mut event {
                *it = repeat;
            }
            let mut screen = Screen::new();
            // egui marque lui-même la répétition : la touche est déjà enfoncée.
            if repeat {
                screen.frame(0.1, vec![key(TRASH_KEY, true)], |_| {});
            }
            screen.frame(0.1, vec![event], |ui| it.shell.keyboard(ui.ctx()));
            assert_eq!(moves(&it).len(), count, "répétition : {repeat}");
        }
    }

    /// Un service d'avant : les boutons sont gris, avec leur raison, et rien ne part.
    #[test]
    fn an_old_service_greys_the_buttons_and_says_why() {
        let mut it = played();
        let click = |it: &mut Played| {
            click_through(&mut Screen::new(), &["Archiver"], |ui| {
                ui.horizontal(|ui| it.shell.message_actions(ui));
            });
            moves(it).len()
        };
        assert_eq!(click(&mut it), 1, "le contrôle : le bouton marche");
        let mut it = played();
        it.say(failed(Ask::Attention, false, true));
        // Personne n'a cliqué : ce n'est pas une erreur à montrer.
        assert_eq!(said(&it), "");
        assert_eq!(click(&mut it), 0);
        assert_eq!(it.shell.refuses(None, 2).as_deref(), Some(TOO_OLD));
        super::super::tests::press(&mut it.shell, ARCHIVE_KEY);
        assert!(moves(&it).is_empty());
        assert_eq!(said(&it), TOO_OLD);
        // Et on ne le lui redemande pas à chaque changement.
        it.say(Reply::Changed);
        assert!(!it.take().iter().any(|it| matches!(it, Request::Moves(_))));
    }

    #[test]
    fn a_double_click_files_one_message() {
        let mut it = played();
        let mut screen = Screen::new();
        let mut draw = |ui: &mut egui::Ui| {
            ui.horizontal(|ui| it.shell.message_actions(ui));
        };
        let at = crate::settle::tests::place(&settled(&mut screen, &mut draw), "Corbeille");
        for _ in 0..2 {
            screen.frame(0.05, crate::settle::tests::click(at), &mut draw);
        }
        assert_eq!(moves(&it).len(), 1);
    }

    #[test]
    fn the_folders_offered_are_those_of_the_account_and_typing_narrows_them() {
        let mut it = played();
        let names: Vec<String> = it
            .shell
            .destinations(&[2])
            .into_iter()
            .map(|it| it.1)
            .collect();
        assert_eq!(
            names,
            ["Clients / Fontaine", "Factures", "Archive", "Corbeille"]
        );
        let mut screen = Screen::new();
        let draw = |shell: &mut Shell, ui: &mut egui::Ui| {
            ui.horizontal(|ui| shell.message_actions(ui));
            shell.keyboard(ui.ctx());
        };
        screen.frame(0.1, vec![key(MOVE_KEY, true)], |ui| draw(&mut it.shell, ui));
        settled(&mut screen, |ui| draw(&mut it.shell, ui));
        assert!(it.shell.moving.is_choosing());
        // Échap ferme la liste, et pas le message.
        screen.frame(0.1, vec![key(egui::Key::Escape, true)], |ui| {
            draw(&mut it.shell, ui);
        });
        assert!(!it.shell.moving.is_choosing());
        assert_eq!(it.shell.selected, Some(2));
        settled(&mut screen, |ui| draw(&mut it.shell, ui));

        click_through(&mut screen, &["Déplacer"], |ui| draw(&mut it.shell, ui));
        settled(&mut screen, |ui| draw(&mut it.shell, ui));
        let typed = vec![egui::Event::Text("fact".to_owned())];
        screen.frame(0.1, typed, |ui| draw(&mut it.shell, ui));
        screen.frame(0.1, vec![key(egui::Key::Enter, true)], |ui| {
            draw(&mut it.shell, ui);
        });
        let asked = moves(&it);
        assert!(
            matches!(&asked[..], [Ask::File { params, .. }] if params.to == Target::Folder(8)),
            "{asked:?}"
        );
        it.say(filed(1, taken(2)));
        assert_eq!(said(&it), "Rangé dans Factures : Sujet 2");
    }

    /// Un compte sans archive : on demande où, et créer est la première réponse.
    #[test]
    fn an_account_without_an_archive_asks_where() {
        let mut it = played();
        it.shell.file_aimed(Goal::Archive);
        it.take();
        let answer = Filed {
            undecided: vec![Undecided {
                account: 1,
                role: Role::Archive,
                candidates: Vec::new(),
                messages: vec![2],
                reason: "Pas de dossier d'archive.".to_owned(),
            }],
            ..nothing()
        };
        it.say(filed(1, answer));
        click_through(&mut Screen::new(), &["Créer « Archive »"], |ui| {
            ui.horizontal(|ui| it.shell.message_actions(ui));
        });
        let asked = moves(&it);
        assert!(
            matches!(&asked[..], [Ask::File { params, .. }]
                if params.to == Target::Create { account: 1, path: "Archive".to_owned() }),
            "{asked:?}"
        );
    }

    #[test]
    fn a_gmail_account_does_not_offer_what_would_be_refused() {
        let mut it = played();
        assert_eq!(it.shell.refuses(Some(&Goal::Archive), 2), None);
        let mut folders = it.shell.folders.clone();
        folders.push(folder(20, 1, "[Gmail]/Tous les messages", "archive"));
        it.shell.know_folders(folders);
        assert!(it.shell.refuses(Some(&Goal::Archive), 2).is_some());
        assert_eq!(it.shell.refuses(Some(&Goal::Trash), 2), None);
        assert!(it.shell.destinations(&[2]).iter().all(|it| it.0 != 20));
    }

    /// Une option de terminal ne se tape nulle part ici.
    #[test]
    fn a_refusal_never_quotes_a_command() {
        for raw in [
            "le dossier n'existe pas sur le serveur ; relancez avec --create. Rien n'a été touché.",
            "Retirez la marque dans ce client, puis --retry.",
            "mail move --cancel rend le message à la source",
        ] {
            let said = plain(raw);
            assert!(
                !said.contains("--") && !said.contains("mail move"),
                "{said}"
            );
        }
        assert_eq!(plain("Le quota est plein."), "Le quota est plein.");
    }

    #[test]
    fn what_could_not_be_filed_is_announced_once_and_kept_in_activity() {
        let mut it = played();
        let refused = || {
            let row: Attention = serde_json::from_value(serde_json::json!({
                "id": 3, "folder": INBOX, "message": 2, "state": "refused", "target": 8,
                "in_progress": false, "cancellable": true, "retryable": true, "asked_at": 1,
                "last_error": "relancez avec --create", "subject": "Le devis",
                "from_addr": "a@exemple.fr",
            }))
            .unwrap();
            Reply::Moves(Answer::Attention(vec![row]))
        };
        it.say(refused());
        assert_eq!(it.shell.offer, Some(Offer::Attention));
        it.shell.status = None;
        it.shell.offer = None;
        it.say(refused());
        assert_eq!(it.shell.offer, None);
        it.take();
        let mut screen = Screen::new();
        let texts = settled(&mut screen, |ui| it.shell.attention_body(ui));
        assert!(texts.iter().any(|it| it.0 == "Réception → Factures"));
        assert!(!texts.iter().any(|it| it.0.contains("--")));
        assert!(it.take().is_empty(), "personne n'a cliqué");
        click_through(&mut screen, &["Laisser dans Réception"], |ui| {
            it.shell.attention_body(ui);
        });
        let asked = moves(&it);
        assert!(matches!(&asked[..], [Ask::Cancel { ids }] if *ids == [3]));
    }

    /// Le dernier dossier choisi se propose en tête, une fois la liste trop longue pour se lire d'un
    /// coup, et seulement s'il est de ce compte.
    #[test]
    fn the_last_folder_used_comes_first_in_a_long_list() {
        let mut it = played();
        let chosen = |it: &mut Played| {
            it.shell.file_aimed(Goal::Folder {
                id: 8,
                name: "Factures".to_owned(),
            });
            let id = it.shell.moving.last;
            let open = it.shell.moving.asked[0].taken[0].id;
            it.say(filed(id, taken(open)));
        };
        chosen(&mut it);
        assert_eq!(it.shell.recent.of(1), [8]);
        assert_eq!(
            it.shell.places(&[1]).1,
            0,
            "quatre dossiers se lisent tels quels"
        );
        for id in 30..34 {
            let more = folder(id, 1, &format!("Zone {id}"), "other");
            it.shell.folders.push(more);
        }
        let (places, recent) = it.shell.places(&[1]);
        assert_eq!((places[0].0, recent), (8, 1), "{places:?}");
        assert_eq!(places.len(), it.shell.destinations(&[1]).len());
        // Un refus et la corbeille ne comptent pas.
        it.shell.file_aimed(Goal::Trash);
        let (id, open) = (it.shell.moving.last, it.shell.moving.asked[0].taken[0].id);
        it.say(filed(id, taken(open)));
        it.shell.file_aimed(Goal::Folder {
            id: 7,
            name: "Fontaine".to_owned(),
        });
        it.say(filed(it.shell.moving.last, nothing()));
        assert_eq!(it.shell.recent.of(1), [8]);
        let texts = settled(&mut Screen::new(), |ui| {
            it.shell.moving.choosing = None;
            let (places, recent) = it.shell.places(&[1]);
            let mut choosing = Choosing {
                ids: vec![1],
                from: Origin::Folder(INBOX),
                query: String::new(),
                at: 0,
                reason: None,
                places,
                recent,
                create: None,
            };
            choosing.draw(ui, &mut None);
        });
        let at = |label: &str| texts.iter().find(|it| it.0 == label).unwrap().1.y;
        assert!(at("Derniers utilisés") < at("Factures") && at("Factures") < at("Zone 30"));
    }

    #[test]
    fn the_home_page_files_every_inbox_and_a_search_lets_the_service_choose() {
        let mut it = played();
        it.shell.current = Some(HOME);
        it.shell.rows[1].folder = Some(INBOX);
        it.shell.file_aimed(Goal::Trash);
        let asked = moves(&it);
        assert!(
            matches!(&asked[..], [Ask::File { params, .. }] if params.items[0].from == Origin::Inboxes)
        );
        let mut it = played();
        it.shell.searched = "sujet".to_owned();
        it.shell.show_results(vec![row(2), row(40)]);
        it.shell.file_aimed(Goal::Trash);
        assert_eq!(it.shell.selected, Some(40));
        let ask = moves(&it).remove(0);
        assert!(
            matches!(&ask, Ask::File { params, .. } if params.items[0].from == Origin::Anywhere)
        );
        // Le compte de ce résultat n'est pas connu : pas de dossier au hasard.
        assert!(it.shell.refuses(None, 40).is_some());
        it.say(failed(ask, false, false));
        let found: Vec<i64> = it.shell.visible().iter().map(|it| it.id).collect();
        assert_eq!(found, [2, 40]);
    }
}
