//! Ce que coûtent les filtres : la passe après chaque moisson, et « Appliquer à la boîte de
//! réception » sur une grosse boîte.
//!
//! ## Pourquoi cette mesure existe
//!
//! `filters.apply` lit **toute** la boîte de réception, et `maild` l'a d'abord servi sous le
//! verrou de la boîte : pendant ce temps, aucune page, aucun message ouvert. Une condition sur
//! les destinataires lit en plus les en-têtes de chaque message dans son blob. Le premier relevé,
//! le 2026-12-10 — plusieurs secondes sur trente mille messages avec une condition sur les
//! destinataires, sous Windows, machine pas au repos —, en a fait un job de fond (`maild`, `Kind::FilterApply`) avant
//! la première version publiée. Le banc reste pour la passe qui suit chaque moisson, et pour
//! qu'un changement de `apply_now` se mesure.
//!
//! ## Elle crée son propre store, et n'accepte aucun chemin
//!
//! Pas de `--store` : le banc écrit, et un paramètre qui peut désigner le store réel le
//! désignera (`measure-attachment`, 2026-09-09). Le répertoire est jetable et effacé en partant.
//!
//! ## Le corpus est synthétique, et c'est dit
//!
//! Des en-têtes à rallonge — des `Received` comme en porte un vrai courrier —, un corps de
//! quelques kilooctets, trois destinataires. Ce qui est mesuré fidèlement est l'ordre de grandeur
//! par message, et le rapport entre une condition sur le store et une condition qui lit le blob.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use camino::Utf8PathBuf;
use mailcore::Store;
use mailcore::store::filters::{Condition, Field, FilterId, FilterSpec, Operator};

/// Combien d'expéditeurs différents ; un message sur `SENDERS` vient de la lettre filtrée.
const SENDERS: usize = 50;

/// Point d'entrée de la sous-commande.
///
/// # Errors
///
/// Si le store jetable ne peut pas être créé, ou si une passe échoue.
pub fn measure(messages: usize) -> Result<()> {
    let dir = tempfile::tempdir().context("répertoire jetable")?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| anyhow::anyhow!("chemin non UTF-8 : {}", path.display()))?;

    println!("Banc des filtres");
    println!("  corpus synthétique : {messages} messages dans la boîte de réception");
    println!("  store jetable      : créé et effacé par ce banc\n");

    let store = Store::open(&root).context("ouverture du store jetable")?;
    let world = seed(&store, messages)?;
    let by_sender = filter(
        &store,
        &world,
        "expéditeur",
        Condition {
            field: Field::From,
            operator: Operator::Is,
            value: sender(0),
        },
    )?;
    let by_recipient = filter(
        &store,
        &world,
        "destinataires",
        Condition {
            field: Field::Recipients,
            operator: Operator::Contains,
            value: "liste-3@exemple.invalid".to_owned(),
        },
    )?;

    // La première passe pose le repère : elle n'est pas mesurée comme une passe ordinaire.
    let first = mailcore::filters::update(&store, None, 1).context("première passe")?;
    anyhow::ensure!(first.started == 1, "le repère n'a pas été posé");

    println!("{:<48} {:>10} {:>10} {:>10}", "", "jetée", "2ᵉ", "3ᵉ");
    let mut rows: Vec<(String, [Duration; 3])> = Vec::new();
    for (name, id) in [
        ("appliquer à blanc, condition sur l'expéditeur", by_sender),
        (
            "appliquer à blanc, condition sur les destinataires",
            by_recipient,
        ),
    ] {
        let mut runs = [Duration::ZERO; 3];
        for run in &mut runs {
            let at = Instant::now();
            let applied =
                mailcore::filters::apply_now(&store, id, true, 1, &mailcore::Progress::new())
                    .with_context(|| format!("application : {name}"))?;
            *run = at.elapsed();
            anyhow::ensure!(
                applied.matched > 0,
                "{name} : rien ne correspond, le banc est faux"
            );
        }
        rows.push((name.to_owned(), runs));
    }

    let mut idle = [Duration::ZERO; 3];
    for run in &mut idle {
        let at = Instant::now();
        let stats = mailcore::filters::update(&store, None, 1).context("passe à vide")?;
        *run = at.elapsed();
        anyhow::ensure!(
            stats.examined == 0,
            "la passe à vide a examiné quelque chose"
        );
    }
    rows.push(("passe après une moisson sans arrivée".to_owned(), idle));

    let mut one = [Duration::ZERO; 3];
    for (rank, run) in one.iter_mut().enumerate() {
        add(&store, &world, messages + rank)?;
        let at = Instant::now();
        let stats = mailcore::filters::update(&store, None, 1).context("passe d'une arrivée")?;
        *run = at.elapsed();
        anyhow::ensure!(stats.examined == 1, "la passe n'a pas examiné l'arrivée");
    }
    rows.push(("passe après une arrivée (deux filtres)".to_owned(), one));

    // **Une fois lu** (version 21) : chaque passe relit toutes les attentes de la boîte. Le pire
    // cas — toute la boîte de réception attend, non lue — borne ce que coûtent des lettres
    // d'information qu'on ne lit jamais.
    let after_read = store
        .save_filter(
            None,
            &FilterSpec {
                account: world.account,
                name: "une fois lu".to_owned(),
                enabled: true,
                match_all: true,
                conditions: vec![Condition {
                    field: Field::From,
                    operator: Operator::EndsWith,
                    value: "@exemple.invalid".to_owned(),
                }],
                target: world.target,
                after_read: Some(true),
            },
            1,
        )
        .context("écriture du filtre « une fois lu »")?
        .id;
    let applied =
        mailcore::filters::apply_now(&store, after_read, false, 1, &mailcore::Progress::new())
            .context("application du filtre « une fois lu »")?;
    anyhow::ensure!(
        applied.staged == 0 && applied.waiting > 0,
        "rien n'attend la lecture, le banc est faux"
    );
    let mut waiting = [Duration::ZERO; 3];
    for run in &mut waiting {
        let at = Instant::now();
        let stats = mailcore::filters::update(&store, None, 1).context("passe des attentes")?;
        *run = at.elapsed();
        anyhow::ensure!(
            stats.staged == 0 && stats.settled == 0,
            "la passe a tranché une attente non lue"
        );
    }
    rows.push((
        format!("passe sans arrivée, {} attentes non lues", applied.waiting),
        waiting,
    ));

    for (name, runs) in &rows {
        println!(
            "{name:<48} {:>10} {:>10} {:>10}",
            show(runs[0]),
            show(runs[1]),
            show(runs[2])
        );
    }
    println!(
        "\nLire la dispersion avant la médiane : la première exécution est jetée, les deux \
         suivantes doivent s'accorder."
    );
    Ok(())
}

fn show(elapsed: Duration) -> String {
    let ms = elapsed.as_secs_f64() * 1000.0;
    if ms >= 100.0 {
        format!("{ms:.0} ms")
    } else {
        format!("{ms:.2} ms")
    }
}

struct World {
    account: mailcore::AccountId,
    inbox: mailcore::FolderId,
    target: mailcore::FolderId,
}

fn filter(store: &Store, world: &World, name: &str, condition: Condition) -> Result<FilterId> {
    Ok(store
        .save_filter(
            None,
            &FilterSpec {
                account: world.account,
                name: name.to_owned(),
                enabled: true,
                match_all: true,
                conditions: vec![condition],
                target: world.target,
                after_read: None,
            },
            1,
        )
        .context("écriture d'un filtre")?
        .id)
}

fn seed(store: &Store, messages: usize) -> Result<World> {
    use mailcore::{AuthKind, FolderKind, Security, Server, SyncState};

    let writer = store.writer()?;
    let account = writer.upsert_imap_account(
        "moi@exemple.invalid",
        &Server {
            host: "imap.exemple.invalid".to_owned(),
            port: 993,
            username: "moi@exemple.invalid".to_owned(),
            auth: AuthKind::Password,
            security: Security::Tls,
        },
    )?;
    let inbox = writer.upsert_folder(account, "INBOX", FolderKind::Inbox)?;
    let target = writer.upsert_folder(account, "Lettres", FolderKind::Other)?;
    for (folder, validity, name) in [(inbox, 1_000, "INBOX"), (target, 2_000, "Lettres")] {
        writer.set_sync_state(
            folder,
            &SyncState {
                remote_name: name.as_bytes().to_vec(),
                uidvalidity: Some(validity),
                synced_at: Some(1),
                ..SyncState::default()
            },
        )?;
    }
    writer.commit()?;
    let world = World {
        account,
        inbox,
        target,
    };

    let at = Instant::now();
    // Une transaction par millier : le banc mesure les filtres, pas son propre remplissage.
    for start in (0..messages).step_by(1_000) {
        let writer = store.writer()?;
        for index in start..messages.min(start + 1_000) {
            insert(store, &writer, &world, index)?;
        }
        writer.commit()?;
    }
    println!("Corpus préparé en {:.1?}\n", at.elapsed());
    Ok(world)
}

fn add(store: &Store, world: &World, index: usize) -> Result<()> {
    let writer = store.writer()?;
    insert(store, &writer, world, index)?;
    writer.commit()?;
    Ok(())
}

fn insert(
    store: &Store,
    writer: &mailcore::store::write::Writer<'_>,
    world: &World,
    index: usize,
) -> Result<()> {
    use mailcore::store::write::NewMessage;
    use mailcore::{MessageFlags, RemoteCopy};

    let raw = synthetic(index);
    let blob = store.blobs().put(raw.as_bytes())?.hash;
    let date = 1_700_000_000 + index as i64;
    let from = sender(index);
    let subject = format!("Message {index}");
    let (id, _) = writer.insert_message(&NewMessage {
        blob,
        rfc822_id: None,
        date,
        from_addr: &from,
        from_name: None,
        subject: &subject,
        size: raw.len() as u64,
        has_attachments: false,
    })?;
    writer.record_copy(&RemoteCopy {
        folder: world.inbox,
        uid: u32::try_from(index + 1).context("trop de messages pour des UID")?,
        message: id,
        flags: MessageFlags::empty(),
        modseq: None,
    })?;
    writer.insert_ref(id, world.inbox, date, MessageFlags::empty())?;
    Ok(())
}

fn sender(index: usize) -> String {
    format!("expediteur-{}@exemple.invalid", index % SENDERS)
}

/// Un message aux en-têtes d'un vrai courrier : une dizaine de `Received`, un `DKIM-Signature`,
/// trois destinataires, puis un corps de quelques kilooctets.
fn synthetic(index: usize) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(8 * 1024);
    for hop in 0..10 {
        let _ = write!(
            out,
            "Received: from relais-{hop}.exemple.invalid (relais-{hop}.exemple.invalid \
             [192.0.2.{hop}])\r\n\tby mx.exemple.invalid with ESMTPS id {index:08x}{hop}\r\n\t\
             for <moi@exemple.invalid>; Thu, 10 Dec 2026 10:00:00 +0100\r\n"
        );
    }
    let _ = write!(
        out,
        "DKIM-Signature: v=1; a=rsa-sha256; d=exemple.invalid; s=s1; h=from:to:subject;\r\n\t\
         b={}\r\n",
        "A".repeat(340)
    );
    let _ = write!(
        out,
        "From: Expéditeur <{}>\r\nTo: moi@exemple.invalid, autre-{}@exemple.invalid\r\n\
         Cc: liste-{}@exemple.invalid\r\nSubject: Message {index}\r\n\
         Date: Thu, 10 Dec 2026 10:00:00 +0100\r\n\
         Message-ID: <{index}.banc@exemple.invalid>\r\nMIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\r\n",
        sender(index),
        index % 7,
        index % 11,
    );
    for line in 0..60 {
        let _ = write!(
            out,
            "Ligne {line} du message {index}, assez longue pour peser ce qu'un courrier pèse.\r\n"
        );
    }
    out
}
