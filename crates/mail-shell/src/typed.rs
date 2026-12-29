//! La lettre qu'une touche écrit, avant ce que sa place commande.
//!
//! Quand un caractère n'est pas une touche connue, le système de fenêtres donne la touche **de cette
//! place** : AltGr+E, qui écrit « € », arrive comme E sans modificateur, et « ^ » puis « e » aussi.
//! Hors d'un champ, E range le message. Le texte, lui, dit ce qui a été écrit ; il suit sa touche.

use eframe::egui;

/// Retire les lettres frappées qui en ont écrit une autre, ou rien.
pub fn keep_what_was_typed(input: &mut egui::InputState) {
    let events = std::mem::take(&mut input.events);
    let mut next = events.iter().skip(1);
    let kept: Vec<bool> = events.iter().map(|it| is_true(it, next.next())).collect();
    let mut kept = kept.into_iter();
    input.events = events;
    input.events.retain(|_| kept.next().unwrap_or(true));
}

fn is_true(event: &egui::Event, next: Option<&egui::Event>) -> bool {
    let egui::Event::Key {
        key,
        // Sans elle, l'évènement ne vient pas d'un clavier.
        physical_key: Some(_),
        pressed: true,
        modifiers,
        ..
    } = event
    else {
        return true;
    };
    let mut name = key.name().chars();
    let (Some(letter), None) = (name.next(), name.next()) else {
        return true;
    };
    if !letter.is_ascii_alphabetic() || modifiers.ctrl || modifiers.alt || modifiers.command {
        return true;
    }
    match next {
        Some(egui::Event::Text(text)) => text.chars().next().is_some_and(|it| says(it, letter)),
        // Une touche morte n'écrit rien.
        _ => false,
    }
}

/// Ce caractère est la lettre de la touche, ou vient d'un alphabet qui n'a pas de lettres latines : là,
/// seule la place de la touche peut servir.
fn says(typed: char, letter: char) -> bool {
    let latin = typed <= '\u{24f}' || ('\u{1e00}'..='\u{1eff}').contains(&typed);
    if latin {
        typed.eq_ignore_ascii_case(&letter)
    } else {
        typed.is_alphabetic()
    }
}
