//! Une pièce jointe reçue : **ce qu'elle est, comment on la montre, sous quel nom on l'écrit**.
//!
//! Tout ici lit des octets et un nom choisis par un inconnu. Le module est donc pur — pas de
//! réseau, pas d'interface —, à une fonction près, [`save`], qui écrit un fichier là où on lui dit.
//! Le transport est dans `crate::fetching`.
//!
//! ## Trois règles
//!
//! - **le type vient des octets**, jamais du type MIME déclaré ni du nom. Le nom ne sert qu'à se
//!   méfier davantage : `photo.png` qui commence par `MZ` est un programme, et `notes.bat` en est un
//!   aussi, sans rien dans ses octets qui le dise ;
//! - **HTML et SVG se montrent en source.** Rien ne les interprète ;
//! - **le nom écrit est celui qu'on montre.** L'interface affiche [`safe_file_name`], pas le nom
//!   reçu : un nom qui se lit autrement qu'il ne s'écrit est la moitié d'une attaque.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

// ---------------------------------------------------------------------------------------------
// Le nom
// ---------------------------------------------------------------------------------------------

/// Le nom d'une pièce qui n'en a pas d'utilisable.
const FALLBACK: &str = "piece-jointe";

/// Longueur du nom sans son extension, en octets UTF-8.
///
/// Le plafond d'un nom est de 255 — octets sous Linux, unités UTF-16 sous Windows — et le chemin
/// entier est souvent borné à 260 sous Windows. 120 laisse la place du répertoire, de l'extension
/// et du suffixe « (2) ».
const MAX_STEM: usize = 120;

/// Longueur maximale d'une extension. Au-delà, ce n'en est pas une.
const MAX_EXTENSION: usize = 20;

/// Les extensions que l'explorateur de fichiers **interprète sans qu'on clique** : il va chercher
/// l'icône ou le contenu là où le fichier le dit, donc parfois chez l'expéditeur, avec une
/// authentification Windows en prime. Afficher le dossier Téléchargements suffit.
const READ_BY_EXPLORER: &[&str] = &[
    "appref-ms",
    "deskthemepack",
    "inf",
    "library-ms",
    "lnk",
    "scf",
    "search-ms",
    "searchconnector-ms",
    "theme",
    "themepack",
    "url",
    "website",
];

/// Un nom de fichier qu'on peut écrire **et** montrer, à partir de celui que l'expéditeur a choisi.
///
/// - le dernier segment seulement : `../../x` et `C:\y\x` donnent `x` ;
/// - ni séparateur, ni `:` — un flux alternatif NTFS —, ni caractère interdit, ni contrôle ;
/// - ni caractère invisible ou de sens d'écriture : `facture<U+202E>fdp.exe` se lirait `factureexe.pdf` ;
/// - ni point ni espace au bout, que Windows retire en silence, donc `x.exe.` serait `x.exe` ;
/// - pas un nom de périphérique (`CON`, `NUL.txt`), ni un `desktop.ini` que l'explorateur lirait ;
/// - un raccourci et ses semblables reçoivent `.txt` : voir [`READ_BY_EXPLORER`] ;
/// - une longueur bornée, **l'extension réelle gardée** : la couper cacherait un `.exe`.
#[must_use]
pub fn safe_file_name(name: Option<&str>) -> String {
    let clean = clean(name.unwrap_or_default());
    match split(&clean) {
        (stem, Some(extension)) if READ_BY_EXPLORER.contains(&&*extension.to_lowercase()) => {
            // L'ancienne extension rejoint le nom, et compte donc dans sa longueur.
            let stem = trim(cut(stem, MAX_STEM - extension.len() - 1));
            format!("{stem}.{extension}.txt")
        }
        _ => clean,
    }
}

/// Le nom assaini, avant qu'une extension dangereuse ne soit désamorcée : c'est lui que
/// [`classify`] juge.
fn clean(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let mut kept = String::with_capacity(last.len());
    for c in last.chars() {
        // Une seule espace de suite : cinquante d'affilée pousseraient l'extension hors de la vue.
        if c.is_whitespace() {
            if !kept.ends_with(' ') {
                kept.push(' ');
            }
        } else if is_invisible(c) {
            // Retiré, pas remplacé : il ne se voyait pas.
        } else if c.is_control() || matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|') {
            kept.push('_');
        } else {
            kept.push(c);
        }
    }

    let trimmed = trim(&kept);
    let (stem, extension) = split(trimmed);
    let stem = trim(cut(stem, MAX_STEM));
    let mut out = match (stem.is_empty(), extension) {
        (true, None) => FALLBACK.to_owned(),
        (true, Some(extension)) => format!("{FALLBACK}.{extension}"),
        (false, None) => stem.to_owned(),
        (false, Some(extension)) => format!("{stem}.{extension}"),
    };
    if is_reserved(&out) {
        out.insert(0, '_');
    }
    out
}

/// Sans points ni espaces aux deux bouts. Au début aussi : un `.bashrc` serait un fichier caché.
fn trim(name: &str) -> &str {
    name.trim_matches([' ', '.'])
}

/// Coupe à `max` octets, sur une frontière de caractère.
fn cut(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Le nom et son extension, sans le point.
fn split(name: &str) -> (&str, Option<&str>) {
    match name.rsplit_once('.') {
        Some((stem, extension))
            if !extension.is_empty()
                && extension.len() <= MAX_EXTENSION
                && !extension.contains(' ') =>
        {
            (stem, Some(extension))
        }
        _ => (name, None),
    }
}

/// L'extension en minuscules, vide s'il n'y en a pas.
fn extension(name: &str) -> String {
    split(name).1.unwrap_or_default().to_lowercase()
}

/// Un nom que Windows donne à un périphérique, ou que l'explorateur lit de lui-même.
///
/// Le radical s'arrête au **premier** point et perd ses espaces : `nul.tar.gz` et `con .txt` ouvrent
/// le périphérique.
fn is_reserved(name: &str) -> bool {
    let lower = name.to_lowercase();
    if matches!(lower.as_str(), "desktop.ini" | "autorun.inf" | "thumbs.db") {
        return true;
    }
    let stem = lower.split('.').next().unwrap_or_default().trim_end();
    if matches!(stem, "con" | "prn" | "aux" | "nul" | "conin$" | "conout$") {
        return true;
    }
    // `COM¹` compte : Windows lit les exposants comme des chiffres.
    ["com", "lpt"].iter().any(|port| {
        stem.strip_prefix(port).is_some_and(|rest| {
            let mut chars = rest.chars();
            matches!(chars.next(), Some('0'..='9' | '¹' | '²' | '³')) && chars.next().is_none()
        })
    })
}

/// Un caractère qui change le sens d'écriture : il fait lire autre chose que ce qui est écrit.
const fn is_bidi(c: char) -> bool {
    matches!(
        c,
        '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// Vrai si le nom reçu portait des caractères invisibles : [`safe_file_name`] les retire, et il faut
/// le dire, parce qu'un nom honnête n'en a pas.
pub fn hides_characters(name: Option<&str>) -> bool {
    name.is_some_and(|it| it.chars().any(is_invisible))
}

/// Un caractère qui ne se voit pas, sens d'écriture compris.
const fn is_invisible(c: char) -> bool {
    is_bidi(c)
        || matches!(
            c,
            '\u{00ad}'
                | '\u{034f}'
                | '\u{115f}'
                | '\u{1160}'
                | '\u{180e}'
                | '\u{200b}'..='\u{200d}'
                | '\u{2060}'..='\u{2065}'
                | '\u{206a}'..='\u{206f}'
                | '\u{3164}'
                | '\u{feff}'
                | '\u{ffa0}'
                | '\u{fff9}'..='\u{fffb}'
                | '\u{e0000}'..='\u{e007f}'
        )
}

// ---------------------------------------------------------------------------------------------
// L'écriture
// ---------------------------------------------------------------------------------------------

/// Combien de noms sont essayés avant de renoncer.
const MAX_TRIES: u32 = 999;

/// Une pièce écrite sur le disque.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    /// Où elle est — le nom peut porter « (2) ».
    pub path: PathBuf,
    /// Vrai si la provenance « Internet » a été posée. Faux hors de Windows, et sur un volume qui
    /// ne sait pas la garder (clé USB en FAT) : l'avertissement de Windows à l'ouverture manquera.
    pub marked: bool,
}

/// Écrit une pièce dans `dir`, **sans jamais rien écraser**.
///
/// `name` est le nom reçu : il est assaini ici, pas par l'appelant. Le système refuse un nom déjà
/// pris, lien symbolique compris, donc deux enregistrements simultanés ne se marchent pas dessus.
///
/// **Le nom de la pièce n'apparaît qu'avec tout son contenu.** Jusque-là elle s'écrit sous un nom
/// en `.partiel` : l'application tuée au milieu laisse au pire celui-là, que rien n'ouvre. Fermée,
/// elle l'efface ([`Drafts::abandon`]). La marque de provenance est posée **avant** le contenu : le fichier n'existe jamais
/// entier sans elle.
///
/// # Errors
///
/// L'erreur du système, ou `AlreadyExists` si tous les noms essayés sont pris.
pub fn save(
    drafts: &Drafts,
    dir: &Path,
    name: Option<&str>,
    bytes: &[u8],
) -> std::io::Result<Saved> {
    Partial::write(drafts, dir, bytes)?.publish(name)
}

/// Les fichiers provisoires **que ce processus a créés** et qui existent encore.
///
/// C'est la seule liste d'après laquelle on efface : Téléchargements n'est jamais balayé d'après un
/// motif. Elle ne survit pas au processus, donc ce qu'une application **tuée** a laissé reste là :
/// la ranger sur le disque ferait effacer plus tard, d'après un chemin, un fichier que quelqu'un a
/// pu remplacer entre-temps.
#[derive(Debug, Default)]
pub struct Drafts(Mutex<Open>);

#[derive(Debug, Default)]
struct Open {
    paths: Vec<PathBuf>,
    /// L'application se ferme : plus rien ne commence, et ce qui s'écrit s'arrête.
    closed: bool,
}

impl Drafts {
    fn open(&self) -> MutexGuard<'_, Open> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// À la fermeture : arrête l'écriture en cours et efface ce qu'elle laissait. Rend la main en
    /// deux secondes au plus, même si Windows retient l'effacement.
    pub fn abandon(&self) {
        let paths = {
            let mut open = self.open();
            open.closed = true;
            open.paths.clone()
        };
        if paths.is_empty() {
            return;
        }
        let (done, finished) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("mailcore-shell-menage".to_owned())
            .spawn(move || {
                for path in paths {
                    let _ = std::fs::remove_file(path);
                }
                let _ = done.send(());
            });
        if spawned.is_ok() {
            let _ = finished.recv_timeout(Duration::from_secs(2));
        }
    }
}

/// Ce qui s'écrit d'un coup, avant de regarder si l'on ferme.
const CHUNK: usize = 1024 * 1024;

fn closing() -> std::io::Error {
    std::io::Error::other("l'application se ferme")
}

/// Une pièce écrite sous un nom provisoire. Lâchée sans être publiée, elle s'efface.
struct Partial<'a> {
    drafts: &'a Drafts,
    dir: &'a Path,
    path: PathBuf,
    marked: bool,
}

impl<'a> Partial<'a> {
    fn write(drafts: &'a Drafts, dir: &'a Path, bytes: &[u8]) -> std::io::Result<Self> {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        for _ in 0..MAX_TRIES {
            let number = COUNT.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("mailcore-{}-{number}.partiel", std::process::id()));
            let mut file = match std::fs::File::create_new(&path) {
                Ok(file) => file,
                Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(source) => return Err(source),
            };
            // Le nôtre, créé à l'instant : il s'efface si la suite échoue.
            let mut partial = Self {
                drafts,
                dir,
                path,
                marked: false,
            };
            // Inscrit **après** sa création : avant, le nom pouvait être celui d'un autre fichier.
            let closed = {
                let mut open = drafts.open();
                open.paths.push(partial.path.clone());
                open.closed
            };
            if closed {
                drop(file);
                return Err(closing());
            }
            partial.marked = mark_from_internet(&partial.path);
            let written = bytes.chunks(CHUNK).try_for_each(|chunk| {
                if drafts.open().closed {
                    return Err(closing());
                }
                file.write_all(chunk)
            });
            // Fermé avant tout effacement : Windows garde un fichier ouvert.
            drop(file);
            return written.map(|()| partial);
        }
        Err(std::io::ErrorKind::AlreadyExists.into())
    }

    /// Donne son nom à la pièce, le premier qui soit libre.
    fn publish(self, name: Option<&str>) -> std::io::Result<Saved> {
        let name = safe_file_name(name);
        let (stem, extension) = split(&name);
        for number in 1..=MAX_TRIES {
            let path = self.dir.join(match (number, extension) {
                (1, _) => name.clone(),
                (_, Some(extension)) => format!("{stem} ({number}).{extension}"),
                (_, None) => format!("{stem} ({number})"),
            });
            // Un second nom pour le même fichier, marque comprise, puis le premier s'en va : le
            // système refuse un nom pris, là où un renommage l'écraserait.
            let named = std::fs::hard_link(&self.path, &path).or_else(|source| {
                if path.symlink_metadata().is_ok() {
                    return Err(std::io::ErrorKind::AlreadyExists.into());
                }
                if source.kind() == std::io::ErrorKind::NotFound {
                    return Err(source);
                }
                move_to_free_name(&self.path, &path)
            });
            match named {
                Ok(()) => {
                    return Ok(Saved {
                        path,
                        marked: self.marked,
                    });
                }
                Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(source) => return Err(source),
            }
        }
        Err(std::io::ErrorKind::AlreadyExists.into())
    }
}

impl Drop for Partial<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        self.drafts.open().paths.retain(|it| *it != self.path);
    }
}

/// Sur un volume sans liens (clé USB en FAT) : le nom se réserve vide, puis le contenu prend sa
/// place. Arrêté entre les deux, il reste un fichier **vide** sous ce nom, jamais tronqué.
fn move_to_free_name(from: &Path, to: &Path) -> std::io::Result<()> {
    drop(std::fs::File::create_new(to)?);
    std::fs::rename(from, to).inspect_err(|_| {
        let _ = std::fs::remove_file(to);
    })
}

/// Pose la « marque du Web » : Windows avertit alors avant d'ouvrir, et Office ouvre en lecture
/// protégée. C'est un flux NTFS à côté du contenu, qui s'écrit par son chemin.
///
/// `ZoneId=3` et rien d'autre : ni expéditeur, ni message — le fichier peut être transmis.
///
/// **Windows peut retenir cette écriture** : quelques millisecondes d'ordinaire, vingt et une
/// secondes relevées sur une machine saturée d'écritures. Jamais sur le fil de l'interface, ni sur
/// ceux des aperçus : voir `fetching::SAVE_LANES`.
#[cfg(windows)]
fn mark_from_internet(path: &Path) -> bool {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    std::fs::write(stream, b"[ZoneTransfer]\r\nZoneId=3\r\n").is_ok()
}

/// Rien à poser : cette marque n'existe que sous Windows.
#[cfg(not(windows))]
fn mark_from_internet(_path: &Path) -> bool {
    false
}

// ---------------------------------------------------------------------------------------------
// Le classement
// ---------------------------------------------------------------------------------------------

/// Un format d'image matricielle, reconnu à ses premiers octets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Gif,
    WebP,
    Bmp,
}

/// Ce qu'une pièce est, d'après ses octets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Une image matricielle. **Reconnue, pas décodée** : ses dimensions restent à borner par qui
    /// la décode.
    Image(ImageFormat),
    /// Du texte, à montrer tel quel. `markup` : du HTML ou du SVG, donc une **source**, à annoncer
    /// comme telle et jamais interprétée.
    Text { markup: bool },
    /// Un PDF.
    Pdf,
    /// Tout le reste : à enregistrer, sans aperçu.
    Other,
}

/// Pourquoi une pièce est dangereuse à ouvrir.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Danger {
    /// Un programme, d'après ses octets ou son nom.
    Program,
    /// Un script.
    Script,
    /// Un raccourci : il lance ou va chercher ce qu'il désigne.
    Shortcut,
    /// Une image disque : son contenu échappe à la marque de provenance.
    DiskImage,
    /// Un document Office qui porte des macros.
    Macros,
    /// Une page web : ouverte dans un navigateur, elle peut imiter un écran de connexion.
    WebPage,
}

impl Danger {
    /// La phrase à montrer à côté de la pièce.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Program => {
                "C'est un programme, pas un document : il peut prendre le contrôle de l'ordinateur."
            }
            Self::Script => "Script : il s'exécute à l'ouverture",
            Self::Shortcut => "Raccourci : il lance ce qu'il désigne",
            Self::DiskImage => "Image disque : son contenu échappe aux protections du système",
            Self::Macros => "Document à macros : il peut exécuter du code",
            Self::WebPage => "Page web : elle peut imiter un écran de connexion",
        }
    }
}

/// Le verdict sur une pièce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Class {
    pub kind: Kind,
    pub danger: Option<Danger>,
    /// Vrai si l'interface peut proposer « Ouvrir » avec l'application du système.
    ///
    /// **Une liste de ce qui est permis**, pas de ce qui est interdit : image, PDF ou texte simple,
    /// dont l'extension dit la même chose que les octets — c'est l'extension que le système suit.
    /// Tout le reste s'enregistre, documents Office compris.
    pub can_open: bool,
}

const PROGRAMS: &[&str] = &[
    "apk",
    "app",
    "appimage",
    "appinstaller",
    "application",
    "appx",
    "appxbundle",
    "bin",
    "chm",
    "class",
    "com",
    "command",
    "cpl",
    "deb",
    "dll",
    "dmg",
    "drv",
    "elf",
    "exe",
    "gadget",
    "hlp",
    "hta",
    "jar",
    "jnlp",
    "msc",
    "msi",
    "msix",
    "msixbundle",
    "msp",
    "mst",
    "ocx",
    "pif",
    "pkg",
    "rpm",
    "run",
    "scr",
    "sys",
    "xbap",
    "xll",
];
const SCRIPTS: &[&str] = &[
    "ahk",
    "applescript",
    "bash",
    "bat",
    "cmd",
    "csh",
    "desktop",
    "fish",
    "inf",
    "js",
    "jse",
    "ksh",
    "mjs",
    "pl",
    "ps1",
    "ps1xml",
    "ps2",
    "psc1",
    "psd1",
    "psm1",
    "py",
    "pyc",
    "pyw",
    "pyz",
    "rb",
    "reg",
    "rgs",
    "sct",
    "sh",
    "shb",
    "tcl",
    "vb",
    "vbe",
    "vbs",
    "wasm",
    "ws",
    "wsc",
    "wsf",
    "wsh",
    "zsh",
];
const SHORTCUTS: &[&str] = &[
    "appref-ms",
    "diagcab",
    "glk",
    "iqy",
    "library-ms",
    "lnk",
    "ppkg",
    "rdp",
    "scf",
    "search-ms",
    "searchconnector-ms",
    "settingcontent-ms",
    "shs",
    "slk",
    "theme",
    "themepack",
    "url",
    "webloc",
    "website",
];
const DISK_IMAGES: &[&str] = &["img", "iso", "udf", "vhd", "vhdx", "wim"];
const MACROS: &[&str] = &[
    "accda", "accde", "accdb", "ade", "adp", "docm", "dotm", "mda", "mdb", "mde", "potm", "ppam",
    "ppsm", "pptm", "sldm", "wll", "xla", "xlam", "xlm", "xlsb", "xlsm", "xltm",
];
const WEB_PAGES: &[&str] = &[
    "htm", "html", "mht", "mhtml", "shtml", "svg", "svgz", "xht", "xhtml",
];
/// Des extensions de texte : elles rendent le jugement sur les octets plus tolérant, jamais plus.
const TEXTS: &[&str] = &[
    "asc",
    "c",
    "cfg",
    "conf",
    "cpp",
    "cs",
    "css",
    "csv",
    "diff",
    "eml",
    "go",
    "h",
    "hpp",
    "ics",
    "ini",
    "java",
    "json",
    "log",
    "md",
    "patch",
    "php",
    "properties",
    "rs",
    "rst",
    "sql",
    "srt",
    "tex",
    "toml",
    "ts",
    "tsv",
    "txt",
    "vcf",
    "xml",
    "yaml",
    "yml",
];

/// Juge une pièce sur ses octets, et se méfie en plus de son nom.
///
/// `name` est le nom reçu ; il est assaini ici, donc `x.exe.` est jugé comme `x.exe` — ce que
/// Windows écrirait.
#[must_use]
pub fn classify(name: Option<&str>, bytes: &[u8]) -> Class {
    let extension = extension(&clean(name.unwrap_or_default()));
    let kind = kind_of(&extension, bytes);
    let danger = danger_of(&extension, kind, bytes);
    let extension = extension.as_str();
    let can_open = danger.is_none()
        && match kind {
            // Le même format : une visionneuse qui reçoit un GIF nommé `.png` est un détail, mais
            // une extension qui ment est une raison de ne pas insister.
            Kind::Image(format) => match format {
                ImageFormat::Png => extension == "png",
                ImageFormat::Jpeg => matches!(extension, "jpg" | "jpeg" | "jfif"),
                ImageFormat::Gif => extension == "gif",
                ImageFormat::WebP => extension == "webp",
                ImageFormat::Bmp => extension == "bmp",
            },
            Kind::Pdf => extension == "pdf",
            Kind::Text { markup: false } => matches!(extension, "txt" | "log" | "md"),
            Kind::Text { markup: true } | Kind::Other => false,
        };
    Class {
        kind,
        danger,
        can_open,
    }
}

fn kind_of(extension: &str, bytes: &[u8]) -> Kind {
    if let Some(format) = image_format(bytes) {
        return Kind::Image(format);
    }
    if bytes.starts_with(b"%PDF-") {
        return Kind::Pdf;
    }
    // Du RTF est de l'ASCII, et sa source n'apprend rien à personne.
    if bytes.starts_with(b"{\\rtf") || encoding_of(extension, bytes).is_none() {
        return Kind::Other;
    }
    Kind::Text {
        markup: is_markup(extension, bytes),
    }
}

fn image_format(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(ImageFormat::Png);
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        return Some(ImageFormat::Jpeg);
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some(ImageFormat::Gif);
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return Some(ImageFormat::WebP);
    }
    // Deux lettres ne suffisent pas : un texte peut commencer par « BM ». Les octets réservés sont
    // nuls, et la taille du second en-tête est l'une des sept qui existent.
    let header = bytes.get(14..18).and_then(|it| it.try_into().ok());
    if bytes.starts_with(b"BM")
        && bytes.get(6..10) == Some(&[0; 4])
        && matches!(
            header.map(u32::from_le_bytes),
            Some(12 | 40 | 52 | 56 | 64 | 108 | 124)
        )
    {
        return Some(ImageFormat::Bmp);
    }
    None
}

/// Vrai si le début ressemble à du HTML ou à du SVG, ou si le nom le dit.
fn is_markup(extension: &str, bytes: &[u8]) -> bool {
    if WEB_PAGES.contains(&extension) {
        return true;
    }
    let start = &bytes[..bytes.len().min(4096)];
    // Les octets nuls retirés : la même recherche vaut alors pour de l'UTF-16.
    let start: Vec<u8> = start
        .iter()
        .filter(|it| **it != 0)
        .map(u8::to_ascii_lowercase)
        .collect();
    [
        &b"<!doctype html"[..],
        b"<html",
        b"<svg",
        b"<script",
        b"<body",
    ]
    .iter()
    .any(|tag| contains(&start, tag))
}

fn contains(bytes: &[u8], needle: &[u8]) -> bool {
    bytes.windows(needle.len()).any(|it| it == needle)
}

fn danger_of(extension: &str, kind: Kind, bytes: &[u8]) -> Option<Danger> {
    // Les octets d'abord : ils disent ce que la pièce est, quel que soit son nom.
    let binary = kind == Kind::Other;
    if (binary && bytes.starts_with(b"MZ"))
        || [
            &b"\x7fELF"[..],
            b"\xca\xfe\xba\xbe",
            b"\xfe\xed\xfa\xce",
            b"\xfe\xed\xfa\xcf",
            b"\xce\xfa\xed\xfe",
            b"\xcf\xfa\xed\xfe",
        ]
        .iter()
        .any(|magic| bytes.starts_with(magic))
    {
        return Some(Danger::Program);
    }
    if bytes.starts_with(b"\x4c\x00\x00\x00\x01\x14\x02\x00") {
        return Some(Danger::Shortcut);
    }
    if bytes.starts_with(b"#!") {
        return Some(Danger::Script);
    }

    for (list, danger) in [
        (PROGRAMS, Danger::Program),
        (SCRIPTS, Danger::Script),
        (SHORTCUTS, Danger::Shortcut),
        (DISK_IMAGES, Danger::DiskImage),
        (MACROS, Danger::Macros),
        (WEB_PAGES, Danger::WebPage),
    ] {
        if list.contains(&extension) {
            return Some(danger);
        }
    }
    // Un `.docx` qui porte des macros : Word le refuse, d'autres non. Les noms des fichiers d'une
    // archive ZIP y sont écrits en clair.
    if bytes.starts_with(b"PK\x03\x04") && contains(bytes, b"vbaProject.bin") {
        return Some(Danger::Macros);
    }
    (kind == Kind::Text { markup: true }).then_some(Danger::WebPage)
}

// ---------------------------------------------------------------------------------------------
// L'aperçu d'un texte
// ---------------------------------------------------------------------------------------------

/// Combien d'octets sont lus pour un aperçu. Au-delà, il faut enregistrer le fichier.
const MAX_BYTES: usize = 1024 * 1024;

/// Combien de lignes sont montrées.
const MAX_LINES: usize = 5_000;

/// Au-delà, une ligne est repliée : un JSON d'un mégaoctet tient souvent sur une seule, et la mise
/// en page d'une telle ligne arrêterait l'interface.
const MAX_LINE: usize = 1_000;

/// L'encodage reconnu d'un texte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    Utf16Le,
    Utf16Be,
    Windows1252,
}

impl Encoding {
    /// Le nom à montrer.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf16Le | Self::Utf16Be => "UTF-16",
            Self::Windows1252 => "Windows-1252",
        }
    }
}

/// Un texte prêt à dessiner : borné, et sans rien qui agisse sur l'affichage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextPreview {
    /// Les lignes, séparées par `\n`.
    pub text: String,
    pub encoding: Encoding,
    /// Combien de lignes [`Self::text`] contient.
    pub lines: usize,
    /// Vrai si le fichier continue après ce qui est montré.
    pub truncated: bool,
    /// Lignes repliées parce que trop longues.
    pub folded: usize,
    /// Caractères de contrôle ou de sens d'écriture rendus visibles, comme `\u{202e}`.
    pub neutralised: usize,
    /// Séquences illisibles dans l'encodage reconnu, rendues par `U+FFFD`.
    pub invalid: usize,
}

impl TextPreview {
    /// Ce que l'aperçu ne montre pas tel quel, en une phrase ; `None` s'il montre tout.
    #[must_use]
    pub fn note(&self) -> Option<String> {
        let mut said = Vec::new();
        if self.truncated {
            said.push(format!(
                "Aperçu limité aux {} premières lignes : enregistrer la pièce pour la lire en entier.",
                self.lines
            ));
        }
        if self.folded > 0 {
            said.push("Des lignes très longues sont repliées.".to_owned());
        }
        if self.neutralised > 0 {
            said.push(format!(
                "{} caractère(s) de contrôle rendu(s) visible(s).",
                self.neutralised
            ));
        }
        if self.invalid > 0 {
            said.push(format!("{} séquence(s) illisible(s).", self.invalid));
        }
        (!said.is_empty()).then(|| said.join(" "))
    }
}

/// Prépare l'aperçu d'une pièce texte. `None` si ses octets n'en sont pas.
#[must_use]
pub fn text_preview(name: Option<&str>, bytes: &[u8]) -> Option<TextPreview> {
    let extension = extension(&clean(name.unwrap_or_default()));
    let encoding = encoding_of(&extension, bytes)?;
    let cut = bytes.len() > MAX_BYTES;
    let (text, invalid) = decode(encoding, &bytes[..bytes.len().min(MAX_BYTES)], cut);
    let mut preview = TextPreview {
        text: String::with_capacity(text.len()),
        encoding,
        lines: 1,
        truncated: cut,
        folded: 0,
        neutralised: 0,
        invalid,
    };
    lay_out(&text, &mut preview);
    Some(preview)
}

/// Combien d'octets d'une page sont lus. L'UTF-16 en prend deux par caractère, et l'assainisseur
/// s'arrête à 8 Mio de texte.
const MAX_PAGE: usize = 16 * 1024 * 1024;

/// Une page web jointe, assainie comme le corps d'un message et par la même fonction.
///
/// Aucune image du message ne lui est jamais donnée : ses `cid:` partent ici, et la demande de
/// rendu ne porte aucune pièce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebPage {
    /// Le HTML assaini. L'enfant de rendu l'assainit encore.
    pub html: String,
    /// La même page en blocs : ce que ses liens affichent.
    pub body: Vec<mailhtml::blocks::Block>,
    /// Images distantes retirées.
    pub blocked_images: usize,
    /// Vrai si elle avait une feuille de style : l'assainisseur les retire toutes, comme dans un
    /// message. Seuls les styles écrits sur les éléments restent.
    pub unstyled: bool,
    /// Vrai si la fin manque.
    pub truncated: bool,
    /// Pourquoi elle ne se met pas en page. Sa source se lit quand même.
    pub refused: Option<&'static str>,
}

impl WebPage {
    fn refused(why: &'static str) -> Self {
        Self {
            html: String::new(),
            body: Vec::new(),
            blocked_images: 0,
            unstyled: false,
            truncated: false,
            refused: Some(why),
        }
    }
}

/// Prépare la mise en page d'une pièce HTML. `None` si ce n'en est pas une : un SVG, une archive
/// MHTML et un texte qui cite des balises restent en source.
#[must_use]
pub fn web_page(name: Option<&str>, bytes: &[u8]) -> Option<WebPage> {
    let extension = extension(&clean(name.unwrap_or_default()));
    if danger_of(&extension, kind_of(&extension, bytes), bytes) != Some(Danger::WebPage) {
        return None;
    }
    // Le même encodage que la source, jugé sur le même début.
    let encoding = encoding_of(&extension, bytes)?;
    let (start, _) = decode(encoding, &bytes[..bytes.len().min(MAX_BYTES)], true);
    if !is_page(&extension, &start) {
        return None;
    }
    const HEAVY: &str = "Cette page est trop lourde ou trop complexe.";
    if bytes.len() > MAX_PAGE {
        return Some(WebPage::refused(HEAVY));
    }
    let (raw, _) = decode(encoding, bytes, false);
    if !mailhtml::is_bounded(&raw) {
        return Some(WebPage::refused(HEAVY));
    }
    let cleaned = mailhtml::clean(&raw, mailhtml::Policy::default());
    let lower = raw.to_ascii_lowercase();
    let unstyled = lower.contains("<style") || lower.contains("stylesheet");
    drop((raw, lower));
    // La borne d'un corps de message, et la même coupe.
    let mut html = cleaned.html;
    let truncated = html.len() > mailcore::query::MAX_BODY_HTML;
    if truncated {
        html.truncate(html.floor_char_boundary(mailcore::query::MAX_BODY_HTML));
    }
    let body = mailhtml::blocks::blocks(&html);
    if body.is_empty() && !html.contains("<img") {
        return Some(WebPage::refused(
            "Cette page est vide sans ses scripts, qui ne sont jamais exécutés.",
        ));
    }
    Some(WebPage {
        html,
        body,
        blocked_images: cleaned.blocked_images,
        unstyled,
        truncated,
        refused: None,
    })
}

/// Vrai si une pièce est un dessin SVG, donc une image à montrer. Ses octets vont tels quels à l'enfant
/// de rendu, qui n'en lit que l'UTF-8.
#[must_use]
pub fn is_drawing(name: Option<&str>, bytes: &[u8]) -> bool {
    let extension = extension(&clean(name.unwrap_or_default()));
    danger_of(&extension, kind_of(&extension, bytes), bytes) == Some(Danger::WebPage)
        && std::str::from_utf8(bytes).is_ok_and(|it| {
            let text = it.strip_prefix('\u{feff}').unwrap_or(it);
            first_element(text).as_deref() == Some("svg")
        })
}

/// Vrai si le document **est** une page HTML : son nom le dit, ou il commence par une balise qui n'a
/// de sens que là. Dans les deux cas, un premier élément `<svg>` dit le contraire.
fn is_page(extension: &str, text: &str) -> bool {
    let first = first_element(text);
    if first.as_deref() == Some("svg") {
        return false;
    }
    match extension {
        "htm" | "html" | "shtml" | "xht" | "xhtml" => true,
        "svg" | "svgz" | "mht" | "mhtml" => false,
        _ => matches!(
            first.as_deref(),
            Some("html" | "head" | "title" | "meta" | "style" | "body" | "script")
        ),
    }
}

/// Le premier élément d'un document, passé ce qui peut le précéder ; `None` si du texte vient avant.
fn first_element(text: &str) -> Option<String> {
    let mut rest = text;
    loop {
        rest = rest.trim_start();
        rest = if let Some(comment) = rest.strip_prefix("<!--") {
            comment.split_once("-->")?.1
        } else if let Some(doctype) = rest.strip_prefix("<!") {
            // Le sous-ensemble interne d'un doctype porte lui-même des `>`.
            let end = doctype.find('>')?;
            match doctype.find('[') {
                Some(open) if open < end => {
                    let inside = &doctype[open..];
                    inside[inside.find(']')?..].split_once('>')?.1
                }
                _ => &doctype[end + 1..],
            }
        } else if let Some(instruction) = rest.strip_prefix("<?") {
            instruction.split_once('>')?.1
        } else {
            let name: String = rest
                .strip_prefix('<')?
                .chars()
                .take_while(|it| it.is_ascii_alphanumeric() || *it == ':')
                .take(32)
                .collect();
            let name = name.to_ascii_lowercase();
            // `<svg:svg>` est du SVG sous un préfixe.
            return Some(name.rsplit(':').next().unwrap_or_default().to_owned());
        };
    }
}

/// Recopie le texte ligne à ligne, borné et neutralisé.
///
/// `mailcore::source` fait le même travail pour les octets d'un message, et s'arrête aux contrôles
/// ASCII : c'est une source, montrée en l'état. Ici, le sens d'écriture compte aussi — « CVE-2021-42574 »
/// a montré ce qu'il fait lire dans du code.
fn lay_out(text: &str, out: &mut TextPreview) {
    let mut column = 0;
    let mut folded = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let newline = match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                true
            }
            '\n' | '\u{2028}' | '\u{2029}' => true,
            _ => false,
        };
        if newline || column >= MAX_LINE {
            if !newline && !folded {
                folded = true;
                out.folded += 1;
            }
            if out.lines >= MAX_LINES {
                // Une fin de ligne en toute fin de fichier ne cache rien.
                out.truncated |= !newline || chars.peek().is_some();
                return;
            }
            out.text.push('\n');
            out.lines += 1;
            column = 0;
            if newline {
                folded = false;
                continue;
            }
        }
        // Les liants invisibles restent : le persan et les émojis en ont besoin, et ils ne
        // déplacent rien.
        let hidden = is_bidi(c) || matches!(c, '\u{e0000}'..='\u{e007f}');
        if hidden || (c.is_control() && c != '\t') {
            let code = u32::from(c);
            let shown = if code < 0x100 {
                format!("\\x{code:02x}")
            } else {
                format!("\\u{{{code:x}}}")
            };
            column += shown.len();
            out.text.push_str(&shown);
            out.neutralised += 1;
        } else {
            out.text.push(c);
            column += 1;
        }
    }
}

/// L'encodage d'un texte, ou `None` si ces octets n'en sont pas un.
///
/// Un octet nul suffit à refuser, hors UTF-16 annoncé : aucun texte n'en porte, presque tout format
/// binaire si.
fn encoding_of(extension: &str, bytes: &[u8]) -> Option<Encoding> {
    let cut = bytes.len() > MAX_BYTES;
    let sample = &bytes[..bytes.len().min(MAX_BYTES)];
    let known = TEXTS.contains(&extension)
        || SCRIPTS.contains(&extension)
        || WEB_PAGES.contains(&extension);

    for (mark, encoding) in [
        (&b"\xff\xfe"[..], Encoding::Utf16Le),
        (b"\xfe\xff", Encoding::Utf16Be),
    ] {
        if sample.starts_with(mark) {
            let (text, invalid) = decode(encoding, sample, cut);
            let total = text.chars().count();
            return (!text.contains('\0')
                && few_controls(&text, 10)
                && (known || invalid * 100 <= total))
                .then_some(encoding);
        }
    }
    if sample.contains(&0) {
        return None;
    }

    match std::str::from_utf8(sample) {
        Ok(text) => return few_controls(text, 10).then_some(Encoding::Utf8),
        // Coupé au milieu d'un caractère par notre propre borne.
        Err(error) if cut && error.error_len().is_none() => {
            let text = std::str::from_utf8(&sample[..error.valid_up_to()]).unwrap_or_default();
            return few_controls(text, 10).then_some(Encoding::Utf8);
        }
        Err(_) if sample.starts_with(b"\xef\xbb\xbf") => return Some(Encoding::Utf8),
        Err(_) => {}
    }

    // Windows-1252 accepte presque tout : c'est au contenu de prouver qu'il est du texte.
    let (text, invalid) = decode(Encoding::Windows1252, sample, cut);
    let high = sample.iter().filter(|it| **it >= 0x80).count();
    let plausible = if known {
        few_controls(&text, 10)
    } else {
        invalid == 0 && few_controls(&text, 1) && high * 100 <= sample.len() * 30
    };
    plausible.then_some(Encoding::Windows1252)
}

/// Vrai si au plus `percent` % des caractères sont des contrôles sans rôle dans un texte. À 10 %,
/// quelques-uns passent toujours : dans un texte très court, un seul pèse déjà trop.
fn few_controls(text: &str, percent: usize) -> bool {
    let mut total = 0;
    let mut controls = 0;
    for c in text.chars() {
        total += 1;
        if c.is_control() && !matches!(c, '\t' | '\n' | '\r' | '\u{c}') {
            controls += 1;
        }
    }
    controls * 100 <= total * percent || (percent >= 10 && controls <= 8)
}

/// Décode, marque d'ordre des octets retirée, et compte ce qui n'a pas pu l'être.
///
/// `cut` : la fin est notre coupure, pas celle du fichier. Une séquence qui s'y arrête n'est alors
/// pas une erreur du fichier.
fn decode(encoding: Encoding, bytes: &[u8], cut: bool) -> (String, usize) {
    match encoding {
        Encoding::Utf8 => {
            let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
            let mut out = String::with_capacity(bytes.len());
            let mut invalid = 0;
            for chunk in bytes.utf8_chunks() {
                out.push_str(chunk.valid());
                if !chunk.invalid().is_empty() {
                    out.push('\u{fffd}');
                    invalid += 1;
                }
            }
            if cut && std::str::from_utf8(bytes).is_err_and(|it| it.error_len().is_none()) {
                out.pop();
                invalid -= 1;
            }
            (out, invalid)
        }
        Encoding::Utf16Le | Encoding::Utf16Be => {
            let (pairs, rest) = bytes.get(2..).unwrap_or_default().as_chunks::<2>();
            let units = pairs.iter().map(|pair| {
                if encoding == Encoding::Utf16Le {
                    u16::from_le_bytes(*pair)
                } else {
                    u16::from_be_bytes(*pair)
                }
            });
            let mut invalid = usize::from(!rest.is_empty() && !cut);
            let mut out = String::with_capacity(bytes.len() / 2);
            for unit in char::decode_utf16(units) {
                out.push(unit.unwrap_or_else(|_| {
                    invalid += 1;
                    '\u{fffd}'
                }));
            }
            // Une paire de substitution coupée en deux par notre borne.
            if cut && out.ends_with('\u{fffd}') {
                out.pop();
                invalid = invalid.saturating_sub(1);
            }
            (out, invalid)
        }
        Encoding::Windows1252 => {
            let mut invalid = 0;
            let out = bytes
                .iter()
                .map(|byte| match byte {
                    0x80..=0x9f => {
                        let c = WINDOWS_1252[usize::from(byte - 0x80)];
                        if c == '\u{fffd}' {
                            invalid += 1;
                        }
                        c
                    }
                    other => char::from(*other),
                })
                .collect();
            (out, invalid)
        }
    }
}

/// Les octets 0x80 à 0x9F de Windows-1252. Les cinq qui n'y sont pas définis donnent `U+FFFD`.
const WINDOWS_1252: [char; 32] = [
    '€', '\u{fffd}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{fffd}', 'Ž',
    '\u{fffd}', '\u{fffd}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{fffd}',
    'ž', 'Ÿ',
];

// ---------------------------------------------------------------------------------------------
// Les images embarquées
// ---------------------------------------------------------------------------------------------

/// Combien d'images embarquées sont lues pour un message.
pub const MAX_INLINE: usize = 40;

/// Combien de références distinctes sont examinées : la plupart des corps en ont moins de dix.
const MAX_REFERENCES: usize = 1_000;

/// Combien d'octets elles font au plus, ensemble.
pub const MAX_INLINE_BYTES: usize = 32 * 1024 * 1024;

/// Une pièce que le corps désigne par `cid:`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineWanted {
    /// Son rang dans `dto::Message::attachments`.
    pub part: usize,
    /// Son `Content-ID`, tel que la liste le donne.
    pub cid: String,
}

/// Les pièces que le HTML **assaini** montre en image, dans l'ordre du corps, chacune une fois.
///
/// Une référence sans pièce est ignorée, et de deux pièces au même identifiant la première gagne.
/// Le texte d'un message qui écrirait `src="cid:…"` en toutes lettres ferait au pire lire une de
/// ses propres pièces.
#[must_use]
pub fn inline_wanted(html: &str, attachments: &[mailapi::dto::Attachment]) -> Vec<InlineWanted> {
    const START: &str = "src=\"cid:";
    let mut wanted: Vec<InlineWanted> = Vec::new();
    // Une table, et la première des homonymes : un corps peut citer mille fois ce qu'il n'a pas, à
    // côté de mille pièces.
    let mut ranks = std::collections::HashMap::new();
    for (part, it) in attachments.iter().enumerate() {
        if let Some(cid) = it.content_id.as_deref() {
            ranks.entry(cid).or_insert(part);
        }
    }
    if ranks.is_empty() {
        return wanted;
    }
    let mut seen = std::collections::HashSet::new();
    for (at, _) in html.match_indices(START) {
        if wanted.len() >= MAX_INLINE || seen.len() >= MAX_REFERENCES {
            break;
        }
        let rest = &html[at + START.len()..];
        let Some(end) = rest.find('"') else { break };
        // L'assainisseur n'écrit qu'une entité possible dans un identifiant.
        let written = rest[..end].replace("&amp;", "&");
        if !seen.insert(written.clone()) {
            continue;
        }
        let found = ranks.get_key_value(written.as_str()).or_else(|| {
            let decoded = percent_decoded(&written)?;
            ranks.get_key_value(decoded.as_str())
        });
        if let Some((cid, part)) = found
            && !wanted.iter().any(|it| it.part == *part)
        {
            wanted.push(InlineWanted {
                part: *part,
                cid: (*cid).to_owned(),
            });
        }
    }
    wanted
}

/// Un identifiant sans ses `%XX`. `None` s'il en porte un faux.
fn percent_decoded(text: &str) -> Option<String> {
    let mut out = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let mut digit = || char::from(bytes.next()?).to_digit(16);
            let (high, low) = (digit()?, digit()?);
            out.push(u8::try_from(high * 16 + low).ok()?);
        } else {
            out.push(byte);
        }
    }
    String::from_utf8(out).ok()
}

/// Vrai si ces octets sont une image matricielle : rien d'autre n'est remis au rendu.
#[must_use]
pub fn is_image(bytes: &[u8]) -> bool {
    image_format(bytes).is_some()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn safe(name: &str) -> String {
        safe_file_name(Some(name))
    }

    #[test]
    fn an_ordinary_name_is_left_alone() {
        // Le contrôle de tous les tests qui suivent : une règle trop large abîmerait ceux-ci.
        for name in [
            "FA2608-0092.pdf",
            "Rapport été 2026.docx",
            "archive.tar.gz",
            "Capture d'écran (3).png",
            "console.txt",
            "COM10.log",
            "auxiliaire.csv",
            "契約書.pdf",
            "sans extension",
        ] {
            assert_eq!(safe(name), name);
        }
    }

    #[test]
    fn a_name_never_leaves_its_directory() {
        for (hostile, expected) in [
            ("../../.ssh/authorized_keys", "authorized_keys"),
            (r"C:\Windows\system32\evil.dll", "evil.dll"),
            (r"\\serveur\partage\x.txt", "x.txt"),
            ("..", FALLBACK),
            ("../..", FALLBACK),
            ("", FALLBACK),
            (" . . ", FALLBACK),
            ("/", FALLBACK),
            ("notes.txt:cache.exe", "notes.txt_cache.exe"),
            ("C:x.txt", "C_x.txt"),
            (".bashrc", "bashrc"),
        ] {
            assert_eq!(safe(hostile), expected, "{hostile:?}");
        }
        assert_eq!(safe_file_name(None), FALLBACK);
    }

    #[test]
    fn a_name_reads_as_it_is_written() {
        // Affiché tel quel, le premier se lit « factureexe.pdf ».
        assert_eq!(safe("facture\u{202e}fdp.exe"), "facturefdp.exe");
        assert_eq!(safe("a\u{200b}b\u{2066}c\u{feff}.txt"), "abc.txt");
        // L'extension poussée hors de la vue par des espaces, insécables comprises.
        let spaced = format!("facture.pdf{}.exe", " \u{a0}".repeat(80));
        assert_eq!(safe(&spaced), "facture.pdf.exe");
        assert_eq!(safe("a\nb\u{1b}[2J\0.txt"), "a b_[2J_.txt");
        // Windows retire ces fins en silence : le nom écrit doit être celui qu'on a jugé.
        assert_eq!(safe("x.exe. . "), "x.exe");
    }

    #[test]
    fn a_device_name_is_defused_whatever_its_shape() {
        for name in [
            "CON",
            "nul",
            "Aux.txt",
            "nul.tar.gz",
            "con .txt",
            "COM1",
            "lpt9.pdf",
            "COM¹.txt",
            "CONOUT$",
            "desktop.ini",
            "Autorun.inf",
        ] {
            let safe = safe(name);
            assert!(safe.starts_with('_'), "{name:?} → {safe:?}");
        }
    }

    #[test]
    fn a_file_the_explorer_reads_by_itself_loses_that_power() {
        assert_eq!(safe("Facture.lnk"), "Facture.lnk.txt");
        assert_eq!(safe("x.SCF"), "x.SCF.txt");
        assert_eq!(safe("a.library-ms"), "a.library-ms.txt");
        assert_eq!(safe("a.deskthemepack"), "a.deskthemepack.txt");
        // Et le danger reste dit, d'après le nom d'origine.
        assert_eq!(
            classify(Some("a.url"), b"[InternetShortcut]").danger,
            Some(Danger::Shortcut)
        );
    }

    #[test]
    fn a_long_name_keeps_its_real_extension() {
        let long = safe(&format!("{}.exe", "é".repeat(400)));
        assert!(long.ends_with("é.exe"), "{long}");
        assert!(long.len() <= MAX_STEM + 1 + MAX_EXTENSION, "{}", long.len());
        let endless = safe(&"a".repeat(5_000));
        assert_eq!(endless.len(), MAX_STEM);
    }

    #[test]
    fn whatever_comes_in_the_name_that_goes_out_is_writable() {
        // La propriété, sur des noms fabriqués avec tout ce qui fait mal, trois par trois.
        let bits = [
            "a",
            ".",
            " ",
            "..",
            "/",
            "\\",
            ":",
            "CON",
            "nul",
            ".exe",
            ".lnk",
            "\u{202e}",
            "\0",
            "é",
            "\n",
            "*",
            "desktop.ini",
            "\u{3000}",
            "-",
        ];
        for a in bits {
            for b in bits {
                for c in bits {
                    let long = "x".repeat(MAX_STEM - 1);
                    for name in [format!("{a}{b}{c}"), format!("{long}{a}{b}{c}")] {
                        let safe = safe(&name);
                        assert!(!safe.is_empty());
                        assert!(!is_reserved(&safe), "{name:?} → {safe:?}");
                        assert_eq!(trim(&safe), safe, "{name:?}");
                        assert!(
                            !safe.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|']),
                            "{name:?} → {safe:?}"
                        );
                        assert!(
                            !safe.chars().any(|c| c.is_control() || is_invisible(c)),
                            "{name:?} → {safe:?}"
                        );
                        assert!(safe.len() <= MAX_STEM + MAX_EXTENSION + 6, "{safe:?}");
                        assert_eq!(
                            super::safe_file_name(Some(&safe)),
                            safe,
                            "instable : {name:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn saving_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"a moi").unwrap();
        // Un répertoire du même nom ne doit pas arrêter la recherche.
        std::fs::create_dir(dir.path().join("a (2).txt")).unwrap();

        let saved = save(dir.path(), Some("../a.txt"), b"recu").unwrap();
        assert_eq!(saved.path, dir.path().join("a (3).txt"));
        assert_eq!(std::fs::read(&saved.path).unwrap(), b"recu");
        assert_eq!(std::fs::read(dir.path().join("a.txt")).unwrap(), b"a moi");

        let bare = save(dir.path(), Some("sans"), b"1").unwrap();
        let again = save(dir.path(), Some("sans"), b"2").unwrap();
        assert_eq!(bare.path, dir.path().join("sans"));
        assert_eq!(again.path, dir.path().join("sans (2)"));
    }

    fn save(dir: &Path, name: Option<&str>, bytes: &[u8]) -> std::io::Result<Saved> {
        super::save(&Drafts::default(), dir, name, bytes)
    }

    #[test]
    fn closing_removes_our_partial_file_and_no_other() {
        let dir = tempfile::tempdir().unwrap();
        // Au motif près le nôtre, et pourtant pas à nous.
        let stranger = format!("mailcore-{}-999999.partiel", std::process::id());
        std::fs::write(dir.path().join(&stranger), b"a moi").unwrap();
        let drafts = Drafts::default();
        let ours = Partial::write(&drafts, dir.path(), b"contenu").unwrap();
        assert_eq!(names(dir.path()).len(), 2);
        drafts.abandon();
        assert_eq!(names(dir.path()), [&*stranger]);
        // Le fil qui écrivait encore ne peut plus rien publier, ni rien commencer.
        assert!(ours.publish(Some("a.txt")).is_err());
        assert!(super::save(&drafts, dir.path(), Some("b.txt"), b"x").is_err());
        assert_eq!(names(dir.path()), [&*stranger]);
        // Une pièce finie n'est plus dans la liste : la fermeture n'y touche pas.
        let drafts = Drafts::default();
        super::save(&drafts, dir.path(), Some("fini.txt"), b"x").unwrap();
        assert!(drafts.open().paths.is_empty());
        drafts.abandon();
        assert_eq!(names(dir.path()), ["fini.txt", &stranger]);
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|it| it.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_volume_without_links_does_not_overwrite_either() {
        let dir = tempfile::tempdir().unwrap();
        let [from, to] = ["x.partiel", "a.txt"].map(|it| dir.path().join(it));
        std::fs::write(&from, b"recu").unwrap();
        std::fs::write(&to, b"a moi").unwrap();
        let refused = move_to_free_name(&from, &to).unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&to).unwrap(), b"a moi");
        std::fs::remove_file(&to).unwrap();
        move_to_free_name(&from, &to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"recu");
        assert_eq!(names(dir.path()), ["a.txt"]);
    }

    #[test]
    fn an_interrupted_save_never_looks_finished() {
        let dir = tempfile::tempdir().unwrap();
        // Arrêtée après le dernier octet et avant son nom : le pire moment.
        let drafts = Drafts::default();
        let partial = Partial::write(&drafts, dir.path(), b"contenu").unwrap();
        let left = names(dir.path());
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(left[0].ends_with(".partiel"), "{left:?}");
        // L'application tuée n'efface rien : la suivante n'y touche pas, et prend le bon nom.
        std::mem::forget(partial);
        let saved = save(dir.path(), Some("a.txt"), b"autre").unwrap();
        assert_eq!(saved.path, dir.path().join("a.txt"));
        assert_eq!(names(dir.path()), ["a.txt", &left[0]]);
        // Lâchée, elle s'efface.
        drop(Partial::write(&drafts, dir.path(), b"contenu").unwrap());
        assert_eq!(names(dir.path()).len(), 2);
    }

    #[test]
    fn saving_where_nothing_can_be_written_says_so() {
        let dir = tempfile::tempdir().unwrap();
        assert!(save(&dir.path().join("absent"), Some("a.txt"), b"x").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn a_saved_file_carries_the_mark_of_the_web() {
        let dir = tempfile::tempdir().unwrap();
        let saved = save(dir.path(), Some("a.txt"), b"contenu").unwrap();
        assert!(saved.marked);
        let mut stream = saved.path.clone().into_os_string();
        stream.push(":Zone.Identifier");
        let mark = std::fs::read_to_string(stream).unwrap();
        assert!(mark.contains("ZoneId=3"), "{mark}");
        // Le contenu, lui, n'a pas bougé.
        assert_eq!(std::fs::read(&saved.path).unwrap(), b"contenu");
    }

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    fn bmp() -> Vec<u8> {
        let mut bytes = b"BM\x40\0\0\0\0\0\0\0\x36\0\0\0\x28\0\0\0".to_vec();
        bytes.extend_from_slice(&[0; 40]);
        bytes
    }

    #[test]
    fn the_kind_comes_from_the_bytes_and_not_from_the_name() {
        let text = Kind::Text { markup: false };
        for (name, bytes, expected) in [
            ("a.png", PNG, Kind::Image(ImageFormat::Png)),
            ("a.pdf", PNG, Kind::Image(ImageFormat::Png)),
            (
                "a.jpg",
                b"\xff\xd8\xff\xe0\0",
                Kind::Image(ImageFormat::Jpeg),
            ),
            ("a.gif", b"GIF89a\x01\0", Kind::Image(ImageFormat::Gif)),
            (
                "a.webp",
                b"RIFF\x10\0\0\0WEBPVP8 ",
                Kind::Image(ImageFormat::WebP),
            ),
            ("a.bmp", &bmp(), Kind::Image(ImageFormat::Bmp)),
            ("a.png", b"%PDF-1.7\n", Kind::Pdf),
            ("a.png", b"simplement du texte", text),
            ("a", b"BMW et compagnie, un texte ordinaire", text),
            ("a.csv", b"nom;prix\r\ncaf\xe9;2\r\n", text),
            ("a.ics", b"BEGIN:VCALENDAR\r\n", text),
            ("a.eml", b"From: a@exemple.invalid\r\n\r\nbonjour", text),
            ("vide.txt", b"", text),
            ("a.txt", b"\0\x01\x02binaire", Kind::Other),
            ("a.docx", b"PK\x03\x04\x14\0\0\0", Kind::Other),
            ("a.rtf", b"{\\rtf1 bonjour}", Kind::Other),
            // Des octets hauts sans un nul ni un contrôle : un fichier compressé, pas du texte.
            ("a", &[0xb7; 200], Kind::Other),
        ] {
            assert_eq!(classify(Some(name), bytes).kind, expected, "{name}");
        }
    }

    #[test]
    fn html_and_svg_never_open_from_here() {
        for (name, bytes) in [
            ("a.html", &b"<p>bonjour"[..]),
            (
                "logo.svg",
                b"<svg xmlns='http://www.w3.org/2000/svg'><script/></svg>",
            ),
            (
                "photo.png",
                b"<?xml version='1.0'?><!-- x --><SVG onload='x()'>",
            ),
            ("notes.txt", b"\xff\xfe<\0h\0t\0m\0l\0>\0"),
        ] {
            let class = classify(Some(name), bytes);
            assert_eq!(class.kind, Kind::Text { markup: true }, "{name}");
            assert_eq!(class.danger, Some(Danger::WebPage), "{name}");
            assert!(!class.can_open, "{name}");
        }
    }

    #[test]
    fn a_program_is_dangerous_by_its_bytes_or_by_its_name() {
        for (name, bytes, expected) in [
            ("photo.png", &b"MZ\x90\0\x03\0"[..], Danger::Program),
            ("facture.pdf", b"\x7fELF\x02\x01\x01\0", Danger::Program),
            ("a.txt", b"#!/bin/sh\nrm -rf /", Danger::Script),
            ("a.bat", b"@echo off", Danger::Script),
            ("a.PS1", b"Get-Item", Danger::Script),
            ("a.js", b"alert(1)", Danger::Script),
            ("facture.pdf.exe", b"n'importe quoi", Danger::Program),
            // Ce que Windows écrirait, pas ce qui est affiché.
            ("facture.exe. ", b"n'importe quoi", Danger::Program),
            ("a\u{202e}gnp.scr", PNG, Danger::Program),
            ("a.iso", b"\0\0", Danger::DiskImage),
            ("a.docm", b"PK\x03\x04", Danger::Macros),
            (
                "a.docx",
                b"PK\x03\x04\0\0word/vbaProject.bin",
                Danger::Macros,
            ),
            ("a", b"\x4c\0\0\0\x01\x14\x02\0", Danger::Shortcut),
        ] {
            let class = classify(Some(name), bytes);
            assert_eq!(class.danger, Some(expected), "{name:?}");
            assert!(!class.can_open, "{name:?}");
        }
    }

    #[test]
    fn only_what_is_what_it_says_can_be_opened() {
        for (name, bytes, expected) in [
            ("a.png", PNG, true),
            ("a.pdf", &b"%PDF-1.4"[..], true),
            ("a.txt", b"bonjour", true),
            // Aucun danger connu, et pas d'ouverture pour autant : l'extension ment ou manque.
            ("a.pdf", PNG, false),
            ("a", b"%PDF-1.4", false),
            ("a.docx", b"PK\x03\x04", false),
            ("a.csv", b"=cmd|'/c calc'!A1", false),
        ] {
            let class = classify(Some(name), bytes);
            assert_eq!(class.can_open, expected, "{name}");
            assert_eq!(class.danger, None, "{name}");
        }
    }

    #[test]
    fn only_a_web_page_is_laid_out() {
        const SVG: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\"><text>a</text></svg>";
        let page = |name: &str, text: &str| web_page(Some(name), text.as_bytes()).is_some();
        for (name, text) in [
            ("a.html", "<h1>a</h1>"),
            ("a.htm", "bonjour, sans une balise"),
            (
                "a.xhtml",
                "<?xml version=\"1.0\"?><html><body>a</body></html>",
            ),
            (
                "a.txt",
                "\n<!-- b --><!DOCTYPE html><title>a</title><html><p>a</p>",
            ),
            (
                "a.html",
                "<!DOCTYPE html [<!ENTITY a \">\">]><html><p>a</p></html>",
            ),
            // Un dessin dans une page n'en fait pas un dessin.
            (
                "a.html",
                &format!("<html><body><p>a</p>{SVG}</body></html>"),
            ),
        ] {
            assert!(page(name, text), "{name} : {text}");
        }
        for (name, text) in [
            ("a.svg", SVG),
            ("a.svg", "<html><p>a</p></html>"),
            // Un SVG qui se dit page.
            ("a.html", SVG),
            (
                "a.html",
                &format!(
                    "\u{feff} <?xml version=\"1.0\"?><!-- c -->\n<!DOCTYPE svg PUBLIC \"a\" \"b\">{SVG}"
                ),
            ),
            (
                "a.html",
                "<!DOCTYPE svg [<!ENTITY a \"<html>\">]><svg><p>a</p></svg>",
            ),
            ("a.html", "<S:SVG><p>a</p></S:SVG>"),
            (
                "a.mht",
                "From: a\nContent-Type: text/html\n\n<html><p>a</p></html>",
            ),
            ("a.eml", "Subject: a\n\n<html><p>a</p></html>"),
            ("a.txt", "Écrire <html> puis <body>."),
            ("a.txt", "rien"),
        ] {
            assert!(!page(name, text), "{name} : {text}");
        }
        assert_eq!(web_page(Some("a.html"), b"MZ\x90\0"), None);
    }

    #[test]
    fn a_drawing_is_told_by_its_first_element() {
        for (name, text, expected) in [
            ("a.svg", "<svg/>", true),
            (
                "a.html",
                "\u{feff}<?xml version=\"1.0\"?><!-- b -->\n<svg/>",
                true,
            ),
            ("a.svg", "<html><svg/></html>", false),
            ("a.svg", "du texte", false),
            // Le nom d'un programme l'emporte sur ce qu'il contient.
            ("a.svg.exe", "<svg/>", false),
        ] {
            assert_eq!(
                is_drawing(Some(name), text.as_bytes()),
                expected,
                "{name} : {text}"
            );
        }
    }

    #[test]
    fn a_web_page_loses_its_scripts_its_forms_and_everything_remote() {
        let raw = "<html><head><base href=\"https://loin.example/\">\
                   <link rel=stylesheet href=\"https://loin.example/a.css\">\
                   <meta http-equiv=refresh content=\"0;url=https://loin.example/\"></head>\
                   <body onload=\"alert(1)\"><script>alert('jamais')</script><h1>Maquette</h1>\
                   <form action=\"https://loin.example/vol\"><input name=mdp type=password>\
                   <button>Entrer</button></form><iframe src=\"https://loin.example/f\"></iframe>\
                   <img src=\"https://loin.example/p.png\" alt=photo><img src=\"cid:photo@exemple\">\
                   <div style=\"background:url(https://loin.example/b.png);color:red\">fin</div></body></html>";
        let page = web_page(Some("maquette.html"), raw.as_bytes()).unwrap();
        for gone in [
            "script",
            "alert",
            "onload",
            "loin.example",
            "<form",
            "<input",
            "password",
            "iframe",
            "http-equiv",
            "cid:",
            "url(",
        ] {
            // Le contrôle : c'était dans la pièce.
            assert!(raw.contains(gone), "{gone}");
            assert!(!page.html.contains(gone), "{gone} : {}", page.html);
        }
        assert!(page.html.contains("<h1>Maquette</h1>") && page.html.contains("fin"));
        assert_eq!((page.blocked_images, page.refused), (1, None));
        assert!(page.unstyled);
        let plain = web_page(Some("a.html"), b"<p style=\"color:red\">a</p>").unwrap();
        assert!(!plain.unstyled && plain.html.contains("color:red"));
    }

    #[test]
    fn a_web_page_is_read_in_the_encoding_of_its_source() {
        let utf16 = |text: &str| -> Vec<u8> {
            let units = text.encode_utf16().flat_map(u16::to_le_bytes);
            [0xff, 0xfe].into_iter().chain(units).collect()
        };
        let text = "<html><p>\u{e9}t\u{e9}</p></html>";
        for bytes in [
            text.as_bytes().to_vec(),
            text.chars().map(|it| it as u8).collect(),
            utf16(text),
        ] {
            let page = web_page(Some("a.html"), &bytes).unwrap();
            assert!(page.html.contains("\u{e9}t\u{e9}"), "{}", page.html);
            let source = text_preview(Some("a.html"), &bytes).unwrap();
            assert!(source.text.contains("\u{e9}t\u{e9}"));
        }
        // Loin du début aussi : la source s'arrête à un mégaoctet, pas la page.
        let long = format!("<p>{}</p><p>fin</p>", "mot ".repeat(MAX_BYTES / 3));
        let page = web_page(Some("a.html"), long.as_bytes()).unwrap();
        assert!(page.html.contains("fin") && !page.truncated);
    }

    #[test]
    fn a_page_too_heavy_or_empty_says_why() {
        let deep = "<div>".repeat(5_000) + "a";
        let heavy = "a".repeat(MAX_PAGE + 1);
        let empty = "<html><body><div id=app></div><script>go()</script></body></html>";
        for raw in [deep.as_str(), &heavy, empty] {
            let page = web_page(Some("a.html"), raw.as_bytes()).unwrap();
            assert!(page.refused.is_some() && page.html.is_empty());
        }
        let long = format!(
            "<p>{}</p>",
            "é".repeat(mailcore::query::MAX_BODY_HTML / 2 + 9)
        );
        let page = web_page(Some("a.html"), long.as_bytes()).unwrap();
        assert!(page.truncated && page.refused.is_none());
        assert!(page.html.len() <= mailcore::query::MAX_BODY_HTML);
    }

    fn preview(bytes: &[u8]) -> TextPreview {
        text_preview(Some("a.txt"), bytes).unwrap()
    }

    #[test]
    fn a_plain_text_comes_out_unchanged_and_without_a_note() {
        // Le contrôle négatif de la neutralisation : tabulations, fins de ligne Windows, émojis.
        let it = preview("un\tdeux\r\ntrois « été » 👩‍💻\r\n".as_bytes());
        assert_eq!(it.text, "un\tdeux\ntrois « été » 👩‍💻\n");
        assert_eq!(it.encoding, Encoding::Utf8);
        assert_eq!(it.note(), None);
    }

    #[test]
    fn the_three_encodings_are_recognised() {
        let utf16 = |to: fn(u16) -> [u8; 2]| -> Vec<u8> {
            "\u{feff}été 👍".encode_utf16().flat_map(to).collect()
        };
        for (bytes, encoding) in [
            (utf16(u16::to_le_bytes), Encoding::Utf16Le),
            (utf16(u16::to_be_bytes), Encoding::Utf16Be),
            ("\u{feff}été 👍".as_bytes().to_vec(), Encoding::Utf8),
        ] {
            let it = preview(&bytes);
            assert_eq!((it.text.as_str(), it.encoding), ("été 👍", encoding));
        }
        let it = preview(b"\xe9t\xe9 \x80 \x9cuf");
        assert_eq!(
            (it.text.as_str(), it.encoding),
            ("été € œuf", Encoding::Windows1252)
        );
    }

    #[test]
    fn broken_encodings_are_counted_and_never_panic() {
        // Un substitut seul et un octet orphelin.
        let it = preview(b"\xff\xfea\0\x00\xd8b\0c");
        assert_eq!((it.text.as_str(), it.invalid), ("a\u{fffd}b", 2));
        let it = preview(b"\xef\xbb\xbfa\xffb");
        assert_eq!((it.text.as_str(), it.invalid), ("a\u{fffd}b", 1));
        assert!(it.note().unwrap().contains("illisible"));
        for bytes in [&b"\xff\xfe"[..], b"\xfe\xff\x00", b"\xef\xbb\xbf", b"\xff"] {
            let _ = text_preview(Some("a.txt"), bytes);
            let _ = classify(Some("a.txt"), bytes);
        }
    }

    #[test]
    fn nothing_in_the_text_acts_on_the_display() {
        let it = preview("a\u{202e}b\u{1b}[2Jc\u{2066}d\u{85}e".as_bytes());
        assert_eq!(it.text, "a\\u{202e}b\\x1b[2Jc\\u{2066}d\\x85e");
        assert_eq!(it.neutralised, 4);
        // Un retour chariot seul est une fin de ligne, pas de quoi réécrire par-dessus.
        assert_eq!(preview(b"vrai\rfaux").text, "vrai\nfaux");
    }

    #[test]
    fn a_huge_text_is_cut_and_says_so() {
        let it = preview("ligne\n".repeat(MAX_LINES + 10).as_bytes());
        assert_eq!(it.lines, MAX_LINES);
        assert_eq!(it.text.lines().count(), MAX_LINES);
        assert!(it.note().unwrap().contains("limité"));
        // Exactement à la limite : rien ne manque, donc rien n'est annoncé.
        let it = preview("ligne\n".repeat(MAX_LINES).as_bytes());
        assert!(!it.truncated);

        // Une seule ligne d'un mégaoctet : repliée, sans rien perdre.
        let it = preview(&vec![b'x'; 100_000]);
        assert_eq!((it.folded, it.truncated), (1, false));
        assert!(it.text.lines().all(|line| line.len() <= MAX_LINE));
        assert_eq!(it.text.matches('x').count(), 100_000);
    }

    #[test]
    fn our_own_cut_is_not_blamed_on_the_file() {
        // La borne tombe au milieu d'un « é », puis au milieu d'une paire de substitution.
        let mut bytes = vec![b'a'];
        bytes.extend("é".repeat(MAX_BYTES).as_bytes());
        let it = preview(&bytes);
        assert_eq!(
            (it.encoding, it.invalid, it.truncated),
            (Encoding::Utf8, 0, true)
        );

        let mut bytes = b"\xff\xfe".to_vec();
        bytes.extend(
            "👍"
                .repeat(MAX_BYTES / 2)
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        );
        let it = preview(&bytes);
        assert_eq!((it.encoding, it.invalid), (Encoding::Utf16Le, 0));
    }

    fn attachment(content_id: Option<&str>) -> mailapi::dto::Attachment {
        mailapi::dto::Attachment {
            name: None,
            mime: "image/png".to_owned(),
            size: 1,
            content_id: content_id.map(str::to_owned),
        }
    }

    #[test]
    fn the_body_names_its_images_and_gets_their_ranks() {
        let listed = [
            attachment(None),
            attachment(Some("b@x")),
            attachment(Some("a&b")),
            attachment(Some("b@x")),
            attachment(Some("jamais-cité")),
        ];
        let html = r#"<img src="cid:a&amp;b"><img src="cid:b%40x"><img src="cid:b@x">
            <img src="cid:absent"><img src="cid:%zz"><img src="cid:"#;
        let wanted = inline_wanted(html, &listed);
        let ranks: Vec<(usize, &str)> = wanted.iter().map(|it| (it.part, &*it.cid)).collect();
        // Dans l'ordre du corps, la première des deux homonymes, une seule fois.
        assert_eq!(ranks, [(2, "a&b"), (1, "b@x")]);
        assert!(inline_wanted("<p>rien</p>", &listed).is_empty());
    }

    #[test]
    fn a_body_cannot_ask_for_more_images_than_the_limit() {
        let listed: Vec<_> = (0..100)
            .map(|it| attachment(Some(&format!("i{it}"))))
            .collect();
        let html: String = (0..100)
            .map(|it| format!(r#"<img src="cid:i{it}">"#))
            .collect();
        assert_eq!(inline_wanted(&html, &listed).len(), MAX_INLINE);
        // Ni en faire examiner sans fin : la bonne, derrière trop de fausses, n'est plus cherchée.
        let behind = |others: usize| {
            let html: String = (0..others)
                .map(|it| format!(r#"<img src="cid:faux{it}">"#))
                .chain([r#"<img src="cid:i0">"#.to_owned()])
                .collect();
            inline_wanted(&html, &listed).len()
        };
        assert_eq!(behind(MAX_REFERENCES - 1), 1);
        assert_eq!(behind(MAX_REFERENCES), 0);
    }
}
