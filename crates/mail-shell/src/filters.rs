//! L'écran des filtres — `docs/design-filtres.md`, « La surface ».
//!
//! Un filtre range le courrier qui **arrive** : c'est `maild` qui l'applique, là où il tourne, et
//! l'écran ne fait qu'écrire des règles. Il passe donc par l'API — `filters.*` —, contrairement
//! à la page des comptes : une règle ne porte aucun secret, et c'est le démon distant qui tient
//! le store.
//!
//! ## Ce que la page ne fait jamais seule
//!
//! Une page que personne n'a cliquée ne demande rien : la liste est demandée par la coquille à
//! l'ouverture de la fenêtre, et ensuite par un clic. Et **rien ne déplace sans avoir dit
//! combien** : « Appliquer à la boîte de réception » commence par un essai à blanc, et seul le
//! second clic met en file.
//!
//! ## La validation est chez le démon
//!
//! Comme pour la rédaction : l'écran montre le refus, il ne le rejoue pas. Une deuxième copie de
//! la règle divergerait, et du mauvais côté — le démon sert aussi d'autres clients. Le seul
//! bouton grisé est celui qu'on ne saurait pas même envoyer : un filtre sans dossier cible.

use crate::names::Names;
use crate::spoken::Spoken as _;
use mailapi::dto;
use mailcore::store::filters::{Field, Operator};

/// La place des gestes, à droite d'un filtre.
const GESTURES: f32 = 200.0;

/// Les champs qu'une condition regarde, dans l'ordre du menu.
const FIELDS: [(Field, &str); 3] = [
    (Field::From, "Expéditeur"),
    (Field::Recipients, "Destinataires (À, Cc)"),
    (Field::Subject, "Sujet"),
];

/// Les comparaisons, dans l'ordre du menu.
const OPERATORS: [(Operator, &str); 3] = [
    (Operator::Is, "est"),
    (Operator::Contains, "contient"),
    (Operator::EndsWith, "finit par"),
];

/// Dit avant d'écrire un filtre, et dans l'aide : deux programmes qui rangent le même courrier se
/// gênent.
const THUNDERBIRD: &str = "Si Thunderbird a déjà ce filtre, supprimez-le là-bas : sinon les deux \
                           rangeront le même courrier.";

fn field_label(field: Field) -> &'static str {
    FIELDS
        .iter()
        .find(|it| it.0 == field)
        .map_or("?", |it| it.1)
}

fn operator_label(operator: Operator) -> &'static str {
    OPERATORS
        .iter()
        .find(|it| it.0 == operator)
        .map_or("?", |it| it.1)
}

/// Un dossier où ranger : son numéro, et son nom à l'écran.
type Target = (i64, String);

/// Ce qu'une saisie désigne : collée d'un message, « Marie <marie@exemple.fr> » est une adresse.
fn meant(value: &str) -> String {
    match mailcore::addresses::one(value) {
        (Some(_), address) if address.contains('@') => address,
        _ => value.trim().to_owned(),
    }
}

/// La comparaison qu'une saisie appelle. Le formulaire simple ne la demande pas, il dit laquelle.
fn deduced(value: &str) -> Operator {
    let value = meant(value);
    if value.starts_with('@') {
        Operator::EndsWith
    } else if value.contains('@') && !value.contains(char::is_whitespace) {
        Operator::Is
    } else {
        Operator::Contains
    }
}

/// Le seul expéditeur que ce filtre regarde, s'il n'a que cette condition.
fn sender(conditions: &[dto::FilterCondition]) -> Option<&dto::FilterCondition> {
    match conditions {
        [only] if only.field == Field::From => Some(only),
        _ => None,
    }
}

/// Du texte dont une partie est en gras : `(texte, gras)`.
fn phrase(ui: &egui::Ui, parts: &[(&str, bool)]) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    for (text, strong) in parts {
        let (font, ink) = if *strong {
            let font = crate::theme::strong_font(ui.ctx(), crate::theme::BODY_SIZE);
            (font, ui.visuals().strong_text_color())
        } else {
            let font = egui::FontId::proportional(crate::theme::BODY_SIZE);
            (font, ui.visuals().text_color())
        };
        job.append(text, 0.0, egui::TextFormat::simple(font, ink));
    }
    job
}

/// Le formulaire d'un filtre, neuf ou existant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Form {
    /// `None` pour un filtre neuf.
    pub id: Option<i64>,
    /// Le compte du filtre. Il ne change pas : le démon le refuserait.
    pub account: i64,
    /// Le nom, tel que tapé.
    pub name: String,
    /// Actif.
    pub enabled: bool,
    /// Toutes les conditions, ou l'une d'elles.
    pub match_all: bool,
    /// Les conditions, telles que tapées.
    pub conditions: Vec<dto::FilterCondition>,
    /// Le dossier cible.
    pub target: Option<i64>,
}

impl Form {
    /// Un filtre neuf pour un compte : une condition vide, pour qu'il y ait où taper.
    #[must_use]
    pub fn new(account: i64) -> Self {
        Self {
            id: None,
            account,
            name: String::new(),
            enabled: true,
            match_all: true,
            conditions: vec![dto::FilterCondition {
                field: Field::From,
                operator: Operator::Is,
                value: String::new(),
            }],
            target: None,
        }
    }

    /// Le formulaire d'un filtre existant.
    #[must_use]
    pub fn of(filter: &dto::Filter) -> Self {
        Self {
            id: Some(filter.id),
            account: filter.account,
            name: filter.name.clone(),
            enabled: filter.enabled,
            match_all: filter.match_all,
            conditions: filter.conditions.clone(),
            target: filter.target,
        }
    }

    /// Tient dans « ce qui vient de … va dans … » : rien d'autre à montrer. Un filtre désactivé n'y
    /// tient pas, il faut le voir ; une comparaison qu'on n'aurait pas choisie non plus.
    fn is_simple(&self) -> bool {
        self.enabled
            && sender(&self.conditions)
                .is_some_and(|it| it.value.trim().is_empty() || it.operator == deduced(&it.value))
    }

    /// L'expéditeur change : la comparaison suit, et le nom aussi si personne n'en a choisi un.
    pub fn sender_changed(&mut self, before: &str) {
        let Some(condition) = self.conditions.first_mut() else {
            return;
        };
        condition.operator = deduced(&condition.value);
        if self.name.trim().is_empty() || self.name == before {
            self.name.clone_from(&condition.value);
        }
    }
}

/// Un essai à blanc rendu, en attente de confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    /// Le filtre essayé.
    pub filter: i64,
    /// Les messages de la boîte de réception qui correspondent.
    pub matched: u64,
    /// Ceux qui seraient mis en file.
    pub staged: u64,
    /// Ceux qui seraient refusés.
    pub refused: u64,
    /// La phrase du dernier refus.
    pub last_refusal: Option<String>,
}

/// Une application en cours chez le démon : un job, suivi par son numéro.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    /// Le job.
    pub job: u64,
    /// Le filtre appliqué.
    pub filter: i64,
    /// Un comptage, ou une application réelle.
    pub dry_run: bool,
    /// L'état du job au dernier relevé : `queued` attend une autre tâche.
    pub state: String,
    /// Messages examinés.
    pub done: u64,
    /// Messages à examiner.
    pub total: u64,
}

/// Ce que la page demande à la coquille.
#[derive(Debug, Default, PartialEq, Eq)]
pub enum Outcome {
    /// Rien à faire.
    #[default]
    Idle,
    /// Lire les filtres d'un compte — un autre compte a été choisi.
    Load(i64),
    /// Enregistrer un filtre.
    Save(Box<Form>),
    /// Supprimer un filtre. Ce qu'il a déjà mis en file reste en file.
    Delete(i64),
    /// Le nouvel ordre complet des filtres d'un compte.
    Reorder {
        /// Le compte.
        account: i64,
        /// Tous ses filtres, dans le nouvel ordre.
        ids: Vec<i64>,
    },
    /// Compter ce qu'un filtre prendrait dans la boîte de réception, sans rien écrire.
    Try(i64),
    /// Mettre en file ce qu'un filtre prend dans la boîte de réception.
    Apply(i64),
}

/// L'état de la page.
#[derive(Debug, Default)]
pub struct Page {
    /// Le compte montré.
    pub account: Option<i64>,
    /// Ses filtres, dans l'ordre ; `None` tant que la liste n'est pas arrivée.
    pub filters: Option<Vec<dto::Filter>>,
    /// Le formulaire ouvert.
    pub editing: Option<Form>,
    /// Le formulaire montre tout, à la demande ou parce que ce filtre ne tient pas dans une phrase.
    pub detailed: bool,
    /// Le filtre dont la suppression attend sa confirmation.
    pub deleting: Option<i64>,
    /// L'essai à blanc qui attend sa confirmation.
    pub preview: Option<Preview>,
    /// L'application en cours chez le démon.
    pub pending: Option<Pending>,
    /// Une demande est partie, la réponse n'est pas arrivée : les boutons d'écriture attendent.
    pub busy: bool,
    /// Le service n'a pas encore rendu les comptes : ne pas dire qu'il n'y en a pas.
    pub loading: bool,
    /// Ce que la dernière réponse a dit.
    pub message: Option<String>,
    /// Vrai si c'était un refus.
    pub failed: bool,
    /// La question posée quand on ferme sur un filtre pas enregistré.
    pub leaving: crate::leaving::Leaving,
}

impl Page {
    /// Une page ouverte sur un compte, en attente de sa liste.
    #[must_use]
    pub fn on(account: Option<i64>) -> Self {
        Self {
            account,
            ..Self::default()
        }
    }

    /// Vrai si le formulaire ouvert diffère de ce qui est rangé.
    #[must_use]
    pub fn unsaved(&self) -> bool {
        let Some(form) = &self.editing else {
            return false;
        };
        let Some(id) = form.id else {
            return *form != Form::new(form.account);
        };
        // Un filtre que la liste n'a plus : ce qui est à l'écran n'est rangé nulle part.
        self.filters
            .iter()
            .flatten()
            .find(|it| it.id == id)
            .is_none_or(|it| Form::of(it) != *form)
    }

    /// Dessine la page et rend ce qu'elle demande.
    ///
    /// `folders` est la liste de tous les dossiers ; la page n'offre en cible que ceux du compte
    /// montré, boîte de réception exceptée.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        accounts: &[dto::Account],
        folders: &[dto::Folder],
        names: &Names,
    ) -> Outcome {
        let mut outcome = Outcome::Idle;

        if self.editing.is_none() {
            ui.label(
                "Un filtre range tout seul le courrier qui arrive. Il déplace, il ne supprime \
                 jamais.",
            );
            ui.add_space(8.0);
        }

        // Pas pendant qu'on écrit un filtre : en choisir un autre l'effacerait.
        if self.editing.is_none() {
            self.account_choice(ui, accounts, names, &mut outcome);
        }

        if let Some(message) = &self.message {
            let color = if self.failed {
                crate::theme::error(ui.ctx())
            } else {
                ui.visuals().text_color()
            };
            let _ = ui
                .colored_label(color, message)
                .announced(message, self.failed);
            ui.add_space(6.0);
        }

        if let Some(pending) = &self.pending {
            ui.horizontal(|ui| {
                ui.spinner();
                let what = if pending.dry_run {
                    "Comptage"
                } else {
                    "Rangement"
                };
                if pending.state == "queued" {
                    ui.label(format!("{what} en attente : une autre tâche tourne avant."));
                } else if pending.total > 0 {
                    ui.label(format!(
                        "{what} en cours : {} sur {}.",
                        pending.done.min(pending.total),
                        pending.total
                    ));
                } else {
                    ui.label(format!("{what} en cours…"));
                }
            });
            ui.add_space(6.0);
        }

        let Some(account) = self.account else {
            ui.weak(if self.loading {
                "Chargement…"
            } else {
                "Aucun compte : il n'y a rien à filtrer."
            });
            return outcome;
        };
        let targets: Vec<Target> = folders
            .iter()
            .filter(|it| is_target(it) && belongs(it, account, accounts))
            .map(|it| (it.id, crate::side::full_name(it, folders)))
            .collect();

        if self.editing.is_some() {
            self.form(ui, &targets, &mut outcome);
            return outcome;
        }
        self.list(ui, account, &targets, &mut outcome);
        outcome
    }

    /// Ouvre le formulaire sur ce filtre.
    fn open(&mut self, form: Form) {
        self.editing = Some(form);
        self.detailed = false;
        self.message = None;
    }

    /// Le choix du compte : un clic, donc une lecture demandée.
    fn account_choice(
        &mut self,
        ui: &mut egui::Ui,
        accounts: &[dto::Account],
        names: &Names,
        outcome: &mut Outcome,
    ) {
        // Un seul compte, et c'est celui qu'on montre : rien à choisir.
        if accounts.is_empty() || (accounts.len() == 1 && self.account == Some(accounts[0].id)) {
            return;
        }
        let named = |it: &dto::Account| names.short(Some(it.id), &it.name).to_owned();
        let shown = self
            .account
            .and_then(|id| accounts.iter().find(|it| it.id == id))
            .map_or_else(|| "—".to_owned(), named);
        ui.horizontal(|ui| {
            ui.label("Compte");
            let list = egui::ComboBox::from_id_salt("filtres-compte").selected_text(shown);
            crate::theme::drop_list(ui, list, |ui| {
                for it in accounts {
                    let mut line = crate::theme::entry(ui, self.account == Some(it.id), named(it));
                    if let Some(address) = names.full(Some(it.id), &it.name) {
                        line = line.on_hover_text(address);
                    }
                    if line.clicked() && self.account != Some(it.id) {
                        self.account = Some(it.id);
                        self.filters = None;
                        self.editing = None;
                        self.deleting = None;
                        self.preview = None;
                        self.message = None;
                        *outcome = Outcome::Load(it.id);
                    }
                }
            })
            .named("Compte");
        });
        ui.add_space(6.0);
    }

    fn list(&mut self, ui: &mut egui::Ui, account: i64, targets: &[Target], outcome: &mut Outcome) {
        // Une copie : le dessin écrit dans la page pendant qu'il parcourt la liste. Il y a peu
        // de filtres, et la liste ne vit qu'une image.
        let Some(filters) = self.filters.clone() else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Lecture des filtres…");
            });
            return;
        };
        if filters.is_empty() {
            ui.weak("Aucun filtre pour l'instant.");
        } else if filters.len() > 1 {
            ui.weak("Essayés dans cet ordre : le premier qui correspond range le message.");
        }
        let ids: Vec<i64> = filters.iter().map(|it| it.id).collect();
        for (rank, filter) in filters.iter().enumerate() {
            ui.separator();
            ui.push_id(filter.id, |ui| {
                self.one(ui, filter, (rank, &ids), account, targets, outcome);
            });
        }
        ui.separator();
        if ui
            .add_enabled(!self.busy, crate::theme::primary("＋ Nouveau filtre"))
            .clicked()
        {
            self.open(Form::new(account));
        }
        ui.add_space(8.0);
        let help = egui::CollapsingHeader::new("Comment ça marche ?").id_salt("filtres-aide");
        crate::theme::fold(ui, help, |ui| {
            ui.label(
                "Les messages sont déplacés chez votre fournisseur, donc sur tous vos \
                     appareils. Si mailcore tourne sur un serveur, le courrier se range même \
                     ordinateur éteint.",
            );
            ui.label(
                "Le courrier déjà là ne bouge pas, sauf par « Plus », « Appliquer à la boîte \
                     de réception ».",
            );
            ui.label(THUNDERBIRD);
        });
    }

    /// Un filtre : ce qu'il fait, ce qui ne va pas, et ses boutons.
    fn one(
        &mut self,
        ui: &mut egui::Ui,
        filter: &dto::Filter,
        (rank, ids): (usize, &[i64]),
        account: i64,
        targets: &[Target],
        outcome: &mut Outcome,
    ) {
        let asking = self.deleting == Some(filter.id)
            || self.preview.as_ref().map(|it| it.filter) == Some(filter.id);
        ui.horizontal_top(|ui| {
            // Les gestes à droite, et la phrase passe à la ligne avant eux.
            let room = (ui.available_width() - GESTURES).max(0.0);
            ui.vertical(|ui| {
                ui.set_width(room);
                self.said(ui, filter, targets);
            });
            if !asking {
                let line = egui::Layout::right_to_left(egui::Align::TOP);
                ui.with_layout(line, |ui| {
                    ui.spacing_mut().item_spacing.x = 16.0;
                    let more = ui.add(crate::theme::link(ui, "Plus"));
                    crate::theme::menu(&more).show(|ui| {
                        ui.set_min_width(180.0);
                        self.rare(ui, filter, (rank, ids), account, outcome);
                    });
                    if ui.add(crate::theme::link(ui, "Retirer")).clicked() {
                        self.deleting = Some(filter.id);
                    }
                    if ui.add(crate::theme::link(ui, "Modifier")).clicked() {
                        self.open(Form::of(filter));
                    }
                });
            }
        });
        if filter.target.is_none() {
            ui.colored_label(
                crate::theme::warn(ui.ctx()),
                "Son dossier n'existe plus : il ne range rien tant que vous n'en choisissez pas \
                 un autre.",
            );
        }
        let refused = filter.refused + filter.server_refused;
        if refused > 0 {
            let reason = filter
                .server_last_refusal
                .as_deref()
                .or(filter.last_refusal.as_deref())
                .map_or("sans raison connue", crate::plain::refusal);
            ui.colored_label(
                crate::theme::warn(ui.ctx()),
                format!("{} Dernier refus : {reason}", stayed(refused)),
            );
        }

        if self
            .preview
            .as_ref()
            .is_some_and(|it| it.filter == filter.id)
        {
            self.preview_panel(ui, filter, targets, outcome);
            return;
        }
        if self.deleting == Some(filter.id) {
            ui.label(
                "Retirer ce filtre ? Ce qu'il a déjà demandé de déplacer le sera quand même, et le \
                 courrier rangé reste où il est.",
            );
            ui.horizontal(|ui| {
                let free = !self.busy;
                let sure = |ui: &mut egui::Ui| {
                    crate::settle::button(ui, ("retirer", filter.id), "Retirer")
                };
                if ui.add_enabled_ui(free, sure).inner {
                    self.busy = true;
                    self.deleting = None;
                    *outcome = Outcome::Delete(filter.id);
                }
                if ui.add(crate::theme::link(ui, "Garder")).clicked() {
                    self.deleting = None;
                }
            });
        }
    }

    /// Ce que fait un filtre, en une phrase.
    fn said(&self, ui: &mut egui::Ui, filter: &dto::Filter, targets: &[Target]) {
        let place = target_name(filter.target, targets);
        if let Some(from) = sender(&filter.conditions) {
            let from = from.value.trim();
            let parts = [
                ("Ce qui vient de ", false),
                (from, true),
                (" va dans ", false),
                (&place, true),
            ];
            ui.label(phrase(ui, &parts));
            if filter.name.trim() != from {
                ui.weak(&filter.name);
            }
        } else {
            ui.label(phrase(ui, &[(&filter.name, true)]));
            ui.label(summary(filter, targets));
        }
        if !filter.enabled {
            ui.colored_label(crate::theme::warn(ui.ctx()), "Ce filtre est désactivé.");
        }
    }

    /// Les gestes rares d'un filtre, dans son menu « Plus ». Une question qu'ils posent se
    /// dessine dans la page : le menu, lui, se ferme au clic.
    fn rare(
        &mut self,
        ui: &mut egui::Ui,
        filter: &dto::Filter,
        (rank, ids): (usize, &[i64]),
        account: i64,
        outcome: &mut Outcome,
    ) {
        let usable = filter.enabled && filter.target.is_some();
        if ui
            .add_enabled(
                usable && !self.busy,
                egui::Button::new("Appliquer à la boîte de réception…"),
            )
            .on_hover_text(
                "Pour le courrier déjà là. Dit d'abord combien de messages il rangerait ; rien ne \
                 bouge avant le second clic.",
            )
            .on_disabled_hover_text(if usable {
                "Une demande est déjà en cours."
            } else {
                "Un filtre désactivé, ou sans dossier, ne range rien."
            })
            .clicked()
        {
            self.busy = true;
            self.message = None;
            *outcome = Outcome::Try(filter.id);
            ui.close();
        }
        if ids.len() > 1 {
            let last = ids.len() - 1;
            let up = ui
                .add_enabled(rank > 0 && !self.busy, egui::Button::new("Monter"))
                .on_hover_text("Essayer ce filtre avant le précédent");
            let down = ui
                .add_enabled(rank < last && !self.busy, egui::Button::new("Descendre"))
                .on_hover_text("Essayer ce filtre après le suivant");
            if up.clicked() || down.clicked() {
                let mut order = ids.to_vec();
                let other = if up.clicked() { rank - 1 } else { rank + 1 };
                order.swap(rank, other);
                self.busy = true;
                *outcome = Outcome::Reorder {
                    account,
                    ids: order,
                };
                ui.close();
            }
        }
        ui.separator();
        ui.weak(match filter.moved {
            0 => "Rien rangé pour l'instant".to_owned(),
            1 => "1 message rangé".to_owned(),
            n => format!("{n} messages rangés"),
        });
    }

    /// Ce qu'un essai à blanc a compté, et le second clic.
    fn preview_panel(
        &mut self,
        ui: &mut egui::Ui,
        filter: &dto::Filter,
        targets: &[Target],
        outcome: &mut Outcome,
    ) {
        let Some(preview) = self.preview.clone() else {
            return;
        };
        let target = target_name(filter.target, targets);
        if preview.staged == 0 {
            let said = if preview.matched == 0 {
                "Aucun message de la boîte de réception ne correspond.".to_owned()
            } else {
                let why = preview.last_refusal.as_deref().map(crate::plain::refusal);
                let why = why.map(|it| it.trim_end_matches('.'));
                let why = why.map(|it| format!(" — {it}")).unwrap_or_default();
                match preview.matched {
                    1 => format!("1 message correspond, mais il ne peut pas être rangé{why}."),
                    n => format!("{n} messages correspondent, mais aucun ne peut être rangé{why}."),
                }
            };
            ui.horizontal(|ui| {
                ui.label(said);
                if ui.button("Fermer").clicked() {
                    self.preview = None;
                }
            });
            return;
        }
        let mut said = match preview.staged {
            1 => format!("1 message de la boîte de réception irait dans « {target} »."),
            n => format!("{n} messages de la boîte de réception iraient dans « {target} »."),
        };
        match preview.refused {
            0 => {}
            1 => said.push_str(" 1 autre correspond, mais ne peut pas être rangé."),
            n => said.push_str(&format!(
                " {n} autres correspondent, mais ne peuvent pas être rangés."
            )),
        }
        ui.label(said);
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!self.busy, egui::Button::new("Les déplacer"))
                .clicked()
            {
                self.busy = true;
                *outcome = Outcome::Apply(preview.filter);
                self.preview = None;
            }
            if ui.button("Annuler").clicked() {
                self.preview = None;
            }
        });
    }

    fn form(&mut self, ui: &mut egui::Ui, targets: &[Target], outcome: &mut Outcome) {
        let busy = self.busy;
        let Some(form) = &mut self.editing else {
            return;
        };
        let mut close = false;
        // Collant : un formulaire ouvert en entier ne se replie pas sous la main.
        self.detailed |= !form.is_simple();
        let title = if form.id.is_some() {
            "Modifier le filtre"
        } else {
            "Nouveau filtre"
        };
        ui.label(phrase(ui, &[(title, true)]));
        ui.add_space(6.0);
        if self.detailed {
            detailed(ui, form, targets);
        } else {
            self.detailed = simple(ui, form, targets);
        }
        if targets.is_empty() {
            ui.colored_label(
                crate::theme::warn(ui.ctx()),
                "Ce compte n'a pas d'autre dossier que la boîte de réception : synchronisez-le, \
                 ou créez le dossier dans votre messagerie.",
            );
        }
        ui.add_space(6.0);
        ui.weak("Le courrier déjà reçu ne bouge pas.");
        if form.id.is_none() {
            ui.weak(THUNDERBIRD);
        }
        ui.add_space(10.0);
        let save = if form.id.is_some() {
            "Enregistrer"
        } else {
            "Créer le filtre"
        };

        ui.horizontal(|ui| {
            if ui
                .add_enabled(form.target.is_some() && !busy, crate::theme::primary(save))
                .on_disabled_hover_text("Choisissez le dossier où ranger.")
                .clicked()
            {
                let mut form = form.clone();
                if !self.detailed
                    && let Some(it) = form.conditions.first_mut()
                {
                    it.value = meant(&it.value);
                }
                *outcome = Outcome::Save(Box::new(form));
            }
            if ui.add(crate::theme::link(ui, "Annuler")).clicked() {
                close = true;
            }
            if form.target.is_none() {
                ui.weak("Choisissez le dossier où ranger.");
            }
        });
        if matches!(outcome, Outcome::Save(_)) {
            self.busy = true;
            self.message = None;
        }
        if close {
            self.editing = None;
        }
    }

    /// La liste d'un compte est arrivée.
    pub fn listed(&mut self, account: i64, filters: Vec<dto::Filter>) {
        // Une réponse pour un compte qu'on ne regarde plus est jetée : la page a changé de
        // compte pendant qu'elle voyageait.
        if self.account == Some(account) {
            self.filters = Some(filters);
            self.busy = false;
        }
    }

    /// Un enregistrement a réussi : le formulaire se ferme sur ce qui a été rangé.
    pub fn saved(&mut self, filter: &dto::Filter) {
        self.busy = false;
        self.failed = false;
        self.message = Some(format!("Filtre « {} » enregistré.", filter.name));
        if self
            .editing
            .as_ref()
            .is_some_and(|it| it.id.is_none() || it.id == Some(filter.id))
        {
            self.editing = None;
        }
    }

    /// Le démon a mis l'application en file : la page suit ce job.
    pub fn started(&mut self, filter: i64, dry_run: bool, job: &dto::Job) {
        self.busy = true;
        self.failed = false;
        self.message = None;
        self.pending = Some(Pending {
            job: job.id,
            filter,
            dry_run,
            state: job.state.clone(),
            done: job.done,
            total: job.total,
        });
    }

    /// Relit le job suivi dans la liste des jobs. Rend vrai quand une application **réelle**
    /// vient de finir : la liste des filtres est alors à relire, ses compteurs ont bougé.
    ///
    /// Un job absent de la liste — le démon a redémarré, l'historique l'a oublié — n'est pas
    /// attendu pour toujours : la page le dit et rend la main.
    pub fn follow(&mut self, jobs: &[dto::Job]) -> bool {
        let Some(pending) = &mut self.pending else {
            return false;
        };
        let Some(job) = jobs.iter().find(|it| it.id == pending.job) else {
            self.pending = None;
            self.refused(
                "mailcore a peut-être redémarré entre-temps : on ne sait pas si le filtre a fini. \
                 Regardez la boîte de réception, puis recommencez si besoin."
                    .to_owned(),
            );
            return false;
        };
        pending.state.clone_from(&job.state);
        pending.done = job.done;
        pending.total = job.total;
        let (filter, dry_run) = (pending.filter, pending.dry_run);
        match (job.state.as_str(), &job.filter) {
            ("queued" | "running", _) => false,
            // **Les nombres décident, pas l'état** : une application réelle annulée pendant sa
            // poussée a déjà mis en file, et les messages ont déjà quitté la liste. Dire « rien »
            // serait faux ; la phrase du job dit ce qui reste à pousser.
            (_, Some(applied)) if !dry_run && applied.staged > 0 => {
                self.pending = None;
                self.applied(filter, dry_run, applied, job.message.as_deref());
                true
            }
            ("done", Some(applied)) => {
                self.pending = None;
                self.applied(filter, dry_run, applied, job.message.as_deref());
                !dry_run
            }
            ("cancelled", _) => {
                self.pending = None;
                self.refused("Annulé : aucun message n'a bougé.".to_owned());
                false
            }
            _ => {
                self.pending = None;
                self.refused(
                    job.message
                        .clone()
                        .unwrap_or_else(|| "L'application du filtre a échoué.".to_owned()),
                );
                !dry_run
            }
        }
    }

    /// Une application est finie, et voici ses nombres.
    fn applied(
        &mut self,
        filter: i64,
        dry_run: bool,
        applied: &dto::FilterApplied,
        said: Option<&str>,
    ) {
        self.busy = false;
        self.failed = false;
        if dry_run {
            self.preview = Some(Preview {
                filter,
                matched: applied.matched,
                staged: applied.staged,
                refused: applied.refused,
                last_refusal: applied.last_refusal.clone(),
            });
            return;
        }
        self.preview = None;
        // La phrase du job dit si la poussée a eu lieu : elle est composée après la décision,
        // par celui qui l'a prise.
        self.message = Some(match (applied.staged, said) {
            (0, _) => "Aucun message n'a bougé : la boîte de réception a changé depuis le \
                       comptage."
                .to_owned(),
            (_, Some(said)) => format!("{said}."),
            (1, None) => "1 message rangé.".to_owned(),
            (n, None) => format!("{n} messages rangés."),
        });
    }

    /// Un refus du démon, ou une coupure.
    pub fn refused(&mut self, message: String) {
        self.busy = false;
        self.failed = true;
        self.message = Some(message);
        // Un essai à blanc refusé ne laisse pas un « Les déplacer » qui ne repose sur rien.
        self.preview = None;
    }
}

/// Ce que des déplacements refusés ont laissé en place.
fn stayed(refused: u64) -> String {
    match refused {
        1 => {
            "1 message n'a pas pu être rangé : il est resté dans la boîte de réception.".to_owned()
        }
        n => format!(
            "{n} messages n'ont pas pu être rangés : ils sont restés dans la boîte de réception."
        ),
    }
}

/// Un filtre en une phrase. Vrai quand tous les réglages sont demandés.
fn simple(ui: &mut egui::Ui, form: &mut Form, targets: &[Target]) -> bool {
    let mut value = sender(&form.conditions).map_or_else(String::new, |it| it.value.clone());
    let before = value.clone();
    ui.horizontal_wrapped(|ui| {
        ui.label("Ce qui vient de");
        let field = egui::TextEdit::singleline(&mut value)
            .desired_width(210.0)
            .hint_text("adresse, domaine ou nom");
        crate::theme::field(ui, field)
            .named("Ce qui vient de")
            .first();
        ui.label("va dans");
        target_choice(ui, &mut form.target, targets);
    });
    if value != before
        && let Some(it) = form.conditions.first_mut()
    {
        it.value.clone_from(&value);
        form.sender_changed(&before);
    }
    ui.add_space(4.0);
    let typed = meant(&value);
    if !typed.is_empty() {
        // La comparaison n'est pas demandée, donc elle se dit.
        ui.weak(match deduced(&typed) {
            Operator::Is => format!("Seulement le courrier de « {typed} »."),
            Operator::EndsWith => format!("Toutes les adresses qui finissent par « {typed} »."),
            Operator::Contains => {
                format!("Tout expéditeur dont le nom ou l'adresse contient « {typed} ».")
            }
        });
    }
    ui.add(crate::theme::link(ui, "Plus de réglages"))
        .on_hover_text("Le destinataire, le sujet, plusieurs conditions, le nom du filtre")
        .clicked()
}

/// Le choix du dossier.
fn target_choice(ui: &mut egui::Ui, target: &mut Option<i64>, targets: &[Target]) {
    let list = egui::ComboBox::from_id_salt("filtre-cible").selected_text(match target {
        Some(_) => target_name(*target, targets),
        None => "choisir un dossier".to_owned(),
    });
    crate::theme::drop_list(ui, list, |ui| {
        for (id, name) in targets {
            crate::theme::entry_for(ui, target, Some(*id), name);
        }
    })
    .named("Dossier où ranger");
}

/// Tous les réglages d'un filtre.
fn detailed(ui: &mut egui::Ui, form: &mut Form, targets: &[Target]) {
    ui.horizontal(|ui| {
        ui.label("Nom");
        crate::theme::field(
            ui,
            egui::TextEdit::singleline(&mut form.name).hint_text("Lettres d'information"),
        )
        .named("Nom")
        .first();
    });
    ui.add_space(8.0);

    let single = form.conditions.len() == 1;
    ui.horizontal(|ui| {
        ui.label("Quand un message arrive et que");
        // Avec une seule condition, « toutes » et « l'une » disent la même chose.
        if !single {
            crate::theme::boxed(ui);
            ui.radio_value(&mut form.match_all, true, "toutes ces conditions")
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            ui.radio_value(&mut form.match_all, false, "l'une de ces conditions")
                .on_hover_cursor(egui::CursorIcon::PointingHand);
        }
    });
    let mut removed = None;
    for (rank, condition) in form.conditions.iter_mut().enumerate() {
        ui.horizontal(|ui| {
            let list = egui::ComboBox::from_id_salt(("filtre-champ", rank))
                .selected_text(field_label(condition.field));
            crate::theme::drop_list(ui, list, |ui| {
                for (field, label) in FIELDS {
                    crate::theme::entry_for(ui, &mut condition.field, field, label);
                }
            })
            .named(&format!("Champ de la condition {}", rank + 1));
            let list = egui::ComboBox::from_id_salt(("filtre-comparaison", rank))
                .selected_text(operator_label(condition.operator));
            crate::theme::drop_list(ui, list, |ui| {
                for (operator, label) in OPERATORS {
                    crate::theme::entry_for(ui, &mut condition.operator, operator, label);
                }
            })
            .named(&format!("Comparaison de la condition {}", rank + 1));
            crate::theme::field(
                ui,
                egui::TextEdit::singleline(&mut condition.value)
                    .desired_width(260.0)
                    .hint_text(match condition.field {
                        Field::Subject => "un mot du sujet",
                        _ => "adresse, domaine ou nom",
                    }),
            )
            .named(&format!("Valeur de la condition {}", rank + 1));
            if !single
                && ui
                    .small_button("✕")
                    .named(&format!("Retirer la condition {}", rank + 1))
                    .on_hover_text("Retirer cette condition")
                    .clicked()
            {
                removed = Some(rank);
            }
        });
    }
    if let Some(rank) = removed {
        form.conditions.remove(rank);
    }
    if ui.button("＋ Autre condition").clicked() {
        form.conditions.push(dto::FilterCondition {
            field: Field::From,
            operator: Operator::Is,
            value: String::new(),
        });
    }
    if form
        .conditions
        .iter()
        .any(|it| it.operator == Operator::EndsWith && it.field != Field::Subject)
    {
        // Le point 7 de la conception : le suffixe est celui de Thunderbird, et l'écran le
        // dit plutôt que de laisser découvrir le cas de `nonexemple.fr`.
        ui.weak(
            "« finit par » compare la fin de l'adresse : « @exemple.fr » désigne le \
                 domaine ; « exemple.fr » prend aussi « nonexemple.fr ».",
        );
    }
    ui.add_space(6.0);

    ui.horizontal(|ui| {
        ui.label("le ranger dans");
        target_choice(ui, &mut form.target, targets);
    });
    crate::theme::check(ui, &mut form.enabled, "Filtre actif");
}

/// Un dossier qu'un filtre peut viser : ni la boîte de réception, ni ce que le fournisseur vide
/// — le démon refuserait, et l'écran ne propose pas ce qui serait refusé.
fn is_target(folder: &dto::Folder) -> bool {
    !matches!(folder.kind.as_str(), "inbox" | "trash" | "junk")
}

/// Ce dossier est-il de ce compte ? Par numéro ; à défaut — un démon d'avant les filtres —, par
/// nom, ce qui ne sert qu'à afficher puisqu'un tel démon ne sert pas `filters.*`.
fn belongs(folder: &dto::Folder, account: i64, accounts: &[dto::Account]) -> bool {
    match folder.account_id {
        Some(id) => id == account,
        None => accounts
            .iter()
            .any(|it| it.id == account && it.name == folder.account),
    }
}

/// Le dossier cible, par son chemin, ou ce qu'on en sait.
fn target_name(target: Option<i64>, targets: &[Target]) -> String {
    match target {
        None => "aucun dossier".to_owned(),
        Some(id) => targets
            .iter()
            .find(|it| it.0 == id)
            .map_or_else(|| "un dossier disparu".to_owned(), |it| it.1.clone()),
    }
}

/// Une phrase pour un filtre : ses conditions, et où il range.
fn summary(filter: &dto::Filter, targets: &[Target]) -> String {
    let joint = if filter.match_all { " et " } else { " ou " };
    let conditions: Vec<String> = filter
        .conditions
        .iter()
        .map(|it| {
            format!(
                "{} {} « {} »",
                field_label(it.field),
                operator_label(it.operator),
                it.value
            )
        })
        .collect();
    format!(
        "Si {} → {}",
        conditions.join(joint),
        target_name(filter.target, targets)
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn account() -> dto::Account {
        serde_json::from_value(serde_json::json!({
            "id": 1,
            "name": "Perso",
            "address": "marie@exemple.fr",
            "can_send": true,
            "enabled": true,
        }))
        .unwrap()
    }

    fn folder(id: i64, path: &str, kind: &str, account: Option<i64>) -> dto::Folder {
        dto::Folder {
            id,
            account: if account == Some(2) {
                "Travail"
            } else {
                "Perso"
            }
            .to_owned(),
            account_id: account,
            path: path.to_owned(),
            kind: kind.to_owned(),
            total: 0,
            unread: 0,
        }
    }

    fn folders() -> Vec<dto::Folder> {
        vec![
            folder(1, "INBOX", "inbox", Some(1)),
            folder(2, "Lettres", "other", Some(1)),
            folder(3, "Ailleurs", "other", Some(2)),
            folder(5, "Corbeille", "trash", Some(1)),
            folder(6, "Spam", "junk", Some(1)),
        ]
    }

    fn a_filter() -> dto::Filter {
        serde_json::from_value(serde_json::json!({
            "id": 7,
            "account": 1,
            "name": "lettres",
            "position": 1,
            "enabled": true,
            "match_all": false,
            "conditions": [
                {"field": "from", "operator": "ends_with", "value": "@ailleurs.fr"},
                {"field": "subject", "operator": "contains", "value": "lettre"}
            ],
            "target": 2,
            "moved": 3,
            "refused": 0,
            "server_refused": 1,
            "server_last_refusal": "dossier introuvable",
        }))
        .unwrap()
    }

    fn draw(page: &mut Page) -> Outcome {
        let mut outcome = Outcome::Idle;
        egui::__run_test_ui(|ui| {
            outcome = page.show(ui, &[account()], &folders(), &Names::default());
        });
        outcome
    }

    fn states() -> Vec<Page> {
        let listed = |filters| Page {
            account: Some(1),
            filters: Some(filters),
            ..Page::default()
        };
        vec![
            Page::default(),
            Page::on(Some(1)),
            listed(Vec::new()),
            listed(vec![
                a_filter(),
                dto::Filter {
                    id: 8,
                    enabled: false,
                    target: None,
                    ..a_filter()
                },
            ]),
            Page {
                editing: Some(Form::new(1)),
                ..listed(Vec::new())
            },
            Page {
                editing: Some(Form::of(&a_filter())),
                busy: true,
                ..listed(vec![a_filter()])
            },
            Page {
                deleting: Some(7),
                ..listed(vec![a_filter()])
            },
            Page {
                preview: Some(Preview {
                    filter: 7,
                    matched: 4,
                    staged: 3,
                    refused: 1,
                    last_refusal: Some("déjà en cours".to_owned()),
                }),
                ..listed(vec![a_filter()])
            },
            Page {
                preview: Some(Preview {
                    filter: 7,
                    matched: 2,
                    staged: 0,
                    refused: 2,
                    last_refusal: None,
                }),
                message: Some("un refus".to_owned()),
                failed: true,
                ..listed(vec![a_filter()])
            },
            // Une application suivie, en attente puis en cours.
            Page {
                pending: Some(Pending {
                    job: 3,
                    filter: 7,
                    dry_run: true,
                    state: "queued".to_owned(),
                    done: 0,
                    total: 0,
                }),
                busy: true,
                ..listed(vec![a_filter()])
            },
            Page {
                pending: Some(Pending {
                    job: 3,
                    filter: 7,
                    dry_run: false,
                    state: "running".to_owned(),
                    done: 12,
                    total: 40,
                }),
                busy: true,
                ..listed(vec![a_filter()])
            },
        ]
    }

    #[test]
    fn every_state_of_the_page_draws_without_panicking() {
        for mut page in states() {
            draw(&mut page);
        }
    }

    #[test]
    fn a_page_that_nobody_clicked_asks_for_nothing() {
        // Une page qui rendrait `Apply` sans clic déplacerait du courrier à chaque image.
        for mut page in states() {
            assert_eq!(draw(&mut page), Outcome::Idle, "{page:?}");
        }
    }

    #[test]
    fn drawing_twice_keeps_the_form_and_the_preview() {
        let mut page = Page {
            editing: Some(Form {
                name: "en cours".to_owned(),
                ..Form::new(1)
            }),
            ..states().remove(2)
        };
        draw(&mut page);
        draw(&mut page);
        assert_eq!(page.editing.as_ref().unwrap().name, "en cours");
        let mut page = states().remove(7);
        draw(&mut page);
        draw(&mut page);
        assert!(page.preview.is_some());
    }

    #[test]
    fn only_folders_of_the_account_and_never_its_inbox_are_targets() {
        let accounts = [account()];
        let all = folders();
        let targets: Vec<i64> = all
            .iter()
            .filter(|it| is_target(it) && belongs(it, 1, &accounts))
            .map(|it| it.id)
            .collect();
        assert_eq!(targets, [2]);
        // Un démon d'avant les filtres ne donne pas le numéro : le nom sert alors.
        let old = folder(4, "Vieux", "other", None);
        assert!(belongs(&old, 1, &accounts));
        assert!(!belongs(&old, 2, &accounts));
    }

    fn job(id: u64, state: &str, filter: Option<dto::FilterApplied>, said: &str) -> dto::Job {
        dto::Job {
            filter,
            ..serde_json::from_value(serde_json::json!({
                "id": id,
                "kind": "filter",
                "state": state,
                "done": 10,
                "total": 40,
                "message": said,
                "queued_at": 1,
            }))
            .unwrap()
        }
    }

    fn numbers() -> dto::FilterApplied {
        dto::FilterApplied {
            matched: 4,
            staged: 3,
            refused: 1,
            last_refusal: None,
        }
    }

    #[test]
    fn a_count_waits_for_its_job_then_shows_a_preview_and_says_nothing_moved() {
        let mut page = states().remove(3);
        page.started(7, true, &job(40, "queued", None, ""));
        assert!(page.busy);
        assert!(!page.follow(&[job(40, "queued", None, "")]));
        assert!(!page.follow(&[job(40, "running", None, "")]));
        assert_eq!(page.pending.as_ref().map(|it| it.done), Some(10));
        assert!(
            page.preview.is_none(),
            "un comptage pas fini a montré un résultat"
        );
        assert!(!page.follow(&[job(40, "done", Some(numbers()), "4 correspondent")]));
        assert_eq!(page.preview.as_ref().map(|it| it.staged), Some(3));
        assert!(page.pending.is_none() && !page.busy);
        assert!(
            page.message.is_none(),
            "un essai à blanc a parlé de déplacement"
        );
    }

    #[test]
    fn a_real_run_says_what_its_job_said_and_asks_for_the_list_again() {
        let mut page = states().remove(3);
        page.started(7, false, &job(41, "queued", None, ""));
        let said = "3 messages rangés, chez le fournisseur aussi";
        assert!(page.follow(&[job(41, "done", Some(numbers()), said)]));
        assert!(
            page.message
                .as_deref()
                .unwrap()
                .contains("3 messages rangés")
        );
        assert!(!page.failed && !page.busy);
    }

    #[test]
    fn a_real_run_cancelled_after_staging_says_what_was_staged_and_not_nothing() {
        let mut page = states().remove(3);
        page.started(7, false, &job(43, "queued", None, ""));
        let said = "3 messages rangés ici — annulé avant de le dire au fournisseur, qui le saura à la \
                    prochaine synchronisation";
        assert!(
            page.follow(&[job(43, "cancelled", Some(numbers()), said)]),
            "la liste n'est pas relue alors que des messages sont partis"
        );
        let message = page.message.as_deref().unwrap();
        assert!(message.contains("3 messages rangés"), "{message}");
        assert!(!message.contains("rien"), "{message}");
    }

    #[test]
    fn a_lost_cancelled_or_failed_job_gives_the_hand_back_with_a_sentence() {
        for (jobs, phrase) in [
            (Vec::new(), "on ne sait pas si le filtre a fini"),
            (vec![job(42, "cancelled", None, "")], "Annulé"),
            (
                vec![job(42, "failed", None, "ce filtre n'existe plus")],
                "n'existe plus",
            ),
        ] {
            let mut page = states().remove(3);
            page.preview = None;
            page.started(7, true, &job(42, "queued", None, ""));
            page.follow(&jobs);
            assert!(page.pending.is_none() && !page.busy && page.failed);
            assert!(
                page.message.as_deref().unwrap().contains(phrase),
                "{:?}",
                page.message
            );
            assert!(
                page.preview.is_none(),
                "pas de « Les déplacer » sur un échec"
            );
        }
    }

    #[test]
    fn a_list_for_an_account_no_longer_shown_is_dropped() {
        let mut page = Page::on(Some(1));
        page.listed(2, vec![a_filter()]);
        assert!(page.filters.is_none());
        page.listed(1, vec![a_filter()]);
        assert_eq!(page.filters.as_ref().map(Vec::len), Some(1));
    }

    use crate::settle::tests::{Screen, click_through, settled};

    /// Joue ces clics et rend ce que la page a demandé en chemin.
    fn after(page: &mut Page, path: &[&str]) -> (Outcome, String) {
        after_with(page, path, &[account()])
    }

    fn after_with(page: &mut Page, path: &[&str], accounts: &[dto::Account]) -> (Outcome, String) {
        let mut screen = Screen::new();
        let mut asked = Outcome::Idle;
        let mut draw = |ui: &mut egui::Ui| match page.show(
            ui,
            accounts,
            &folders(),
            &Names::of(&folders(), accounts),
        ) {
            Outcome::Idle => {}
            other => asked = other,
        };
        click_through(&mut screen, path, &mut draw);
        let said = settled(&mut screen, &mut draw)
            .into_iter()
            .map(|it| it.0 + "\n")
            .collect();
        (asked, said)
    }

    /// Une page qui montre ces filtres.
    fn listing(filters: Vec<dto::Filter>) -> Page {
        Page {
            account: Some(1),
            filters: Some(filters),
            ..Page::default()
        }
    }

    fn two() -> Page {
        listing(vec![
            a_filter(),
            dto::Filter {
                id: 8,
                name: "autres".to_owned(),
                ..a_filter()
            },
        ])
    }

    #[test]
    fn every_hidden_gesture_of_a_filter_is_reachable() {
        let (asked, said) = after(&mut two(), &["Plus"]);
        assert_eq!(asked, Outcome::Idle, "ouvrir un menu a agi");
        for label in ["Monter", "Descendre", "3 messages rangés"] {
            assert!(said.contains(label), "{label} manque : {said}");
        }

        let (asked, _) = after(&mut two(), &["Plus", "Appliquer à la boîte de réception…"]);
        assert_eq!(asked, Outcome::Try(7));
        let (asked, _) = after(&mut two(), &["Plus", "Descendre"]);
        let ids = vec![8, 7];
        assert_eq!(asked, Outcome::Reorder { account: 1, ids });
        // Le premier ne monte pas.
        assert_eq!(after(&mut two(), &["Plus", "Monter"]).0, Outcome::Idle);

        // La question survit à la fermeture du menu, et seul le second clic supprime.
        let mut page = two();
        let (asked, said) = after(&mut page, &["Retirer"]);
        assert_eq!(asked, Outcome::Idle, "supprimé sans confirmation");
        assert!(said.contains("Retirer ce filtre ?"), "{said}");
        assert_eq!(after(&mut page, &["Retirer"]).0, Outcome::Delete(7));

        let mut page = two();
        after(&mut page, &["Modifier"]);
        assert_eq!(page.editing.as_ref().and_then(|it| it.id), Some(7));
    }

    #[test]
    fn what_is_wrong_with_a_filter_stays_in_sight() {
        let (_, said) = after(
            &mut listing(vec![dto::Filter {
                enabled: false,
                target: None,
                ..a_filter()
            }]),
            &[],
        );
        for expected in [
            "désactivé",
            "Son dossier n'existe plus",
            "dossier introuvable",
        ] {
            assert!(said.contains(expected), "{expected} manque : {said}");
        }
        // Et un filtre qui ne range rien ne s'applique pas.
        let mut idle = listing(vec![dto::Filter {
            enabled: false,
            ..a_filter()
        }]);
        let path = ["Plus", "Appliquer à la boîte de réception…"];
        assert_eq!(after(&mut idle, &path).0, Outcome::Idle);
    }

    #[test]
    fn the_form_shows_the_least_and_grows_with_its_conditions() {
        let mut page = listing(Vec::new());
        let (asked, said) = after(&mut page, &["＋ Nouveau filtre"]);
        assert_eq!(asked, Outcome::Idle);
        assert!(!said.contains("l'une de ces conditions"), "{said}");
        assert!(!said.contains("Filtre actif"), "{said}");
        for expected in ["Ce qui vient de", "Thunderbird", "Choisissez le dossier"] {
            assert!(said.contains(expected), "{expected} manque : {said}");
        }
        after(
            &mut page,
            &[
                "Plus de réglages",
                "＋ Autre condition",
                "l'une de ces conditions",
                "Filtre actif",
            ],
        );
        let form = page.editing.clone().unwrap();
        assert_eq!(form.conditions.len(), 2);
        assert!(!form.match_all && !form.enabled);
        // Sans dossier, rien ne s'enregistre ; avec, si.
        assert_eq!(after(&mut page, &["Créer le filtre"]).0, Outcome::Idle);
        page.editing.as_mut().unwrap().target = Some(2);
        let (asked, _) = after(&mut page, &["✕", "Créer le filtre"]);
        let Outcome::Save(saved) = asked else {
            panic!("{asked:?}");
        };
        assert_eq!(saved.conditions.len(), 1);
        assert!(!saved.match_all, "retirer une condition a changé la règle");
    }

    /// Une phrase à remplir suffit : la comparaison et le nom suivent la saisie, et se disent.
    #[test]
    fn a_sender_and_a_folder_are_enough() {
        for (typed, operator, says) in [
            (
                "marie@exemple.fr",
                Operator::Is,
                "Seulement le courrier de « marie@exemple.fr »",
            ),
            (
                "@exemple.fr",
                Operator::EndsWith,
                "finissent par « @exemple.fr »",
            ),
            ("Gazette", Operator::Contains, "contient « Gazette »"),
            (
                "Marie <marie@exemple.fr>",
                Operator::Is,
                "Seulement le courrier de « marie@exemple.fr »",
            ),
        ] {
            let mut page = listing(Vec::new());
            after(&mut page, &["＋ Nouveau filtre"]);
            let form = page.editing.as_mut().unwrap();
            form.conditions[0].value = typed.to_owned();
            form.sender_changed("");
            let (_, said) = after(&mut page, &["choisir un dossier", "Lettres"]);
            assert!(said.contains(says), "{said}");
            let Outcome::Save(saved) = after(&mut page, &["Créer le filtre"]).0 else {
                panic!("rien d'enregistré");
            };
            assert_eq!(saved.conditions[0].operator, operator);
            assert_eq!(saved.conditions[0].value, meant(typed));
            assert_eq!((saved.name.as_str(), saved.target), (typed, Some(2)));
        }
        // Un nom choisi ne suit pas.
        let mut form = Form {
            name: "à moi".to_owned(),
            ..Form::new(1)
        };
        form.conditions[0].value = "x".to_owned();
        form.sender_changed("");
        assert_eq!(form.name, "à moi");
    }

    /// Ce qui ne tient pas dans la phrase se montre en entier : rien n'est changé dans le dos.
    #[test]
    fn a_filter_the_phrase_cannot_tell_opens_in_full() {
        let only = |operator, value: &str| dto::Filter {
            conditions: vec![dto::FilterCondition {
                field: Field::From,
                operator,
                value: value.to_owned(),
            }],
            ..a_filter()
        };
        let plain = only(Operator::Is, "marie@exemple.fr");
        let mut page = listing(vec![plain.clone()]);
        let (_, said) = after(&mut page, &[]);
        assert!(
            said.contains("Ce qui vient de marie@exemple.fr va dans Lettres"),
            "{said}"
        );
        assert!(said.contains("lettres\n"), "le nom choisi : {said}");
        assert!(!after(&mut page, &["Modifier"]).1.contains("Filtre actif"));
        for odd in [
            a_filter(),
            only(Operator::Contains, "marie@exemple.fr"),
            dto::Filter {
                enabled: false,
                ..plain
            },
        ] {
            let (_, said) = after(&mut listing(vec![odd]), &["Modifier"]);
            assert!(said.contains("Filtre actif"), "{said}");
        }
    }

    #[test]
    fn the_account_choice_appears_with_a_second_account_and_the_help_unfolds() {
        let mut second = account();
        second.id = 2;
        second.name = "Travail".to_owned();
        second.address = Some("paul@exemple.fr".to_owned());
        let mut page = listing(Vec::new());
        assert!(!after(&mut page, &[]).1.contains("Compte"));
        let both = [account(), second];
        let path = ["Perso", "Travail"];
        assert_eq!(after_with(&mut page, &path, &both).0, Outcome::Load(2));

        let mut page = listing(Vec::new());
        assert!(!after(&mut page, &[]).1.contains("Thunderbird"));
        let (asked, said) = after(&mut page, &["Comment ça marche ?"]);
        assert_eq!(asked, Outcome::Idle);
        assert!(said.contains("Thunderbird"), "{said}");
    }

    #[test]
    fn a_filter_being_written_is_not_lost_to_another_account() {
        let mut second = account();
        second.id = 2;
        second.name = "autre".to_owned();
        let accounts = [account(), second];
        let mut page = two();
        let first = page.filters.as_ref().unwrap()[0].clone();
        assert!(!page.unsaved());
        assert!(after_with(&mut page, &[], &accounts).1.contains("Compte\n"));
        for untouched in [Form::new(1), Form::of(&first)] {
            page.editing = Some(untouched);
            assert!(!page.unsaved(), "ouvert, rien de tapé");
            page.editing.as_mut().unwrap().name = "autre nom".to_owned();
            assert!(page.unsaved());
            let (asked, said) = after_with(&mut page, &[], &accounts);
            assert_eq!(asked, Outcome::Idle);
            assert!(!said.contains("Compte\n"), "{said}");
        }
    }

    #[test]
    fn every_gesture_of_the_filters_answers_the_mouse() {
        crate::feedback::check("filtres, Plus", &["Plus"], || {
            let mut page = states().swap_remove(3);
            move |ui: &mut egui::Ui| {
                page.show(ui, &[account()], &folders(), &Names::default());
            }
        });
        for path in [
            &["choisir un dossier"][..],
            &["Plus de réglages"],
            &["Plus de réglages", "Expéditeur"],
        ] {
            crate::feedback::check(&path.join(", "), path, || {
                let mut page = states().swap_remove(4);
                move |ui: &mut egui::Ui| {
                    page.show(ui, &[account()], &folders(), &Names::default());
                }
            });
        }
        crate::feedback::check("filtres, conditions", &[], || {
            let mut page = Page {
                busy: false,
                ..states().swap_remove(5)
            };
            move |ui: &mut egui::Ui| {
                page.show(ui, &[account()], &folders(), &Names::default());
            }
        });
        for at in 0..states().len() {
            let page = || states().swap_remove(at);
            let still = page().filters.is_none() && page().editing.is_none();
            if still || page().busy {
                continue;
            }
            crate::feedback::check(&format!("filtres {at}"), &[], || {
                let mut page = page();
                move |ui: &mut egui::Ui| {
                    page.show(ui, &[account()], &folders(), &Names::default());
                }
            });
        }
    }
}
