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
];

/// La couleur de l'image jointe : aucune du thème, ni du message.
const INK: [u8; 3] = [214, 31, 158];
/// Ses côtés, tels que le HTML les demande.
const SIDE: [u32; 2] = [60, 40];

/// Ne borne qu'un blocage : l'enfant a déjà ses propres délais.
const PATIENCE: Duration = Duration::from_secs(120);

fn an_embedded_image_reaches_the_screen() {
    let (shown, inked) = read_message(true);
    assert!(shown, "pas de mise en page");
    assert_eq!(inked, (SIDE[0] * SIDE[1]) as usize, "pixels de l'image");
}

/// Le contrôle : le même corps, sans la pièce. Sans lui, la couleur pourrait venir d'ailleurs.
fn a_body_without_its_image_shows_no_such_pixel() {
    let (shown, inked) = read_message(false);
    assert!(shown, "pas de mise en page");
    assert_eq!(inked, 0);
}

/// Ouvre le message dans une coquille entière. Rend si sa mise en page est affichée, et combien de
/// pixels de [`INK`] ont été remis à la carte graphique.
fn read_message(with_image: bool) -> (bool, usize) {
    let dir = tempfile::tempdir().unwrap();
    let root = camino::Utf8Path::from_path(dir.path()).unwrap().join("s");
    let id = store(&root, &message(with_image));
    let service =
        maild::Service::open(&root, Vec::new(), maild::vectors::Launch::disabled()).unwrap();
    let mut shell = Shell::new(Setup {
        worker: Worker::start(Backend::Embedded(service)),
        started: Instant::now(),
        bench: Bench::None,
        cache_host: None,
        seed: None,
        local: None,
        journal: None,
        capture: None,
    });
    shell.open_message(id, false);

    let ctx = egui::Context::default();
    let started = Instant::now();
    let mut inked = 0;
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
        let output = ctx.run_ui(input, |ui| {
            shell.absorb();
            shell.absorb_reading(ui.ctx());
            shell.panes(ui);
        });
        for delta in output.textures_delta.set.iter().flat_map(|(_, it)| it) {
            let egui::ImageData::Color(image) = &delta.image;
            inked += image
                .pixels
                .iter()
                .filter(|it| it.to_array()[..3] == INK)
                .count();
        }
        output.drop_without_applying_deltas();
        if shell.open_error.is_none() && shell.message.is_some() && shell.reading_settled() {
            settled += 1;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    (shell.page.is_shown(), inked)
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

/// Un corps HTML qui montre une pièce par `cid:`, et cette pièce.
fn message(with_image: bool) -> Vec<u8> {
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
