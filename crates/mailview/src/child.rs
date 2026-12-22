//! L'enfant : lit des demandes sur son entrée standard, rend des images sur sa sortie.
//!
//! Il n'essaie de survivre à rien. Une panique, une pile débordée, une allocation refusée le
//! tuent, et c'est le parent qui en tire la conclusion : un enfant abîmé ne sert pas le message
//! suivant.

use std::io::{self, BufReader, BufWriter, Read, Write};

use crate::wire::{self, Answer, Ask};
use crate::{BAND_HEIGHT, Failure, engine::Engine, picture};

/// La pile du fil de rendu : le moteur descend l'arbre par récursion. Réservée, pas consommée.
pub(crate) const STACK: usize = 256 * 1024 * 1024;

pub(crate) fn run() -> i32 {
    // Le message d'une panique peut citer le contenu d'un mail.
    std::panic::set_hook(Box::new(|_| {}));
    if mailbound::die_with_parent().is_err() {
        return 1;
    }
    let served = std::thread::Builder::new()
        .name("mailview".to_owned())
        .stack_size(STACK)
        .spawn(|| serve(io::stdin().lock(), io::stdout().lock()))
        .map(std::thread::JoinHandle::join);
    match served {
        Ok(Ok(Ok(()))) => 0,
        _ => 1,
    }
}

/// Sert jusqu'à la fin de l'entrée : le parent la ferme pour congédier l'enfant.
fn serve(input: impl Read, output: impl Write) -> io::Result<()> {
    let mut input = BufReader::new(input);
    let mut output = BufWriter::new(output);
    // Avant la première demande : lancé d'avance, l'enfant a déjà ses polices quand elle arrive.
    let engine = Engine::default();
    // Tous les fils existent : le moteur n'en crée pas (`StyleThreading::Sequential`).
    mailbound::forbid_new_processes()?;
    while let Some(ask) = wire::read_header::<Ask>(&mut input)? {
        match ask {
            Ask::Render {
                seq,
                html,
                parts,
                width,
                scale,
            } => {
                let html = wire::read_bytes(&mut input, html, wire::HTML_CAP)?;
                let mut given = Vec::with_capacity(parts.len().min(wire::PARTS_CAP));
                for (cid, len) in parts {
                    given.push((cid, wire::read_bytes(&mut input, len, wire::BYTES_CAP)?));
                }
                let html = String::from_utf8_lossy(&html);
                match engine.lay_out(&html, given, width, scale) {
                    Ok(mut page) => {
                        let answer = Answer::Rendered {
                            seq,
                            width: page.width,
                            height: page.height,
                            links: std::mem::take(&mut page.links),
                            images_missing: page.images_missing,
                            images_remote: page.images_remote,
                            truncated: page.truncated,
                        };
                        wire::write_header(&mut output, &answer)?;
                        page.paint(BAND_HEIGHT, |_, rgba| output.write_all(rgba))?;
                    }
                    Err(failure) => refuse(&mut output, seq, failure)?,
                }
            }
            Ask::Decode {
                seq,
                bytes,
                max_side,
            } => {
                let bytes = wire::read_bytes(&mut input, bytes, wire::BYTES_CAP)?;
                match picture::show(&bytes, max_side) {
                    Ok(shown) => {
                        let answer = Answer::Picture {
                            seq,
                            width: shown.size.0,
                            height: shown.size.1,
                            original_width: shown.original.0,
                            original_height: shown.original.1,
                            format: shown.format,
                        };
                        wire::write_header(&mut output, &answer)?;
                        output.write_all(&shown.rgba)?;
                    }
                    Err(failure) => refuse(&mut output, seq, failure)?,
                }
            }
        }
        output.flush()?;
    }
    Ok(())
}

fn refuse(output: &mut impl Write, seq: u64, failure: Failure) -> io::Result<()> {
    wire::write_header(output, &Answer::Refused { seq, failure })
}
