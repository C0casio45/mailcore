//! Le fil de rendu : il tient l'enfant de `mailview`, et l'interface ne l'attend jamais.
//!
//! `Viewer` bloque jusqu'à vingt secondes ; il ne s'appelle donc que d'ici. Une seule mise en page
//! attend à la fois — la dernière demandée remplace la précédente —, et elle passe devant les
//! images des pièces.
//!
//! `Viewer` ne s'interrompt pas. Un message piégé qu'on a quitté retiendrait donc le suivant vingt
//! secondes : passé une seconde, son fil est laissé finir seul et un autre prend la suite.
//!
//! **egui ne décode rien.** Ce qui sort d'ici est déjà des pixels, découpés en tuiles à la taille
//! que la carte graphique accepte : la conversion de quarante millions de pixels n'a pas sa place
//! dans une image de l'interface.

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use mailview::{Failure, ImageRequest, InlinePart, Link, Picture, RenderRequest, Rendered, Viewer};

use crate::fetching::PartBytes;

/// La hauteur d'une tuile, en pixels : assez peu pour qu'en envoyer une à la carte graphique ne se
/// voie pas pendant un défilement.
const TILE: u32 = 512;

/// Jusqu'où un message plus large que le volet est réduit. En dessous il ne se lirait plus : il
/// garde sa taille et défile de côté.
pub const SHRINK_AT_MOST: f32 = 0.7;

/// Ce qu'un travail dont plus personne ne veut peut prendre au suivant.
const HOLDS_UP: Duration = Duration::from_secs(1);
/// Combien de fils peuvent finir seuls à la fois. Chacun tient un enfant, borné par `mailview`.
const STRAYS: usize = 2;

/// Une image embarquée remise au rendu.
#[derive(Clone)]
pub struct Embedded {
    pub cid: String,
    pub bytes: PartBytes,
}

/// À qui sert une mise en page. Chacun a sa place : l'une n'efface jamais l'autre.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sheet {
    /// Le corps du message ouvert.
    Message,
    /// La pièce jointe en aperçu.
    Piece,
}

/// Une mise en page demandée.
pub struct PageJob {
    pub sheet: Sheet,
    /// Ce qui distingue cette demande des précédentes ; rendu tel quel.
    pub ticket: u64,
    pub html: String,
    pub parts: Vec<Embedded>,
    /// En points.
    pub width: u32,
    pub pixels_per_point: f32,
    /// Le plus grand côté d'une texture.
    pub side: usize,
}

/// Une image de pièce jointe à décoder.
pub struct PictureJob<K> {
    pub key: K,
    pub bytes: PartBytes,
    pub max_side: u32,
}

/// Un morceau de la mise en page, prêt à devenir une texture.
pub struct Tile {
    pub x: u32,
    pub y: u32,
    pub image: Arc<egui::ColorImage>,
}

/// Une mise en page prête à dessiner. Les mesures sont en pixels de l'image.
pub struct Laid {
    pub width: u32,
    pub height: u32,
    /// Pixels de l'image par point d'écran, réduction comprise : tout se divise par lui.
    pub density: f32,
    pub tiles: Vec<Tile>,
    pub links: Vec<Link>,
    pub truncated: bool,
}

/// Une image décodée, et sa taille d'origine.
pub struct Decoded {
    pub image: Arc<egui::ColorImage>,
    pub original: [u32; 2],
}

/// Ce qui revient du fil.
pub enum Done<K> {
    Page {
        sheet: Sheet,
        ticket: u64,
        laid: Result<Laid, Failure>,
    },
    Picture {
        key: K,
        decoded: Result<Decoded, Failure>,
    },
}

struct Slots<K> {
    page: Option<PageJob>,
    /// Celle de la pièce en aperçu : c'est elle qu'on regarde, elle passe devant.
    piece: Option<PageJob>,
    pictures: VecDeque<PictureJob<K>>,
    warm: bool,
    closing: bool,
    /// Depuis quand le fil travaille.
    busy: Option<Instant>,
    /// La page qu'il fait, si c'en est une.
    laying: Option<Sheet>,
    /// Vrai si ce travail est pour un message qu'on a quitté.
    unwanted: bool,
}

struct Shared<K> {
    slots: Mutex<Slots<K>>,
    changed: Condvar,
}

impl<K> Shared<K> {
    fn slots(&self) -> MutexGuard<'_, Slots<K>> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

enum Job<K> {
    Warm,
    Page(PageJob),
    Picture(PictureJob<K>),
}

impl<K> Slots<K> {
    /// La demande suivante : la page qu'on regarde d'abord.
    fn next(&mut self) -> Option<Job<K>> {
        self.busy = None;
        self.unwanted = false;
        self.laying = None;
        if let Some(page) = self.piece.take().or_else(|| self.page.take()) {
            self.warm = false;
            self.laying = Some(page.sheet);
            self.busy = Some(Instant::now());
            return Some(Job::Page(page));
        }
        if let Some(picture) = self.pictures.pop_front() {
            self.warm = false;
            self.busy = Some(Instant::now());
            return Some(Job::Picture(picture));
        }
        std::mem::take(&mut self.warm).then_some(Job::Warm)
    }
}

/// La poignée que l'interface garde. `K` désigne une image de pièce.
pub struct Studio<K> {
    shared: Arc<Shared<K>>,
    outbox: Sender<Done<K>>,
    inbox: Receiver<Done<K>>,
    /// Le fil démarre à la première demande : jamais avant la première image.
    running: bool,
    /// Les fils laissés finir seuls, tant qu'ils vivent.
    strays: Vec<Weak<Shared<K>>>,
}

impl<K> Shared<K> {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            slots: Mutex::new(Slots {
                page: None,
                piece: None,
                pictures: VecDeque::new(),
                warm: false,
                closing: false,
                busy: None,
                laying: None,
                unwanted: false,
            }),
            changed: Condvar::new(),
        })
    }
}

impl<K: Send + 'static> Studio<K> {
    pub fn new() -> Self {
        let (outbox, inbox) = channel();
        Self {
            shared: Shared::new(),
            outbox,
            inbox,
            running: false,
            strays: Vec::new(),
        }
    }

    /// Lance l'enfant d'avance, sans rien lui demander.
    pub fn warm_up(&mut self, ctx: &egui::Context) {
        self.shared.slots().warm = true;
        self.wake(ctx);
    }

    /// Demande une mise en page. Celle qui attendait **à la même place** est oubliée.
    pub fn lay_out(&mut self, ctx: &egui::Context, job: PageJob) {
        {
            let mut slots = self.shared.slots();
            match job.sheet {
                Sheet::Message => slots.page = Some(job),
                Sheet::Piece => slots.piece = Some(job),
            }
        }
        self.wake(ctx);
    }

    /// Demande une image de pièce.
    pub fn decode(&mut self, ctx: &egui::Context, job: PictureJob<K>) {
        self.shared.slots().pictures.push_back(job);
        self.wake(ctx);
    }

    /// Oublie ce qui n'a pas commencé : le message a changé.
    pub fn forget(&self) {
        let mut slots = self.shared.slots();
        slots.page = None;
        slots.piece = None;
        slots.pictures.clear();
        slots.unwanted = slots.busy.is_some();
    }

    /// L'aperçu a changé : la page de sa pièce n'est plus attendue. Le message garde la sienne.
    pub fn forget_piece(&self) {
        let mut slots = self.shared.slots();
        slots.piece = None;
        // Tout sauf la page du message : une image longue à décoder retiendrait la pièce suivante.
        slots.unwanted |= slots.busy.is_some() && slots.laying != Some(Sheet::Message);
    }

    /// Ne laisse pas un travail dont plus personne ne veut retenir ce qu'on attend. À chaque image.
    pub fn relieve(&mut self, ctx: &egui::Context) {
        match self.hand_over() {
            Some(left) if left.is_zero() => self.wake(ctx),
            Some(left) => ctx.request_repaint_after(left),
            None => {}
        }
    }

    /// Passe ce qui attend à un fil neuf, s'il le faut. Rend le temps qui reste avant de le faire :
    /// zéro quand c'est fait.
    fn hand_over(&mut self) -> Option<Duration> {
        let mut slots = self.shared.slots();
        let waiting = slots.page.is_some() || slots.piece.is_some() || !slots.pictures.is_empty();
        let since = slots.busy.filter(|_| slots.unwanted && waiting)?;
        let left = HOLDS_UP.saturating_sub(since.elapsed());
        if !left.is_zero() {
            return Some(left);
        }
        self.strays.retain(|it| it.strong_count() > 0);
        if self.strays.len() >= STRAYS {
            // Son tour viendra : `mailview` borne chaque travail.
            return None;
        }
        let next = Shared::new();
        {
            let mut taken = next.slots();
            taken.page = slots.page.take();
            taken.piece = slots.piece.take();
            taken.pictures = std::mem::take(&mut slots.pictures);
        }
        // Ce fil-là s'arrête à la fin de son travail, et son enfant avec lui.
        slots.closing = true;
        drop(slots);
        self.strays.push(Arc::downgrade(&self.shared));
        self.shared = next;
        self.running = false;
        Some(Duration::ZERO)
    }

    /// Ce qui est arrivé depuis la dernière image.
    pub fn done(&self) -> Vec<Done<K>> {
        self.inbox.try_iter().collect()
    }

    fn wake(&mut self, ctx: &egui::Context) {
        if !self.running {
            let shared = Arc::clone(&self.shared);
            let outbox = self.outbox.clone();
            let ctx = ctx.clone();
            let spawned = std::thread::Builder::new()
                .name("mailcore-shell-rendu".to_owned())
                .spawn(move || run(&shared, &outbox, &ctx));
            match spawned {
                Ok(_) => self.running = true,
                Err(source) => {
                    tracing::error!(%source, "fil de rendu non démarré");
                    let mut slots = self.shared.slots();
                    slots.warm = false;
                    let pages = [slots.page.take(), slots.piece.take()];
                    for page in pages.into_iter().flatten() {
                        let _ = self.outbox.send(Done::Page {
                            sheet: page.sheet,
                            ticket: page.ticket,
                            laid: Err(Failure::Spawn),
                        });
                    }
                    for picture in slots.pictures.drain(..) {
                        let _ = self.outbox.send(Done::Picture {
                            key: picture.key,
                            decoded: Err(Failure::Spawn),
                        });
                    }
                }
            }
        }
        self.shared.changed.notify_one();
    }
}

impl<K> Drop for Studio<K> {
    /// Le fil lâche son `Viewer`, qui tue l'enfant. S'il est au milieu d'un rendu, personne ne
    /// l'attend : la fin du processus ferme la borne de l'enfant, et l'emporte avec elle.
    fn drop(&mut self) {
        let mut slots = self.shared.slots();
        slots.closing = true;
        slots.page = None;
        slots.piece = None;
        slots.pictures.clear();
        drop(slots);
        self.shared.changed.notify_all();
    }
}

fn run<K>(shared: &Shared<K>, outbox: &Sender<Done<K>>, ctx: &egui::Context) {
    // Relevé ici et pas au démarrage : c'est un appel système dont la première image se passe.
    let viewer = std::env::current_exe().map(Viewer::new);
    if let Err(source) = &viewer {
        tracing::error!(%source, "exécutable introuvable : pas de mise en page");
    }
    let viewer = viewer.ok();
    loop {
        let job = {
            let mut slots = shared.slots();
            loop {
                if slots.closing {
                    return;
                }
                if let Some(job) = slots.next() {
                    break job;
                }
                slots = shared
                    .changed
                    .wait(slots)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        let done = match job {
            Job::Warm => {
                if let Some(viewer) = &viewer {
                    viewer.warm_up();
                }
                continue;
            }
            Job::Page(job) => Done::Page {
                sheet: job.sheet,
                ticket: job.ticket,
                laid: viewer
                    .as_ref()
                    .ok_or(Failure::Spawn)
                    .and_then(|viewer| lay_out(viewer, job)),
            },
            Job::Picture(job) => Done::Picture {
                decoded: viewer
                    .as_ref()
                    .ok_or(Failure::Spawn)
                    .and_then(|viewer| {
                        viewer.decode_image(&ImageRequest {
                            bytes: job.bytes.0.to_vec(),
                            max_side: job.max_side,
                        })
                    })
                    .map(|picture| decoded(&picture)),
                key: job.key,
            },
        };
        if outbox.send(done).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

/// La réduction à appliquer à un message de `natural` points dans un volet de `available`.
///
/// `None` : trop large pour être réduit lisiblement, il défilera.
pub fn shrink(natural: f32, available: f32) -> Option<f32> {
    if natural <= available {
        return Some(1.0);
    }
    let factor = available / natural;
    (factor >= SHRINK_AT_MOST).then_some(factor)
}

#[allow(clippy::cast_precision_loss)]
fn lay_out(viewer: &Viewer, job: PageJob) -> Result<Laid, Failure> {
    let mut request = RenderRequest {
        html: job.html,
        parts: job
            .parts
            .into_iter()
            .map(|part| InlinePart {
                cid: part.cid,
                bytes: part.bytes.0.to_vec(),
            })
            .collect(),
        width: job.width,
        scale: job.pixels_per_point,
    };
    let mut rendered = viewer.render_html(&request)?;
    let mut factor = 1.0;
    let natural = rendered.width as f32 / rendered.scale;
    // Un message plus large que le volet est **recalculé** plus petit, pas étiré : des pixels
    // réduits par la carte graphique donnent un texte flou.
    if let Some(wanted) = shrink(natural, job.width as f32).filter(|it| *it < 1.0) {
        request.scale = job.pixels_per_point * wanted;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        {
            request.width = natural.ceil() as u32;
        }
        if let Ok(smaller) = viewer.render_html(&request) {
            rendered = smaller;
            factor = wanted;
        }
    }
    Ok(laid(rendered, factor, job.side))
}

/// Découpe un rendu en tuiles d'au plus `side` pixels de côté.
fn laid(rendered: Rendered, factor: f32, side: usize) -> Laid {
    let side = u32::try_from(side).unwrap_or(u32::MAX).max(1);
    let mut tiles = Vec::new();
    for band in &rendered.bands {
        for top in (0..band.height).step_by(TILE.min(side) as usize) {
            let height = (band.height - top).min(TILE.min(side));
            for x in (0..rendered.width).step_by(side as usize) {
                let width = (rendered.width - x).min(side);
                tiles.push(Tile {
                    x,
                    y: band.y + top,
                    image: Arc::new(cut(&band.rgba, rendered.width, [x, top], [width, height])),
                });
            }
        }
    }
    Laid {
        width: rendered.width,
        height: rendered.height,
        density: rendered.scale / factor,
        tiles,
        links: rendered.links,
        truncated: rendered.truncated,
    }
}

/// Un rectangle d'une image RGBA de `stride` pixels de large.
fn cut(rgba: &[u8], stride: u32, [x, y]: [u32; 2], [width, height]: [u32; 2]) -> egui::ColorImage {
    let mut pixels = Vec::with_capacity(width as usize * height as usize);
    for row in rgba
        .chunks_exact(stride as usize * 4)
        .skip(y as usize)
        .take(height as usize)
    {
        pixels.extend(
            row.chunks_exact(4)
                .skip(x as usize)
                .take(width as usize)
                .map(|it| egui::Color32::from_rgb(it[0], it[1], it[2])),
        );
    }
    // `mailview` garantit la taille des bandes ; une bande courte donnerait une tuile fausse, et
    // une texture dont la taille ment arrête le programme.
    pixels.resize(width as usize * height as usize, egui::Color32::WHITE);
    egui::ColorImage::new([width as usize, height as usize], pixels)
}

fn decoded(picture: &Picture) -> Decoded {
    let size = [picture.width as usize, picture.height as usize];
    let mut pixels: Vec<egui::Color32> = picture
        .rgba
        .chunks_exact(4)
        .map(|it| egui::Color32::from_rgba_unmultiplied(it[0], it[1], it[2], it[3]))
        .collect();
    pixels.resize(size[0] * size[1], egui::Color32::TRANSPARENT);
    Decoded {
        image: Arc::new(egui::ColorImage::new(size, pixels)),
        original: [picture.original_width, picture.original_height],
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn job(ticket: u64) -> PageJob {
        PageJob {
            sheet: Sheet::Message,
            ticket,
            html: String::new(),
            parts: Vec::new(),
            width: 600,
            pixels_per_point: 1.0,
            side: 2048,
        }
    }

    #[test]
    fn only_the_last_page_waits_and_it_goes_first() {
        let studio = Studio::<u8>::new();
        {
            let mut slots = studio.shared.slots();
            slots.pictures.push_back(PictureJob {
                key: 7,
                bytes: PartBytes(Arc::default()),
                max_side: 1,
            });
            for ticket in 1..=50 {
                slots.page = Some(job(ticket));
            }
            assert!(matches!(slots.next(), Some(Job::Page(it)) if it.ticket == 50));
            assert!(matches!(slots.next(), Some(Job::Picture(it)) if it.key == 7));
            assert!(slots.next().is_none());
            slots.page = Some(job(51));
        }
        studio.forget();
        assert!(studio.shared.slots().next().is_none());
    }

    /// La page du message, demandée avant l'aperçu, est encore là quand on en revient.
    #[test]
    fn a_piece_goes_first_and_never_takes_the_place_of_the_message() {
        let mut studio = Studio::<u8>::new();
        // Aucun fil n'est lancé : la file se lit à la main.
        studio.running = true;
        let ctx = egui::Context::default();
        let piece = |ticket| PageJob {
            sheet: Sheet::Piece,
            ..job(ticket)
        };
        studio.lay_out(&ctx, job(1));
        studio.lay_out(&ctx, piece(1));
        studio.lay_out(&ctx, piece(2));
        let taken = |studio: &Studio<u8>| match studio.shared.slots().next() {
            Some(Job::Page(it)) => Some((it.sheet, it.ticket)),
            _ => None,
        };
        assert_eq!(taken(&studio), Some((Sheet::Piece, 2)));
        // Quitter la pièce : son travail en cours ne retient plus rien, le message attend encore.
        studio.lay_out(&ctx, piece(3));
        studio.forget_piece();
        assert!(studio.shared.slots().unwanted);
        assert_eq!(taken(&studio), Some((Sheet::Message, 1)));
        // Le contrôle : le travail du message, lui, reste voulu.
        studio.forget_piece();
        assert!(!studio.shared.slots().unwanted);
        assert_eq!(taken(&studio), None);
    }

    #[test]
    fn a_wide_message_shrinks_only_while_it_stays_readable() {
        assert_eq!(shrink(500.0, 500.0), Some(1.0));
        assert_eq!(shrink(100.0, 500.0), Some(1.0));
        assert_eq!(shrink(625.0, 500.0), Some(0.8));
        assert_eq!(shrink(1000.0, 500.0), None);
    }

    /// Un travail quitté ne retient pas le suivant ; un travail voulu, si.
    #[test]
    fn a_job_nobody_wants_does_not_hold_up_the_next_message() {
        let old = Instant::now().checked_sub(HOLDS_UP * 2).unwrap();
        for (unwanted, since, replaced) in [
            (true, old, true),
            (false, old, false),
            (true, Instant::now(), false),
        ] {
            let mut studio = Studio::<u8>::new();
            // Un fil occupé, sans en lancer un : il tient `held`.
            studio.running = true;
            let held = Arc::clone(&studio.shared);
            {
                let mut slots = held.slots();
                slots.busy = Some(since);
                slots.unwanted = unwanted;
                slots.pictures.push_back(PictureJob {
                    key: 1,
                    bytes: PartBytes(Arc::default()),
                    max_side: 1,
                });
            }
            let _ = studio.hand_over();
            assert_eq!(!Arc::ptr_eq(&held, &studio.shared), replaced);
            assert_eq!(held.slots().closing, replaced);
            assert_eq!(held.slots().pictures.is_empty(), replaced);
        }
    }

    #[test]
    fn threads_left_alone_stay_few() {
        let mut studio = Studio::<u8>::new();
        let mut held = Vec::new();
        for _ in 0..5 {
            studio.running = true;
            let shared = Arc::clone(&studio.shared);
            {
                let mut slots = shared.slots();
                slots.busy = Instant::now().checked_sub(HOLDS_UP * 2);
                slots.unwanted = true;
                slots.warm = false;
                slots.page = Some(job(1));
            }
            held.push(shared);
            let _ = studio.hand_over();
        }
        assert_eq!(studio.strays.len(), STRAYS);
    }

    /// Chaque pixel porte sa place : une tuile décalée ou une ligne sautée se voit.
    #[test]
    fn tiles_put_back_together_are_the_image() {
        let (width, height) = (5_u32, 7_u32);
        let band = |y: u32, rows: u32| mailview::Band {
            y,
            height: rows,
            rgba: (y..y + rows)
                .flat_map(|row| {
                    (0..width).flat_map(move |x| {
                        [u8::try_from(x).unwrap(), u8::try_from(row).unwrap(), 0, 255]
                    })
                })
                .collect(),
        };
        let made = laid(
            Rendered {
                width,
                height,
                scale: 2.0,
                bands: vec![band(0, 4), band(4, 3)],
                links: Vec::new(),
                images_missing: 0,
                images_remote: 0,
                truncated: false,
            },
            0.5,
            3,
        );
        assert!((made.density - 4.0).abs() < f32::EPSILON);
        let mut seen = vec![false; (width * height) as usize];
        for tile in &made.tiles {
            let [w, h] = tile.image.size;
            assert!(w <= 3 && h <= 3, "{w}x{h}");
            for y in 0..h {
                for x in 0..w {
                    let (gx, gy) = (tile.x as usize + x, tile.y as usize + y);
                    let pixel = tile.image.pixels[y * w + x];
                    assert_eq!((usize::from(pixel.r()), usize::from(pixel.g())), (gx, gy));
                    seen[gy * width as usize + gx] = true;
                }
            }
        }
        assert!(seen.into_iter().all(|it| it));
    }
}
