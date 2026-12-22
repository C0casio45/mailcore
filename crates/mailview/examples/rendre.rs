//! Rend des messages vers des PNG, par l'enfant ou en direct, et mesure.
//!
//! ```text
//! rendre <fichier .eml|.html | répertoire> <répertoire de sortie> [largeur=700] [échelle=1] [mode=enfant]
//! ```
//!
//! `mode` : `enfant` passe par [`mailview::Viewer`], comme l'application ; `garder`, `retirer` et
//! `minimum` rendent dans ce processus avec un traitement donné de la hauteur des cellules.
//!
//! `enfant:300` borne l'enfant à 300 Mio : la plus petite borne qui rend tout est la mémoire de
//! pointe. Le premier lancement est chronométré à part.
//!
//! Les échantillons réels vivent hors du dépôt. La sortie ne cite que des noms de fichiers.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::time::Instant;

use mail_parser::{MessageParser, MimeHeaders};
use mailview::engine::{Cells, Engine};
use mailview::{InlinePart, Limits, RenderRequest, Viewer};

fn main() {
    mailview::dispatch();
    let mut args = std::env::args().skip(1);
    let input = PathBuf::from(args.next().expect("fichier ou répertoire"));
    let output = PathBuf::from(args.next().expect("répertoire de sortie"));
    let width: u32 = args.next().map_or(700, |it| it.parse().expect("largeur"));
    let scale: f32 = args.next().map_or(1.0, |it| it.parse().expect("échelle"));
    let mode = args.next().unwrap_or_else(|| "enfant".to_owned());
    std::fs::create_dir_all(&output).expect("répertoire de sortie");

    let mut files: Vec<PathBuf> = if input.is_dir() {
        std::fs::read_dir(&input)
            .expect("répertoire lisible")
            .map(|it| it.expect("entrée").path())
            .collect()
    } else {
        vec![input]
    };
    files.sort();

    let mut limits = Limits::default();
    if let Some(mib) = mode.strip_prefix("enfant:") {
        limits.memory = mib.parse::<usize>().expect("Mio") * 1024 * 1024;
    }
    let viewer = Viewer::with_limits(std::env::current_exe().expect("exécutable"), limits);
    let engine = match mode.as_str() {
        "garder" => Some(Engine::new(Cells::Keep)),
        "retirer" => Some(Engine::new(Cells::Drop)),
        "minimum" => Some(Engine::new(Cells::Minimum)),
        _ => None,
    };
    if engine.is_none() {
        let started = Instant::now();
        let first = viewer.render_html(&RenderRequest {
            html: "<p>premier".to_owned(),
            parts: Vec::new(),
            width,
            scale,
        });
        println!(
            "démarrage à froid : {:.1?}, {}",
            started.elapsed(),
            first.map_or_else(|failure| failure.code(), |_| "rendu")
        );
    }
    let mut times = Vec::new();
    for file in files {
        let Some((html, parts)) = read(&file) else {
            println!("{} : pas de HTML", name(&file));
            continue;
        };
        let started = Instant::now();
        let (elapsed, size, rgba, links, missing, note) = if let Some(engine) = &engine {
            let parts = parts.into_iter().map(|it| (it.cid, it.bytes)).collect();
            let mut page = engine.lay_out(&html, parts, width, scale).expect("rendu");
            let mut rgba = Vec::new();
            page.paint(mailview::BAND_HEIGHT, |_, band| {
                rgba.extend_from_slice(band);
                Ok::<(), ()>(())
            })
            .expect("peinture");
            (
                started.elapsed(),
                (page.width, page.height),
                rgba,
                page.links.len(),
                page.images_missing,
                format!("refus={}", page.refused),
            )
        } else {
            let request = RenderRequest {
                html,
                parts,
                width,
                scale,
            };
            let answer = viewer.render_html(&request);
            let elapsed = started.elapsed();
            match answer {
                Ok(it) => (
                    elapsed,
                    (it.width, it.height),
                    it.bands.iter().flat_map(|band| band.rgba.clone()).collect(),
                    it.links.len(),
                    it.images_missing,
                    format!("coupé={}", it.truncated),
                ),
                Err(failure) => {
                    println!("{} : {}", name(&file), failure.code());
                    continue;
                }
            }
        };
        times.push(elapsed);
        println!(
            "{} : {}x{} liens={links} absentes={missing} {note} {:.1} ms",
            name(&file),
            size.0,
            size.1,
            elapsed.as_secs_f64() * 1000.0
        );
        image::save_buffer(
            output.join(format!("{}.png", name(&file))),
            &rgba,
            size.0,
            size.1,
            image::ColorType::Rgba8,
        )
        .expect("PNG");
    }
    times.sort();
    if let (Some(median), Some(worst)) = (times.get(times.len() / 2), times.last()) {
        println!(
            "{} rendus, médiane {median:.1?}, pire {worst:.1?}",
            times.len()
        );
    }
}

fn name(file: &Path) -> String {
    file.file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// Le HTML d'un message et ses parties désignées par `Content-ID`.
fn read(file: &Path) -> Option<(String, Vec<InlinePart>)> {
    let raw = std::fs::read(file).expect("fichier lisible");
    if file.extension().is_some_and(|it| it == "html") {
        return Some((String::from_utf8_lossy(&raw).into_owned(), Vec::new()));
    }
    let message = MessageParser::default().parse(&raw)?;
    message.html_bodies().next()?;
    let html = message.body_html(0)?.into_owned();
    let parts = message
        .parts
        .iter()
        .filter_map(|part| {
            Some(InlinePart {
                cid: part.content_id()?.to_owned(),
                bytes: part.contents().to_vec(),
            })
        })
        .collect();
    Some((html, parts))
}
