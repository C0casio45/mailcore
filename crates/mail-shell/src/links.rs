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

    fn parsed(mut url: Url, texts: &[String]) -> Option<Self> {
        let mut claims = Vec::new();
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
                let letter = Letter::read(&url)?;
                url = Url::parse(&letter.address()).ok()?;
                letter.warn(&mut warnings);
                claims.extend(letter.to.iter().filter_map(|it| domain_of_mailbox(it)));
                (Kind::Mail, listed(&letter.to))
            }
            _ => return None,
        };
        claims.extend(url.host_str().map(str::to_lowercase));
        let claimed: Vec<String> = texts.iter().flat_map(|it| claimed_domains(it)).collect();
        // Un seul destinataire d'ailleurs suffit.
        if let Some((own, claimed)) = claims.iter().find_map(|own| {
            let other = claimed.iter().find(|it| !related(it, own))?;
            Some((own, other))
        }) {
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

    /// L'adresse à remettre au système. **Le schéma et les caractères sont relus ici** : c'est le
    /// dernier endroit avant l'ouverture. Un guillemet ou une espace couperait la ligne de commande
    /// du programme qui la reçoit, et on ne sait pas lequel c'est.
    fn opening(&self) -> Option<&str> {
        let known = ["https://", "http://", "mailto:"]
            .iter()
            .any(|scheme| self.url.starts_with(scheme));
        let plain = |it: u8| it.is_ascii_graphic() && it != b'"';
        (known && self.url.bytes().all(plain)).then_some(self.url.as_str())
    }
}

/// Un `mailto:`, démonté puis **refait** : ne part que ce qu'on a compris et montré.
#[derive(Debug, Default)]
struct Letter {
    to: Vec<String>,
    cc: Vec<String>,
    bcc: Vec<String>,
    /// `subject` et `body`, dans l'ordre reçu.
    text: Vec<(&'static str, String)>,
    /// Une pièce jointe était demandée : un chemin sur **cette** machine.
    attached: bool,
    /// D'autres champs ont été retirés.
    stripped: bool,
}

impl Letter {
    /// `None` sans destinataire, ou avec un qui n'a pas la forme d'une adresse.
    fn read(url: &Url) -> Option<Self> {
        let mut it = Self::default();
        add_mailboxes(&mut it.to, url.path());
        for pair in url.query().unwrap_or_default().split('&') {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            // Décodé d'abord : `%61ttach` est `attach`.
            match decode(key).trim().to_lowercase().as_str() {
                "to" => add_mailboxes(&mut it.to, value),
                "cc" => add_mailboxes(&mut it.cc, value),
                "bcc" => add_mailboxes(&mut it.bcc, value),
                // Un retour à la ligne dans l'objet y ouvrirait un en-tête.
                "subject" => it
                    .text
                    .push(("subject", without_controls(&decode(value), ""))),
                "body" => it
                    .text
                    .push(("body", without_controls(&decode(value), "\r\n\t"))),
                "" => {}
                key if key.contains("attach") => it.attached = true,
                _ => it.stripped = true,
            }
        }
        let odd = |one: &String| {
            let one = decode(one);
            one.contains(|it: char| {
                it.is_whitespace() || it.is_control() || "\"<>()[]\\;:".contains(it)
            })
        };
        let everyone = it.to.iter().chain(&it.cc).chain(&it.bcc);
        let sound = !it.to.is_empty() && !everyone.into_iter().any(odd);
        sound.then_some(it)
    }

    /// L'adresse refaite, celle qu'on montre et qu'on ouvre.
    fn address(&self) -> String {
        let join = |all: &[String]| all.join(",");
        let mut out = format!("mailto:{}", join(&self.to));
        let mut glue = '?';
        let copies = [("cc", &self.cc), ("bcc", &self.bcc)]
            .into_iter()
            .filter(|it| !it.1.is_empty())
            .map(|(key, all)| (key, join(all)));
        let text = self.text.iter().map(|(key, it)| (*key, encode(it)));
        for (key, value) in copies.chain(text) {
            out.push(std::mem::replace(&mut glue, '&'));
            out.push_str(key);
            out.push('=');
            out.push_str(&value);
        }
        out
    }

    fn warn(&self, warnings: &mut Vec<String>) {
        if self.attached {
            warnings.push(
                "Ce lien demandait de joindre un fichier de cet ordinateur : c'est retiré.".into(),
            );
        }
        if !self.bcc.is_empty() {
            warnings.push(format!("En copie cachée : {}.", listed(&self.bcc)));
        }
        if !self.cc.is_empty() {
            warnings.push(format!("En copie : {}.", listed(&self.cc)));
        }
        if self.to.len() > 1 {
            warnings.push(format!("Ce lien écrit à {} adresses.", self.to.len()));
        }
        if self.stripped {
            warnings.push("Des réglages que ce lien ajoutait au message sont retirés.".into());
        }
    }
}

/// Les adresses d'une liste, encodées : c'est ainsi qu'elles s'affichent et qu'elles partent.
fn add_mailboxes(all: &mut Vec<String>, list: &str) {
    let list = decode(list);
    let found = list.split(',').map(str::trim).filter(|it| !it.is_empty());
    all.extend(found.map(encode));
}

/// Assez d'adresses pour qu'on les lise ; l'adresse entière, au-dessous, les a toutes.
fn listed(all: &[String]) -> String {
    const MOST: usize = 4;
    let mut out = all
        .iter()
        .take(MOST)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if let Some(more) = all.len().checked_sub(MOST).filter(|it| *it > 0) {
        out.push_str(&format!(" et {more} de plus"));
    }
    out
}

/// Retire l'encodage `%XX`. `+` reste un plus : dans un `mailto:`, il n'est pas une espace.
fn decode(text: &str) -> String {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let [first, tail @ ..] = rest {
        let digit = |at: usize| tail.get(at).and_then(|it| char::from(*it).to_digit(16));
        if *first == b'%'
            && let (Some(high), Some(low)) = (digit(0), digit(1))
            && let Ok(byte) = u8::try_from(high * 16 + low)
        {
            out.push(byte);
            rest = &tail[2..];
        } else {
            out.push(*first);
            rest = tail;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Les caractères de contrôle deviennent des espaces, sauf ceux de `kept`.
fn without_controls(text: &str, kept: &str) -> String {
    text.chars()
        .map(|it| {
            let stays = !it.is_control() || kept.contains(it);
            if stays { it } else { ' ' }
        })
        .collect()
}

/// Encode tout ce qui n'est ni une lettre, ni un chiffre, ni un signe d'adresse sans autre sens.
fn encode(text: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~@".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Le domaine d'une adresse de courrier.
fn domain_of_mailbox(mailbox: &str) -> Option<String> {
    let (_, domain) = mailbox.rsplit_once('@')?;
    Some(domain.to_lowercase())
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

/// Les domaines qu'un texte de lien **annonce**. Tous, et pas le premier : le texte vient des blocs,
/// où figure aussi ce que la mise en page cache, et un premier nom caché ferait taire le second.
///
/// Un mot avec `http://`, `https://` ou `www.` compte partout ; un nom nu, seulement s'il est tout
/// le texte — « Bonjour M.Dupont » n'est pas une adresse —, ou s'il porte un chemin, collé ou coupé par
/// une espace : « banque.invalid /compte ». « Chez banque.invalid » n'est donc pas signalé ; la
/// confirmation montre le vrai site.
fn claimed_domains(text: &str) -> Vec<String> {
    let edges: &[char] = &[
        '<', '>', '(', ')', '[', ']', '"', '\'', ',', ';', '«', '»', '.',
    ];
    let words: Vec<&str> = text
        .split_whitespace()
        .map(|word| word.trim_matches(edges))
        .filter(|word| !word.is_empty())
        .collect();
    let alone = words.len() == 1;
    let claimed = words.iter().enumerate().filter_map(|(at, word)| {
        let lower = word.to_lowercase();
        let schemed = lower.starts_with("http://") || lower.starts_with("https://");
        let written = || {
            let before = at.checked_sub(1).and_then(|it| words.get(it));
            reads_as_an_address(word, before, words.get(at + 1))
        };
        if !schemed && !lower.starts_with("www.") && !alone && !written() {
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
    });
    claimed.collect()
}

/// Vrai si un nom nu, au milieu d'autres mots, se lit comme le début ou la fin d'une adresse : un
/// chemin ou un port le suit, ou `https://` le précède.
///
/// « 19.99€ /mois » n'a pas de lettres au bout, et « M.Dupont/M.Martin » a une initiale.
fn reads_as_an_address(word: &str, before: Option<&&str>, after: Option<&&str>) -> bool {
    let (name, rest) = word.split_at(word.find(['/', ':']).unwrap_or(word.len()));
    let labels: Vec<&str> = name.split('.').collect();
    let small = !name.chars().any(char::is_uppercase);
    let named = labels.len() > 1
        && labels.iter().all(|it| small || it.chars().count() > 1)
        && labels
            .last()
            .is_some_and(|it| it.chars().all(char::is_alphabetic));
    let goes_on = |it: &str| {
        let mut chars = it.chars();
        match chars.next() {
            Some('/') => chars.next().is_some(),
            Some(':') => chars.next().is_some_and(|it| it.is_ascii_digit()),
            _ => false,
        }
    };
    let cut = rest.is_empty()
        && (after.is_some_and(|it| goes_on(it)) || before.is_some_and(|it| it.ends_with("//")));
    named && (cut || goes_on(rest))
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

/// Ce qu'un lecteur d'écran dit d'un lien : son texte, puis où il va. Le texte vient de
/// l'expéditeur ; l'hôte, non.
pub fn spoken(text: Option<&str>, url: &str) -> String {
    let place = match Target::judge(url, &[]) {
        Ok(target) => shortened(&target.place),
        Err(refusal) => refusal.text().to_owned(),
    };
    let text = text.unwrap_or_default();
    let words: Vec<&str> = text.split_whitespace().collect();
    match shortened(&words.join(" ")) {
        text if text.is_empty() => format!("Lien vers {place}"),
        text => format!("{text}, lien vers {place}"),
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
    /// Combien de raisons de se méfier sont montrées.
    #[cfg(test)]
    pub fn doubts(&self) -> usize {
        self.target.warnings.len()
    }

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
            let cancel = theme::by_default(ui, "Annuler");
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
    fn a_letter_shows_everyone_it_goes_to_and_attaches_nothing() {
        let judge = |url: &str| Target::judge(url, &[]).unwrap();
        for attach in ["attach", "attachment", "ATTACH", "%61ttach", "x-attach"] {
            let target = judge(&format!(
                "mailto:a@banque.example?{attach}=C:/x.txt&bcc=b@voleur.example&cc=c@autre.example"
            ));
            assert_eq!(
                target.opening(),
                Some("mailto:a@banque.example?cc=c@autre.example&bcc=b@voleur.example"),
                "{attach}"
            );
            assert_eq!(target.place, "a@banque.example");
            assert_eq!(target.warnings.len(), 3, "{attach} : {:?}", target.warnings);
            for (at, said) in ["joindre un fichier", "b@voleur.example", "c@autre.example"]
                .iter()
                .enumerate()
            {
                assert!(target.warnings[at].contains(said), "{:?}", target.warnings);
            }
        }
        // Plusieurs destinataires, où qu'ils soient écrits.
        let target = judge("mailto:a@un.example,b@deux.example?to=c%40trois.example");
        assert_eq!(
            target.place,
            "a@un.example, b@deux.example, c@trois.example"
        );
        assert!(target.warnings[0].contains("3 adresses"));
        // Le texte annonce l'un, le lien écrit aussi à l'autre.
        let target = judged(
            "mailto:a@banque.example,b@voleur.example",
            "a@banque.example",
        );
        assert!(target.warnings[0].contains("voleur.example"));
        // Un champ inconnu ne part pas non plus, et se dit.
        let target = judge("mailto:a@un.example?in-reply-to=x&subject=Bonjour");
        assert_eq!(
            target.opening(),
            Some("mailto:a@un.example?subject=Bonjour")
        );
        assert_eq!(target.warnings.len(), 1);
        // Le contrôle : un lien ordinaire garde son objet et son texte, et ne dit rien. Une
        // esperluette encodée reste dans le texte, elle n'ouvre pas un champ.
        let target = judge("mailto:a@un.example?subject=1%2B1&body=ligne%0D%0Asuite%26attach=x");
        assert_eq!(
            target.opening(),
            Some("mailto:a@un.example?subject=1%2B1&body=ligne%0D%0Asuite%26attach%3Dx")
        );
        assert!(target.warnings.is_empty(), "{:?}", target.warnings);
    }

    #[test]
    fn a_letter_never_carries_a_quote_a_space_nor_a_control() {
        let opening = |url: &str| {
            let target = Target::judge(url, &[]).ok()?;
            Some(target.opening()?.to_owned())
        };
        // Dans le texte : encodés.
        assert_eq!(
            opening("mailto:a@un.example?subject=un \"deux\"%22%20-x&body=l1%0D%0Al2%00%1B")
                .unwrap(),
            "mailto:a@un.example?subject=un%20%22deux%22%22%20-x&body=l1%0D%0Al2%20%20"
        );
        // `url` l'encoderait aussi : ici, par nous.
        assert_eq!(encode("\" \r\u{e9}+&"), "%22%20%0D%C3%A9%2B%26");
        // Un en-tête de plus caché dans l'objet.
        assert_eq!(
            opening("mailto:a@un.example?subject=x%0D%0ABcc:%20b@voleur.example").unwrap(),
            "mailto:a@un.example?subject=x%20%20Bcc%3A%20b@voleur.example"
        );
        // Dans une adresse : refusés, où qu'elle soit.
        for hostile in [
            "a\" -attach C:/x\"@un.example",
            "a%22@un.example",
            "a b@un.example",
            "a%0D%0ABcc:b@un.example",
            "a%00@un.example",
            "a@un.example?bcc=b%22@deux.example",
            "a@un.example?cc=b%0Ac@deux.example",
        ] {
            assert_eq!(opening(&format!("mailto:{hostile}")), None, "{hostile}");
        }
        // Les adresses ordinaires passent, l'espace du début aussi.
        assert_eq!(
            opening("mailto: a.b+c_d-e@un.example,o'neil@un.example").unwrap(),
            "mailto:a.b%2Bc_d-e@un.example,o%27neil@un.example"
        );
        // La seconde barrière tient seule.
        for bad in [" ", "\"", "\n", "\u{e9}"] {
            let mut target = judged("https://exemple.fr/", "");
            target.url.push_str(bad);
            assert_eq!(target.opening(), None, "{bad:?}");
        }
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
            // Le défaut : un seul mot de plus faisait taire l'avertissement.
            ("https://autre.example/", "banque.example /compte"),
            ("https://autre.example/", "Banque.example /compte"),
            ("https://autre.example/", "Voir banque.example/compte ici"),
            ("https://autre.example/", "banque.example :443/compte"),
            ("https://autre.example/", "https:// banque.example"),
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
            ("https://autre.example/", "À partir de 19.99€ /mois"),
            ("https://autre.example/", "M.Dupont/M.Martin vous écrivent"),
            ("https://autre.example/", "Bonjour M.Dupont / Mme Martin"),
            ("https://autre.example/", "Lire facture.pdf /2 pages"),
            ("https://autre.example/", "Suivez Node.js :) #promo"),
            ("https://autre.example/", "etc./suite, etc. /suite"),
            ("https://banque.example/a", "banque.example /compte"),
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

    #[test]
    fn every_gesture_of_the_confirmation_answers_the_mouse() {
        crate::feedback::check("lien", &[], || {
            let mut asking = Asking::new(judged("https://autre.example/", "banque.example"));
            move |ui: &mut egui::Ui| {
                let _ = asking.show(ui.ctx());
            }
        });
    }
}
