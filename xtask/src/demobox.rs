//! La boîte d'essai : des messages **inventés**, écrits comme un profil Thunderbird pour que
//! `mail import` les lise. Aucune donnée réelle, des adresses en `.invalid`, des dates fixes —
//! deux captures à des jours différents se comparent.
//!
//! Elle réunit ce qui met l'affichage à l'épreuve : HTML en tables, images embarquées et
//! distantes, pièces jointes de chaque sorte, noms de fichiers hostiles, image corrompue.

use std::fmt::Write as _;

use anyhow::{Context, Result};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use camino::Utf8Path;
use image::{ImageFormat, Rgb, RgbImage};

/// La date du message le plus récent : le 15 décembre 2026 à 17 h UTC.
const NEWEST: i64 = 1_797_354_000;

/// Le destinataire de tout ce courrier.
const ME: &str = "Dominique <dominique@exemple.invalid>";

/// Une partie jointe.
struct Part {
    mime: &'static str,
    name: String,
    /// `Content-ID`, pour une image appelée par le HTML.
    cid: Option<&'static str>,
    bytes: Vec<u8>,
}

impl Part {
    fn file(mime: &'static str, name: impl Into<String>, bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            mime,
            name: name.into(),
            cid: None,
            bytes: bytes.into(),
        }
    }
}

/// Un message de la boîte.
struct Mail {
    from: &'static str,
    subject: String,
    text: String,
    html: Option<String>,
    parts: Vec<Part>,
    unread: bool,
    id: &'static str,
    reply_to: Option<&'static str>,
}

impl Mail {
    fn new(
        id: &'static str,
        from: &'static str,
        subject: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        Self {
            from,
            subject: subject.into(),
            text: text.into(),
            html: None,
            parts: Vec::new(),
            unread: false,
            id,
            reply_to: None,
        }
    }

    fn html(mut self, html: impl Into<String>) -> Self {
        self.html = Some(html.into());
        self
    }

    fn with(mut self, part: Part) -> Self {
        self.parts.push(part);
        self
    }

    fn unread(mut self) -> Self {
        self.unread = true;
        self
    }

    fn replying(mut self, to: &'static str) -> Self {
        self.reply_to = Some(to);
        self
    }
}

/// Une page jointe : des couleurs, un lien, et ce qui ne doit pas paraître — un script, un
/// formulaire, une image distante.
const PAGE: &str = r##"<!DOCTYPE html>
<html><head><meta charset="utf-8"><title>Maquette</title></head>
<body style="margin:0;font-family:Arial,sans-serif">
<table width="100%" cellpadding="24" cellspacing="0" bgcolor="#2f5d50"><tr><td>
<h1 style="color:#ffffff;margin:0">Maquette d'accueil</h1>
<p style="color:#cfe3da">Troisième version, décembre</p></td></tr></table>
<table width="100%" cellpadding="18" cellspacing="0"><tr>
<td width="50%" bgcolor="#f2efe8" valign="top"><h2 style="color:#8a4b2a">Atelier</h2>
<p>Les horaires, le plan et la prise de rendez-vous.</p></td>
<td width="50%" bgcolor="#e3ecf4" valign="top"><h2 style="color:#2a4f8a">Galerie</h2>
<p>Douze images, puis <a href="https://plume.invalid/galerie">toute la galerie</a>.</p></td>
</tr></table>
<p style="padding:0 18px"><img src="https://plume.invalid/photo.jpg" width="220" height="60" alt="Photo de l'atelier"></p>
<form action="https://plume.invalid/connexion"><input name="mdp" type="password"><button>Entrer</button></form>
<script>alert('jamais')</script>
</body></html>
"##;

/// Une image de synthèse : un dégradé et un disque, pour voir l'échelle et le cadrage.
fn picture(width: u32, height: u32, hue: [u8; 3], format: ImageFormat) -> Result<Vec<u8>> {
    let radius = i64::from(height / 3);
    let image = RgbImage::from_fn(width, height, |x, y| {
        let (dx, dy) = (
            i64::from(x) - i64::from(width / 2),
            i64::from(y) - i64::from(height / 2),
        );
        if dx * dx + dy * dy < radius * radius {
            return Rgb([250, 245, 230]);
        }
        let shade = |base: u8| {
            let mix = u32::from(base) * (width + height - x - y / 2) / (width + height);
            u8::try_from(mix.min(255)).unwrap_or(u8::MAX)
        };
        Rgb([shade(hue[0]), shade(hue[1]), shade(hue[2])])
    });
    let mut out = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut out, format)
        .with_context(|| format!("encodage {format:?}"))?;
    Ok(out.into_inner())
}

/// Un PDF d'une page, sa table `xref` calculée.
fn pdf(lines: &[&str]) -> Vec<u8> {
    let mut content = String::from("BT /F1 14 Tf 60 780 Td 20 TL\n");
    for line in lines {
        let _ = writeln!(content, "({line}) Tj T*");
    }
    content.push_str("ET\n");
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_owned(),
        format!(
            "<< /Length {} >>\nstream\n{content}endstream",
            content.len()
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
    ];
    let mut out = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    for (rank, object) in objects.iter().enumerate() {
        offsets.push(out.len());
        let _ = write!(out, "{} 0 obj\n{object}\nendobj\n", rank + 1);
    }
    let xref = out.len();
    let _ = write!(out, "xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
    for offset in offsets {
        let _ = writeln!(out, "{offset:010} 00000 n ");
    }
    let _ = write!(
        out,
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
        objects.len() + 1
    );
    out.into_bytes()
}

/// La lettre d'information : tables imbriquées, cartes colorées, boutons.
fn newsletter() -> String {
    let card = |color: &str, title: &str, text: &str| {
        format!(
            r##"<td width="33%" valign="top" style="padding:6px">
<table width="100%" cellpadding="12" cellspacing="0" bgcolor="{color}" style="border-radius:8px">
<tr><td><h3 style="margin:0;color:#ffffff">{title}</h3>
<p style="color:#ffffff">{text}</p>
<table cellpadding="8" bgcolor="#ffffff"><tr><td><a href="https://jardin.invalid/{title}" style="color:{color};text-decoration:none"><b>Découvrir</b></a></td></tr></table>
</td></tr></table></td>"##
        )
    };
    format!(
        r##"<html><head><style>body{{font-family:Arial,sans-serif}} h1{{font-size:28px}}</style></head>
<body bgcolor="#f2efe8" style="margin:0">
<table width="100%" cellpadding="0" cellspacing="0" bgcolor="#f2efe8"><tr><td align="center">
<table width="600" cellpadding="0" cellspacing="0" bgcolor="#ffffff">
<tr><td bgcolor="#2f5d50" style="padding:28px" align="center"><h1 style="color:#ffffff;margin:0">Le Potager du mois</h1>
<p style="color:#cfe3da">Numéro 12 — décembre</p></td></tr>
<tr><td style="padding:20px"><p>Bonjour Dominique, voici ce qui pousse en hiver : mâche, poireaux et choux frisés.</p></td></tr>
<tr><td style="padding:10px"><table width="100%" cellpadding="0" cellspacing="0"><tr>{}{}{}</tr></table></td></tr>
<tr><td bgcolor="#eeeeee" style="padding:14px;font-size:11px;color:#777777" align="center">Vous recevez cette lettre parce que vous vous êtes inscrit.
<a href="https://jardin.invalid/desinscription">Se désinscrire</a></td></tr>
</table></td></tr></table></body></html>"##,
        card("#c0563f", "Semis", "Les fèves se sèment dès maintenant."),
        card("#3f6fc0", "Outils", "Affûter la bêche avant le gel."),
        card("#8a5a9e", "Recette", "Velouté de potimarron."),
    )
}

/// Le reçu de commande : un tableau de lignes et un total.
fn receipt() -> String {
    let rows: String = [
        ("Carnet relié A5", 2, "18,00"),
        ("Stylo plume", 1, "32,50"),
        ("Encre bleu nuit 50 ml", 3, "27,00"),
        ("Frais de port", 1, "4,90"),
    ]
    .iter()
    .map(|(item, count, price)| {
        format!(
            r#"<tr><td style="border-bottom:1px solid #ddd">{item}</td><td align="center" style="border-bottom:1px solid #ddd">{count}</td><td align="right" style="border-bottom:1px solid #ddd">{price} €</td></tr>"#
        )
    })
    .collect();
    format!(
        r##"<html><body style="font-family:Helvetica,sans-serif;color:#222">
<h2 style="color:#1b5eb8">Merci pour votre commande n° 2026-0481</h2>
<p>Bonjour Dominique, votre colis partira demain.</p>
<table width="480" cellpadding="8" cellspacing="0">
<tr bgcolor="#1b5eb8"><th align="left" style="color:#fff">Article</th><th style="color:#fff">Qté</th><th align="right" style="color:#fff">Prix</th></tr>
{rows}
<tr><td colspan="2" align="right"><b>Total TTC</b></td><td align="right"><b>82,40 €</b></td></tr>
</table>
<p style="font-size:12px;color:#888">Papeterie des Lilas — 12 rue des Lilas, 69000 Lyon</p></body></html>"##
    )
}

/// Un tableau plus large que tout volet : il doit défiler, sans emporter le lecteur.
fn wide() -> String {
    let cells = |row: usize| -> String {
        (1..=14)
            .map(|column| {
                format!("<td width=\"100\" bgcolor=\"#e8eef7\">Mesure {row}.{column}</td>")
            })
            .collect()
    };
    let rows: String = (1..=12)
        .map(|row| format!("<tr>{}</tr>", cells(row)))
        .collect();
    format!(
        "<html><body style=\"font-family:Arial\"><h2>Semaine 50</h2>\
         <table width=\"1400\" cellpadding=\"6\" cellspacing=\"2\">{rows}</table></body></html>"
    )
}

/// Les messages, **du plus récent au plus ancien** : le rang dans la liste est le rang ici.
fn mails() -> Result<Vec<Mail>> {
    let png = picture(640, 360, [60, 130, 200], ImageFormat::Png)?;
    let jpeg = picture(1600, 1200, [200, 120, 60], ImageFormat::Jpeg)?;
    let gif = picture(200, 150, [90, 160, 90], ImageFormat::Gif)?;
    let webp = picture(320, 240, [150, 90, 170], ImageFormat::WebP)?;
    let logo = picture(240, 80, [47, 93, 80], ImageFormat::Png)?;
    // Une signature PNG, puis n'importe quoi : un décodeur doit refuser, pas tomber.
    let mut corrupt = png[..24].to_vec();
    corrupt.extend((0..600_u32).map(|it| u8::try_from(it * 37 % 251).unwrap_or(0)));

    let mut mails = vec![
        Mail::new(
            "texte",
            "Camille Martin <camille.martin@exemple.invalid>",
            "Réunion de jeudi",
            "Bonjour Dominique,\n\nLa réunion est avancée à 14 h, salle Ampère. Peux-tu apporter le \
             compte rendu du mois dernier ?\n\nMerci et à jeudi,\nCamille\n",
        )
        .unread(),
        Mail::new(
            "html-simple",
            "Sophie Bernard <sophie@exemple.invalid>",
            "Déjeuner dimanche ?",
            "Déjeuner dimanche midi à la maison ?",
        )
        .html(
            "<html><body><p>Coucou !</p><p>Déjeuner <b>dimanche midi</b> à la maison ? J'ai prévu un \
             <i>gratin dauphinois</i>.</p><ul><li>Apporte le dessert</li><li>Et les photos</li></ul>\
             <blockquote>On se tient au courant samedi.</blockquote>\
             <p><a href=\"https://plan.invalid/maison\">Voir le plan</a></p><p>Sophie</p></body></html>",
        )
        .unread(),
        Mail::new(
            "newsletter",
            "Le Potager du mois <lettre@jardin.invalid>",
            "Ce qui pousse en hiver",
            "Mâche, poireaux et choux frisés.",
        )
        .html(newsletter())
        .unread(),
        Mail::new(
            "recu",
            "Papeterie des Lilas <commandes@papeterie.invalid>",
            "Votre commande n° 2026-0481 est confirmée",
            "Total TTC : 82,40 €.",
        )
        .html(receipt()),
    ];

    let mut embedded = Mail::new(
        "cid",
        "Atelier Vert <contact@atelier.invalid>",
        "Notre nouvelle enseigne",
        "Voici notre nouvelle enseigne.",
    )
    .html(
        "<html><body><p>Voici notre nouvelle enseigne :</p>\
         <p><img src=\"cid:logo@atelier\" width=\"240\" height=\"80\" alt=\"Enseigne de l'atelier\"></p>\
         <p>Elle sera posée en janvier.</p></body></html>",
    )
    .with(Part::file("image/png", "enseigne.png", logo));
    embedded.parts[0].cid = Some("logo@atelier");
    mails.push(embedded);

    mails.push(
        Mail::new(
            "distante",
            "Soldes <offres@boutique.invalid>",
            "Dernière chance : -40 %",
            "Offres à durée limitée.",
        )
        .html(
            "<html><body><table width=\"600\" bgcolor=\"#fff3d6\"><tr><td align=\"center\">\
             <img src=\"https://images.invalid/banniere.png\" width=\"600\" height=\"200\" \
             alt=\"Bannière des soldes\"><h2>-40 % sur tout</h2>\
             <img src=\"https://suivi.invalid/pixel.gif\" width=\"1\" height=\"1\"></td></tr></table>\
             </body></html>",
        ),
    );
    mails.extend([
        Mail::new(
            "photos",
            "Julien Petit <julien@exemple.invalid>",
            "Les photos de la randonnée",
            "Salut ! Voici deux photos du sommet. La seconde est en pleine taille.\n\nJulien",
        )
        .with(Part::file("image/png", "sommet.png", png.clone()))
        .with(Part::file("image/jpeg", "panorama.jpg", jpeg))
        .unread(),
        Mail::new(
            "gif-webp",
            "Julien Petit <julien@exemple.invalid>",
            "Deux images de plus",
            "Une animation et une image WebP.",
        )
        .with(Part::file("image/gif", "vagues.gif", gif))
        .with(Part::file("image/webp", "lavande.webp", webp)),
        Mail::new(
            "textes",
            "Comptabilité <compta@exemple.invalid>",
            "Export de novembre (texte, CSV, JSON)",
            "Les trois fichiers de l'export sont joints.",
        )
        .with(Part::file(
            "text/plain",
            "notes.txt",
            "Notes de novembre\n- relancer le fournisseur\n- vérifier les frais de déplacement\n",
        ))
        .with(Part::file(
            "text/csv",
            "depenses.csv",
            "date;libellé;montant\n2026-11-03;Train;48,00\n2026-11-12;Repas;23,50\n",
        ))
        .with(Part::file(
            "application/json",
            "export.json",
            "{\n  \"mois\": \"2026-11\",\n  \"total\": 71.5,\n  \"lignes\": 2\n}\n",
        )),
        Mail::new(
            "pdf",
            "Mairie de Saint-Exemple <accueil@mairie.invalid>",
            "Votre attestation",
            "Veuillez trouver ci-joint votre attestation.",
        )
        .with(Part::file(
            "application/pdf",
            "attestation.pdf",
            pdf(&["Attestation de domicile", "Document de démonstration", "Saint-Exemple, 2026"]),
        )),
        Mail::new(
            "html-svg",
            "Studio Plume <studio@plume.invalid>",
            "Maquette et pictogramme",
            "La maquette en HTML et le pictogramme en SVG.",
        )
        .with(Part::file(
            "text/html",
            "maquette.html",
            PAGE,
        ))
        .with(Part::file(
            "image/svg+xml",
            "pictogramme.svg",
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"64\" height=\"64\"><circle cx=\"32\" \
             cy=\"32\" r=\"28\" fill=\"#2f5d50\"/><script>alert('jamais')</script></svg>",
        ))
        .with(Part::file(
            "text/html",
            "application.html",
            "<html><body><div id=\"app\"></div>\n<script>demarrer()</script></body></html>\n",
        )),
        Mail::new(
            "exe",
            "Support Technique <support@urgence.invalid>",
            "Installez la mise à jour immédiatement",
            "Ouvrez la pièce jointe pour sécuriser votre poste.",
        )
        .with(Part::file(
            "application/octet-stream",
            "mise-a-jour.exe",
            "Fichier factice : ceci n'est pas un programme.\n",
        )),
        Mail::new(
            "noms",
            "Expéditeur inconnu <inconnu@ailleurs.invalid>",
            "Documents (noms de fichiers piégés)",
            "Trois pièces au nom hostile : traversée, inversion droite-gauche, longueur.",
        )
        .with(Part::file("text/plain", "../../../etc/passwd", "rien\n"))
        .with(Part::file(
            "application/octet-stream",
            "facture\u{202e}fdp.exe",
            "Fichier factice.\n",
        ))
        .with(Part::file(
            "text/plain",
            format!("rapport-{}.txt", "tres-long-".repeat(20)),
            "long\n",
        )),
        Mail::new(
            "corrompue",
            "Julien Petit <julien@exemple.invalid>",
            "La photo abîmée",
            "La carte mémoire a fait des siennes, dis-moi si tu arrives à l'ouvrir.",
        )
        .with(Part::file("image/png", "abimee.png", corrupt)),
        Mail::new(
            "long-sujet",
            "Syndic de la résidence des Tilleuls <syndic@tilleuls.invalid>",
            "Convocation à l'assemblée générale ordinaire des copropriétaires de la résidence des \
             Tilleuls, bâtiments A, B et C, le mardi 19 janvier à 18 h 30 en salle polyvalente, \
             ordre du jour et pouvoirs joints",
            "Madame, Monsieur,\n\nVous êtes convié à l'assemblée générale.\n",
        ),
        Mail::new(
            "emoji",
            "Yuki 田中 <yuki@exemple.invalid>",
            "🎉 Joyeux anniversaire ! お誕生日おめでとう 生日快乐",
            "🎂🎈 Très bon anniversaire !\n\nお誕生日おめでとうございます。\n生日快乐！\n생일 축하해요\n",
        )
        .unread(),
        Mail::new(
            "fil-3",
            "Camille Martin <camille.martin@exemple.invalid>",
            "Re: Week-end à Annecy",
            "Parfait, je réserve les billets ce soir.\n\n> Je préfère le train de 9 h 12.\n",
        )
        .replying("fil-2"),
        Mail::new(
            "fil-2",
            "Julien Petit <julien@exemple.invalid>",
            "Re: Week-end à Annecy",
            "Je préfère le train de 9 h 12.\n\n> On part vendredi ou samedi ?\n",
        )
        .replying("fil-1"),
        Mail::new(
            "fil-1",
            "Camille Martin <camille.martin@exemple.invalid>",
            "Week-end à Annecy",
            "On part vendredi ou samedi ? J'ai trouvé un gîte près du lac.\n",
        ),
        Mail::new(
            "long",
            "Gazette du quartier <gazette@quartier.invalid>",
            "Compte rendu de la réunion de quartier",
            (1..=18)
                .map(|it| {
                    format!(
                        "Point {it}. La circulation rue des Lilas a été discutée longuement, avec \
                         des propositions pour le stationnement et les pistes cyclables. Détails sur \
                         https://quartier.invalid/reunion/point-{it}\n\n"
                    )
                })
                .collect::<String>(),
        ),
        Mail::new(
            "liens",
            "Service Clients <alerte@banque-securite.invalid>",
            "Vérifiez votre compte",
            "Votre compte est suspendu.",
        )
        .html(
            "<html><body style=\"font-family:Arial\"><p>Votre compte est suspendu. Connectez-vous \
             sur <a href=\"https://www.banque.invalid@verification.ailleurs.invalid/connexion?\
             suite=compte&amp;jeton=0123456789abcdef0123456789abcdef\">www.banque.invalid</a> \
             avant ce soir.</p><p>Une question ? <a href=\"mailto:aide@banque.invalid\">Écrivez-\
             nous</a>.</p></body></html>",
        ),
        Mail::new(
            "large",
            "Tableau de bord <rapport@mesures.invalid>",
            "Rapport hebdomadaire",
            "Un tableau de 1400 pixels.",
        )
        .html(wide()),
    ]);
    Ok(mails)
}

/// Un en-tête non ASCII, en mots encodés (RFC 2047) repliés.
fn encoded(value: &str) -> String {
    if value.is_ascii() {
        return value.to_owned();
    }
    let mut words = Vec::new();
    let mut chunk = String::new();
    for c in value.chars() {
        if chunk.len() + c.len_utf8() > 42 {
            words.push(std::mem::take(&mut chunk));
        }
        chunk.push(c);
    }
    words.push(chunk);
    words
        .iter()
        .map(|it| format!("=?UTF-8?B?{}?=", STANDARD.encode(it)))
        .collect::<Vec<_>>()
        .join("\r\n ")
}

/// `Nom <adresse>` avec le nom encodé.
fn address(value: &str) -> String {
    match value.split_once(" <") {
        Some((name, rest)) => format!("{} <{rest}", encoded(name)),
        None => value.to_owned(),
    }
}

/// Un nom de fichier en paramètre étendu (RFC 2231) : tout ce qui n'est pas sûr est échappé.
fn extended(name: &str) -> String {
    name.bytes()
        .map(|it| {
            if it.is_ascii_alphanumeric() || b"-._".contains(&it) {
                char::from(it).to_string()
            } else {
                format!("%{it:02X}")
            }
        })
        .collect()
}

/// Du base64 à 76 colonnes.
fn base64_lines(bytes: &[u8]) -> String {
    let text = STANDARD.encode(bytes);
    let mut out = String::with_capacity(text.len() + text.len() / 38);
    let mut rest = text.as_str();
    while !rest.is_empty() {
        let (line, tail) = rest.split_at(rest.len().min(76));
        out.push_str(line);
        out.push_str("\r\n");
        rest = tail;
    }
    out
}

fn text_part(mime: &str, body: &str) -> String {
    format!(
        "Content-Type: {mime}; charset=utf-8\r\nContent-Transfer-Encoding: 8bit\r\n\r\n{}\r\n",
        body.replace('\n', "\r\n")
    )
}

fn multipart(subtype: &str, boundary: &str, parts: &[String]) -> String {
    let mut out = format!("Content-Type: multipart/{subtype}; boundary=\"{boundary}\"\r\n\r\n");
    for part in parts {
        let _ = write!(out, "--{boundary}\r\n{part}\r\n");
    }
    let _ = write!(out, "--{boundary}--\r\n");
    out
}

/// Le message au format RFC 5322.
fn rfc5322(mail: &Mail, unix: i64) -> Result<String> {
    let date = jiff::Timestamp::from_second(unix)
        .context("date d'essai")?
        .strftime("%a, %d %b %Y %H:%M:%S +0000");
    let mut out = format!(
        "Date: {date}\r\nFrom: {}\r\nTo: {}\r\nSubject: {}\r\nMessage-ID: <{}@essai.invalid>\r\n",
        address(mail.from),
        ME,
        encoded(&mail.subject),
        mail.id
    );
    if let Some(parent) = mail.reply_to {
        let _ = write!(
            out,
            "In-Reply-To: <{parent}@essai.invalid>\r\nReferences: <{parent}@essai.invalid>\r\n"
        );
    }
    out.push_str("MIME-Version: 1.0\r\n");

    let mut body = match &mail.html {
        Some(html) => multipart(
            "alternative",
            "alt-essai",
            &[
                text_part("text/plain", &mail.text),
                text_part("text/html", html),
            ],
        ),
        None => text_part("text/plain", &mail.text),
    };
    if !mail.parts.is_empty() {
        let mut parts = vec![body];
        for part in &mail.parts {
            let name = extended(&part.name);
            let disposition = if part.cid.is_some() {
                "inline"
            } else {
                "attachment"
            };
            let mut head = format!(
                "Content-Type: {}; name*=UTF-8''{name}\r\nContent-Disposition: {disposition}; \
                 filename*=UTF-8''{name}\r\nContent-Transfer-Encoding: base64\r\n",
                part.mime
            );
            if let Some(cid) = part.cid {
                let _ = write!(head, "Content-ID: <{cid}>\r\n");
            }
            parts.push(format!("{head}\r\n{}", base64_lines(&part.bytes)));
        }
        let kind = if mail.parts.iter().all(|it| it.cid.is_some()) {
            "related"
        } else {
            "mixed"
        };
        body = multipart(kind, "piece-essai", &parts);
    }
    out.push_str(&body);
    Ok(out)
}

/// Ajoute un message à un mbox, lignes `From ` du corps échappées.
pub(crate) fn append(mbox: &mut Vec<u8>, message: &[u8], unread: bool) {
    mbox.extend_from_slice(b"From - Mon Dec 14 12:00:00 2026\r\n");
    let status = if unread { "0000" } else { "0001" };
    mbox.extend_from_slice(format!("X-Mozilla-Status: {status}\r\n").as_bytes());
    for line in message.split_inclusive(|&it| it == b'\n') {
        let quoted = line.iter().position(|&it| it != b'>').unwrap_or(line.len());
        if line[quoted..].starts_with(b"From ") {
            mbox.push(b'>');
        }
        mbox.extend_from_slice(line);
    }
    mbox.extend_from_slice(b"\r\n");
}

/// Le mbox de la boîte d'essai, et le nombre de ses messages.
fn mbox() -> Result<(Vec<u8>, usize)> {
    let mails = mails()?;
    let mut out = Vec::new();
    // Le plus ancien d'abord, comme un vrai dossier qui grossit par la fin.
    for (rank, mail) in mails.iter().enumerate().rev() {
        let unix = NEWEST - i64::try_from(rank)? * 5 * 3600;
        append(&mut out, rfc5322(mail, unix)?.as_bytes(), mail.unread);
    }
    Ok((out, mails.len()))
}

/// Écrit le profil factice : `Mail/Local Folders/Inbox`.
pub(crate) fn write_profile(profile: &Utf8Path) -> Result<usize> {
    let (bytes, count) = mbox()?;
    write_inbox(profile, &bytes)?;
    Ok(count)
}

/// Écrit un mbox comme boîte de réception d'un profil factice.
pub(crate) fn write_inbox(profile: &Utf8Path, mbox: &[u8]) -> Result<()> {
    let folder = profile.join("Mail").join("Local Folders");
    std::fs::create_dir_all(&folder).with_context(|| format!("création de {folder}"))?;
    std::fs::write(folder.join("Inbox"), mbox).context("écriture du mbox")?;
    Ok(())
}

/// Un message des comptes en plus : expéditeur, objet, combien de jours avant aujourd'hui et à
/// quelle heure, puis `!` s'il n'est pas lu et `+` s'il porte une pièce.
type Line = (&'static str, &'static str, i64, &'static str, &'static str);

/// Ceux de la maquette choisie le 2026-12-22 : les captures se posent à côté des siennes.
const ACCOUNTS: [(&str, &[Line]); 14] = [
    (
        "imap.atelier.invalid/INBOX",
        &[
            (
                "Claire Fontaine",
                "Devis pour les étagères",
                0,
                "09:42",
                "!",
            ),
            (
                "Suivi de chantier",
                "Rapport du 21 décembre : peintures finies, parquet demain",
                0,
                "09:12",
                "!",
            ),
            (
                "Support Technique",
                "Installez la mise à jour",
                0,
                "07:12",
                "!+",
            ),
            ("Marc Olivier", "Re: Choix du bois", 1, "17:20", ""),
            ("Scierie du Val", "Tarifs 2027", 2, "11:05", "+"),
            ("Studio Plume", "Maquette de l'enseigne", 3, "15:30", ""),
            ("Fournitures Pro", "Facture 2026-481", 4, "16:40", "+"),
            (
                "Comptabilité",
                "Pièces manquantes pour clore l'exercice",
                4,
                "10:00",
                "",
            ),
            ("Atelier Vert", "Règlement bien reçu", 7, "09:00", ""),
            ("Fournitures Pro", "Facture 2026-402", 40, "09:00", "+"),
        ],
    ),
    (
        "imap.atelier.invalid/Sent",
        &[("Dominique", "Choix du bois", 2, "18:00", "")],
    ),
    (
        "imap.atelier.invalid/Clients",
        &[("Claire Fontaine", "Plan du salon", 12, "10:00", "")],
    ),
    (
        "imap.atelier.invalid/Clients.sbd/Fontaine",
        &[("Claire Fontaine", "Mesures du mur", 16, "10:00", "!")],
    ),
    (
        "imap.atelier.invalid/Clients.sbd/Olivier",
        &[("Marc Olivier", "Premier contact", 20, "10:00", "")],
    ),
    ("imap.atelier.invalid/Trash", &[]),
    (
        "imap.association.invalid/INBOX",
        &[
            (
                "Gazette du quartier",
                "Les marchés de fin d'année",
                0,
                "08:20",
                "!",
            ),
            ("Trésorerie", "Cotisations reçues", 0, "07:40", ""),
            (
                "Bureau de l'association",
                "Ordre du jour de la réunion du 8 janvier",
                1,
                "08:15",
                "!",
            ),
            (
                "Gazette du quartier",
                "Le numéro de décembre : travaux, fêtes et bénévoles",
                3,
                "09:00",
                "",
            ),
            ("Paul Renard", "Adhésion 2027", 5, "19:10", ""),
            (
                "Location de salles",
                "Facture de la salle, 12 décembre",
                7,
                "14:00",
                "+",
            ),
        ],
    ),
    ("imap.association.invalid/Sent", &[]),
    ("imap.association.invalid/Trash", &[]),
    (
        "imap.perso.invalid/INBOX",
        &[
            ("Boutique Lin", "Dernière chance : -40 %", 0, "09:30", "!"),
            (
                "Julien Petit",
                "Les photos de la randonnée",
                0,
                "09:05",
                "!+",
            ),
            ("Camille Martin", "Re: Week-end à Annecy", 0, "08:41", "!"),
            (
                "Papeterie des Lilas",
                "Votre commande est partie, livraison prévue le 23 décembre",
                1,
                "16:02",
                "",
            ),
            ("Sophie Bernard", "Déjeuner dimanche ?", 1, "12:30", "!"),
            (
                "Mairie de Saint-Exemple",
                "Votre attestation",
                1,
                "11:00",
                "+",
            ),
            ("Service Clients", "Vérifiez votre compte", 1, "10:10", ""),
            (
                "Le Potager du mois",
                "Ce qui pousse en hiver",
                2,
                "18:00",
                "",
            ),
            ("Boutique Lin", "Livraison offerte", 2, "12:00", ""),
            (
                "Syndic de la résidence",
                "Convocation à l'assemblée générale",
                2,
                "09:00",
                "",
            ),
            (
                "Yuki 田中",
                "Joyeux anniversaire ! お誕生日",
                3,
                "20:00",
                "",
            ),
            ("Boutique Lin", "Nouvelle collection", 4, "08:00", ""),
            (
                "Énergie du Port",
                "Votre facture de décembre",
                6,
                "08:00",
                "+",
            ),
            ("Garage des Quais", "Devis de réparation", 7, "15:00", ""),
        ],
    ),
    ("imap.perso.invalid/Sent", &[]),
    ("imap.perso.invalid/Familles", &[]),
    ("imap.perso.invalid/Trash", &[]),
    ("imap.perso.invalid/Junk", &[]),
];

/// Ajoute au profil factice trois comptes, avec des dossiers et des sous-dossiers. Les dates
/// partent d'aujourd'hui : « hier » et « dim. 20 » ne se verraient pas sur des dates fixes.
pub(crate) fn write_accounts(profile: &Utf8Path) -> Result<()> {
    let today = jiff::Zoned::now().start_of_day()?;
    let mut rank = 0;
    for (folder, lines) in ACCOUNTS {
        let file = profile.join("ImapMail").join(folder);
        std::fs::create_dir_all(file.parent().context("dossier")?)?;
        let account = folder.split('.').nth(1).context("compte")?;
        let mut mbox = Vec::new();
        for (from, subject, days, hour, marks) in lines {
            rank += 1;
            let (hour, minute) = hour.split_once(':').context("heure")?;
            let date = today
                .checked_sub(jiff::Span::new().days(*days))?
                .with()
                .hour(hour.parse()?)
                .minute(minute.parse()?)
                .build()?
                .strftime("%a, %d %b %Y %H:%M:%S %z");
            let text = "Bonjour Dominique,\r\n\r\nLe devis me convient. Pouvez-vous commencer la \
                        semaine du 12 janvier ? Il me faudrait aussi une cinquième étagère, même \
                        bois, même profondeur.\r\n\r\nJe vous règle l'acompte dès que vous me \
                        confirmez la date.\r\n\r\nBonne journée,\r\nClaire\r\n";
            let plain =
                "Content-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: 8bit";
            let body = if marks.contains('+') {
                format!(
                    "Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n--b\r\n{plain}\r\n\r\n\
                     {text}\r\n--b\r\nContent-Type: text/csv; name=\"liste.csv\"\r\n\
                     Content-Disposition: attachment; filename=\"liste.csv\"\r\n\r\n\
                     article;prix\r\nplanche;12\r\n--b--\r\n"
                )
            } else {
                format!("{plain}\r\n\r\n{text}")
            };
            let raw = format!(
                "From: {from} <contact{rank}@exemple.invalid>\r\n\
                 To: Dominique <dominique@{account}.invalid>, Marc Olivier <marc@olivier.invalid>\r\n\
                 Subject: {subject}\r\nMessage-ID: <compte{rank}@exemple.invalid>\r\n\
                 Date: {date}\r\nMIME-Version: 1.0\r\n{body}"
            );
            append(&mut mbox, raw.as_bytes(), marks.contains('!'));
        }
        std::fs::write(&file, mbox)?;
    }
    Ok(())
}

/// Le rang, à partir de 1, du message d'identifiant `id` dans la liste.
pub(crate) fn rank(id: &str) -> Result<usize> {
    mails()?
        .iter()
        .position(|it| it.id == id)
        .map(|it| it + 1)
        .with_context(|| format!("aucun message d'essai « {id} »"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use mail_parser::MimeHeaders as _;

    #[test]
    fn every_message_is_read_back_with_its_parts() {
        let (bytes, count) = mbox().unwrap();
        let mut reader = mailimport::mbox::MboxReader::new(bytes.as_slice());
        let mut message = Vec::new();
        let mut read = 0;
        let mut names = Vec::new();
        let mut images = Vec::new();
        while reader.read_message_into(&mut message).unwrap().is_some() {
            read += 1;
            let parsed = mail_parser::MessageParser::default()
                .parse(&message)
                .unwrap();
            for part in parsed.attachments() {
                let name = part.attachment_name().unwrap_or_default().to_owned();
                if part.content_type().is_some_and(|it| it.ctype() == "image") {
                    images.push((name.clone(), part.contents().to_vec()));
                }
                names.push(name);
            }
        }
        assert_eq!(read, count);
        assert!(count >= 20);
        // Les noms hostiles arrivent tels quels : c'est à l'affichage de les rendre sûrs.
        assert!(names.iter().any(|it| it == "../../../etc/passwd"));
        assert!(names.iter().any(|it| it == "facture\u{202e}fdp.exe"));
        assert!(names.iter().any(|it| it.chars().count() > 200));
        for (name, content) in images {
            if name.ends_with(".svg") {
                continue;
            }
            let decoded = image::load_from_memory(&content);
            assert_eq!(decoded.is_err(), name == "abimee.png", "{name}");
        }
    }
}
