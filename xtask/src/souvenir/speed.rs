//! Combien de temps prend une demande comprise, sur une grande boîte inventée — par l'API du démon,
//! à côté de l'ancienne recherche sur les mêmes mots.
//!
//! **Aucun `--store`** : la boîte se construit dans un répertoire jetable. Rien n'est jugé ici : le banc
//! imprime la dispersion, puis la médiane, tour par tour, et c'est à qui lance de jeter le premier.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use mailapi::souvenir::Recollected;
use maild::api::jsonrpc::Api;
use serde_json::{Value, json};

use super::*;

/// Les mots tirés pour le corps des messages : assez pour que l'index ait la taille d'un vrai.
const VOCABULARY: usize = 60_000;
/// Des correspondants de passage, en plus de ceux du banc.
const STRANGERS: usize = 9_000;
/// Combien de fois chaque demande est jouée par tour.
const PLAYS: usize = 25;
/// Ce que l'écran demande.
const PAGE: usize = 100;

/// Une demande, et ce que l'ancienne recherche recevait à la place. `None` : elle ne savait pas.
fn asks() -> Vec<(&'static str, Value, Option<Value>)> {
    let old = |text: &str| Some(json!({"query": text, "limit": PAGE, "places": true}));
    let new = |text: &str| json!({"query": text, "limit": PAGE, "interpret": true, "places": true});
    let mut out = Vec::new();
    for (name, text) in [
        ("mots seuls", "devis contrat"),
        ("un mot courant", "facture"),
        ("personne", "facture de Paul"),
        ("période", "facture en mars 2024"),
        ("pièce pdf", "le pdf du contrat"),
        ("pièce quelconque", "contrat avec une pièce jointe"),
        ("envoyé", "facture que j'ai envoyée"),
        ("dossier", "facture dans le dossier Travaux"),
        (
            "tout ensemble",
            "contrat pdf envoyé à Martine l'an dernier dans le dossier Travaux",
        ),
        ("sans mot", "ce que j'ai envoyé à Martine cet été"),
        ("rien à trouver", "xylophage quincaillier"),
        ("exacte", "\"votre facture\" -relance"),
    ] {
        out.push((name, new(text), old(text)));
    }
    let mut dated = new("facture de Paul");
    dated["sort"] = json!("date");
    let mut former = json!({"query": "facture de Paul", "limit": PAGE, "places": true});
    former["sort"] = json!("date");
    out.push(("par date", dated, Some(former)));
    for (name, filters) in [
        (
            "filtre : année et pièce",
            json!({"since": "2024-01-01", "until": "2025-01-01", "attachment": "any"}),
        ),
        ("filtre : sans corbeille", json!({"bin": false})),
        (
            "filtre : personne",
            json!({"person": {"address": "paul.durand@exemple.invalid"}}),
        ),
    ] {
        out.push((
            name,
            json!({"query": "", "limit": PAGE, "interpret": true, "places": true, "filters": filters}),
            None,
        ));
    }
    let mut clean = new("facture de Paul");
    clean["filters"] = json!({"bin": false});
    out.push(("personne, sans corbeille", clean, None));
    out
}

/// Construit la boîte, puis joue les demandes.
///
/// # Errors
///
/// Si la boîte jetable ne se construit pas, ou si une demande est refusée.
pub fn measure(work: &Utf8Path, messages: usize, rounds: usize) -> Result<()> {
    std::fs::create_dir_all(work).with_context(|| format!("création de {work}"))?;
    let dir = tempfile::tempdir_in(work).context("répertoire jetable")?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| anyhow::anyhow!("chemin non UTF-8 : {}", path.display()))?;
    let at = Instant::now();
    build(&root, messages)?;
    println!("  boîte construite en {:.0} s", at.elapsed().as_secs_f64());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    for round in 1..=rounds {
        println!(
            "\nTour {round}{}",
            if round == 1 { " — à jeter" } else { "" }
        );
        println!(
            "  {:<26} {:>9} | {:>24} {:>8} | {:>24} {:>8} | {:>8}",
            "demande",
            "première",
            "comprise : min – max",
            "médiane",
            "avant : min – max",
            "médiane",
            "trouvés | résultat, compris"
        );
        // Un service neuf par tour. La toute première demande ouvre la connexion à part ; le cache du
        // système, lui, reste chaud.
        let (api, mailbox) = serve(&root)?;
        let (opening, _) = runtime.block_on(played(&api, &asks()[2].1))?;
        println!(
            "  première demande d'un service neuf : {:.1} ms",
            ms(opening)
        );
        for (name, new, old) in asks() {
            let (first, page) = match runtime.block_on(played(&api, &new)) {
                Ok(it) => it,
                Err(why) => {
                    println!("  {name:<26} {why}");
                    continue;
                }
            };
            let first_ms = ms(first);
            let mut after = runtime.block_on(several(&api, &new))?;
            let before = old
                .map(|old| runtime.block_on(several(&api, &old)))
                .transpose()?;
            let shown = |it: &mut Vec<Duration>| {
                it.sort_unstable();
                (
                    format!("{:.1} – {:.1}", ms(it[0]), ms(it[it.len() - 1])),
                    format!("{:.1}", ms(it[it.len() / 2])),
                )
            };
            let (spread, middle) = shown(&mut after);
            let (old_spread, old_middle) = before
                .map(|mut it| shown(&mut it))
                .unwrap_or_else(|| ("—".to_owned(), "—".to_owned()));
            println!(
                "  {name:<26} {first_ms:>9.1} | {spread:>24} {middle:>8} | {old_spread:>24} {old_middle:>8} | {:>8} | {} {}",
                page.total.unwrap_or_default(),
                stamp(&page),
                understood(&page)
            );
            if name == "un mot courant" {
                // La liste de la première demande est sortie depuis : le démon n'en garde que seize.
                let (_, page) = runtime.block_on(played(&api, &new))?;
                let mut next = new.clone();
                next["after"] = json!(page.next);
                let (spread, middle) = shown(&mut runtime.block_on(several(&api, &next))?);
                println!(
                    "  {:<26} {:>9} | {spread:>24} {middle:>8} |",
                    "  la page suivante", ""
                );
            }
            if name == "personne" {
                let ids: Vec<i64> = page.rows.iter().take(20).map(|it| it.row.id).collect();
                let ask = json!({"ids": ids, "words": ["facture"]});
                let mut spent = Vec::new();
                let mut left = 0;
                for _ in 0..PLAYS {
                    let (took, said) = runtime.block_on(asked(&api, "search.excerpts", &ask))?;
                    left = said["pending"].as_array().map_or(0, Vec::len);
                    spent.push(took);
                }
                let (spread, middle) = shown(&mut spent);
                println!(
                    "  {:<26} {:>9} | {spread:>24} {middle:>8} | {left} non regardés",
                    "  ses vingt extraits", ""
                );
            }
            if name == "tout ensemble" {
                let held = held(&runtime, &api, &mailbox, &new)?;
                println!(
                    "  {:<26} la boîte n'est jamais prise plus de {:.2} ms",
                    "  pendant ce temps",
                    ms(held)
                );
            }
        }
    }
    Ok(())
}

fn serve(root: &Utf8Path) -> Result<(Api, Arc<Mutex<mailcore::Mailbox>>)> {
    let mailbox = Arc::new(Mutex::new(mailcore::Mailbox::open(root)?));
    let jobs = maild::jobs::Jobs::start(
        Arc::clone(&mailbox),
        root.to_owned(),
        maild::jobs::Sources::new(Vec::new()),
    );
    Ok((Api::new(Arc::clone(&mailbox), jobs), mailbox))
}

async fn played(api: &Api, params: &Value) -> Result<(Duration, Recollected)> {
    let (spent, answer) = asked(api, "search.query", params).await?;
    Ok((spent, serde_json::from_value(answer)?))
}

async fn asked(api: &Api, method: &str, params: &Value) -> Result<(Duration, Value)> {
    let text = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
    let at = Instant::now();
    let answer = api.handle_message(&text).await.context("sans réponse")?;
    let spent = at.elapsed();
    let mut answer: Value = serde_json::from_str(&answer)?;
    anyhow::ensure!(answer["error"].is_null(), "refusée : {}", answer["error"]);
    Ok((spent, answer["result"].take()))
}

async fn several(api: &Api, params: &Value) -> Result<Vec<Duration>> {
    let mut out = Vec::with_capacity(PLAYS);
    for _ in 0..PLAYS {
        out.push(played(api, params).await?.0);
    }
    Ok(out)
}

/// Le plus long moment où un autre client trouve la boîte prise, pendant des demandes répétées.
fn held(
    runtime: &tokio::runtime::Runtime,
    api: &Api,
    mailbox: &Mutex<mailcore::Mailbox>,
    params: &Value,
) -> Result<Duration> {
    let over = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            let (mut longest, mut since) = (Duration::ZERO, None::<Instant>);
            while !over.load(Ordering::Relaxed) {
                match mailbox.try_lock() {
                    Err(TryLockError::WouldBlock) => {
                        longest = longest.max(since.get_or_insert_with(Instant::now).elapsed());
                    }
                    _ => since = None,
                }
                std::thread::yield_now();
            }
            longest
        });
        let played = runtime.block_on(several(api, params));
        over.store(true, Ordering::Relaxed);
        played?;
        watcher
            .join()
            .map_err(|_| anyhow::anyhow!("le guetteur est mort"))
    })
}

/// L'empreinte de ce qui est rendu, dans l'ordre : la preuve qu'une correction n'y change rien.
fn stamp(page: &Recollected) -> String {
    let mut hasher = blake3::Hasher::new();
    for row in &page.rows {
        hasher.update(format!("{} {:?}\n", row.row.id, row.places).as_bytes());
    }
    hasher.update(format!("{:?} {:?}", page.total, page.complete).as_bytes());
    hasher.finalize().to_hex()[..10].to_owned()
}

/// Ce qui a été compris : un nom de ligne ne prouve pas que la demande a été lue ainsi.
fn understood(page: &Recollected) -> String {
    page.interpretation.as_ref().map_or_else(String::new, |it| {
        let kinds: Vec<String> = it
            .applied
            .iter()
            .map(|it| format!("{:?}", it.kind))
            .collect();
        format!("{} + {} mots", kinds.join(" "), it.words.len())
    })
}

fn ms(it: Duration) -> f64 {
    it.as_secs_f64() * 1e3
}

/// Trois comptes, une soixantaine de dossiers, neuf mille correspondants, une pièce sur quatre et un PDF
/// sur douze messages : l'ordre de grandeur d'une boîte tenue dix ans.
fn build(root: &Utf8Path, messages: usize) -> Result<()> {
    let store = Store::open(root).context("store jetable")?;
    let mut draw = Draw(SEED);
    let words: Vec<String> = (0..VOCABULARY).map(|_| invented(&mut draw)).collect();
    let writer = store.writer()?;
    let mut places = Vec::new();
    for (name, user) in [
        ("Personnel", ME.1),
        ("Travail", "camille@bureau.invalid"),
        ("Association", "camille@jardins.invalid"),
    ] {
        let account = writer.upsert_imap_account(
            name,
            &Server {
                host: format!("imap.{}.invalid", name.to_lowercase()),
                port: 993,
                username: user.to_owned(),
                auth: AuthKind::Password,
                security: Security::Tls,
            },
        )?;
        let mut of = vec![
            writer.upsert_folder(account, "INBOX", FolderKind::Inbox)?,
            writer.upsert_folder(account, "Envoyés", FolderKind::Sent)?,
            writer.upsert_folder(account, "Corbeille", FolderKind::Trash)?,
            writer.upsert_folder(account, "Indésirables", FolderKind::Junk)?,
            writer.upsert_folder(account, "Travaux", FolderKind::Other)?,
        ];
        for index in 0..15 {
            of.push(writer.upsert_folder(
                account,
                &format!("Classement/{index:02}"),
                FolderKind::Other,
            )?);
        }
        places.push(of);
    }
    let (mut pdfs, mut pieces) = (Vec::new(), 0_usize);
    for index in 0..messages {
        let mut mail = ordinary(&mut draw);
        if !mail.sent() && draw.below(2) == 0 {
            let who = draw.below(STRANGERS);
            let (first, last) = (&words[who], &words[who + STRANGERS]);
            mail.from = (
                format!("{first} {last}"),
                format!("{first}.{last}@divers.invalid"),
            );
        }
        // Un mot sur deux pris parmi les mille premiers : une distribution serrée, comme une langue.
        for _ in 0..(20 + draw.below(220)) {
            let bound = if draw.below(2) == 0 {
                1_000
            } else {
                VOCABULARY
            };
            mail.body.push(' ');
            mail.body.push_str(&words[draw.below(bound)]);
        }
        let date = mail.day.map_or(0, |day| day * 86_400 + 43_200);
        let raw = raw(index, &mail);
        let blob = store.blobs().put(raw.as_bytes())?.hash;
        let (id, _) = writer.insert_message(&NewMessage {
            blob,
            rfc822_id: Some(&format!("{index}@souvenir.invalid")),
            date,
            from_addr: &mail.from.1,
            from_name: Some(&mail.from.0),
            subject: &mail.subject,
            size: raw.len() as u64,
            has_attachments: mail.piece.is_some(),
        })?;
        let of = &places[draw.below(places.len())];
        let folder = match draw.below(10) {
            _ if mail.sent() => of[1],
            0 => of[2 + draw.below(2)],
            1..=4 => of[4 + draw.below(16)],
            _ => of[0],
        };
        writer.insert_ref(id, folder, date, MessageFlags::SEEN)?;
        pieces += usize::from(mail.piece.is_some());
        if mail.piece == Some(Piece::Pdf) {
            pdfs.push((id, blob));
        }
    }
    writer.commit()?;
    let scans: Vec<_> = pdfs
        .iter()
        .map(|(id, blob)| {
            (
                *id,
                *blob,
                vec![mailcore::store::pdfs::PdfRecord::Read {
                    rank: 0,
                    hash: *blob.as_bytes(),
                    state: mailcore::attachtext::PdfState::NoText,
                    revision: 1,
                    size: 9,
                    text: None,
                }],
            )
        })
        .collect();
    for (id, blob, records) in &scans {
        store.record_scan(*id, *blob, records)?;
    }
    mailcore::contacts::update(&store, &Progress::new()).context("carnet")?;
    mailcore::index::update(&store, &Progress::new()).context("indexation")?;
    println!(
        "Vitesse d'une demande comprise, boîte inventée\n  {messages} messages, {pieces} avec une pièce, \
         {} avec un PDF, {} dossiers, 3 comptes",
        scans.len(),
        places.iter().map(Vec::len).sum::<usize>(),
    );
    Ok(())
}

/// Un mot inventé, prononçable.
fn invented(draw: &mut Draw) -> String {
    let mut out = String::new();
    for _ in 0..(2 + draw.below(3)) {
        out.push_str(draw.pick(&[
            "b", "c", "d", "f", "g", "l", "m", "n", "p", "r", "s", "t", "v", "tr", "ch", "pl",
        ]));
        out.push_str(draw.pick(&["a", "e", "i", "o", "u", "ou", "an", "on", "é", "in"]));
    }
    out
}
