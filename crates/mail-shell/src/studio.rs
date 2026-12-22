//! Le fil de rendu : il tient l'enfant de `mailview`, et l'interface ne l'attend jamais.
//!
//! `Viewer` bloque jusqu'à vingt secondes ; il ne s'appelle donc que d'ici. Une seule mise en page
//! attend à la fois — la dernière demandée remplace la précédente —, et elle passe devant les
//! images des pièces.
//!
//! **egui ne décode rien.** Ce qui sort d'ici est déjà des pixels, découpés en tuiles à la taille
//! que la carte graphique accepte : la conversion de quarante millions de pixels n'a pas sa place
//! dans une image de l'interface.

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use mailview::{Failure, ImageRequest, InlinePart, Link, Picture, RenderRequest, Rendered, Viewer};

use crate::fetching::PartBytes;

/// La hauteur d'une tuile, en pixels : assez peu pour qu'en envoyer une à la carte graphique ne se
/// voie pas pendant un défilement.
const TILE: u32 = 512;

/// Jusqu'où un message plus large que le volet est réduit. En dessous il ne se lirait plus : il
/// garde sa taille et défile de côté.
pub const SHRINK_AT_MOST: f32 = 0.7;

/// Une image embarquée remise au rendu.
#[derive(Clone)]
pub struct Embedded {
    pub cid: String,
    pub bytes: PartBytes,
}

/// Une mise en page demandée.
pub struct PageJob {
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
    pictures: VecDeque<PictureJob<K>>,
    warm: bool,
    closing: bool,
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
        if let Some(page) = self.page.take() {
            self.warm = false;
            return Some(Job::Page(page));
        }
        if let Some(picture) = self.pictures.pop_front() {
            self.warm = false;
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
}

impl<K: Send + 'static> Studio<K> {
    pub fn new() -> Self {
        let (outbox, inbox) = channel();
        Self {
            shared: Arc::new(Shared {
                slots: Mutex::new(Slots {
                    page: None,
                    pictures: VecDeque::new(),
                    warm: false,
                    closing: false,
                }),
                changed: Condvar::new(),
            }),
            outbox,
            inbox,
            running: false,
        }
    }

    /// Lance l'enfant d'avance, sans rien lui demander.
    pub fn warm_up(&mut self, ctx: &egui::Context) {
        self.shared.slots().warm = true;
        self.wake(ctx);
    }

    /// Demande une mise en page. Celle qui attendait est oubliée.
    pub fn lay_out(&mut self, ctx: &egui::Context, job: PageJob) {
        self.shared.slots().page = Some(job);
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
        slots.pictures.clear();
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
                    if let Some(page) = slots.page.take() {
                        let _ = self.outbox.send(Done::Page {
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

    #[test]
    fn a_wide_message_shrinks_only_while_it_stays_readable() {
        assert_eq!(shrink(500.0, 500.0), Some(1.0));
        assert_eq!(shrink(100.0, 500.0), Some(1.0));
        assert_eq!(shrink(625.0, 500.0), Some(0.8));
        assert_eq!(shrink(1000.0, 500.0), None);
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
