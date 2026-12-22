//! Ce que l'utilisateur règle de l'apparence : la taille du texte et les couleurs.
//!
//! Un seul fichier par machine, à côté du cache, avec deux mots dedans. Absent ou illisible, il
//! vaut « comme au premier lancement ».

use camino::Utf8PathBuf;
use serde::{Deserialize, Serialize};

/// La taille du texte. Tout l'écran suit, pas seulement les lettres : une colonne qui ne
/// grandirait pas couperait les noms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Text {
    #[default]
    Normal,
    Large,
    Larger,
}

impl Text {
    pub const ALL: [Self; 3] = [Self::Normal, Self::Large, Self::Larger];

    pub const fn zoom(self) -> f32 {
        match self {
            Self::Normal => 1.0,
            // La liste et le message tiennent encore côte à côte dans une fenêtre de 1 280.
            Self::Large => 1.2,
            Self::Larger => 1.6,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Normal => "Normale",
            Self::Large => "Grande",
            Self::Larger => "Très grande",
        }
    }

    /// La taille d'à côté, ou la même au bout.
    pub fn step(self, by: isize) -> Self {
        let at = Self::ALL.iter().position(|it| *it == self).unwrap_or(0);
        let last = Self::ALL.len() - 1;
        Self::ALL[at.saturating_add_signed(by).min(last)]
    }
}

/// Clair, sombre, ou comme le système.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Colours {
    #[default]
    System,
    Light,
    Dark,
}

impl Colours {
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    pub const fn label(self) -> &'static str {
        match self {
            Self::System => "Comme l'ordinateur",
            Self::Light => "Clair",
            Self::Dark => "Sombre",
        }
    }

    const fn theme(self) -> egui::ThemePreference {
        match self {
            Self::System => egui::ThemePreference::System,
            Self::Light => egui::ThemePreference::Light,
            Self::Dark => egui::ThemePreference::Dark,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
struct Kept {
    text: Text,
    colours: Colours,
}

/// L'apparence choisie, et le fichier qui la retient.
#[derive(Debug, Default)]
pub struct Look {
    kept: Kept,
    file: Option<Utf8PathBuf>,
}

impl Look {
    /// Sans fichier — un banc, une capture, un test —, rien n'est lu ni écrit.
    pub fn load(file: Option<Utf8PathBuf>) -> Self {
        let kept = file
            .as_ref()
            .and_then(|it| std::fs::read(it).ok())
            .and_then(|it| serde_json::from_slice(&it).ok())
            .unwrap_or_default();
        Self { kept, file }
    }

    pub const fn text(&self) -> Text {
        self.kept.text
    }

    pub const fn colours(&self) -> Colours {
        self.kept.colours
    }

    /// Pose l'apparence choisie. Avant la première image, puis à chaque changement.
    pub fn apply(&self, ctx: &egui::Context) {
        // Nos trois tailles, et pas les pas de 10 % d'egui : voir `Shell::keyboard`.
        ctx.options_mut(|options| options.zoom_with_keyboard = false);
        ctx.set_zoom_factor(self.kept.text.zoom());
        ctx.set_theme(self.kept.colours.theme());
    }

    pub fn choose_text(&mut self, text: Text, ctx: &egui::Context) {
        self.kept.text = text;
        self.apply(ctx);
        self.save();
    }

    pub fn choose_colours(&mut self, colours: Colours, ctx: &egui::Context) {
        self.kept.colours = colours;
        self.apply(ctx);
        self.save();
    }

    fn save(&self) {
        let Some(file) = &self.file else {
            return;
        };
        let written = serde_json::to_vec(&self.kept)
            .map_err(std::io::Error::other)
            .and_then(|it| {
                if let Some(parent) = file.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(file, it)
            });
        if let Err(source) = written {
            tracing::warn!(%source, "apparence non retenue");
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_choice_survives_the_window_and_a_broken_file_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = Utf8PathBuf::from_path_buf(dir.path().join("a/aspect.json")).unwrap();
        let ctx = egui::Context::default();
        let mut look = Look::load(Some(file.clone()));
        assert_eq!((look.text(), look.colours()), Default::default());
        look.choose_text(Text::Large, &ctx);
        look.choose_colours(Colours::Dark, &ctx);
        let again = Look::load(Some(file.clone()));
        assert_eq!(
            (again.text(), again.colours()),
            (Text::Large, Colours::Dark)
        );
        for broken in ["abîmé", "{\"text\":\"géant\"}"] {
            std::fs::write(&file, broken).unwrap();
            assert_eq!(Look::load(Some(file.clone())).text(), Text::Normal);
        }
        // Une taille seule, écrite par une version d'avant les couleurs.
        std::fs::write(&file, "{\"text\":\"larger\"}").unwrap();
        assert_eq!(Look::load(Some(file)).text(), Text::Larger);
    }

    #[test]
    fn the_steps_stop_at_both_ends() {
        assert_eq!(Text::Normal.step(-1), Text::Normal);
        assert_eq!(Text::Normal.step(1), Text::Large);
        assert_eq!(Text::Larger.step(1), Text::Larger);
        assert_eq!(Text::Larger.step(-1), Text::Large);
    }
}
