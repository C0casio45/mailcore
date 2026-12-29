//! Un vrai message, d'un vrai store jusqu'aux pixels, par le code de la coquille.
//!
//! La coquille met une page en forme dans **son propre exécutable relancé** (`mailview::CHILD_FLAG`),
//! ce que le banc de test ordinaire ne sait pas être. Ce binaire-ci a donc son `main` : lancé en
//! enfant, il rend ; sinon il déroule les cas de `src/end_to_end.rs`. Les modules sont ceux de
//! `src/main.rs`, pas une copie.

#![allow(dead_code, unused_imports, unreachable_pub)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stdout)]

#[path = "../src/app.rs"]
mod app;
#[path = "../src/cache.rs"]
mod cache;
#[path = "../src/clock.rs"]
mod clock;
#[path = "../src/drafting.rs"]
mod drafting;
#[path = "../src/failure.rs"]
mod failure;
#[path = "../src/feedback.rs"]
mod feedback;
#[path = "../src/fetching.rs"]
mod fetching;
#[path = "../src/filing.rs"]
mod filing;
#[path = "../src/filters.rs"]
mod filters;
#[path = "../src/journal.rs"]
mod journal;
#[path = "../src/leaving.rs"]
mod leaving;
#[path = "../src/links.rs"]
mod links;
#[path = "../src/look.rs"]
mod look;
#[path = "../src/names.rs"]
mod names;
#[path = "../src/page.rs"]
mod page;
#[path = "../src/parts.rs"]
mod parts;
#[path = "../src/pieces.rs"]
mod pieces;
#[path = "../src/plain.rs"]
mod plain;
#[path = "../src/problem.rs"]
mod problem;
#[path = "../src/recent.rs"]
mod recent;
#[path = "../src/refused.rs"]
mod refused;
#[path = "../src/settings.rs"]
mod settings;
#[path = "../src/settle.rs"]
mod settle;
#[path = "../src/side.rs"]
mod side;
#[path = "../src/signature.rs"]
mod signature;
#[path = "../src/spans.rs"]
mod spans;
#[path = "../src/spoken.rs"]
mod spoken;
#[path = "../src/studio.rs"]
mod studio;
#[path = "../src/theme.rs"]
mod theme;
#[path = "../src/typed.rs"]
mod typed;
#[path = "../src/window.rs"]
mod window;
#[path = "../src/worker.rs"]
mod worker;

/// Comme dans `src/main.rs`.
const MARK: &str = "MESURE-UI";

/// Comme dans `src/main.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bench {
    Startup,
    Scroll,
    Offline,
    Open,
    Signature,
    None,
}

fn main() {
    mailview::dispatch();
    let mut args = std::env::args_os().skip(1);
    if args
        .next()
        .is_some_and(|it| it == app::end_to_end::WRITER_FLAG)
    {
        app::end_to_end::write_until_killed(args.next().unwrap().as_ref());
        return;
    }
    let wanted: Vec<String> = std::env::args()
        .skip(1)
        .filter(|it| !it.starts_with('-'))
        .collect();
    let mut failed = 0;
    let mut ran = 0;
    for (name, case) in app::end_to_end::CASES {
        if !wanted.is_empty() && !wanted.iter().any(|it| name.contains(it.as_str())) {
            continue;
        }
        ran += 1;
        let passed = std::panic::catch_unwind(case).is_ok();
        println!("test {name} ... {}", if passed { "ok" } else { "FAILED" });
        failed += usize::from(!passed);
    }
    println!("{} cas passés sur {ran}", ran - failed);
    if failed > 0 {
        std::process::exit(1);
    }
}
