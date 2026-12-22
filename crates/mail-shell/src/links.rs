//! Suivre un lien d'un message : **on montre où il va, puis on demande**.
//!
//! `docs/PRIVACY.md` §6. Rien ne s'ouvre au clic : [`Asking`] affiche l'hôte et l'adresse entière,
//! et la sortie par défaut est de ne pas y aller. L'hôte est lu par `url`, la lecture que font les
//! navigateurs, et jamais en cherchant un `/` dans une chaîne.
//!
//! Tout ce qui s'affiche sort de [`url::Url`] : l'hôte y est en ASCII (`xn--…`) et le reste encodé,
//! donc aucun caractère invisible ou de sens d'écriture ne peut faire lire autre chose.

use url::{Host, Url};

use crate::theme;

/// Ce que l'adresse ouvre.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Web,
    Mail,
}

/// La plus longue adresse qu'on ouvre, celle que la mise en page accepte déjà. Au-delà, la relire à
/// chaque image fige la fenêtre, et personne ne la lirait.
pub const MAX_ADDRESS: usize = 8 * 1024;

/// Pourquoi une adresse ne s'ouvre pas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Ni un site ni une adresse de courrier.
    Unsupported,
    /// Plus de [`MAX_ADDRESS`] octets, telle quelle ou une fois encodée.
    TooLong,
}

impl Refusal {
    pub fn text(self) -> &'static str {
        match self {
            Self::Unsupported => "Ce lien ne s'ouvre pas.",
            Self::TooLong => "Ce lien ne s'ouvre pas : son adresse est démesurée.",
        }
    }
}

/// Un lien jugé.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    kind: Kind,
    /// Ce qui dit chez qui on va : l'hôte, ou l'adresse d'un `mailto:`.
    place: String,
    /// L'adresse entière, celle qui serait ouverte.
    url: String,
    /// Ce dont il faut se méfier, en clair.
    warnings: Vec<String>,
}

impl Target {
    /// Juge une adresse. Ce qui n'est ni `http`, ni `https`, ni `mailto` ne s'ouvre pas, ni ce qui
    /// dépasse [`MAX_ADDRESS`].
    ///
    /// `texts` : ce que le message affiche à la place de cette adresse, quand on le sait.
    pub fn judge(raw: &str, texts: &[String]) -> Result<Self, Refusal> {
        // Avant toute lecture : c'est elle qui coûte.
        if raw.len() > MAX_ADDRESS {
            return Err(Refusal::TooLong);
        }
        #[cfg(test)]
        tests::READ.set(tests::READ.get() + 1);
        let url = Url::parse(raw.trim()).map_err(|_| Refusal::Unsupported)?;
        if url.as_str().len() > MAX_ADDRESS {
            return Err(Refusal::TooLong);
        }
        Self::parsed(url, texts).ok_or(Refusal::Unsupported)
    }

    fn parsed(url: Url, texts: &[String]) -> Option<Self> {
        let mut warnings = Vec::new();
        let (kind, place) = match url.scheme() {
            "http" | "https" => {
                let host = url.host()?;
                if !url.username().is_empty() || url.password().is_some() {
                    warnings.push("Ce qui précède « @ » dans l'adresse n'est pas le site.".into());
                }
                match &host {
                    Host::Domain(name) => {
                        if name.split('.').any(|label| label.starts_with("xn--")) {
                            warnings.push(
                                "Ce nom de site utilise des lettres d'un autre alphabet : il peut \
                                 en imiter un autre."
                                    .into(),
                            );
                        }
                    }
                    Host::Ipv4(_) | Host::Ipv6(_) => {
                        warnings.push("Ce site n'a pas de nom, seulement un numéro.".into());
                    }
                }
                let place = match url.port() {
                    Some(port) => format!("{host}:{port}"),
                    None => host.to_string(),
                };
                (Kind::Web, place)
            }
            "mailto" => {
                let address = url.path();
                (!address.trim().is_empty()).then_some(())?;
                (Kind::Mail, address.to_owned())
            }
            _ => return None,
        };
        if let Some(own) = domain_of(kind, &url)
            && let Some(claimed) = texts
                .iter()
                .filter_map(|text| claimed_domain(text))
                .find(|claimed| !related(claimed, &own))
        {
            warnings.insert(
                0,
                format!("Le texte du lien annonce {claimed}, mais il mène à {own}."),
            );
        }
        Some(Self {
            kind,
            place,
            url: url.into(),
            warnings,
        })
    }

    /// L'adresse à remettre au système. **Le schéma est relu ici** : c'est le dernier endroit
    /// avant l'ouverture.
    fn opening(&self) -> Option<&str> {
        ["https://", "http://", "mailto:"]
            .iter()
            .any(|scheme| self.url.starts_with(scheme))
            .then_some(self.url.as_str())
    }
}

/// Le domaine d'une adresse, sans port.
fn domain_of(kind: Kind, url: &Url) -> Option<String> {
    match kind {
        Kind::Web => url.host_str().map(str::to_lowercase),
        Kind::Mail => {
            let (_, domain) = url.path().rsplit_once('@')?;
            Some(domain.to_lowercase())
        }
    }
}

/// Vrai si l'un est l'autre, ou un de ses sous-domaines.
fn related(one: &str, other: &str) -> bool {
    let bare = |it: &str| it.strip_prefix("www.").unwrap_or(it).to_owned();
    let (one, other) = (bare(one), bare(other));
    one == other || one.ends_with(&format!(".{other}")) || other.ends_with(&format!(".{one}"))
}

/// Des fins de noms de fichiers : « facture.pdf » n'annonce pas un site.
const FILES: &[&str] = &[
    "csv", "doc", "docx", "gif", "htm", "html", "ics", "jpeg", "jpg", "json", "md", "odt", "pdf",
    "php", "png", "ppt", "pptx", "rtf", "txt", "webp", "xls", "xlsx", "xml", "zip",
];

/// Le domaine qu'un texte de lien **annonce**, s'il en annonce un.
///
/// Un mot avec `http://`, `https://` ou `www.` compte partout ; un nom nu, seulement s'il est tout
/// le texte — « Bonjour M.Dupont » n'est pas une adresse.
fn claimed_domain(text: &str) -> Option<String> {
    let edges: &[char] = &[
        '<', '>', '(', ')', '[', ']', '"', '\'', ',', ';', '«', '»', '.',
    ];
    let words: Vec<&str> = text
        .split_whitespace()
        .map(|word| word.trim_matches(edges))
        .filter(|word| !word.is_empty())
        .collect();
    let alone = words.len() == 1;
    words.iter().find_map(|word| {
        let lower = word.to_lowercase();
        let schemed = lower.starts_with("http://") || lower.starts_with("https://");
        if !schemed && !lower.starts_with("www.") && !alone {
            return None;
        }
        let url = if schemed {
            Url::parse(&lower)
        } else {
            Url::parse(&format!("http://{lower}"))
        }
        .ok()?;
        let Host::Domain(host) = url.host()? else {
            return None;
        };
        let last = host.rsplit_once('.')?.1;
        let named = last.len() >= 2 && !last.bytes().all(|it| it.is_ascii_digit());
        (named && (schemed || !FILES.contains(&last))).then(|| host.to_owned())
    })
}

/// La cible, au survol : l'hôte d'abord, l'adresse ensuite.
pub fn hover(response: egui::Response, url: &str) {
    response.on_hover_ui_at_pointer(|ui| {
        ui.set_max_width(480.0);
        match Target::judge(url, &[]) {
            Ok(target) => {
                ui.strong(&target.place);
                let address = egui::RichText::new(shortened(&target.url)).weak();
                ui.add(egui::Label::new(address).wrap());
            }
            Err(refusal) => {
                ui.weak(refusal.text());
            }
        }
    });
}

/// De quoi tenir dans une infobulle ; la confirmation, elle, montre l'adresse entière.
fn shortened(url: &str) -> String {
    const MOST: usize = 200;
    if url.len() <= MOST {
        url.to_owned()
    } else {
        url.chars().take(MOST).chain(['…']).collect()
    }
}

/// Ce que la fenêtre de confirmation a décidé.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// Pas encore de réponse.
    Waiting,
    /// On n'y va pas.
    Cancel,
    /// Ouvrir cette adresse.
    Open(String),
}

/// Une confirmation en cours.
#[derive(Debug)]
pub struct Asking {
    target: Target,
    focused: bool,
}

impl Asking {
    pub fn new(target: Target) -> Self {
        Self {
            target,
            focused: false,
        }
    }

    /// Dessine la confirmation, par-dessus tout.
    pub fn show(&mut self, ctx: &egui::Context) -> Answer {
        let frame = egui::Frame::popup(&ctx.global_style())
            .corner_radius(0)
            .inner_margin(16);
        let shown = egui::Modal::new(egui::Id::new("lien"))
            .backdrop_color(egui::Color32::from_black_alpha(60))
            .frame(frame)
            .show(ctx, |ui| self.body(ui));
        if shown.inner == Answer::Waiting && shown.should_close() {
            return Answer::Cancel;
        }
        shown.inner
    }

    fn body(&mut self, ui: &mut egui::Ui) -> Answer {
        ui.set_width((ui.ctx().content_rect().width() - 80.0).clamp(240.0, 520.0));
        ui.weak(match self.target.kind {
            Kind::Web => "Ouvrir ce site dans le navigateur ?",
            Kind::Mail => "Écrire à cette adresse avec le programme du système ?",
        });
        ui.add_space(8.0);
        let place = egui::RichText::new(&self.target.place).strong().size(17.0);
        ui.add(egui::Label::new(place).wrap());
        ui.add_space(4.0);
        egui::ScrollArea::vertical()
            .id_salt("adresse")
            .max_height(120.0)
            .show(ui, |ui| {
                let url = egui::RichText::new(&self.target.url).monospace().size(12.0);
                ui.add(egui::Label::new(url).wrap());
            });
        for warning in &self.target.warnings {
            ui.add_space(8.0);
            let text = egui::RichText::new(format!("⚠ {warning}")).color(theme::warn(ui.ctx()));
            ui.add(egui::Label::new(text).wrap());
        }
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            let cancel = ui.button("Annuler");
            // Entrée répond « non » : c'est la touche qu'on frappe sans lire.
            if !self.focused {
                cancel.request_focus();
                self.focused = true;
            }
            let open = crate::settle::button(ui, ("lien", &self.target.url), "Ouvrir");
            if ui.button("Copier l'adresse").clicked() {
                ui.ctx().copy_text(self.target.url.clone());
            }
            if cancel.clicked() {
                return Answer::Cancel;
            }
            match self.target.opening() {
                Some(url) if open => Answer::Open(url.to_owned()),
                _ => Answer::Waiting,
            }
        })
        .inner
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub mod tests {
    use super::*;

    thread_local! {
        /// Combien d'adresses ont été lues : ce que coûte un lien, sans chronomètre.
        pub static READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn an_endless_address_is_refused_before_being_read() {
        let of = |len: usize| format!("https://exemple.fr/{}", "a".repeat(len - 19));
        assert!(Target::judge(&of(MAX_ADDRESS), &[]).is_ok());
        let before = READ.get();
        for len in [MAX_ADDRESS + 1, 1_900_000] {
            assert_eq!(Target::judge(&of(len), &[]), Err(Refusal::TooLong));
        }
        assert_eq!(
            Target::judge(&" ".repeat(1_900_000), &[]),
            Err(Refusal::TooLong)
        );
        assert_eq!(READ.get(), before, "lue avant d'être refusée");
        // Courte telle quelle, trop longue une fois encodée : c'est celle-là qui s'affiche.
        let accents = format!("https://exemple.fr/{}", "é".repeat(3000));
        assert_eq!(Target::judge(&accents, &[]), Err(Refusal::TooLong));
    }

    fn judged(url: &str, text: &str) -> Target {
        Target::judge(url, &[text.to_owned()]).unwrap()
    }

    #[test]
    fn the_place_is_where_the_browser_would_go() {
        for (url, place) in [
            ("https://exemple.fr/a?b=c#d", "exemple.fr"),
            ("https://banque.example@autre.example/", "autre.example"),
            ("https://banque.example:pw@autre.example/x", "autre.example"),
            ("https://autre.example\\@banque.example/", "autre.example"),
            ("https://autre.example/@banque.example", "autre.example"),
            ("https://autre.example?banque.example", "autre.example"),
            ("https://autre.example:8443/", "autre.example:8443"),
            ("http://[::1]:80/", "[::1]"),
            ("http://2130706433/", "127.0.0.1"),
            ("https://EXEMPLE.fr/", "exemple.fr"),
            ("mailto:a@exemple.fr?subject=x", "a@exemple.fr"),
        ] {
            let target = Target::judge(url, &[]).unwrap();
            assert_eq!(target.place, place, "pour {url}");
            assert!(target.url.is_ascii(), "pour {url}");
        }
        // Un « а » cyrillique ne s'affiche pas comme un « a ».
        let twin = Target::judge("https://b\u{430}nque.example/\u{202e}x", &[]).unwrap();
        assert!(twin.place.starts_with("xn--"), "{}", twin.place);
        assert!(twin.url.is_ascii());
    }

    #[test]
    fn what_must_be_said_is_said_and_an_ordinary_link_says_nothing() {
        for url in [
            "https://banque.example@autre.example/",
            "https://b\u{430}nque.example/",
            "http://192.0.2.1/",
            "http://[2001:db8::1]/",
        ] {
            let warnings = Target::judge(url, &[]).unwrap().warnings;
            assert_eq!(warnings.len(), 1, "{url}");
        }
        for url in ["https://exemple.fr/a@b", "mailto:a@exemple.fr"] {
            let warnings = Target::judge(url, &[]).unwrap().warnings;
            assert!(warnings.is_empty(), "{url}");
        }
    }

    #[test]
    fn nothing_but_the_web_and_mail_opens() {
        for url in [
            "javascript:void(0)",
            "file:///C:/essai.txt",
            "programme:essai",
            "data:text/html,x",
            "ftp://exemple.fr/",
            "mailto:",
            "https://",
            "exemple.fr",
            "",
        ] {
            assert_eq!(Target::judge(url, &[]), Err(Refusal::Unsupported), "{url}");
        }
        // La seconde barrière tient seule, même si la première laissait passer.
        let mut target = judged("https://exemple.fr/", "");
        assert!(target.opening().is_some());
        target.url = "file:///C:/essai.txt".to_owned();
        assert!(target.opening().is_none());
    }

    #[test]
    fn a_text_that_names_another_site_is_reported() {
        for (url, text) in [
            (
                "https://autre.example/",
                "https://www.banque.example/compte",
            ),
            ("https://autre.example/", "banque.example"),
            ("https://autre.example/", "Voir www.banque.example."),
            ("https://banque.example.autre.test/", "banque.example"),
            ("https://banque-example.fr/", "banque.example"),
            ("mailto:x@autre.example", "contact@banque.example"),
        ] {
            let target = judged(url, text);
            assert_eq!(target.warnings.len(), 1, "{url} / {text}");
            assert!(target.warnings[0].contains("banque.example"));
        }
    }

    #[test]
    fn a_text_that_names_the_same_site_or_none_is_not() {
        for (url, text) in [
            ("https://www.banque.example/a", "banque.example"),
            ("https://banque.example/a", "https://www.banque.example"),
            ("https://suivi.banque.example/a", "www.banque.example"),
            ("https://autre.example/", "Découvrir"),
            ("https://autre.example/", "facture.pdf"),
            ("https://autre.example/", "Bonjour M.Dupont, cliquez ici"),
            ("https://autre.example/", "3.14"),
            ("https://autre.example/", ""),
            ("mailto:x@banque.example", "x@banque.example"),
        ] {
            assert!(judged(url, text).warnings.is_empty(), "{url} / {text}");
        }
    }

    /// Une image de la confirmation, avec ces événements.
    fn frame(ctx: &egui::Context, asking: &mut Asking, events: Vec<egui::Event>) -> Answer {
        let time = ctx.input(|input| input.time) + 0.016;
        at(ctx, asking, time, events)
    }

    fn at(ctx: &egui::Context, asking: &mut Asking, time: f64, events: Vec<egui::Event>) -> Answer {
        let mut answer = Answer::Waiting;
        let input = egui::RawInput {
            time: Some(time),
            events,
            ..Default::default()
        };
        ctx.run_ui(input, |ui| answer = asking.show(ui.ctx()))
            .drop_without_applying_deltas();
        answer
    }

    /// Le défaut du 2026-12-22 : la question apparaît sous le second clic d'un double-clic.
    #[test]
    fn a_double_click_on_a_link_does_not_open_it() {
        use crate::settle::tests::{Screen, click, place};
        let mut screen = Screen::new();
        let mut asking = Asking::new(judged("https://autre.example/", ""));
        let mut answer = Answer::Waiting;
        let mut step = |after, events| {
            let texts = screen.frame(after, events, |ui| answer = asking.show(ui.ctx()));
            (answer.clone(), texts)
        };
        step(0.0, Vec::new());
        let at = place(&step(0.016, Vec::new()).1, "Ouvrir");
        assert_eq!(step(0.048, click(at)).0, Answer::Waiting);
        assert_eq!(step(0.2, click(at)).0, Answer::Waiting);
        // Le contrôle : le même clic, une fois la question lue.
        step(0.4, Vec::new());
        assert!(matches!(step(0.016, click(at)).0, Answer::Open(_)));
    }

    fn press(key: egui::Key) -> Vec<egui::Event> {
        vec![egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }]
    }

    #[test]
    fn a_confirmation_opens_nothing_by_itself_nor_on_enter() {
        for key in [egui::Key::Enter, egui::Key::Escape] {
            let ctx = egui::Context::default();
            ctx.set_fonts(egui::FontDefinitions::empty());
            let mut asking = Asking::new(judged("https://autre.example/", "banque.example"));
            for _ in 0..3 {
                assert_eq!(frame(&ctx, &mut asking, Vec::new()), Answer::Waiting);
            }
            assert_eq!(frame(&ctx, &mut asking, press(key)), Answer::Cancel);
        }
    }

    #[test]
    fn opening_takes_a_deliberate_step_to_the_other_button() {
        // Le contrôle inverse : sans lui, un bouton « Ouvrir » mort passerait le test précédent.
        let ctx = egui::Context::default();
        ctx.set_fonts(egui::FontDefinitions::empty());
        let mut asking = Asking::new(judged("https://autre.example/", ""));
        // Le temps de lire, puis une image de plus pour que le bouton s'active.
        for time in [0.0, 0.1, 0.2, 0.8, 0.9] {
            at(&ctx, &mut asking, time, Vec::new());
        }
        assert_eq!(
            frame(&ctx, &mut asking, press(egui::Key::Tab)),
            Answer::Waiting
        );
        frame(&ctx, &mut asking, Vec::new());
        assert_eq!(
            frame(&ctx, &mut asking, press(egui::Key::Enter)),
            Answer::Open("https://autre.example/".to_owned())
        );
    }
}
