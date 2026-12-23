//! `cargo xtask captures` : la boîte d'essai, puis une capture de chaque écran de la coquille.
//!
//! La boîte vit sous `--work`, sans aucun compte, et elle est refaite à chaque fois. Les
//! fenêtres sont lancées une à la fois : deux coquilles sur un même store seraient deux
//! écrivains.

use std::fs::OpenOptions;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use camino::{Utf8Path, Utf8PathBuf};

use crate::demobox;

/// Au-delà, la coquille est arrêtée. La sienne (20 s) se déclenche avant.
const PATIENCE: Duration = Duration::from_secs(30);

/// Posé dans la boîte d'essai : ce qui autorise à l'effacer.
pub(crate) const MARKER: &str = ".boite-d-essai";

struct Shot {
    name: String,
    screen: String,
    theme: &'static str,
    size: &'static str,
    /// Pixels par point.
    scale: &'static str,
    /// La taille du texte : `normal`, `large` ou `larger`.
    text: &'static str,
    /// Ce qui ne s'obtient pas d'une boîte sans compte. Voir `Staged`, dans la coquille.
    state: &'static str,
    /// Les comptes importés passent pour réglés.
    sender: bool,
}

fn shot(name: impl Into<String>, screen: impl Into<String>) -> Shot {
    Shot {
        name: name.into(),
        screen: screen.into(),
        theme: "light",
        size: "1280x800",
        scale: "1",
        text: "normal",
        state: "",
        sender: false,
    }
}

impl Shot {
    fn dark(mut self) -> Self {
        self.theme = "dark";
        self
    }

    /// Après l'ouverture : `text`, `preview:P`, `danger:P` ou `link`.
    fn then(mut self, act: &str) -> Self {
        self.screen = format!("{}/{act}", self.screen);
        self
    }

    fn scaled(mut self, scale: &'static str) -> Self {
        self.scale = scale;
        self
    }

    fn text(mut self, text: &'static str) -> Self {
        self.text = text;
        self
    }

    fn staged(mut self, state: &'static str) -> Self {
        self.state = state;
        self
    }

    fn sized(mut self, size: &'static str) -> Self {
        self.size = size;
        self
    }
}

/// La série de la boîte synthétique.
fn series() -> Result<Vec<Shot>> {
    let message = |name: &str, id: &str| -> Result<Shot> {
        Ok(shot(name, format!("message:{}", demobox::rank(id)?)))
    };
    let mut shots = vec![shot("01-liste", "list")];
    for (rank, id) in [
        "texte",
        "html-simple",
        "newsletter",
        "recu",
        "cid",
        "distante",
        "photos",
        "gif-webp",
        "textes",
        "pdf",
        "html-svg",
        "exe",
        "noms",
        "corrompue",
        "long-sujet",
        "emoji",
        "fil-3",
        "long",
    ]
    .into_iter()
    .enumerate()
    {
        shots.push(message(&format!("{:02}-{id}", rank + 2), id)?);
    }
    shots.extend([
        shot("20-recherche", "search:photos"),
        shot("21-redaction", "compose"),
        shot("22-reglages", "settings"),
        shot("23-filtres", "filters"),
        shot("24-activite", "activity"),
        shot("30-sombre-liste", "list").dark(),
        message("31-sombre-newsletter", "newsletter")?.dark(),
        message("32-sombre-recu", "recu")?.dark(),
        shot("33-sombre-redaction", "compose").dark(),
        message("40-petite-newsletter", "newsletter")?.sized("800x500"),
        message("41-petite-noms", "noms")?.sized("800x500"),
        message("50-large", "large")?,
        message("51-newsletter-texte", "newsletter")?.then("text"),
        message("52-newsletter-hidpi", "newsletter")?.scaled("1.5"),
        message("53-newsletter-grande", "newsletter")?.sized("1800x900"),
        message("60-apercu-photo", "photos")?.then("preview:1"),
        message("61-apercu-texte", "textes")?.then("preview:1"),
        message("62-apercu-source", "html-svg")?.then("preview:1"),
        message("66-apercu-page", "html-svg")?.then("preview:0"),
        message("67-apercu-page-refusee", "html-svg")?.then("preview:2"),
        message("63-apercu-abime", "corrompue")?.then("preview:0"),
        message("64-danger", "exe")?.then("danger:0"),
        message("65-lien", "liens")?.then("link"),
        message("70-sombre-apercu-photo", "photos")?
            .then("preview:0")
            .dark(),
        message("71-sombre-apercu-texte", "textes")?
            .then("preview:2")
            .dark(),
        message("72-sombre-danger", "noms")?.then("danger:1").dark(),
        message("73-sombre-lien", "liens")?.then("link").dark(),
        message("74-sombre-photos", "photos")?.dark(),
        message("75-sombre-apercu-page", "html-svg")?
            .then("preview:0")
            .dark(),
        message("83-petite-apercu-page", "html-svg")?
            .then("preview:0")
            .sized("800x500"),
        message("80-petite-photos", "photos")?.sized("800x500"),
        message("81-petite-apercu", "photos")?
            .then("preview:1")
            .sized("800x500"),
        message("82-petite-lien", "liens")?
            .then("link")
            .sized("800x500"),
    ]);
    Ok(shots)
}

/// La série des comptes : les écrans de la maquette, dans son ordre.
fn accounts_series() -> Vec<Shot> {
    let shots = vec![
        shot("90-accueil", "list"),
        shot("91-lecture", "message:1"),
        shot("92-envoi-annulable", "list").staged("sent"),
        shot("93-recherche", "search:facture"),
        shot("94-dossiers", "list").staged("unfolded"),
        shot("95-parametres", "list").staged("menu"),
        shot("96-probleme", "list").staged("secret"),
        shot("97-hors-ligne", "message:1").staged("offline"),
        shot("98-sombre-accueil", "list").dark(),
        shot("99-sombre-lecture", "message:1").dark(),
        shot("a0-petite-accueil", "list")
            .sized("800x500")
            .staged("secret"),
        shot("a1-petite-lecture", "message:4").sized("800x500"),
        shot("a2-petite-colonne", "list")
            .sized("800x500")
            .staged("column"),
        shot("a3-grande", "message:1").text("large"),
        shot("a4-tres-grande", "list").text("larger"),
        shot("a5-tres-grande-lecture", "message:1").text("larger"),
        shot("a6-large", "message:1").sized("1920x1000"),
        shot("a7-large-accueil", "list").sized("1920x1000"),
        shot("a8-boite-d-envoi", "outbox"),
        shot("d0-comptes", "settings"),
        shot("d1-filtres", "filters"),
        shot("d2-entretien", "activity"),
        shot("d3-sombre-comptes", "settings").dark(),
        shot("d4-petite-parametres", "list")
            .sized("800x500")
            .staged("menu"),
        shot("d5-ajouter-un-compte", "settings").staged("new-account"),
        shot("d6-mot-de-passe", "settings").staged("password"),
        shot("d7-nouveau-filtre", "filters").staged("new-filter"),
        shot("d8-sombre-nouveau-filtre", "filters")
            .staged("new-filter")
            .dark(),
        shot("c0-reponse", "message:1/reply"),
        shot("c1-sombre-nouveau-message", "compose").dark(),
        shot("c2-petite-reponse", "message:1/reply").sized("800x500"),
        shot("c3-tres-grande-reponse", "message:1/reply").text("larger"),
        shot("b0-archive-annuler", "message:4").staged("filed"),
        shot("b1-choisir-un-dossier", "message:1").staged("choosing"),
        shot("b2-service-ancien", "message:1").staged("outdated"),
        shot("b3-liste-refusee", "list").staged("refused"),
        shot("e0-plusieurs", "list").staged("picked"),
        shot("e1-plusieurs-deplacer", "list").staged("picked-choosing"),
        shot("e2-petite-plusieurs", "list")
            .sized("800x500")
            .staged("picked"),
        shot("e3-sombre-plusieurs", "list").staged("picked").dark(),
        shot("b4-sombre-choisir", "message:1")
            .staged("choosing")
            .dark(),
    ];
    shots
        .into_iter()
        .map(|it| Shot { sender: true, ..it })
        .collect()
}

/// Une boîte faite de `.eml` qu'on a déjà : chaque message, dans la limite de `limit`.
fn private_box(source: &Utf8Path, profile: &Utf8Path, limit: usize) -> Result<Vec<Shot>> {
    let mut files: Vec<Utf8PathBuf> = source
        .read_dir_utf8()
        .with_context(|| format!("lecture de {source}"))?
        .filter_map(|it| it.ok().map(camino::Utf8DirEntry::into_path))
        .filter(|it| it.extension() == Some("eml"))
        .collect();
    files.sort();
    files.truncate(limit);
    anyhow::ensure!(!files.is_empty(), "aucun .eml dans {source}");
    let mut mbox = Vec::new();
    for file in &files {
        demobox::append(&mut mbox, &std::fs::read(file)?, false);
    }
    demobox::write_inbox(profile, &mbox)?;
    let mut shots = vec![shot("00-liste", "list")];
    shots.extend(
        (1..=files.len()).map(|it| shot(format!("{it:02}-message"), format!("message:{it}"))),
    );
    Ok(shots)
}

/// Une commande sans rien de ce que l'environnement pourrait désigner d'autre que la boîte.
pub(crate) fn isolated(binary: &Utf8Path) -> Command {
    let mut command = Command::new(binary);
    command
        .env_remove("MAILCORE_STORE")
        .env_remove("MAILCORE_DAEMON")
        .env_remove("MAILCORE_TB_PROFILE")
        .env_remove("MAILCORE_UI_BENCH")
        .env(maild::vectors::DELAY_ENV, crate::guard::NO_BACKGROUND_MS);
    command
}

fn run_cli(mail: &Utf8Path, store: &Utf8Path, arguments: &[&str]) -> Result<()> {
    let output = isolated(mail)
        .args(["--store", store.as_str()])
        .args(arguments)
        .output()
        .with_context(|| format!("lancement de {mail}"))?;
    if !output.status.success() {
        bail!(
            "mail {} : {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

fn capture(
    shell: &Utf8Path,
    store: &Utf8Path,
    shot: &Shot,
    out: &Utf8Path,
    log: &Utf8Path,
) -> Result<()> {
    let png = out.join(format!("{}.png", shot.name));
    // Une capture d'une série précédente ne doit pas passer pour celle-ci.
    if png.exists() {
        std::fs::remove_file(&png).with_context(|| format!("effacement de {png}"))?;
    }
    let traces = OpenOptions::new().create(true).append(true).open(log)?;
    let mut child = isolated(shell)
        .args(["--store", store.as_str()])
        .env("MAILCORE_UI_CAPTURE", &png)
        .env("MAILCORE_UI_CAPTURE_SCREEN", &shot.screen)
        .env("MAILCORE_UI_CAPTURE_THEME", shot.theme)
        .env("MAILCORE_UI_CAPTURE_SIZE", shot.size)
        .env("MAILCORE_UI_CAPTURE_SCALE", shot.scale)
        .env("MAILCORE_UI_CAPTURE_TEXT", shot.text)
        .env("MAILCORE_UI_CAPTURE_STATE", shot.state)
        .envs(shot.sender.then_some(("MAILCORE_UI_CAPTURE_SENDER", "1")))
        // Hors de tout écran : une série en ouvre cinquante.
        .env("MAILCORE_UI_POSITION", "-20000,-20000")
        .env("RUST_LOG", "warn,html5ever=error")
        .stdout(Stdio::null())
        .stderr(traces)
        .spawn()
        .with_context(|| format!("démarrage de {shell}"))?;
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > PATIENCE {
            child.kill()?;
            child.wait()?;
            bail!("{} : la coquille ne s'est pas arrêtée", shot.name);
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    anyhow::ensure!(
        status.success() && png.is_file(),
        "{} : pas de capture ({status}), voir {log}",
        shot.name
    );
    let (width, height) = image::image_dimensions(&png)?;
    println!(
        "{:<28} {width}x{height}  {:>5} ms",
        shot.name,
        started.elapsed().as_millis()
    );
    Ok(())
}

/// Compile `mail` et la coquille, à côté de cet exécutable.
fn binaries(no_build: bool) -> Result<(Utf8PathBuf, Utf8PathBuf)> {
    if !no_build {
        let built = Command::new(env!("CARGO"))
            .args(["build", "-j", "4", "-p", "mail-cli", "-p", "mail-shell"])
            .status()
            .context("compilation")?;
        anyhow::ensure!(built.success(), "la compilation a échoué");
    }
    let here = Utf8PathBuf::from_path_buf(std::env::current_exe()?)
        .map_err(|it| anyhow::anyhow!("chemin non UTF-8 : {}", it.display()))?;
    let dir = here.parent().context("répertoire de compilation")?;
    let binary = |name: &str| dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    Ok((binary("mail"), binary("mail-shell")))
}

pub(crate) fn run(
    work: &Utf8Path,
    out: &Utf8Path,
    eml: Option<&Utf8Path>,
    only: Option<&str>,
    accounts: bool,
    no_build: bool,
) -> Result<()> {
    let (mail, shell) = binaries(no_build)?;
    let started = Instant::now();
    let kind = match (eml, accounts) {
        (Some(_), _) => "prive",
        (None, true) => "comptes",
        (None, false) => "boite",
    };
    let store = work.join(kind);
    let profile = work.join(format!("profil-{kind}"));

    // On n'efface qu'un répertoire qu'on a fait : `--work` peut désigner n'importe quoi.
    for dir in [&store, &profile] {
        if dir.exists() {
            anyhow::ensure!(
                dir.join(MARKER).is_file(),
                "{dir} existe et n'est pas une boîte d'essai : rien n'est effacé"
            );
            std::fs::remove_dir_all(dir).with_context(|| format!("effacement de {dir}"))?;
        }
        std::fs::create_dir_all(dir)?;
        std::fs::write(dir.join(MARKER), "")?;
    }
    let mut shots = match eml {
        Some(source) => private_box(source, &profile, 30)?,
        None => {
            if accounts {
                demobox::write_accounts(&profile)?;
                accounts_series()
            } else {
                demobox::write_profile(&profile)?;
                series()?
            }
        }
    };
    if let Some(only) = only {
        shots.retain(|it| it.name.contains(only));
    }

    run_cli(&mail, &store, &["import", "--profile", profile.as_str()])?;
    run_cli(&mail, &store, &["index"])?;
    run_cli(&mail, &store, &["thread"])?;
    println!("boîte d'essai : {store}");

    std::fs::create_dir_all(out)?;
    let log = work.join("captures.log");
    std::fs::write(&log, "")?;
    let mut failed = 0;
    for shot in &shots {
        // Une reprise, dite : sur une machine chargée, une fenêtre peut dépasser le délai.
        let taken = capture(&shell, &store, shot, out, &log).or_else(|error| {
            println!("{error:#} — second essai");
            capture(&shell, &store, shot, out, &log)
        });
        if let Err(error) = taken {
            println!("{error:#}");
            failed += 1;
        }
    }
    println!(
        "{} captures dans {out} en {:.0} s",
        shots.len() - failed,
        started.elapsed().as_secs_f64()
    );
    anyhow::ensure!(failed == 0, "{failed} capture(s) manquante(s)");
    Ok(())
}
