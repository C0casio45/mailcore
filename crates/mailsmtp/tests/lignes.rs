//! Ce que le serveur **reçoit** : aucune ligne de plus de 998 octets, et le texte intact.
//!
//! La limite est celle de la RFC 5322 §2.1.1 et de la RFC 5321 §4.5.3.1.6. Un serveur qui la fait
//! respecter refuse le message après le `DATA`, ou coupe la ligne où il veut — au milieu d'un
//! caractère, d'une balise —, et la signature DKIM déjà posée ne tient plus.
//!
//! Le contrôle porte sur les octets du fil, pas sur la sortie de l'assemblage : c'est `Stuffing`
//! qui écrit en dernier, et c'est le serveur suivant qui juge.
//!
//! « Texte identique » veut dire identique une fois les fins de ligne en `CRLF`, la seule forme
//! que le protocole transporte.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};

use mail_parser::MimeHeaders;
use mailcore::{AccountKind, Outgoing, Store};
use mailsmtp::compose::{Address, Attachment, Draft};
use mailsmtp::queue::{Outcome, Transport, deliver_one, stage};
use mailsmtp::{Client, Error, Result, Stage};

/// Un serveur qui accepte tout et rend les octets du `DATA`, points dédoublés.
fn receiving(listener: TcpListener) -> Vec<u8> {
    let (stream, _) = listener.accept().unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(120)))
        .unwrap();
    let mut out = stream.try_clone().unwrap();
    let mut io = BufReader::new(stream);
    out.write_all(b"220 pret\r\n").unwrap();
    let mut body = Vec::new();
    loop {
        let mut line = Vec::new();
        if io.read_until(b'\n', &mut line).unwrap_or(0) == 0 {
            return body;
        }
        if line.starts_with(b"DATA") {
            out.write_all(b"354 vas-y\r\n").unwrap();
            loop {
                let mut line = Vec::new();
                if io.read_until(b'\n', &mut line).unwrap_or(0) == 0 {
                    return body;
                }
                if line == b".\r\n" {
                    break;
                }
                body.extend_from_slice(line.strip_prefix(b".").unwrap_or(&line));
            }
        }
        let _ = out.write_all(b"250 ok\r\n");
    }
}

struct Wired(u16);

impl Transport for Wired {
    fn deliver(
        &mut self,
        job: &Outgoing,
        body: &mut dyn std::io::Read,
        frontier: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        let stream =
            TcpStream::connect(("127.0.0.1", self.0)).map_err(|source| Error::Network {
                stage: Stage::Greeting,
                source,
            })?;
        let mut client = Client::greet(stream)?;
        client.ehlo("exemple.fr")?;
        mailsmtp::submit::converse(&mut client, job, body, frontier)
    }
}

/// Le contenu de la pièce jointe des essais.
fn piece() -> Vec<u8> {
    (0..5_000_u32).map(|it| (it % 251) as u8).collect()
}

/// Met le brouillon en file, le remet, et rend ce que le serveur a reçu et la taille annoncée.
fn sent(draft: &Draft) -> (Vec<u8>, u64) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(camino::Utf8Path::from_path(dir.path()).unwrap()).unwrap();
    let account = {
        let writer = store.writer().unwrap();
        let id = writer
            .upsert_account(AccountKind::Imap.as_str(), "compte")
            .unwrap();
        writer.commit().unwrap();
        id
    };
    let mut draft = draft.clone();
    for attachment in &mut draft.attachments {
        attachment.blob = store.blobs().put(&piece()).unwrap().hash;
    }
    let (id, size) = stage(&store, account, &draft, 1_788_000_000, 0).unwrap();
    let job = store.outgoing(id).unwrap().unwrap();

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || receiving(listener));
    let outcome = deliver_one(&store, &mut Wired(port), &job, 1_788_000_000).unwrap();
    assert_eq!(outcome, Outcome::Sent);
    (server.join().unwrap(), size)
}

/// Aucune ligne au-delà de 998 octets, et rien que de l'ASCII : `8BITMIME` n'est pas négocié.
fn assert_lines(raw: &[u8], what: &str) {
    for line in raw.split(|it| *it == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        assert!(
            line.len() <= 998,
            "{what} : une ligne de {} octets part sur le fil",
            line.len()
        );
    }
    assert!(raw.is_ascii(), "{what} : des octets non ASCII partent");
}

/// Les fins de ligne que le protocole transporte.
fn crlf(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\r\n")
}

fn draft(text: &str) -> Draft {
    Draft::new(
        Address::parse("marie@exemple.fr", Some("Marie")).unwrap(),
        vec![Address::parse("jean@ailleurs.fr", None).unwrap()],
        "Essai",
        text,
    )
}

fn attached(name: &str) -> Attachment {
    Attachment {
        filename: name.to_owned(),
        mime: "application/pdf".to_owned(),
        blob: mailcore::BlobHash::from_bytes([0_u8; 32]),
        size: 5_000,
    }
}

/// Une signature riche : c'est elle qui fait partir une partie HTML, en une seule ligne.
fn signature() -> mailhtml::rich::Document {
    let mut it = mailhtml::rich::Document::plain("Éloïse Durand\nexemple.fr");
    it.apply(
        0,
        "Éloïse Durand".len(),
        &mailhtml::rich::Style {
            bold: true,
            ..mailhtml::rich::Style::default()
        },
    );
    it
}

/// Des corps qui ont chacun une raison de casser un encodage.
fn bodies() -> Vec<(&'static str, String)> {
    // Un tirage déterministe : les longueurs de ligne et les octets varient, l'essai se rejoue.
    let alphabet: Vec<char> = "abc .=\t-é€𝄞ف\n".chars().collect();
    let mut seed = 0x2545_F491_4F6C_DD1D_u64;
    let mut mixed = String::new();
    for _ in 0..6_000 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        mixed.push(alphabet[(seed % alphabet.len() as u64) as usize]);
    }
    vec![
        ("vide", String::new()),
        ("court", "Bonjour.\r\n".to_owned()),
        ("ascii long", "mot ".repeat(700)),
        ("sans espace", "x".repeat(5_000)),
        ("accents", "Réunion à l'été, déjà. ".repeat(200)),
        ("arabe", "فاتورة ".repeat(500)),
        ("998 pile", "y".repeat(998)),
        ("999", "y".repeat(999)),
        (
            "blancs en fin de ligne",
            format!("a  \nb\t\n{} \n", "z".repeat(1_200)),
        ),
        (
            "égal et points",
            format!(".\n..\n=\n=3D\n{}\n.", "=.".repeat(900)),
        ),
        ("frontière", "------mailcore-00\n--\nFrom moi\n".to_owned()),
        ("fins mêlées", "a\nb\r\nc\rd\r\r\n\né".to_owned()),
        ("nul", "a\0b".to_owned()),
        ("tirage", mixed),
    ]
}

#[test]
fn no_line_beyond_the_limit_leaves_and_the_text_comes_back_identical() {
    for (name, text) in bodies() {
        for signed in [false, true] {
            for with_piece in [false, true] {
                let what = format!("{name}, signé {signed}, pièce {with_piece}");
                let mut it = draft(&text);
                if signed {
                    it.sign_with(&signature());
                }
                if with_piece {
                    it.attachments.push(attached("relevé été.pdf"));
                }
                let (raw, _) = sent(&it);
                assert_lines(&raw, &what);

                let parsed = mail_parser::MessageParser::default().parse(&raw).unwrap();
                let read = parsed.body_text(0).unwrap_or_default().into_owned();
                let expected = crlf(&it.text);
                // Une partie seule qui ne finit pas sur une fin de ligne en gagne une : le point
                // final du `DATA` est seul sur la sienne. Rien d'autre n'a le droit de changer.
                let single = it.html.is_none() && !with_piece;
                assert!(
                    read == expected || (single && read == format!("{expected}\r\n")),
                    "{what} : texte abîmé\nattendu {expected:?}\nlu      {read:?}"
                );
                if let Some(html) = &it.html {
                    assert_eq!(
                        parsed.body_html(0).unwrap_or_default(),
                        crlf(html),
                        "{what} : HTML abîmé"
                    );
                }
                if with_piece {
                    let part = parsed.attachment(0).unwrap();
                    assert_eq!(part.contents(), piece(), "{what} : pièce abîmée");
                    assert_eq!(part.attachment_name(), Some("relevé été.pdf"), "{what}");
                }
            }
        }
    }
}

#[test]
fn a_short_ascii_body_still_leaves_readable() {
    // Le contrôle inverse : tout encoder passerait le test ci-dessus, et rendrait illisible la
    // source que l'utilisateur ouvre pour vérifier ce qui part.
    let (raw, _) = sent(&draft("Bonjour,\nune = egalite ASCII.\n"));
    let raw = String::from_utf8(raw).unwrap();
    assert!(
        raw.ends_with("\r\n\r\nBonjour,\r\nune = egalite ASCII.\r\n"),
        "{raw}"
    );
}

#[test]
fn the_announced_size_is_what_travels() {
    // `SIZE=` compte les octets du message en `CRLF`, sans les points doublés (RFC 1870 §3).
    let (raw, size) = sent(&draft("un\ndeux\ntrois\n.quatre\n"));
    assert_eq!(raw.len() as u64, size);
}

#[test]
fn headers_stay_under_the_limit_and_read_back() {
    let giant = format!("<{}@exemple.fr>", "a".repeat(3_000));
    let subjects = [
        "Réunion ".repeat(300).trim().to_owned(),
        "é".repeat(1_500),
        "x".repeat(3_000),
        "a\u{20ac}".repeat(40),
    ];
    for subject in subjects {
        let mut it = draft("corps\n");
        it.subject = subject.clone();
        it.from = Address::parse("marie@exemple.fr", Some(&"Éloïse ".repeat(200))).unwrap();
        it.references = vec!["<bon@exemple.fr>".to_owned(), giant.clone()];
        it.in_reply_to = Some(giant.clone());
        let long = format!("{}.pdf", "relevé \"été\" 100% ".repeat(80));
        it.attachments.push(attached(&long));
        it.attachments
            .push(attached(&format!("{}.pdf", "n".repeat(1_500))));
        let (raw, _) = sent(&it);
        assert_lines(&raw, &subject[..8]);

        let parsed = mail_parser::MessageParser::default().parse(&raw).unwrap();
        assert_eq!(parsed.subject(), Some(subject.as_str()));
        assert_eq!(
            parsed
                .from()
                .and_then(|it| it.first())
                .and_then(|it| it.name()),
            Some("Éloïse ".repeat(200).trim())
        );
        assert_eq!(
            parsed.attachment(0).unwrap().attachment_name(),
            Some(long.as_str())
        );
        assert_eq!(
            parsed.attachment(1).unwrap().attachment_name(),
            Some(format!("{}.pdf", "n".repeat(1_500)).as_str())
        );
    }
}

#[test]
fn an_encoded_word_never_exceeds_what_the_rfc_allows() {
    // RFC 2047 §2 : 75 caractères par mot encodé, délimiteurs compris.
    let mut it = draft("corps\n");
    it.subject = "Compte rendu de la réunion d'équipe du début d'année".repeat(4);
    let (raw, _) = sent(&it);
    let raw = String::from_utf8(raw).unwrap();
    let words: Vec<&str> = raw
        .split_whitespace()
        .filter(|it| it.starts_with("=?UTF-8?B?"))
        .collect();
    assert!(words.len() > 1, "{raw}");
    assert!(words.iter().all(|it| it.len() <= 75), "{words:?}");
}
