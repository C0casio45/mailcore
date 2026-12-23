//! La lecture d'un message de bout en bout : store, service, fils de la coquille, enfant de rendu,
//! et les textures remises à la carte graphique.
//!
//! Joué par `tests/rendu.rs`, seul binaire de test qui sache être l'enfant. Dans le banc ordinaire
//! ces fonctions ne servent pas.

use std::time::{Duration, Instant};

use super::{Bench, Setup, Shell};
use crate::worker::{Backend, Worker};

/// Les cas, sous le nom qu'on tape pour n'en jouer qu'un.
pub const CASES: &[(&str, fn())] = &[
    ("image_cid", an_embedded_image_reaches_the_screen),
    (
        "image_cid_absente",
        a_body_without_its_image_shows_no_such_pixel,
    ),
    (
        "piece_html",
        an_attached_page_reaches_the_screen_without_the_images_of_the_message,
    ),
    (
        "piece_html_refusee",
        a_page_the_child_refuses_shows_its_source,
    ),
    (
        "ecriture_tuee",
        a_killed_save_leaves_no_file_that_looks_whole,
    ),
];

/// Ce qui fait de ce binaire un enregistreur, jusqu'à ce qu'on le tue.
pub const WRITER_FLAG: &str = "--ecrire-jusqu-a-la-mort";

/// Assez gros pour qu'on ait le temps de le voir à moitié écrit.
const HEAVY: usize = 48 * 1024 * 1024;

/// Enregistre la même pièce plusieurs fois dans `dir`.
pub fn write_until_killed(dir: &std::path::Path) {
    let bytes = vec![0xA5; HEAVY];
    for _ in 0..20 {
        let drafts = crate::pieces::Drafts::default();
        crate::pieces::save(&drafts, dir, Some("piece.bin"), &bytes).unwrap();
    }
}

/// Un vrai processus, tué au milieu d'une vraie écriture. Plusieurs fois : le moment compte.
fn a_killed_save_leaves_no_file_that_looks_whole() {
    let mut cut = 0;
    let mut whole = 0;
    for round in 0..8 {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(WRITER_FLAG)
            .arg(dir.path())
            .spawn()
            .unwrap();
        // Une fois sur deux, une première pièce finit : le contrôle qu'elle arrive entière.
        let finished = round % 2;
        let started = Instant::now();
        while !halfway(dir.path(), finished) {
            assert!(started.elapsed() < PATIENCE, "rien ne s'écrit");
            std::thread::yield_now();
        }
        writer.kill().unwrap();
        writer.wait().unwrap();
        for (name, size) in files(dir.path()) {
            if name.ends_with(".partiel") {
                cut += usize::from(size < HEAVY as u64);
            } else {
                assert_eq!(
                    size, HEAVY as u64,
                    "« {name} » a son nom et pas son contenu"
                );
                let read = std::fs::read(dir.path().join(&name)).unwrap();
                assert!(read.iter().all(|it| *it == 0xA5), "« {name} » est troué");
                whole += 1;
            }
        }
    }
    println!("  {cut} écritures coupées, {whole} pièces entières");
    assert!(
        cut > 0,
        "aucune écriture n'a été coupée : rien n'est prouvé"
    );
    assert!(whole > 0, "aucune pièce n'a jamais pris son nom");
}

fn files(dir: &std::path::Path) -> Vec<(String, u64)> {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|it| {
            let path = it.unwrap().path();
            // Effacé entre-temps : ce n'est plus un fichier.
            let size = std::fs::metadata(&path).ok()?.len();
            Some((path.file_name()?.to_string_lossy().into_owned(), size))
        })
        .collect()
}

/// Vrai si `finished` pièces ont fini, et qu'une autre a commencé sans finir.
fn halfway(dir: &std::path::Path, finished: usize) -> bool {
    let files = files(dir);
    let part = |size: u64| size > 0 && size < HEAVY as u64;
    let whole = files.iter().filter(|it| it.1 == HEAVY as u64).count();
    files.iter().any(|it| part(it.1)) && whole >= finished
}

/// La couleur de l'image jointe : aucune du thème, ni du message.
const INK: [u8; 3] = [214, 31, 158];
/// Ses côtés, tels que le HTML les demande.
const SIDE: [u32; 2] = [60, 40];
const AREA: usize = (SIDE[0] * SIDE[1]) as usize;
/// La couleur d'une cellule de la page jointe : pas la même.
const PAINT: [u8; 3] = [23, 171, 87];

/// Ne borne qu'un blocage : l'enfant a déjà ses propres délais.
const PATIENCE: Duration = Duration::from_secs(120);

fn an_embedded_image_reaches_the_screen() {
    let mut window = Window::open(&message(true, None));
    let drawn = window.settle();
    assert!(window.shell.page.is_shown(), "pas de mise en page");
    assert_eq!(count(&drawn, INK), AREA, "pixels de l'image");
}

/// Le contrôle : le même corps, sans la pièce. Sans lui, la couleur pourrait venir d'ailleurs.
fn a_body_without_its_image_shows_no_such_pixel() {
    let mut window = Window::open(&message(false, None));
    let drawn = window.settle();
    assert!(window.shell.page.is_shown(), "pas de mise en page");
    assert_eq!(count(&drawn, INK), 0);
}

/// Une page jointe se dessine ; l'image du message, qu'elle demande par le même `cid:`, non.
fn an_attached_page_reaches_the_screen_without_the_images_of_the_message() {
    let [width, height] = SIDE;
    let [r, g, b] = PAINT;
    let page = format!(
        "<html><body><script>document.body.innerHTML = ''</script>\
         <table cellspacing=\"0\" cellpadding=\"0\"><tr><td bgcolor=\"#{r:02x}{g:02x}{b:02x}\" \
         width=\"{width}\" height=\"{height}\"></td></tr></table>\
         <p>Une maquette</p><img src=\"cid:photo@exemple\" width=\"{width}\" height=\"{height}\">\
         <img src=\"https://loin.exemple.invalid/p.png\" width=\"9\" height=\"9\"></body></html>"
    );
    let mut window = Window::open(&message(true, Some(&page)));
    // Le contrôle : le message, lui, montre son image, et pas la couleur de la pièce.
    let drawn = window.settle();
    assert_eq!((count(&drawn, INK), count(&drawn, PAINT)), (AREA, 0));

    window.shell.parts.open(1);
    let drawn = window.settle();
    assert_eq!(count(&drawn, PAINT), AREA, "la cellule de la page");
    assert_eq!(count(&drawn, INK), 0, "une image du message dans la pièce");
    window.expect(&[
        "écran de connexion",
        "Une image distante n'est pas chargée.",
    ]);

    // Le message retrouvé — ses textures sont restées, rien n'est renvoyé —, puis la source.
    window.shell.parts.close();
    let drawn = window.settle();
    assert!(window.shell.page.is_shown());
    assert_eq!(count(&drawn, PAINT), 0);
    window.shell.parts.open(1);
    window.settle();
    window.shell.parts.switch_page();
    window.settle();
    window.expect(&["écran de connexion", "document.body.innerHTML"]);
}

/// Un refus de l'enfant lui-même : la source reste, avec sa raison.
fn a_page_the_child_refuses_shows_its_source() {
    let page = format!("<html><body>{}</body></html>", "<p>a</p>b".repeat(90_000));
    let mut window = Window::open(&message(true, Some(&page)));
    window.settle();
    window.shell.parts.open(1);
    window.settle();
    window.expect(&[
        "source affichée. Cette mise en page est trop complexe.",
        "<p>a</p>",
    ]);
}

/// Une coquille entière, sur un store d'un seul message.
struct Window {
    shell: Shell,
    ctx: egui::Context,
    /// Les textes de la dernière image.
    texts: Vec<String>,
    _dir: tempfile::TempDir,
}

type Pixels = std::collections::HashMap<[u8; 3], usize>;

fn count(drawn: &Pixels, colour: [u8; 3]) -> usize {
    drawn.get(&colour).copied().unwrap_or_default()
}

impl Window {
    fn open(raw: &[u8]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().join("s");
        let id = store(&root, raw);
        let service =
            maild::Service::open(&root, Vec::new(), maild::vectors::Launch::disabled()).unwrap();
        let mut shell = Shell::new(Setup {
            worker: Worker::start(Backend::Embedded(service.into()), std::sync::Arc::default()),
            started: Instant::now(),
            bench: Bench::None,
            cache_host: None,
            seed: None,
            local: None,
            journal: None,
            capture: None,
        });
        shell.open_message(id, false);
        Self {
            shell,
            ctx: egui::Context::default(),
            texts: Vec::new(),
            _dir: dir,
        }
    }

    /// Dessine jusqu'au calme. Rend, par couleur, les pixels remis à la carte graphique depuis
    /// l'appel précédent.
    fn settle(&mut self) -> Pixels {
        let started = Instant::now();
        let mut drawn = Pixels::new();
        let mut settled = 0;
        // Deux images après le calme : la première dessine la page, donc demande ses textures.
        while settled < 3 {
            assert!(started.elapsed() < PATIENCE, "la lecture n'aboutit pas");
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 800.0),
                )),
                ..egui::RawInput::default()
            };
            let shell = &mut self.shell;
            let output = self.ctx.run_ui(input, |ui| {
                shell.absorb();
                shell.absorb_reading(ui.ctx());
                shell.panes(ui);
            });
            for delta in output.textures_delta.set.values().flatten() {
                let egui::ImageData::Color(image) = &delta.image;
                for pixel in &image.pixels {
                    let [r, g, b, _] = pixel.to_array();
                    *drawn.entry([r, g, b]).or_default() += 1;
                }
            }
            self.texts.clear();
            output
                .shapes
                .iter()
                .for_each(|it| gather(&it.shape, &mut self.texts));
            output.drop_without_applying_deltas();
            if shell.open_error.is_none() && shell.message.is_some() && shell.reading_settled() {
                settled += 1;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        drawn
    }

    fn expect(&self, wanted: &[&str]) {
        for text in wanted {
            let there = self.texts.iter().any(|it| it.contains(text));
            assert!(there, "« {text} » n'est pas à l'écran");
        }
    }
}

fn gather(shape: &egui::Shape, out: &mut Vec<String>) {
    match shape {
        egui::Shape::Text(it) => out.push(it.galley.text().to_owned()),
        egui::Shape::Vec(all) => all.iter().for_each(|it| gather(it, out)),
        _ => {}
    }
}

fn store(root: &camino::Utf8Path, raw: &[u8]) -> i64 {
    let store = mailcore::Store::open(root).unwrap();
    let blob = store.blobs().put(raw).unwrap().hash;
    let writer = store.writer().unwrap();
    let (id, _) = writer
        .insert_message(&mailcore::NewMessage {
            blob,
            rfc822_id: Some("<image@exemple.invalid>"),
            date: 1_757_000_000,
            from_addr: "a@exemple.invalid",
            from_name: None,
            subject: "Une image",
            size: raw.len() as u64,
            has_attachments: true,
        })
        .unwrap();
    writer.commit().unwrap();
    id.0
}

/// Un corps HTML qui montre une pièce par `cid:`, cette pièce, et une page jointe.
fn message(with_image: bool, page: Option<&str>) -> Vec<u8> {
    use base64::Engine as _;
    let [width, height] = SIDE;
    let mut raw = format!(
        "From: a@exemple.invalid\r\nSubject: Une image\r\nMIME-Version: 1.0\r\n\
         Content-Type: multipart/related; boundary=\"f\"\r\n\r\n\
         --f\r\nContent-Type: text/html; charset=utf-8\r\n\r\n\
         <table><tr><td>Avant</td></tr></table>\
         <img src=\"cid:photo@exemple\" width=\"{width}\" height=\"{height}\">\r\n"
    );
    if with_image {
        let png = base64::engine::general_purpose::STANDARD.encode(flat_png());
        raw.push_str(
            "--f\r\nContent-Type: image/png; name=\"photo.png\"\r\n\
             Content-ID: <photo@exemple>\r\nContent-Disposition: inline\r\n\
             Content-Transfer-Encoding: base64\r\n\r\n",
        );
        raw.push_str(&png);
        raw.push_str("\r\n");
    }
    if let Some(page) = page {
        raw.push_str(
            "--f\r\nContent-Type: text/html; charset=utf-8; name=\"maquette.html\"\r\n\
             Content-Disposition: attachment; filename=\"maquette.html\"\r\n\
             Content-Transfer-Encoding: base64\r\n\r\n",
        );
        raw.push_str(&base64::engine::general_purpose::STANDARD.encode(page));
        raw.push_str("\r\n");
    }
    raw.push_str("--f--\r\n");
    raw.into_bytes()
}

/// Un rectangle uni de [`INK`].
fn flat_png() -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, SIDE[0], SIDE[1]);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().unwrap();
    writer
        .write_image_data(&INK.repeat((SIDE[0] * SIDE[1]) as usize))
        .unwrap();
    writer.finish().unwrap();
    out
}
