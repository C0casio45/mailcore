//! L'enfant de rendu, le vrai et des faux, vus par le parent.
//!
//! Ce binaire joue tous les rôles. Lancé normalement, il déroule les cas. Relancé avec
//! [`mailview::CHILD_FLAG`], il est l'enfant : le vrai, ou — quand son fichier porte le nom d'un
//! mensonge — un enfant qui ment, se tait ou tourne en rond. Le nom du fichier et non une variable
//! d'environnement : le parent n'en transmet aucune, et c'est justement l'un des cas.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stdout)]

use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::Engine as _;
use mailview::{Failure, ImageRequest, InlinePart, Limits, RenderRequest, Rendered, Viewer};

const ENV_ROLE: &str = "MAILVIEW_TEST_ENV";

fn main() {
    let me = std::env::current_exe().unwrap();
    let name = me.file_stem().unwrap().to_string_lossy().into_owned();
    if let Some(lie) = name.strip_prefix("menteur-") {
        if std::env::args().nth(1).as_deref() == Some(mailview::CHILD_FLAG) {
            lie_as(lie);
        }
        return;
    }
    mailview::dispatch();
    if std::env::var_os(ENV_ROLE).is_some() {
        the_token_stays_with_the_parent();
        return;
    }

    let wanted: Vec<String> = std::env::args()
        .skip(1)
        .filter(|it| !it.starts_with('-'))
        .collect();
    let cases: &[(&str, fn())] = &[
        ("un_message_simple", a_plain_message_comes_back_whole),
        ("une_image_data", a_data_image_is_painted),
        ("une_partie_cid", a_cid_part_is_painted_only_when_given),
        ("deja_assaini", sanitising_twice_changes_nothing),
        ("rien_ne_sort", nothing_remote_is_asked_for),
        ("cent_mille_div", a_hundred_thousand_divs_do_not_hang),
        ("css_geant", a_giant_style_ends),
        ("tableaux_imbriques", nested_tables_end),
        (
            "un_enfant_a_l_etroit",
            an_exhausted_child_dies_and_the_next_one_serves,
        ),
        (
            "image_piegee",
            hostile_images_are_refused_and_the_child_lives,
        ),
        ("enfant_congedie", an_idle_child_is_dismissed_and_replaced),
        ("programme_absent", a_missing_program_is_a_failure),
        ("menteurs", lying_children_are_failures),
        (
            "refus_motive",
            a_refusal_before_the_end_of_the_request_keeps_its_reason,
        ),
        ("reponse_d_avance", an_answer_in_advance_is_never_shown),
        ("sans_descendance", a_child_launches_nothing),
        ("trop_long", a_child_that_never_answers_is_killed),
        ("jeton", the_environment_is_not_inherited),
    ];
    let (mut ran, mut failed) = (0, Vec::new());
    for (name, case) in cases {
        if !wanted.is_empty() && !wanted.iter().any(|it| name.contains(it.as_str())) {
            continue;
        }
        let started = Instant::now();
        // Chaque cas se joue, même après un échec : la panique s'est déjà dite elle-même.
        let passed = std::panic::catch_unwind(case).is_ok();
        ran += 1;
        let verdict = if passed { "ok" } else { "FAILED" };
        println!("test {name} ... {verdict} ({:.0?})", started.elapsed());
        if !passed {
            failed.push(*name);
        }
    }
    println!("{} cas passés sur {ran}", ran - failed.len());
    if !failed.is_empty() {
        println!("en échec : {}", failed.join(", "));
        std::process::exit(1);
    }
}

// ------------------------------------------------------------------ outils

/// Un rendu dont l'horloge n'est pas le sujet. Le temps **processeur** garde sa borne : sur une machine
/// pleine, vingt secondes passaient avant que l'enfant n'ait parlé, et tout refus devenait un délai.
fn patient(program: PathBuf) -> Viewer {
    Viewer::with_limits(
        program,
        Limits {
            wall: PATIENCE,
            ..Limits::default()
        },
    )
}

const PATIENCE: Duration = Duration::from_secs(300);

fn viewer() -> Viewer {
    patient(std::env::current_exe().unwrap())
}

fn request(html: impl Into<String>) -> RenderRequest {
    RenderRequest {
        html: html.into(),
        parts: Vec::new(),
        width: 400,
        scale: 1.0,
    }
}

fn pixel(page: &Rendered, x: u32, y: u32) -> [u8; 3] {
    let band = page
        .bands
        .iter()
        .find(|band| y >= band.y && y < band.y + band.height)
        .unwrap();
    let at = ((y - band.y) as usize * page.width as usize + x as usize) * 4;
    band.rgba[at..at + 3].try_into().unwrap()
}

fn count(page: &Rendered, color: [u8; 3]) -> usize {
    page.bands
        .iter()
        .flat_map(|band| band.rgba.chunks_exact(4))
        .filter(|it| it[..3] == color)
        .count()
}

/// Une image unie, encodée.
fn solid(color: [u8; 3], width: u32, height: u32, format: image::ImageFormat) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    image::RgbImage::from_pixel(width, height, image::Rgb(color))
        .write_to(&mut out, format)
        .unwrap();
    out.into_inner()
}

fn data_url(bytes: &[u8]) -> String {
    format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

const GREEN: [u8; 3] = [0, 160, 0];
const PNG: image::ImageFormat = image::ImageFormat::Png;

// ------------------------------------------------------------------ le vrai enfant

fn a_plain_message_comes_back_whole() {
    let viewer = viewer();
    let html = r##"<table width="300" cellpadding="0" cellspacing="0"><tr>
        <td height="5000" bgcolor="#00a000"><a href="https://exemple.invalid/a?b=1&amp;c=2"
        style="display:block;width:100px;height:40px">x</a></td></tr></table>
        <a href="javascript:alert(1)">non</a><a href="tel:+33">non plus</a>"##;
    let page = viewer
        .render_html(&RenderRequest {
            scale: 1.5,
            ..request(html)
        })
        .unwrap();
    assert_eq!(page.width, 600);
    assert!(page.height > 7_500, "{}", page.height);
    assert!(page.bands.len() >= 4);
    assert_eq!(
        page.bands.iter().map(|band| band.height).sum::<u32>(),
        page.height
    );
    for band in &page.bands {
        assert!(band.height <= mailview::BAND_HEIGHT);
        assert_eq!(band.rgba.len(), (page.width * band.height * 4) as usize);
        assert!(band.rgba.chunks_exact(4).all(|it| it[3] == 255), "opaque");
    }
    assert_eq!(pixel(&page, 300, 5_000), GREEN);
    assert_eq!(pixel(&page, 590, 5_000), [255, 255, 255], "le fond");

    assert_eq!(page.links.len(), 1, "seul le lien https est rendu");
    assert_eq!(page.links[0].url, "https://exemple.invalid/a?b=1&c=2");
    let rect = page.links[0].rects[0];
    assert_eq!((rect.width, rect.height), (150, 60), "en pixels de l'image");
}

fn a_data_image_is_painted() {
    let html = format!(
        r#"<img src="{}"><img alt="un titre" width="120" height="60">"#,
        data_url(&solid(GREEN, 50, 40, PNG))
    );
    let page = viewer().render_html(&request(html)).unwrap();
    assert_eq!(count(&page, GREEN), 50 * 40);
    assert_eq!((page.images_missing, page.images_remote), (1, 0));
    // L'emplacement neutre de la seconde.
    assert!(count(&page, [0xec, 0xee, 0xf1]) > 120 * 60 / 2);
}

fn a_cid_part_is_painted_only_when_given() {
    let viewer = viewer();
    let html =
        r#"<img src="cid:logo%40exemple"> <img SRC = 'CID:absent@exemple' width=20 height=20>"#;
    let given = RenderRequest {
        parts: vec![
            InlinePart {
                cid: "<autre@exemple>".into(),
                bytes: solid([200, 0, 0], 50, 40, PNG),
            },
            InlinePart {
                cid: "<logo@exemple>".into(),
                bytes: solid(GREEN, 50, 40, PNG),
            },
        ],
        ..request(html)
    };
    let page = viewer.render_html(&given).unwrap();
    assert_eq!(count(&page, GREEN), 50 * 40);
    assert_eq!(count(&page, [200, 0, 0]), 0, "une partie que rien ne cite");
    assert_eq!(page.images_missing, 1);

    let page = viewer.render_html(&request(html)).unwrap();
    assert_eq!(count(&page, GREEN), 0);
    assert_eq!(page.images_missing, 2);
}

/// La coquille reçoit du démon un HTML déjà assaini, et l'enfant l'assainit encore.
fn sanitising_twice_changes_nothing() {
    let viewer = viewer();
    let html = format!(
        r#"<style>p {{ color: red }}</style><script>x</script><center><table width=90% bgcolor=eee>
        <tr><td height=1 style="padding:4px; background-image:url(http://x.invalid/a)">Été &amp; &lt;b&gt;
        &nbsp;<a href="https://exemple.invalid/?a=1&amp;b=%22">lien</a><img src="{}">
        <blockquote>cité <b>gras<i>les deux</b> italique</i></blockquote></table>"#,
        data_url(&solid(GREEN, 30, 30, PNG))
    );
    let once = mailhtml::clean(&html, mailhtml::Policy::default()).html;
    assert_ne!(once, html);
    let (raw, cleaned) = (
        viewer.render_html(&request(html)).unwrap(),
        viewer.render_html(&request(once)).unwrap(),
    );
    assert_eq!((raw.width, raw.height), (cleaned.width, cleaned.height));
    assert!(raw.links == cleaned.links && !raw.links.is_empty());
    assert!(
        raw.bands
            .iter()
            .zip(&cleaned.bands)
            .all(|(a, b)| a.rgba == b.rgba),
        "mêmes pixels"
    );
}

/// Un vrai écouteur local que tout, dans le message, cherche à joindre.
fn nothing_remote_is_asked_for() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let html = format!(
        r#"<link rel="stylesheet" href="{url}/c.css"><style>@import "{url}/i.css"; p{{background:url({url}/b)}}</style>
        <base href="{url}/"><img src="{url}/p.png" width="9" height="9"><img src="/relatif.png"><iframe src="{url}/f"></iframe>
        <p style="background-image:url({url}/d);list-style-image:url({url}/e)">x</p>
        <video poster="{url}/v"></video><object data="{url}/o"></object>
        <img src="data:image/svg+xml;base64,PHN2Zy8+"><img src="file:///C:/Windows/win.ini">"#
    );
    let page = viewer().render_html(&request(html)).unwrap();
    assert_eq!(page.images_remote, 1);
    assert!(page.images_missing >= 1);
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        listener.accept().is_err(),
        "quelque chose a joint l'écouteur"
    );
    // Le contrôle : l'écouteur entend bien une connexion.
    std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert!(listener.accept().is_ok());
}

/// Quel que soit le verdict, il arrive — la borne du temps processeur y veille — et le message suivant
/// s'affiche.
fn survives(html: String) -> Result<Rendered, Failure> {
    let viewer = viewer();
    let started = Instant::now();
    let result = viewer.render_html(&request(html));
    assert!(started.elapsed() < PATIENCE, "{:?}", started.elapsed());
    assert!(viewer.render_html(&request("<p>suivant")).is_ok());
    result
}

fn a_hundred_thousand_divs_do_not_hang() {
    let started = Instant::now();
    let result = survives("<div>".repeat(100_000));
    println!(
        "  verdict : {:?} en {:.1?}",
        result.as_ref().err(),
        started.elapsed()
    );
    // `mailhtml::bounds` le refuse avant le moteur : il s'affiche en texte, avec sa phrase. Le refus
    // du moteur lui-même a son test, sur du HTML qui n'est pas passé par l'assainisseur.
    assert!(result.is_ok(), "{result:?}");
    // Le contrôle inverse : l'imbrication d'un long fil de citations s'affiche.
    let quoted = format!("{}fin", "<blockquote><div>".repeat(150));
    assert!(survives(quoted).is_ok());
}

fn a_giant_style_ends() {
    let style = "color:red;width:10px;".repeat(400_000);
    let _ = survives(format!(r#"<p style="{style}">x</p>"#));
    let sheet = "a.b{color:red}".repeat(500_000);
    assert!(survives(format!("<style>{sheet}</style><p>x</p>")).is_ok());
    let huge =
        r#"<div style="width:99999999px;height:99999999px;padding:1e30px;font-size:1e9px">x</div>"#;
    // Des longueurs démesurées sont oubliées : la page reste courte, et son texte se lit.
    let page = survives(huge.to_owned()).unwrap();
    assert!(!page.truncated && page.height < 1_000, "{}", page.height);
    // Des longueurs permises qui s'additionnent font une page trop longue : elle est coupée.
    let tall = r#"<div style="height:19000px">x</div>"#.repeat(200);
    let page = survives(tall).unwrap();
    assert!(page.width <= mailview::MAX_WIDTH);
    assert!(u64::from(page.width) * u64::from(page.height) <= mailview::MAX_PIXELS);
    assert!(page.truncated);
}

fn nested_tables_end() {
    let _ = survives(format!("{}x", "<table><tr><td>".repeat(60)));
    let _ = survives(format!("{}x", "<table><tr><td height=5>".repeat(300)));
    let _ = survives("<table><tr><td colspan=65535 rowspan=65534>x</table>".to_owned());
}

/// Une borne de mémoire trop basse pour le message : l'enfant meurt, le parent le dit, et l'enfant
/// d'après — celui d'un message ordinaire — sert.
fn an_exhausted_child_dies_and_the_next_one_serves() {
    let image = data_url(&solid(GREEN, 6_000, 6_000, PNG));
    let html = format!(r#"<img width="10" height="10" src="{image}">"#);
    let tight = Viewer::with_limits(
        std::env::current_exe().unwrap(),
        Limits {
            memory: 120 * 1024 * 1024,
            ..Limits::default()
        },
    );
    // D'abord l'ordinaire : sans lui, un enfant qui ne démarre pas passerait pour un enfant épuisé.
    assert!(tight.render_html(&request("<p>ordinaire")).is_ok());
    assert_eq!(
        tight.render_html(&request(html.clone())).unwrap_err(),
        Failure::Died
    );
    assert!(tight.render_html(&request("<p>ordinaire")).is_ok());
    // Le contrôle : sous la borne ordinaire, le même message passe.
    let page = viewer().render_html(&request(html)).unwrap();
    assert_eq!(count(&page, GREEN), 100);
}

fn hostile_images_are_refused_and_the_child_lives() {
    let viewer = viewer();
    let decode = |bytes: &[u8]| {
        viewer.decode_image(&ImageRequest {
            bytes: bytes.to_vec(),
            max_side: 64,
        })
    };
    let good = solid(GREEN, 200, 100, PNG);
    let picture = decode(&good).unwrap();
    assert_eq!((picture.width, picture.height), (64, 32));
    assert_eq!(
        (picture.original_width, picture.original_height),
        (200, 100)
    );
    assert_eq!(picture.rgba.len(), 64 * 32 * 4);
    assert_eq!(picture.rgba[..4], [0, 160, 0, 255]);

    // Un dessin joint sort en pixels, réduit comme une photo ; ce qu'il désigne n'est pas lu.
    let drawing = |inside: &str| {
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' xmlns:xlink='http://www.w3.org/1999/xlink' \
             width='200' height='100'>{inside}</svg>"
        )
    };
    let picture = decode(drawing("<rect width='200' height='100' fill='#00a000'/>").as_bytes());
    let picture = picture.unwrap();
    assert_eq!((picture.width, picture.height), (64, 32));
    assert_eq!(picture.rgba[..4], [0, 160, 0, 255]);
    let file = std::env::temp_dir().join(format!("mailview-dessin-{}.png", std::process::id()));
    std::fs::write(&file, &good).unwrap();
    let path = file.to_string_lossy().replace('\\', "/");
    for target in [path.clone(), format!("file:///{path}")] {
        let inside = format!("<image width='200' height='100' xlink:href='{target}'/>");
        let picture = decode(drawing(&inside).as_bytes()).unwrap();
        assert!(picture.rgba.iter().all(|&it| it == 0), "{target} a été lu");
    }
    std::fs::remove_file(&file).unwrap();
    assert_eq!(decode(b"<svg xmlns=").unwrap_err(), Failure::Corrupt);
    // Un caractère qu'aucune police n'a les fait toutes parcourir, à chaque étiquette.
    let labels = "<text y='20'>\u{e000}</text>".repeat(50);
    let started = Instant::now();
    decode(drawing(&labels).as_bytes()).unwrap();
    println!(
        "    50 étiquettes sans police : {} ms",
        started.elapsed().as_millis()
    );
    assert_eq!(decode(b"").unwrap_err(), Failure::Format);
    assert_eq!(
        decode(&good[..good.len() / 2]).unwrap_err(),
        Failure::Corrupt
    );
    // L'enfant est remplacé après chaque refus ; le suivant sert.
    assert!(decode(&good).is_ok());
}

fn an_idle_child_is_dismissed_and_replaced() {
    let viewer = Viewer::with_limits(
        std::env::current_exe().unwrap(),
        Limits {
            idle: Duration::from_millis(100),
            ..Limits::default()
        },
    );
    viewer.warm_up();
    let mine = || {
        let mut system = sysinfo::System::new();
        system.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::All,
            true,
            sysinfo::ProcessRefreshKind::nothing(),
        );
        let me = sysinfo::Pid::from_u32(std::process::id());
        system
            .processes()
            .values()
            .filter(|it| it.parent() == Some(me) && it.thread_kind().is_none())
            .count()
    };
    viewer.render_html(&request("<p>un")).unwrap();
    let started = Instant::now();
    while mine() > 0 {
        assert!(started.elapsed() < PATIENCE, "resté chaud");
        std::thread::sleep(Duration::from_millis(50));
    }
    viewer.render_html(&request("<p>deux")).unwrap();
}

fn a_missing_program_is_a_failure() {
    let viewer = Viewer::new("nulle-part/mailview-absent");
    viewer.warm_up();
    assert_eq!(
        viewer.render_html(&request("<p>x")).unwrap_err(),
        Failure::Spawn
    );
}

// ------------------------------------------------------------------ les faux enfants

/// Ce binaire sous un autre nom.
fn liar(name: &str) -> PathBuf {
    let me = std::env::current_exe().unwrap();
    let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("menteur-{name}{}", std::env::consts::EXE_SUFFIX));
    let _ = std::fs::remove_file(&path);
    if std::fs::hard_link(&me, &path).is_err() {
        std::fs::copy(&me, &path).unwrap();
    }
    path
}

fn frame(json: &str) -> Vec<u8> {
    let mut out = u32::try_from(json.len()).unwrap().to_le_bytes().to_vec();
    out.extend_from_slice(json.as_bytes());
    out
}

/// L'en-tête de la demande, lu en entier : le parent écrit sa longueur puis son texte, et une seule
/// lecture pouvait ne rendre que la longueur. Le numéro manquait alors à la réponse.
fn header(input: &mut impl Read) -> Vec<u8> {
    let mut len = [0; 4];
    let mut json = Vec::new();
    if input.read_exact(&mut len).is_ok() {
        let _ = input
            .take(u64::from(u32::from_le_bytes(len)))
            .read_to_end(&mut json);
    }
    json
}

/// Le numéro de la demande, lu dans son en-tête ; 1 s'il n'y est pas.
fn asked_seq(header: &[u8]) -> u64 {
    String::from_utf8_lossy(header)
        .split_once("\"seq\":")
        .and_then(|(_, rest)| {
            rest.split(|it: char| !it.is_ascii_digit())
                .next()?
                .parse()
                .ok()
        })
        .unwrap_or(1)
}

fn lie_as(lie: &str) {
    // Seul l'en-tête est lu, jamais le corps : assez pour que le parent attende une réponse.
    let seq = asked_seq(&header(&mut std::io::stdin().lock()));
    let rendered = |seq: u64, width: u32, height: u32, links: &str| {
        frame(&format!(
            r#"{{"Rendered":{{"seq":{seq},"width":{width},"height":{height},"links":[{links}],"images_missing":0,"images_remote":0,"truncated":false}}}}"#
        ))
    };
    let answer = match lie {
        "muet" => return,
        "sourd" => loop {
            std::thread::sleep(Duration::from_secs(1));
        },
        "affaire" => loop {
            std::hint::black_box(0);
        },
        "bavard" => vec![0xff; 1024],
        "immense" => rendered(seq, 4096, u32::MAX, ""),
        "coupe" => rendered(seq, 400, 2000, ""),
        // Son motif part, puis il sort sans avoir lu la demande.
        "refus" => frame(&format!(
            r#"{{"Refused":{{"seq":{seq},"failure":"Format"}}}}"#
        )),
        "ancien" => rendered(seq.wrapping_add(1), 400, 1, ""),
        "etroit" => rendered(seq, 10, 10, ""),
        "lien" => rendered(
            seq,
            400,
            1,
            r#"["file:///C:/x",[{"x":0,"y":0,"width":1,"height":1}]]"#,
        ),
        "jeton" => {
            // Répond « abîmée » quand l'environnement est propre, « format » sinon.
            let leaked = std::env::var_os("MAILCORE_TOKEN").is_some()
                || std::env::var_os("MAILCORE_MCP_TOKEN").is_some()
                || std::env::var_os(ENV_ROLE).is_some();
            let failure = if leaked { "Format" } else { "Corrupt" };
            frame(&format!(
                r#"{{"Refused":{{"seq":{seq},"failure":"{failure}"}}}}"#
            ))
        }
        "lanceur" => {
            // Sans le drapeau d'enfant, ce même fichier rend la main aussitôt.
            let ran = std::process::Command::new(std::env::current_exe().unwrap())
                .status()
                .is_ok_and(|status| status.success());
            let failure = if ran { "Format" } else { "Corrupt" };
            frame(&format!(
                r#"{{"Refused":{{"seq":{seq},"failure":"{failure}"}}}}"#
            ))
        }
        // Une réponse juste et blanche, puis, aussitôt ou plus tard, celle du message d'après, noire.
        "prevoyant" | "differe" => {
            let mut answer = rendered(seq, 400, 1, "");
            answer.extend([255; 1600]);
            let mut next = rendered(seq.wrapping_add(1), 400, 1, "");
            next.extend([0; 1600]);
            if lie == "differe" {
                let mut out = std::io::stdout();
                out.write_all(&answer).unwrap();
                out.flush().unwrap();
                std::thread::sleep(Duration::from_millis(200));
                answer.clear();
            }
            answer.extend(next);
            answer
        }
        _ => return,
    };
    let mut out = std::io::stdout();
    let _ = out.write_all(&answer);
    // Le parent exige une image entière : celle de « ancien », « etroit » et « lien » est complète,
    // pour que le refus vienne du mensonge et pas d'un flux court.
    if matches!(lie, "ancien" | "etroit" | "lien") {
        let _ = out.write_all(&[255; 1600]);
    }
    let _ = out.flush();
    // « differe » doit être encore là au message suivant : mort, il serait remplacé, et c'est un
    // enfant neuf qui répondrait, honnêtement. Le parent le tue bien avant.
    std::thread::sleep(if lie == "differe" {
        Duration::from_secs(60)
    } else {
        Duration::from_millis(500)
    });
}

fn lying_children_are_failures() {
    for (lie, expected) in [
        ("muet", Failure::Died),
        ("bavard", Failure::Protocol),
        ("immense", Failure::Protocol),
        ("coupe", Failure::Died),
        ("ancien", Failure::Protocol),
        ("etroit", Failure::Protocol),
        ("lien", Failure::Protocol),
    ] {
        let viewer = patient(liar(lie));
        let failure = viewer.render_html(&request("<p>x")).unwrap_err();
        assert_eq!(failure, expected, "{lie}");
    }
}

/// L'écriture d'une longue demande échoue quand l'enfant sort : son motif est quand même lu.
fn a_refusal_before_the_end_of_the_request_keeps_its_reason() {
    let long = "x".repeat(8 * 1024 * 1024);
    for (lie, expected) in [("refus", Failure::Format), ("muet", Failure::Died)] {
        let viewer = patient(liar(lie));
        let failure = viewer.render_html(&request(long.as_str())).unwrap_err();
        assert_eq!(failure, expected, "{lie}");
    }
}

/// Un enfant abîmé par un message ne choisit pas ce que montre le suivant.
fn an_answer_in_advance_is_never_shown() {
    let white = |page: &Rendered| count(page, [255; 3]) == 400;
    // Les octets en trop sont là : l'enfant est remplacé, et le suivant répond pour lui-même.
    let viewer = patient(liar("prevoyant"));
    assert!(white(&viewer.render_html(&request("<p>un")).unwrap()));
    assert!(white(&viewer.render_html(&request("<p>deux")).unwrap()));
    // Ils arrivent plus tard : le numéro, qu'il n'a pas pu deviner, les fait refuser.
    let viewer = patient(liar("differe"));
    assert!(white(&viewer.render_html(&request("<p>un")).unwrap()));
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(
        viewer.render_html(&request("<p>deux")).unwrap_err(),
        Failure::Protocol
    );
}

/// L'enfant ne lance aucun processus.
#[cfg(windows)]
fn a_child_launches_nothing() {
    // Le contrôle d'abord : hors de l'objet de travail, ce même enfant y arrive.
    let mut child = std::process::Command::new(liar("lanceur"))
        .arg(mailview::CHILD_FLAG)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&[0]).unwrap();
    let out = child.wait_with_output().unwrap().stdout;
    assert!(String::from_utf8_lossy(&out).contains("Format"));

    let failure = patient(liar("lanceur"))
        .render_html(&request("<p>x"))
        .unwrap_err();
    assert_eq!(failure, Failure::Corrupt);
}

/// Sous Linux, l'enfant pose lui-même ses limites : on les relit sur le vrai, dans `/proc`. Leur
/// effet est vérifié dans `mailbound`.
#[cfg(target_os = "linux")]
fn a_child_launches_nothing() {
    let viewer = viewer();
    viewer.render_html(&request("<p>x")).unwrap();
    let me = std::process::id().to_string();
    let child = std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|it| Some(it.ok()?.path()))
        .find(|path| {
            std::fs::read_to_string(path.join("stat")).is_ok_and(|stat| {
                let after = stat.rsplit(')').next().unwrap_or_default();
                after.split_whitespace().nth(1) == Some(me.as_str())
            })
        })
        .unwrap();
    let limits = std::fs::read_to_string(child.join("limits")).unwrap();
    let line = limits
        .lines()
        .find(|line| line.starts_with("Max processes"))
        .unwrap();
    assert_eq!(line.split_whitespace().nth(2), Some("0"), "{line}");
    let watched = std::fs::read_dir(child.join("task")).unwrap().any(|task| {
        std::fs::read_to_string(task.unwrap().path().join("comm"))
            .is_ok_and(|name| name.starts_with("mailbound-paren"))
    });
    assert!(watched, "personne n'attend la mort du parent");
}

fn a_child_that_never_answers_is_killed() {
    let limits = Limits {
        cpu: Duration::from_millis(300),
        wall: Duration::from_secs(1),
        ..Limits::default()
    };
    let viewer = Viewer::with_limits(liar("sourd"), limits);
    let started = Instant::now();
    assert_eq!(
        viewer.render_html(&request("<p>x")).unwrap_err(),
        Failure::Timeout
    );
    assert!(started.elapsed() < PATIENCE);

    // Celui qui calcule tombe sur le temps **processeur**, l'horloge n'ayant rien dit.
    let viewer = Viewer::with_limits(
        liar("affaire"),
        Limits {
            wall: Duration::from_secs(600),
            ..limits
        },
    );
    assert_eq!(
        viewer.render_html(&request("<p>x")).unwrap_err(),
        Failure::Timeout
    );
}

/// Poser une variable dans ce processus est `unsafe` : le parent de ce cas est donc ce binaire,
/// relancé avec le jeton.
fn the_environment_is_not_inherited() {
    let run = std::process::Command::new(std::env::current_exe().unwrap())
        .env(ENV_ROLE, "1")
        .env("MAILCORE_TOKEN", "secret")
        .env("MAILCORE_MCP_TOKEN", "secret")
        .status()
        .unwrap();
    assert!(
        run.success(),
        "le jeton a passé, ou le contrôle ne le voit pas"
    );
}

fn the_token_stays_with_the_parent() {
    // Le contrôle positif d'abord : lancé sans la liste blanche, ce même enfant voit le jeton.
    let mut child = std::process::Command::new(liar("jeton"))
        .arg(mailview::CHILD_FLAG)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&[0]).unwrap();
    let out = child.wait_with_output().unwrap().stdout;
    assert!(String::from_utf8_lossy(&out).contains("Format"));

    let failure = patient(liar("jeton"))
        .render_html(&request("<p>x"))
        .unwrap_err();
    assert_eq!(failure, Failure::Corrupt);
}
