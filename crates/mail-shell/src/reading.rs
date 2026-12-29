//! Le lecteur, côté branchements : la mise en page, les pièces et les liens du message ouvert.
//!
//! Enfant de `app`, comme `capture`, pour lire l'état de la coquille sans l'exposer. Chaque partie
//! vit dans son module — `crate::page`, `crate::links` — et rien ici ne décide à sa place.

use mailapi::dto;
use mailhtml::blocks::Block;

use super::Shell;
use crate::fetching::{Order, Outcome, Reason};
use crate::links::{Answer, Asking, Target};
use crate::page::Mode;
use crate::parts::{Ask, LAYOUT_KEY, PREVIEW_KEY, SAVE_KEY};
use crate::studio::{Done, Embedded, PictureJob, Sheet};
use crate::worker::{Opened, Request};
use crate::{Bench, theme};

impl Shell {
    /// Relève les pièces lues et ce que le fil de rendu a rendu. À chaque image, après `absorb`.
    pub(super) fn absorb_reading(&mut self, ctx: &egui::Context) {
        for fetched in self.worker.fetched() {
            match fetched.part {
                Some(part) => self.parts.arrived(fetched.id, part, fetched.outcome),
                // Les images du corps, d'un coup — ou l'échec de leur lecture : la mise en page
                // se fait alors sans elles.
                None if self
                    .message
                    .as_ref()
                    .is_some_and(|it| it.row.id == fetched.id) =>
                {
                    self.inline_arrived(fetched.outcome);
                }
                None => {}
            }
        }
        for done in self.studio.done() {
            match done {
                Done::Page {
                    sheet: Sheet::Message,
                    ticket,
                    laid,
                } => self.page.arrived(ticket, laid),
                Done::Page {
                    sheet: Sheet::Piece,
                    ticket,
                    laid,
                } => self.parts.laid(ticket, laid),
                Done::Picture { key, decoded } => self.parts.decoded(ctx, key, decoded),
            }
        }
        // Un banc n'aperçoit rien : il mesurerait des lectures que personne n'a demandées.
        if self.bench == Bench::None {
            self.parts.pump(ctx);
        }
        self.serve_parts(ctx);
        self.studio.relieve(ctx);
        // L'enfant se lance d'avance, mais **après** les premières lignes : il ne prend rien au
        // démarrage. Jamais dans un banc, qui mesurerait alors deux processus.
        if !self.studio_warmed && self.rows_announced && self.bench == Bench::None {
            self.studio_warmed = true;
            self.studio.warm_up(ctx);
        }
    }

    fn inline_arrived(&mut self, outcome: Outcome) {
        let (images, missing) = match outcome {
            Outcome::Inline { images, missing } => (images, missing > 0),
            // Un renoncement vient de nous : le même message rouvert attend la réponse suivante.
            Outcome::Failed {
                reason: Reason::Cancelled,
                ..
            } => return,
            _ => (Vec::new(), true),
        };
        self.inline_of = None;
        self.inline_missing = missing;
        let embedded = images.into_iter().map(|it| Embedded {
            cid: it.cid,
            bytes: it.bytes,
        });
        self.page.embed(embedded.collect());
    }

    /// Fait ce que le panneau des pièces a demandé.
    fn serve_parts(&mut self, ctx: &egui::Context) {
        for ask in self.parts.take_asks() {
            match ask {
                Ask::Fetch(order) => self.worker.ask(Request::FetchPart(order)),
                Ask::Cancel { id, part } => self.worker.ask(Request::CancelPart {
                    id,
                    part: Some(part),
                }),
                Ask::Decode {
                    key,
                    bytes,
                    max_side,
                } => self.studio.decode(
                    ctx,
                    PictureJob {
                        key,
                        bytes,
                        max_side,
                    },
                ),
                Ask::LayOut(job) => self.studio.lay_out(ctx, job),
                Ask::ForgetPage => self.studio.forget_piece(),
                Ask::Say(tone, text) => self.say(tone, text),
            }
        }
    }

    /// Un message vient d'arriver : rien du précédent ne reste, et ses images se demandent.
    pub(super) fn reading_opened(&mut self, opened: &Opened) {
        let id = opened.message.row.id;
        self.reading_closed();
        self.has_layout = has_layout(&opened.message);
        let embedded: Vec<usize> = opened.inline.iter().map(|it| it.part).collect();
        self.parts.reset(id, &opened.message.attachments, &embedded);
        if !opened.inline.is_empty() && self.bench == Bench::None {
            self.page.reset(true);
            self.inline_of = Some(id);
            self.worker.ask(Request::FetchPart(Order::Inline {
                id,
                wanted: opened.inline.clone(),
            }));
        }
    }

    /// Plus de message ouvert.
    pub(super) fn reading_closed(&mut self) {
        if let Some(id) = self.inline_of.take() {
            self.worker.ask(Request::CancelPart { id, part: None });
        }
        self.inline_missing = false;
        self.has_layout = false;
        self.studio.forget();
        self.page.reset(false);
        self.parts.reset(0, &[], &[]);
        self.following = None;
    }

    /// Un banc mesure le texte, qui est ce que l'utilisateur attend. Et un message qu'on quitte n'a
    /// plus besoin d'être mis en page.
    fn wants_page(&self, id: i64) -> bool {
        self.bench == Bench::None && self.selected == Some(id) && self.has_layout
    }

    /// Demande la mise en page du message ouvert si ce volet en veut une nouvelle.
    pub(super) fn ask_for_page(&mut self, ui: &egui::Ui, message: &dto::Message) {
        if !self.wants_page(message.row.id) {
            return;
        }
        let Some(html) = &message.html else { return };
        let available = ui.available_width() - ui.spacing().scroll.allocated_width();
        if let Some(job) = self.page.request(ui.ctx(), &html.html, available) {
            self.studio.lay_out(ui.ctx(), job);
        }
    }

    /// Fait le geste demandé par le mode capture.
    pub(super) fn act(&mut self, act: super::capture::Act) {
        use super::capture::Act;
        match act {
            Act::Text => self.page.mode = Mode::Text,
            Act::Preview(part) => self.parts.open(part),
            Act::Danger(part) => {
                self.parts.ask_first(part);
            }
            Act::Reply => {
                self.start_reply(false);
                if let Some(it) = &mut self.compose {
                    let quoted = std::mem::take(&mut it.text);
                    it.text = format!(
                        "Bonjour Claire,\n\nC'est noté pour la semaine du 12 janvier, avec la \
                         cinquième étagère. Je vous envoie le devis corrigé demain.\n\nDominique{quoted}"
                    );
                }
            }
            Act::Link => {
                let body = std::mem::take(&mut self.body);
                let mut runs = body.iter().flat_map(|it| &it.runs);
                if let Some(url) = runs.find_map(|it| it.style.link.as_deref()) {
                    self.follow(url, &body);
                }
                self.body = body;
            }
        }
    }

    /// Vrai si le lecteur n'attend plus rien : le mode capture prend alors son image.
    pub(super) fn reading_settled(&self) -> bool {
        let laid_out = self.page.mode == Mode::Text || !self.has_layout || self.page.settled();
        laid_out && self.inline_of.is_none() && self.parts.settled()
    }

    /// L'entrée de menu qui passe de la mise en page au texte. Vrai si elle a servi.
    pub(super) fn layout_choice(&mut self, ui: &mut egui::Ui) -> bool {
        let label = match self.page.mode {
            Mode::Layout => "Afficher le texte seul",
            Mode::Text => "Afficher la mise en page",
        };
        let clicked = self.has_layout && ui.add(super::keyed(label, LAYOUT_KEY)).clicked();
        if clicked {
            self.page.mode = self.page.mode.other();
        }
        clicked
    }

    /// Ce qui précède le corps : la mise en page impossible, ou coupée.
    pub(super) fn body_notes(&self, ui: &mut egui::Ui, message: &dto::Message) {
        if let Some(failure) = self.page.trouble() {
            crate::page::trouble(ui, failure);
        }
        if self.inline_missing && self.page.is_shown() {
            ui.weak("Des images jointes à ce message n'ont pas pu être lues.");
            ui.add_space(4.0);
        }
        let cut = message.html.as_ref().is_some_and(|it| it.truncated);
        if cut || self.page.is_truncated() {
            ui.colored_label(
                theme::warn(ui.ctx()),
                "Message tronqué : sa fin n'est pas affichée.",
            );
            ui.add_space(4.0);
        }
    }

    /// Un lien a été cliqué : demander, jamais ouvrir.
    pub(super) fn follow(&mut self, url: &str, body: &[Block]) {
        self.ask_about(url, &texts_of(url, body));
    }

    fn ask_about(&mut self, url: &str, texts: &[String]) {
        match Target::judge(url, texts) {
            Ok(target) => self.following = Some(Asking::new(target)),
            Err(refusal) => self.say(theme::Tone::Attention, refusal.text()),
        }
    }

    /// Le même geste dans une page jointe : ses liens se comparent à **son** texte.
    pub(super) fn follow_in_piece(&mut self, url: &str) {
        let texts = texts_of(url, self.parts.page_body());
        self.ask_about(url, &texts);
    }

    /// La confirmation d'un lien, quand il y en a une.
    pub(super) fn link_window(&mut self, ctx: &egui::Context) {
        let Some(asking) = &mut self.following else {
            return;
        };
        match asking.show(ctx) {
            Answer::Waiting => {}
            Answer::Cancel => self.following = None,
            Answer::Open(url) => {
                self.following = None;
                ctx.open_url(egui::OpenUrl::new_tab(url));
            }
        }
    }

    /// Les touches du lecteur. Rend vrai si elles ont servi, et que la liste doit les ignorer.
    pub(super) fn reading_keys(&mut self, ctx: &egui::Context) -> bool {
        if self.following.is_some() {
            return true;
        }
        if self.view != super::View::Messages {
            return false;
        }
        let pressed = |key| ctx.input(|input| !input.modifiers.any() && input.key_pressed(key));
        if self.parts.is_previewing() {
            // L'aperçu tient le volet : les flèches passent de pièce en pièce, et la liste ne
            // bouge pas dessous.
            if pressed(egui::Key::Escape) {
                self.parts.close();
            } else if pressed(SAVE_KEY) && self.acts_on_shown() {
                self.parts.save_previewed();
            } else if pressed(LAYOUT_KEY) && self.acts_on_shown() {
                self.parts.switch_page();
            } else if !super::on_widget(ctx)
                && (pressed(egui::Key::ArrowRight) || pressed(egui::Key::ArrowLeft))
            {
                self.parts.step(pressed(egui::Key::ArrowRight));
            }
            return true;
        }
        // Pendant qu'un autre message s'ouvre, celui qu'on voit encore ne reçoit aucun geste.
        if !self.acts_on_shown() {
            return false;
        }
        if pressed(egui::Key::Escape) && self.parts.refuse_all() {
            return true;
        }
        if pressed(PREVIEW_KEY) {
            self.parts.open_first();
        }
        if pressed(LAYOUT_KEY) && self.has_layout {
            self.page.mode = self.page.mode.other();
        }
        false
    }
}

/// Vrai si le message a une mise en page à montrer.
///
/// Un message en texte seul arrive aussi en HTML, composé par `mailhtml::plain` : des paragraphes et
/// des citations, sans un attribut. Le lecteur les dessine mieux lui-même, sélectionnables et dans le
/// thème, et la bascule n'y changerait rien.
fn has_layout(message: &dto::Message) -> bool {
    let html = message.html.as_ref();
    html.is_some_and(|it| !mailhtml::visible::is_plain(&it.html))
}

/// Ce que le message affiche à la place de cette adresse, une entrée par lien.
///
/// La mise en page ne rend que des rectangles ; les textes viennent des blocs, qui sont le même
/// corps. Un lien qui n'y est pas — une image — n'a pas de texte, donc rien à comparer.
fn texts_of(url: &str, body: &[Block]) -> Vec<String> {
    // Ce qui ne s'ouvre pas n'a pas à être comparé.
    let canonical = |raw: &str| {
        let short = raw.len() <= crate::links::MAX_ADDRESS;
        short.then(|| url::Url::parse(raw.trim()).map(String::from).ok())?
    };
    let Some(wanted) = canonical(url) else {
        return Vec::new();
    };
    let mut texts = Vec::new();
    for block in body {
        let mut text = String::new();
        for run in &block.runs {
            let here = run
                .style
                .link
                .as_deref()
                .is_some_and(|it| canonical(it).as_ref() == Some(&wanted));
            if here {
                text.push_str(&run.text);
            } else if !text.is_empty() {
                texts.push(std::mem::take(&mut text));
            }
        }
        if !text.is_empty() {
            texts.push(text);
        }
    }
    texts
}

/// Le nom de chaque lien de la mise en page, pour qui ne la voit pas.
///
/// Les textes viennent des blocs, dans l'ordre du message : le énième lien vers une adresse porte
/// le énième de ses textes. **En un seul passage** — chercher les textes lien par lien relirait le
/// message quatre mille fois.
pub(super) fn spoken_links(links: &[mailview::Link], body: &[Block]) -> Vec<String> {
    use std::collections::{HashMap, VecDeque};
    let mut texts: HashMap<String, VecDeque<String>> = HashMap::new();
    for block in body {
        let mut open: Option<(&std::sync::Arc<str>, String)> = None;
        // Un fragment sans lien après le dernier : il ferme celui qui court.
        for run in block.runs.iter().map(Some).chain([None]) {
            let link = run.and_then(|it| it.style.link.as_ref());
            if let (Some((address, text)), Some(link), Some(run)) = (&mut open, link, run)
                && std::sync::Arc::ptr_eq(address, link)
            {
                text.push_str(&run.text);
                continue;
            }
            if let Some((address, text)) = open.take()
                && address.len() <= crate::links::MAX_ADDRESS
                && let Ok(url) = url::Url::parse(address.trim())
            {
                texts.entry(url.into()).or_default().push_back(text);
            }
            open = link.zip(run).map(|(link, run)| (link, run.text.clone()));
        }
    }
    links
        .iter()
        .map(|link| {
            let text = texts.get_mut(&link.url).and_then(VecDeque::pop_front);
            crate::links::spoken(text.as_deref(), &link.url)
        })
        .collect()
}

/// Le lien d'un bloc de texte sous la souris, et s'il est cliqué.
///
/// `response` est celle du `Label` déjà dessiné, `width` la largeur qu'il avait : la même mise en
/// page se redemande à egui, qui la garde en cache.
pub(super) fn text_link(
    ui: &egui::Ui,
    response: &egui::Response,
    block: &Block,
    mut job: egui::text::LayoutJob,
    width: f32,
) -> Option<String> {
    if block.runs.iter().all(|run| run.style.link.is_none()) {
        return None;
    }
    job.wrap.max_width = width;
    let galley = ui.ctx().fonts_mut(|fonts| fonts.layout_job(job));
    let chosen = keyboard_links(ui, response, block, &galley);
    if chosen.is_some() {
        return chosen;
    }
    let pointer = response.hover_pos()?;
    let character = character_at(&galley, pointer - response.rect.min)?;
    let url = link_of(block, character)?;
    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    // L'appui doit avoir commencé sur ce lien : sinon, on sélectionne du texte à travers lui.
    let pressed_on = |at: egui::Pos2| {
        character_at(&galley, at - response.rect.min).and_then(|it| link_of(block, it)) == Some(url)
    };
    let pressed = response.is_pointer_button_down_on()
        && ui.input(|it| {
            !it.pointer.is_decidedly_dragging() && it.pointer.press_origin().is_some_and(pressed_on)
        });
    if pressed {
        let veil = theme::accent(ui.ctx()).gamma_multiply(0.2);
        for line in link_lines(&galley, block, url) {
            let line = line.translate(response.rect.min.to_vec2());
            ui.painter().rect_filled(line, 0, veil);
        }
    }
    crate::links::hover(response.clone(), url);
    response.clicked().then(|| url.to_owned())
}

/// Les liens de ce bloc, pour Tab et pour un lecteur d'écran : le texte entier n'est, pour eux, qu'un
/// texte. Rend celui qu'on a choisi.
fn keyboard_links(
    ui: &egui::Ui,
    response: &egui::Response,
    block: &Block,
    galley: &egui::Galley,
) -> Option<String> {
    let mut chosen = None;
    for (rank, link) in written_links(galley, block).into_iter().enumerate() {
        let WrittenLink { url, text, lines } = link;
        let lines = lines
            .into_iter()
            .map(|it| it.translate(response.rect.min.to_vec2()));
        let Some(around) = lines.clone().reduce(egui::Rect::union) else {
            continue;
        };
        let name = || crate::links::spoken(Some(&text), url);
        if crate::spoken::link(ui, response.id.with(("lien", rank)), around, lines, name) {
            chosen = Some(url.to_owned());
        }
    }
    chosen
}

/// Un lien d'un bloc : où il va, ce qu'il dit, et où il est écrit depuis le coin du texte.
struct WrittenLink<'a> {
    url: &'a str,
    text: String,
    lines: Vec<egui::Rect>,
}

/// Tous les liens d'un bloc, en **un seul** passage sur ses caractères : c'est refait à chaque image,
/// et un expéditeur peut écrire des milliers de liens dans un seul paragraphe.
fn written_links<'a>(galley: &egui::Galley, block: &'a Block) -> Vec<WrittenLink<'a>> {
    let mut links: Vec<WrittenLink<'a>> = Vec::new();
    // Un lien moitié gras est écrit en deux morceaux qui se suivent.
    let mut of_run: Vec<Option<usize>> = Vec::with_capacity(block.runs.len());
    for run in &block.runs {
        let url = run.style.link.as_deref();
        let follows = of_run.last().copied().flatten();
        of_run.push(url.map(|url| {
            match follows {
                Some(last)
                    if links
                        .get(last)
                        .is_some_and(|it: &WrittenLink<'_>| it.url == url) =>
                {
                    links[last].text.push_str(&run.text);
                    last
                }
                _ => {
                    links.push(WrittenLink {
                        url,
                        text: run.text.clone(),
                        lines: Vec::new(),
                    });
                    links.len() - 1
                }
            }
        }));
    }
    let mut owners = block
        .runs
        .iter()
        .zip(of_run)
        .flat_map(|(run, link)| run.text.chars().map(move |_| link));
    for row in &galley.rows {
        let mut current: Option<(usize, egui::Rect)> = None;
        for glyph in &row.row.glyphs {
            let at = row.pos + egui::vec2(glyph.pos.x, 0.0);
            let size = egui::vec2(glyph.advance_width, row.row.size.y);
            let own = egui::Rect::from_min_size(at, size);
            let owner = owners.next().flatten();
            current = match (current, owner) {
                (Some((link, line)), Some(owner)) if link == owner => Some((link, line.union(own))),
                (before, owner) => {
                    if let Some((link, line)) = before {
                        links[link].lines.push(line);
                    }
                    owner.map(|it| (it, own))
                }
            };
        }
        if let Some((link, line)) = current {
            links[link].lines.push(line);
        }
        if row.ends_with_newline {
            owners.next();
        }
    }
    links
}

/// Où ce lien est écrit, ligne par ligne, depuis le coin du texte.
fn link_lines(galley: &egui::Galley, block: &Block, url: &str) -> Vec<egui::Rect> {
    let mut before = 0;
    let mut lines = Vec::new();
    for row in &galley.rows {
        let glyphs = row.row.glyphs.iter().enumerate();
        let own = glyphs.filter(|(rank, _)| link_of(block, before + rank) == Some(url));
        let line = own.fold(egui::Rect::NOTHING, |line, (_, it)| {
            let at = row.pos + egui::vec2(it.pos.x, 0.0);
            let size = egui::vec2(it.advance_width, row.row.size.y);
            line.union(egui::Rect::from_min_size(at, size))
        });
        lines.extend(line.is_positive().then_some(line));
        before += row.row.glyphs.len() + usize::from(row.ends_with_newline);
    }
    lines
}

/// Le rang du caractère dessiné à ce point ; `None` à côté du texte.
fn character_at(galley: &egui::Galley, at: egui::Vec2) -> Option<usize> {
    let mut before = 0;
    for row in &galley.rows {
        let inside = at.to_pos2() - row.pos.to_vec2();
        if at.y >= row.pos.y && at.y < row.pos.y + row.row.size.y {
            return row
                .row
                .glyphs
                .iter()
                .position(|it| inside.x >= it.pos.x && inside.x < it.pos.x + it.advance_width)
                .map(|rank| before + rank);
        }
        before += row.row.glyphs.len() + usize::from(row.ends_with_newline);
    }
    None
}

/// L'adresse du fragment qui porte ce caractère.
fn link_of(block: &Block, character: usize) -> Option<&str> {
    let mut left = character;
    for run in &block.runs {
        let length = run.text.chars().count();
        if left < length {
            return run.style.link.as_deref();
        }
        left -= length;
    }
    None
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn block(html: &str) -> Block {
        mailhtml::blocks::blocks(html).swap_remove(0)
    }

    /// Un message arrivé du service, avec ce corps et cette pièce.
    fn arrived(id: i64, html: &str, attachment: &str) -> Opened {
        let mut message = super::super::tests::opened("a@exemple.fr", None, &[], "corps");
        message.row.id = id;
        message.html = Some(dto::Html {
            html: html.to_owned(),
            truncated: false,
            csp: String::new(),
            sandbox: String::new(),
            blocked_images: 0,
            remote_resources: 0,
            trackers: Vec::new(),
        });
        message.attachments = vec![dto::Attachment {
            name: Some(attachment.to_owned()),
            mime: "text/plain".to_owned(),
            size: 10,
            content_id: None,
        }];
        Opened {
            body: mailhtml::blocks::blocks(html),
            message,
            inline: Vec::new(),
            served_ms: 0.0,
        }
    }

    fn show(shell: &mut Shell, opened: Opened) {
        shell.selected = Some(opened.message.row.id);
        shell.reading_opened(&opened);
        shell.body = opened.body;
        shell.message = Some(Box::new(opened.message));
    }

    #[test]
    fn another_message_leaves_nothing_of_the_previous_one() {
        let mut shell = super::super::tests::reading();
        let link = "<p><a href=\"https://a.example/\">ici</a></p>";
        show(&mut shell, arrived(1, link, "un.txt"));
        assert!(shell.has_layout);
        shell.act(super::super::capture::Act::Link);
        shell.act(super::super::capture::Act::Preview(0));
        shell.page.mode = Mode::Text;
        assert!(shell.following.is_some() && shell.parts.is_previewing());
        show(&mut shell, arrived(2, "<p>deux</p>", "deux.txt"));
        assert!(shell.following.is_none() && !shell.parts.is_previewing());
        assert_eq!(shell.page.mode, Mode::Layout);
        shell.open_folder(5);
        assert!(shell.parts.is_empty() && !shell.page.is_shown());
    }

    /// La fin perdue se dit aussi en vue texte.
    #[test]
    fn a_cut_message_says_so_in_both_views() {
        let mut shell = super::super::tests::reading();
        for mode in [Mode::Text, Mode::Layout] {
            shell.page.mode = mode;
            for cut in [true, false] {
                let mut message = arrived(1, "<h1>un</h1>", "un.txt").message;
                message.html.as_mut().unwrap().truncated = cut;
                let texts = crate::settle::tests::Screen::new()
                    .frame(0.1, Vec::new(), |ui| shell.body_notes(ui, &message));
                let said = texts.iter().any(|it| it.0.starts_with("Message tronqué"));
                assert_eq!(said, cut, "{mode:?}");
            }
        }
    }

    #[test]
    fn a_bench_never_asks_for_a_page_and_the_child_waits_for_the_first_rows() {
        let mut shell = super::super::tests::reading();
        show(&mut shell, arrived(1, "<h1>un</h1>", "un.txt"));
        assert!(shell.wants_page(1));
        assert!(!shell.wants_page(2), "un message qu'on ne regarde pas");
        shell.bench = Bench::Open;
        assert!(!shell.wants_page(1));
        let mut shell = super::super::tests::reading();
        egui::__run_test_ui(|ui| shell.absorb_reading(ui.ctx()));
        assert!(
            !shell.studio_warmed,
            "l'enfant part avant les premières lignes"
        );
    }

    #[test]
    fn the_keys_of_the_reader() {
        use super::super::tests::press;
        use egui::Key;
        let mut shell = super::super::tests::reading();
        show(&mut shell, arrived(1, "<h1>un</h1>", "un.txt"));
        press(&mut shell, Key::M);
        assert_eq!(shell.page.mode, Mode::Text);
        press(&mut shell, Key::M);
        assert_eq!(shell.page.mode, Mode::Layout);
        press(&mut shell, Key::V);
        assert!(shell.parts.is_previewing());
        // Dans l'aperçu, la liste et le message ne reçoivent rien.
        press(&mut shell, Key::R);
        press(&mut shell, Key::M);
        assert!(shell.compose.is_none() && shell.page.mode == Mode::Layout);
        press(&mut shell, Key::Escape);
        assert!(!shell.parts.is_previewing());
        // Un autre message s'ouvre : celui-ci ne reçoit plus rien.
        shell.selected = Some(2);
        press(&mut shell, Key::V);
        press(&mut shell, Key::M);
        assert!(!shell.parts.is_previewing() && shell.page.mode == Mode::Layout);
    }

    /// Les adresses qu'une image de la confirmation demande au système d'ouvrir.
    fn opened(
        ctx: &egui::Context,
        shell: &mut Shell,
        time: f64,
        keys: &[egui::Key],
    ) -> Vec<String> {
        let events = keys.iter().map(|&key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let input = egui::RawInput {
            time: Some(time),
            events: events.collect(),
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| shell.link_window(ui.ctx()));
        let commands = &output.platform_output.commands;
        let urls = commands.iter().filter_map(|it| match it {
            egui::OutputCommand::OpenUrl(open) => Some(open.url.clone()),
            _ => None,
        });
        let urls = urls.collect();
        output.drop_without_applying_deltas();
        urls
    }

    /// Ce qui est **demandé au système**, et non ce que la question répond.
    #[test]
    fn a_link_reaches_the_browser_once_and_only_after_the_answer() {
        const URL: &str = "https://autre.example/";
        for accepts in [false, true] {
            let ctx = egui::Context::default();
            ctx.set_fonts(egui::FontDefinitions::empty());
            let mut shell = super::super::tests::reading();
            shell.follow(URL, &[]);
            // Le temps de lire, puis une image de plus pour que le bouton s'active.
            for time in [0.0, 0.1, 0.2, 0.8, 0.9] {
                assert!(opened(&ctx, &mut shell, time, &[]).is_empty());
            }
            let answer: &[&[egui::Key]] = if accepts {
                &[&[egui::Key::Tab], &[], &[egui::Key::Enter], &[]]
            } else {
                &[&[egui::Key::Escape], &[]]
            };
            let mut urls = Vec::new();
            for (rank, keys) in (1_u32..).zip(answer) {
                urls.extend(opened(
                    &ctx,
                    &mut shell,
                    0.9 + 0.016 * f64::from(rank),
                    keys,
                ));
            }
            assert_eq!(urls.len(), usize::from(accepts), "{urls:?}");
            assert!(urls.iter().all(|it| it == URL), "{urls:?}");
            assert!(shell.following.is_none());
        }
    }

    #[test]
    fn a_page_in_a_piece_has_the_same_key_and_its_own_link_texts() {
        use super::super::tests::press;
        use egui::Key;
        let mut shell = super::super::tests::reading();
        // Le message montre l'adresse telle quelle ; la pièce la fait passer pour une autre.
        let honest = "<h1>un</h1><a href=\"https://voleur.example/\">https://voleur.example/</a>";
        show(&mut shell, arrived(1, honest, "page.html"));
        shell.parts.pretend_page(
            1,
            "<html><a href=\"https://voleur.example/\">https://banque.example/</a></html>",
        );
        press(&mut shell, Key::M);
        assert_eq!(shell.parts.page_mode(), Mode::Text);
        assert_eq!(
            shell.page.mode,
            Mode::Layout,
            "la touche a touché le message"
        );
        press(&mut shell, Key::M);
        assert_eq!(shell.parts.page_mode(), Mode::Layout);
        let doubts = |shell: &mut Shell| shell.following.take().unwrap().doubts();
        shell.follow_in_piece("https://voleur.example/");
        assert_eq!(doubts(&mut shell), 1);
        // Le contrôle : le même lien, jugé sur les textes du message.
        let body = std::mem::take(&mut shell.body);
        shell.follow("https://voleur.example/", &body);
        assert_eq!(doubts(&mut shell), 0);
        // Et ce qui ne s'ouvre d'aucun message ne s'ouvre pas non plus d'une pièce.
        shell.follow_in_piece("file:///c:/windows");
        assert!(shell.following.is_none());
    }

    #[test]
    fn plain_text_is_drawn_by_the_reader_and_anything_more_is_laid_out() {
        let laid = |html: &str| has_layout(&arrived(1, html, "x").message);
        let plain = mailhtml::plain::to_html("a < b & <h1>\n\n> cité\nfin");
        let cleaned = mailhtml::clean(&plain, mailhtml::Policy::default()).html;
        assert!(!laid(&cleaned), "{cleaned}");
        assert!(!laid(""));
        assert!(!laid("<div>un <b>mot</b><br></div>"));
        for more in [
            "<table></table>",
            "<p style=\"color:red\">x</p>",
            "<p>x</p><img>",
        ] {
            assert!(laid(more), "{more}");
        }
    }

    #[test]
    fn giving_up_on_the_images_is_not_their_answer() {
        let mut shell = super::super::tests::reading();
        shell.inline_of = Some(1);
        let failed = |reason| Outcome::Failed {
            reason,
            saving: false,
            message: String::new(),
        };
        shell.inline_arrived(failed(Reason::Cancelled));
        assert!(shell.inline_of.is_some() && !shell.inline_missing);
        shell.inline_arrived(failed(Reason::Outdated));
        assert!(shell.inline_of.is_none() && shell.inline_missing);
    }

    #[test]
    fn a_character_leads_to_its_own_link() {
        let block = block(
            "<p>Voir <a href=\"https://a.example/\">é<b>tage</b></a> ou \
             <a href=\"https://b.example/\">bas</a>.</p>",
        );
        let text: String = block.runs.iter().map(|it| it.text.as_str()).collect();
        assert_eq!(text, "Voir étage ou bas.");
        let links: Vec<Option<&str>> = (0..19).map(|at| link_of(&block, at)).collect();
        // L'espace d'avant un lien est rangée avec lui par `mailhtml::blocks` : rien n'en dépend.
        assert_eq!(links[3], None);
        assert_eq!(links[5], Some("https://a.example/"));
        assert_eq!(links[9], Some("https://a.example/"));
        assert_eq!(links[11], None);
        assert_eq!(links[14], Some("https://b.example/"));
        assert_eq!(links[17], None);
        assert_eq!(links[18], None);
    }

    #[test]
    fn a_point_finds_the_character_drawn_there_on_every_line() {
        // Des polices réelles : sans elles aucun caractère n'a de largeur.
        let ctx = egui::Context::default();
        ctx.run_ui(egui::RawInput::default(), |ui| {
            let text = "un deux trois quatre cinq six sept";
            let galley = ui.painter().layout(
                text.to_owned(),
                egui::FontId::proportional(14.0),
                egui::Color32::BLACK,
                90.0,
            );
            assert!(galley.rows.len() > 1, "le contrôle : le texte est replié");
            let mut seen = String::new();
            let mut before = 0;
            for row in &galley.rows {
                for (rank, glyph) in row.row.glyphs.iter().enumerate() {
                    let middle = row.pos.to_vec2()
                        + egui::vec2(glyph.pos.x + glyph.advance_width / 2.0, 3.0);
                    assert_eq!(character_at(&galley, middle), Some(before + rank));
                    seen.push(glyph.chr);
                }
                before += row.row.glyphs.len();
            }
            assert_eq!(seen, text);
            assert_eq!(character_at(&galley, egui::vec2(-2.0, 3.0)), None);
            assert_eq!(character_at(&galley, egui::vec2(5.0, 900.0)), None);
        })
        .drop_without_applying_deltas();
    }

    /// Dessiner un message ne lit pas les adresses de ses liens ; seul le lien survolé est lu, et
    /// pas s'il est démesuré.
    #[test]
    fn drawing_a_message_does_not_read_its_addresses() {
        use crate::settle::tests::{Screen, place};
        let reads = |address: &str, over: bool| {
            let body = mailhtml::blocks::blocks(&format!("<p><a href=\"{address}\">Ici</a></p>"));
            assert!(body[0].runs[0].style.link.is_some());
            let mut screen = Screen::new();
            let mut events = Vec::new();
            let before = crate::links::tests::READ.get();
            // Une infobulle attend que la souris ne bouge plus.
            for frame in 0..20 {
                let texts = screen.frame(0.1, std::mem::take(&mut events), |ui| {
                    super::super::render_blocks(ui, &body);
                });
                if over && frame == 1 {
                    events.push(egui::Event::PointerMoved(place(&texts, "Ici")));
                }
            }
            crate::links::tests::READ.get() - before
        };
        let endless = format!("https://exemple.fr/{}", "a".repeat(1_900_000));
        assert_eq!(reads("https://exemple.fr/", false), 0);
        assert_eq!(reads(&endless, true), 0);
        // Le contrôle : le survol est bien simulé, et le compteur compte.
        assert!(reads("https://exemple.fr/", true) > 0);
    }

    #[test]
    fn every_link_of_the_page_has_a_name() {
        let body = mailhtml::blocks::blocks(
            "<p><a href=\"https://a.example\">Voir <b>ici</b></a> et \
             <a href=\"https://b.example/x\">banque.example</a></p>\
             <p><a href=\"https://a.example/\">Encore</a></p>",
        );
        let links: Vec<mailview::Link> = [
            "https://a.example/",
            "https://b.example/x",
            "https://a.example/",
            "https://image.example/",
        ]
        .into_iter()
        .map(|url| mailview::Link {
            url: url.to_owned(),
            rects: Vec::new(),
        })
        .collect();
        assert_eq!(
            spoken_links(&links, &body),
            [
                "Voir ici, lien vers a.example",
                "banque.example, lien vers b.example",
                "Encore, lien vers a.example",
                "Lien vers image.example",
            ]
        );
    }

    /// Ce que la mise en page cache figure dans les blocs : il ne doit pas répondre à la place de ce
    /// qu'on lit.
    #[test]
    fn a_hidden_text_does_not_silence_the_warning() {
        let judged = |hidden: &str, shown: &str| {
            let html = format!(
                "<a href=\"https://autre.example\"><span style=\"display:none\">{hidden} </span>\
                 {shown}</a>"
            );
            let html = mailhtml::clean(&html, mailhtml::Policy::default()).html;
            let texts = texts_of("https://autre.example", &mailhtml::blocks::blocks(&html));
            format!("{:?}", Target::judge("https://autre.example", &texts))
        };
        let warned = judged("https://autre.example", "https://banque.example");
        assert!(warned.contains("annonce banque.example"), "{warned}");
        let quiet = judged("https://autre.example", "https://www.autre.example/a");
        assert!(!quiet.contains("annonce"), "{quiet}");
    }

    #[test]
    fn every_text_of_an_address_is_read_and_no_other() {
        let body = mailhtml::blocks::blocks(
            "<p><a href=\"https://autre.example\">banque<b>.example</b></a> puis \
             <a href=\"https://ailleurs.example/\">www.autre.example</a></p>\
             <p><a href=\"https://autre.example/\">Ici</a></p>",
        );
        assert_eq!(
            texts_of("https://autre.example/", &body),
            ["banque.example", "Ici"]
        );
        assert!(texts_of("https://absent.example/", &body).is_empty());
        let target = Target::judge(
            "https://autre.example/",
            &texts_of("https://autre.example/", &body),
        );
        assert!(target.is_ok() && format!("{target:?}").contains("annonce banque.example"));
    }
}
