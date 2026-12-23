//! Le mode capture : ouvrir un écran donné, attendre qu'il soit chargé, l'écrire en PNG, sortir.
//!
//! Actif seulement quand [`OUT_ENV`] nomme un fichier, comme les bancs de [`crate::Bench`] —
//! c'est `cargo xtask captures` qui le pose, sur une boîte jetable. Il n'ouvre ni journal ni
//! profil Thunderbird, et ne marque rien lu : deux captures de la même boîte montrent la même
//! chose.
//!
//! La sortie est garantie par un fil à part ([`watchdog`]) : un délai compté dans la boucle de
//! dessin ne se déclencherait pas si le système cessait de demander des images.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use super::Shell;
use crate::look::Text;
use crate::worker::Compose;

/// Le PNG à écrire. Sa présence active le mode.
const OUT_ENV: &str = "MAILCORE_UI_CAPTURE";
/// L'écran : `list`, `message:N`, `message:N/geste` — voir [`Act`] —, `search:texte`, `settings`, `filters`, `compose`, `drafts`,
/// `outbox`, `activity`.
const SCREEN_ENV: &str = "MAILCORE_UI_CAPTURE_SCREEN";
/// `light` ou `dark`.
const THEME_ENV: &str = "MAILCORE_UI_CAPTURE_THEME";
/// `largeurxhauteur`, en points.
const SIZE_ENV: &str = "MAILCORE_UI_CAPTURE_SIZE";
/// Pixels par point : 1 par défaut, 1.5 pour un écran dense.
const SCALE_ENV: &str = "MAILCORE_UI_CAPTURE_SCALE";

/// La taille du texte : `normal`, `large`, `larger`.
const TEXT_ENV: &str = "MAILCORE_UI_CAPTURE_TEXT";
/// Un état que la boîte jetable ne produit pas : voir [`Staged`].
const STATE_ENV: &str = "MAILCORE_UI_CAPTURE_STATE";
/// Posée, les comptes importés passent pour réglés : la boîte jetable n'en a aucun qui envoie, et
/// ses boutons grisés ne montreraient pas l'écran de tous les jours. En mémoire seulement.
const SENDER_ENV: &str = "MAILCORE_UI_CAPTURE_SENDER";

/// Au-delà, le processus sort en erreur, quoi qu'il fasse.
const DEADLINE: Duration = Duration::from_secs(20);
/// Après que l'écran est prêt, le temps laissé aux dernières réponses et à la mise en page.
const SETTLE: Duration = Duration::from_millis(600);
/// Au-delà, on capture à la taille que le système a bien voulu donner.
const SIZE_PATIENCE: Duration = Duration::from_secs(2);

/// Le pas en cours, pour que la sortie forcée dise où la capture s'est arrêtée.
static REACHED: AtomicU8 = AtomicU8::new(0);

/// L'écran demandé.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Screen {
    /// La liste, sans message ouvert.
    List,
    /// Le N-ième message de la liste, à partir de 1, et le geste à y faire.
    Message(usize, Option<Act>),
    /// Les résultats d'une recherche.
    Search(String),
    /// La fenêtre des paramètres.
    Settings,
    /// La fenêtre des filtres.
    Filters,
    /// La fenêtre de rédaction.
    Compose,
    /// La vue des brouillons.
    Drafts,
    /// La file d'envoi.
    Outbox,
    /// La vue des tâches.
    Activity,
}

/// Un état joué : la boîte jetable n'a ni compte, ni démon, ni file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Staged {
    /// Le service ne répond plus.
    Offline,
    /// Le deuxième compte n'a pas de mot de passe.
    Secret,
    /// Le compte « atelier » est déplié.
    Unfolded,
    /// La colonne d'une petite fenêtre est ouverte.
    Column,
    /// Le menu « Paramètres » est ouvert.
    Menu,
    /// Un message vient d'être mis en file.
    Sent,
    /// Un message vient d'être archivé.
    Filed,
    /// Le choix d'un dossier est ouvert.
    Choosing,
    /// Le service est trop ancien pour ranger.
    Outdated,
    /// Deux messages sont choisis.
    Picked,
    /// Et le choix du dossier est ouvert.
    PickedChoosing,
    /// La liste a été refusée.
    Refused,
    /// Un filtre s'écrit.
    NewFilter,
    /// Un compte s'ajoute, et Thunderbird en connaît un.
    NewAccount,
    /// Il ne manque que le mot de passe.
    Password,
}

impl Staged {
    fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "offline" => Self::Offline,
            "secret" => Self::Secret,
            "unfolded" => Self::Unfolded,
            "column" => Self::Column,
            "menu" => Self::Menu,
            "sent" => Self::Sent,
            "filed" => Self::Filed,
            "choosing" => Self::Choosing,
            "outdated" => Self::Outdated,
            "picked" => Self::Picked,
            "new-filter" => Self::NewFilter,
            "new-account" => Self::NewAccount,
            "password" => Self::Password,
            "picked-choosing" => Self::PickedChoosing,
            "refused" => Self::Refused,
            _ => return None,
        })
    }
}

/// Un geste dans un message ouvert. **Aucun n'écrit ni n'ouvre rien** : la capture montre la
/// question, elle n'y répond pas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    /// `text` : le corps en texte.
    Text,
    /// `preview:P` : l'aperçu de la pièce de rang P, à partir de 0.
    Preview(usize),
    /// `danger:P` : la confirmation d'une pièce dangereuse.
    Danger(usize),
    /// `reply` : une réponse commencée sous le message.
    Reply,
    /// `link` : la confirmation du premier lien.
    Link,
}

impl Act {
    fn parse(raw: &str) -> Option<Self> {
        let rank = |prefix| raw.strip_prefix(prefix)?.parse().ok();
        match raw {
            "text" => Some(Self::Text),
            "link" => Some(Self::Link),
            "reply" => Some(Self::Reply),
            _ => rank("preview:")
                .map(Self::Preview)
                .or_else(|| rank("danger:").map(Self::Danger)),
        }
    }
}

impl Screen {
    /// Lit la valeur de [`SCREEN_ENV`].
    fn parse(raw: &str) -> Option<Self> {
        if let Some(rank) = raw.strip_prefix("message:") {
            let (rank, act) = match rank.split_once('/') {
                Some((rank, act)) => (rank, Some(Act::parse(act)?)),
                None => (rank, None),
            };
            let rank = rank.parse().ok().filter(|&n| n > 0)?;
            return Some(Self::Message(rank, act));
        }
        if let Some(query) = raw.strip_prefix("search:") {
            return (!query.trim().is_empty()).then(|| Self::Search(query.to_owned()));
        }
        Some(match raw {
            "list" => Self::List,
            "settings" => Self::Settings,
            "filters" => Self::Filters,
            "compose" => Self::Compose,
            "drafts" => Self::Drafts,
            "outbox" => Self::Outbox,
            "activity" => Self::Activity,
            _ => return None,
        })
    }
}

/// Ce qu'il faut capturer.
#[derive(Debug, Clone)]
pub struct Plan {
    out: PathBuf,
    screen: Screen,
    theme: egui::Theme,
    /// En points sans agrandissement : la taille de la fenêtre, telle que le système la donne.
    size: egui::Vec2,
    scale: f32,
    text: Text,
    staged: Option<Staged>,
    sender: bool,
}

impl Plan {
    /// Ce que la fenêtre mesure pour egui, dont les points grandissent avec le texte.
    fn points(&self) -> egui::Vec2 {
        self.size / self.text.zoom()
    }
}

/// `1280x800`.
fn parse_size(raw: &str) -> Option<egui::Vec2> {
    let (width, height) = raw.split_once('x')?;
    let width: u16 = width.parse().ok()?;
    let height: u16 = height.parse().ok()?;
    (width > 0 && height > 0).then(|| egui::vec2(f32::from(width), f32::from(height)))
}

impl Plan {
    /// La demande de l'environnement : `None` sans [`OUT_ENV`].
    ///
    /// # Errors
    ///
    /// Une valeur illisible est refusée plutôt que remplacée par un défaut : une capture qui
    /// montre autre chose que ce qu'on a demandé se lit comme un défaut de l'interface.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let Some(out) = std::env::var_os(OUT_ENV) else {
            return Ok(None);
        };
        let read =
            |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.to_owned());
        let screen = read(SCREEN_ENV, "list");
        let theme = read(THEME_ENV, "light");
        let size = read(SIZE_ENV, "1280x800");
        let scale = read(SCALE_ENV, "1");
        let text = read(TEXT_ENV, "normal");
        let state = read(STATE_ENV, "");
        Ok(Some(Self {
            out: out.into(),
            screen: Screen::parse(&screen)
                .ok_or_else(|| anyhow::anyhow!("{SCREEN_ENV} : écran inconnu « {screen} »"))?,
            theme: match theme.as_str() {
                "light" => egui::Theme::Light,
                "dark" => egui::Theme::Dark,
                _ => anyhow::bail!("{THEME_ENV} : « light » ou « dark », pas « {theme} »"),
            },
            size: parse_size(&size)
                .ok_or_else(|| anyhow::anyhow!("{SIZE_ENV} : taille illisible « {size} »"))?,
            scale: scale
                .parse()
                .ok()
                .filter(|it| (0.5..=4.0).contains(it))
                .ok_or_else(|| anyhow::anyhow!("{SCALE_ENV} : échelle illisible « {scale} »"))?,
            text: match text.as_str() {
                "normal" => Text::Normal,
                "large" => Text::Large,
                "larger" => Text::Larger,
                _ => anyhow::bail!("{TEXT_ENV} : taille inconnue « {text} »"),
            },
            sender: std::env::var_os(SENDER_ENV).is_some(),
            staged: match state.as_str() {
                "" => None,
                other => Some(
                    Staged::parse(other)
                        .ok_or_else(|| anyhow::anyhow!("{STATE_ENV} : état inconnu « {other} »"))?,
                ),
            },
        }))
    }
}

/// Où en est la capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Thème, échelle, puis taille.
    Prepare(u8),
    /// Attendre le premier écran.
    Load,
    /// Attendre ce que l'écran demandé a demandé au service.
    Wait,
    /// Laisser la mise en page se poser, depuis cet instant.
    Settle(Instant),
    /// La capture est demandée.
    Shot,
    /// Fini, réussi ou non.
    Done,
}

impl Step {
    /// Un numéro, dans l'ordre de la déclaration.
    const fn rank(self) -> u8 {
        match self {
            Self::Prepare(_) => 1,
            Self::Load => 2,
            Self::Wait => 3,
            Self::Settle(_) => 4,
            Self::Shot => 5,
            Self::Done => 6,
        }
    }
}

/// Une capture en cours.
#[derive(Debug)]
pub struct Capture {
    plan: Plan,
    step: Step,
    sized_at: Option<Instant>,
    /// Le fil de la police de repli : sans elle, le CJK se capture en rectangles.
    fallback: Option<std::thread::JoinHandle<()>>,
    /// Vrai une fois le PNG écrit ; `main` en fait son code de sortie.
    written: Arc<AtomicBool>,
}

impl Capture {
    pub fn new(plan: Plan, written: Arc<AtomicBool>) -> Self {
        Self {
            plan,
            step: Step::Prepare(0),
            sized_at: None,
            fallback: None,
            written,
        }
    }

    /// Garde le fil de la police de repli, pour l'attendre.
    pub(super) fn fallback(&mut self, handle: Option<std::thread::JoinHandle<()>>) {
        self.fallback = handle;
    }
}

/// Arme la sortie forcée. À appeler avant la fenêtre.
///
/// # Errors
///
/// Si le fil ne démarre pas : sans lui, rien ne garantit la sortie.
pub fn watchdog() -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("capture-delai".to_owned())
        .spawn(|| {
            std::thread::sleep(DEADLINE);
            tracing::error!(
                pas = REACHED.load(Ordering::SeqCst),
                "capture : délai de {} s dépassé (pas : 0 fenêtre, 1 préparation, 2 premier écran, \
                 3 réponse, 4 mise en page, 5 image)",
                DEADLINE.as_secs()
            );
            // `abort` et non `exit` : sous Windows, `exit` démonte les bibliothèques et peut rester
            // bloqué sur un fil principal coincé — le cas même que ce fil couvre.
            std::process::abort();
        })
        .map(drop)
}

/// Écrit une image opaque en PNG.
fn write_png(path: &std::path::Path, image: &egui::ColorImage) -> anyhow::Result<()> {
    let file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut encoder = png::Encoder::new(
        file,
        u32::try_from(image.width())?,
        u32::try_from(image.height())?,
    );
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    let pixels: Vec<u8> = image.pixels.iter().flat_map(|it| it.to_array()).collect();
    writer.write_image_data(&pixels)?;
    writer.finish()?;
    Ok(())
}

impl Shell {
    /// Une image de la capture : au plus un pas, et une autre image demandée.
    pub(super) fn advance_capture(&mut self, ctx: &egui::Context) {
        let Some(mut capture) = self.capture.take() else {
            return;
        };
        capture.step = match capture.step {
            Step::Prepare(0) => {
                // Les fenêtres secondaires dessinées dans la principale : eframe ne capture pas
                // une fenêtre immédiate du système.
                ctx.set_embed_viewports(true);
                self.look.choose_text(capture.plan.text, ctx);
                ctx.set_theme(capture.plan.theme);
                ctx.set_pixels_per_point(capture.plan.scale * capture.plan.text.zoom());
                Step::Prepare(1)
            }
            // La taille se donne en points : l'échelle doit déjà être la bonne.
            Step::Prepare(1) => Step::Prepare(2),
            Step::Prepare(_) => {
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(capture.plan.points()));
                capture.sized_at = Some(Instant::now());
                Step::Load
            }
            Step::Load => self.capture_load(ctx, &capture),
            Step::Wait if self.capture_ready() => match &mut capture.plan.screen {
                Screen::Message(_, act) if act.is_some() => {
                    if let Some(act) = act.take() {
                        self.act(act);
                    }
                    Step::Wait
                }
                _ => {
                    // Le service a pu rendre ses vrais comptes entre-temps.
                    if capture.plan.sender {
                        self.pretend_accounts();
                    }
                    self.stage_opened(capture.plan.staged, ctx);
                    Step::Settle(Instant::now())
                }
            },
            Step::Settle(since) if since.elapsed() >= SETTLE => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
                Step::Shot
            }
            Step::Shot => {
                let image = ctx.input(|input| {
                    input.events.iter().find_map(|event| match event {
                        egui::Event::Screenshot { image, .. } => Some(Arc::clone(image)),
                        _ => None,
                    })
                });
                match image {
                    Some(image) => {
                        match write_png(&capture.plan.out, &image) {
                            Ok(()) => capture.written.store(true, Ordering::SeqCst),
                            Err(error) => tracing::error!(%error, "capture : PNG non écrit"),
                        }
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        Step::Done
                    }
                    None => Step::Shot,
                }
            }
            step => step,
        };
        REACHED.store(capture.step.rank(), Ordering::SeqCst);
        if capture.step != Step::Done {
            ctx.request_repaint();
        }
        self.capture = Some(capture);
    }

    /// `imap.atelier.invalid` devient le compte de `dominique@atelier.invalid`, prêt à envoyer.
    fn pretend_accounts(&mut self) {
        let known: std::collections::BTreeMap<i64, String> = self
            .folders
            .iter()
            .filter_map(|it| Some((it.account_id?, it.account.clone())))
            .collect();
        self.accounts = known
            .into_iter()
            .map(|(id, name)| mailapi::dto::Account {
                id,
                address: name
                    .strip_prefix("imap.")
                    .map(|it| format!("dominique@{it}")),
                name,
                can_send: true,
                enabled: true,
            })
            .collect();
        // Et ses messages sont chez leur fournisseur : la boîte jetable n'en a pas.
        if let Some(message) = &mut self.message {
            message.local_only = false;
        }
        self.lay_the_column();
    }

    /// Le premier écran est là : faire le geste demandé.
    fn capture_load(&mut self, ctx: &egui::Context, capture: &Capture) -> Step {
        let sized = (ctx.content_rect().size() - capture.plan.points()).length() < 2.0
            || capture
                .sized_at
                .is_some_and(|at| at.elapsed() > SIZE_PATIENCE);
        let font = capture.fallback.as_ref().is_none_or(|it| it.is_finished());
        if !sized || !font || self.hello.is_none() || self.rows.is_empty() {
            return Step::Load;
        }
        if capture.plan.sender {
            self.pretend_accounts();
        }
        if let Some(staged) = capture.plan.staged {
            self.stage(staged, ctx);
        }
        match &capture.plan.screen {
            Screen::List => {}
            Screen::Message(rank, _) => match self.rows.get(rank - 1) {
                Some(row) => {
                    let id = row.id;
                    self.open_message(id, false);
                }
                None => {
                    tracing::error!(rank, lignes = self.rows.len(), "capture : pas de ligne");
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return Step::Done;
                }
            },
            Screen::Search(query) => {
                self.query.clone_from(query);
                self.run_search();
            }
            Screen::Settings => self.show_page(super::pages::Tab::Accounts),
            Screen::Filters => self.show_page(super::pages::Tab::Filters),
            // Construite ici et non par `start_compose`, qui refuse sans compte d'envoi : la
            // boîte jetable n'en a aucun, et rien ne part.
            Screen::Compose => {
                let window = self.flight.open();
                self.open_compose(Compose {
                    account: self.accounts.first().map_or(0, |it| it.id),
                    window,
                    to: "camille.martin@exemple.invalid".to_owned(),
                    subject: "Réunion de jeudi".to_owned(),
                    text: "Bonjour Camille,\n\nJe confirme la réunion de jeudi à 14 h. \
                           J'apporte le compte rendu.\n\nÀ jeudi,\nDominique"
                        .to_owned(),
                    ..Compose::default()
                });
            }
            Screen::Drafts => self.show_view(super::View::Drafts),
            Screen::Outbox => self.show_view(super::View::Outbox),
            Screen::Activity => self.show_page(super::pages::Tab::Upkeep),
        }
        Step::Wait
    }

    /// Joue un état. Rien n'est demandé ni écrit.
    fn stage(&mut self, staged: Staged, ctx: &egui::Context) {
        match staged {
            Staged::Offline => self.offline = Some("connexion refusée".to_owned()),
            Staged::Secret => {
                self.details = self
                    .folders
                    .iter()
                    .filter_map(|it| Some((it.account_id?, it.account.clone())))
                    .find(|(_, name)| name.contains("association"))
                    .map(|(id, name)| crate::settings::AccountDetail {
                        id,
                        name,
                        server: String::new(),
                        username: String::new(),
                        security: String::new(),
                        auth: "password".to_owned(),
                        secret: false,
                        submission: None,
                        enabled: true,
                    })
                    .into_iter()
                    .collect();
            }
            Staged::Unfolded => {
                if let Some(first) = self.side.iter().find(|it| it.label == "Atelier") {
                    self.folds.toggle(&first.key);
                    self.lay_the_column();
                }
            }
            Staged::Column => egui::Popup::open_id(ctx, super::column::floating()),
            Staged::Menu => self.show_page(super::pages::Tab::General),
            Staged::Sent => {
                self.say(
                    crate::theme::Tone::Done,
                    "Message pour Claire Fontaine mis en file.",
                );
                self.cancellable = Some(0);
            }
            Staged::Refused => {
                self.rows.clear();
                self.page_refused = Some("la base est occupée".to_owned());
            }
            Staged::Picked | Staged::PickedChoosing => {
                let gazette = |it: &&mailapi::dto::Row| {
                    it.subject.contains("marchés") || it.subject.contains("numéro de décembre")
                };
                let ids: Vec<i64> = self.rows.iter().filter(gazette).map(|it| it.id).collect();
                for id in ids {
                    self.pick(id);
                }
                if staged == Staged::PickedChoosing {
                    self.move_aimed(ctx);
                }
            }
            // Une fois l'écran là : voir `stage_opened`.
            Staged::Filed
            | Staged::Choosing
            | Staged::Outdated
            | Staged::NewFilter
            | Staged::NewAccount
            | Staged::Password => {}
        }
    }

    /// Les états qui portent sur le message ou la page ouverte. La boîte jetable n'est chez aucun
    /// fournisseur : un vrai geste y serait refusé.
    fn stage_opened(&mut self, staged: Option<Staged>, ctx: &egui::Context) {
        match staged {
            Some(Staged::Filed) => {
                self.say(
                    crate::theme::Tone::Done,
                    "Archivé : Rapport du 21 décembre : peintures finies, parquet demain",
                );
                self.offer = Some(super::moving::Offer::Undo {
                    gesture: 0,
                    hold: 10,
                });
            }
            Some(Staged::Choosing) => self.move_aimed(ctx),
            Some(Staged::Outdated) => self.pretend_outdated(),
            Some(Staged::NewFilter) => {
                let account = self.filters.as_ref().and_then(|it| it.account);
                let place =
                    |it: &&mailapi::dto::Folder| it.kind == "other" && it.account_id == account;
                let target = self.folders.iter().find(place).map(|it| it.id);
                if let Some((page, account)) = self.filters.as_mut().zip(account) {
                    let mut form = crate::filters::Form::new(account);
                    form.conditions[0].value = "Gazette du quartier".to_owned();
                    form.sender_changed("");
                    form.target = target;
                    page.editing = Some(form);
                }
            }
            Some(staged @ (Staged::NewAccount | Staged::Password)) => {
                if let Some(page) = &mut self.settings {
                    let end = |host: &str, security| maild::config::Endpoint {
                        host: host.to_owned(),
                        port: None,
                        security: Some(security),
                    };
                    let known = maild::config::Mailbox {
                        address: "dominique@chorale.invalid".to_owned(),
                        username: "dominique@chorale.invalid".to_owned(),
                        oauth: false,
                        reading: end("imap.chorale.invalid", "tls"),
                        sending: Some(end("smtp.chorale.invalid", "starttls")),
                    };
                    page.stage_new(known.into(), staged == Staged::Password);
                }
            }
            _ => {}
        }
    }

    /// Ce qui a été demandé au service est arrivé.
    fn capture_ready(&self) -> bool {
        !self.opening
            && self.searching.is_none()
            && self.semantic_retry.is_none()
            && self.reading_settled()
            && (self.selected.is_none() || self.message.is_some() || self.open_error.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::{Act, Screen, parse_size};

    #[test]
    fn the_screens_are_read() {
        assert_eq!(Screen::parse("list"), Some(Screen::List));
        assert_eq!(Screen::parse("message:3"), Some(Screen::Message(3, None)));
        for (raw, act) in [
            ("message:3/text", Act::Text),
            ("message:3/preview:0", Act::Preview(0)),
            ("message:3/danger:2", Act::Danger(2)),
            ("message:3/link", Act::Link),
            ("message:3/reply", Act::Reply),
        ] {
            assert_eq!(Screen::parse(raw), Some(Screen::Message(3, Some(act))));
        }
        assert_eq!(
            Screen::parse("search:facture"),
            Some(Screen::Search("facture".to_owned()))
        );
        for raw in [
            "",
            "message:0",
            "message:x",
            "message:1/",
            "message:1/x",
            "message:1/preview:",
            "search: ",
            "autre",
        ] {
            assert_eq!(Screen::parse(raw), None, "pour {raw:?}");
        }
    }

    #[test]
    fn a_size_is_two_positive_numbers() {
        assert_eq!(parse_size("800x500"), Some(egui::vec2(800.0, 500.0)));
        for raw in ["800", "0x500", "800x0", "ax1", "-1x5"] {
            assert_eq!(parse_size(raw), None, "pour {raw:?}");
        }
    }
}
