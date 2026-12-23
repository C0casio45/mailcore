//! Les coupures, famille par famille.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use camino::{Utf8Path, Utf8PathBuf};
use mailcore::{AccountId, AuthKind, OutboxId, Security, Store};
use mailfake::{Config, Mailbox, Message, Server};
use mailsmtp::compose::{Address, Draft};
use serde_json::Value;

use super::driver::{
    Daemon, PATIENCE, Porter, copy_dir, fresh, letter, mail, mail_index_killed, profile,
};
use super::porteur::Role;
use super::relay::{After, Hold, Relay, Sink};
use super::{Family, ME, PASSWORD, Sabotage, Tools, Verdict, contains, now};

pub(super) fn play(tools: &Tools, family: Family, sabotage: Option<Sabotage>) -> Result<Verdict> {
    let name = match sabotage {
        None => format!("{family:?}"),
        Some(sabotage) => format!("{family:?}-{sabotage:?}"),
    };
    let root = tools.work.join(name.to_lowercase());
    match family {
        Family::Envoi => sending(tools, &fresh(&root)?, sabotage),
        Family::Deplacement => moving(tools, &fresh(&root)?, sabotage),
        Family::Releve => fetching(tools, &fresh(&root)?, sabotage),
        Family::Index | Family::Retour => {
            // La copie apporte son marqueur.
            copy_dir(&imported(tools)?, &root)?;
            if family == Family::Index {
                indexing(tools, &root, sabotage)
            } else {
                returning(tools, &root, sabotage)
            }
        }
    }
}

/// Déclare un compte dont la lecture et l'envoi passent par ces relais. Deux comptes de même hôte et
/// de même identifiant n'en feraient qu'un : `login` les distingue.
fn account(store: &Store, login: &str, imap: &Relay, smtp: &Relay) -> Result<AccountId> {
    let server = |relay: &Relay| mailcore::Server {
        host: relay.address().ip().to_string(),
        port: relay.address().port(),
        username: login.to_owned(),
        auth: AuthKind::Password,
        // Le produit n'a pas de variante en clair : lui échouerait ici, le porteur ouvre lui-même.
        security: Security::Tls,
    };
    let writer = store.writer()?;
    let id = writer.upsert_imap_account(login, &server(imap))?;
    writer.set_submission(id, Some(&server(smtp)))?;
    writer.commit()?;
    Ok(id)
}

// --- envoi ---------------------------------------------------------------------------------------

struct Cut {
    name: &'static str,
    hold: Option<Hold>,
    /// Ce que le serveur a reçu quand on coupe.
    received: usize,
    /// Ce que `mail outbox` doit en dire après la coupure.
    shown: &'static str,
    /// Et ce qu'il doit en dire après la reprise.
    then: &'static str,
}

const DOUBT: &str = "DOUTEUX — peut-être parti, aucune reprise automatique";

const SENDING: [Cut; 4] = [
    Cut {
        name: "avant-enveloppe",
        hold: Some(Hold {
            on: "MAIL FROM",
            nth: 1,
            after: After::Nothing,
        }),
        received: 0,
        shown: "interrompu avant le corps — sera repris",
        then: "envoyé",
    },
    Cut {
        name: "pendant-corps",
        hold: Some(Hold {
            on: "DATA\r\n",
            nth: 1,
            after: After::Request(20_000),
        }),
        received: 0,
        shown: DOUBT,
        then: DOUBT,
    },
    Cut {
        name: "point-final",
        hold: Some(Hold {
            on: "\r\n.\r\n",
            nth: 1,
            after: After::Reply(0),
        }),
        received: 1,
        shown: DOUBT,
        then: DOUBT,
    },
    Cut {
        name: "apres-accord",
        hold: None,
        received: 1,
        shown: DOUBT,
        then: DOUBT,
    },
];

fn queue(store: &Store, account: AccountId, subject: &str, bytes: usize) -> Result<OutboxId> {
    let line = "Une ligne inventée, pour que le corps dure.\n";
    let draft = Draft::new(
        Address::parse(ME, None)?,
        vec![Address::parse("camille@essai.invalid", None)?],
        subject,
        &line.repeat(bytes / line.len() + 1),
    );
    Ok(mailsmtp::queue::stage(store, account, &draft, now(), 0)?.0)
}

/// La ligne de la file, telle que `mail outbox` la montre.
fn shown(tools: &Tools, root: &Utf8Path, id: OutboxId) -> Result<Option<String>> {
    let (ok, said) = mail(tools, root, &["outbox"])?;
    ensure!(ok, "mail outbox : {said}");
    let start = format!("#{} ", id.0);
    Ok(said
        .lines()
        .find(|it| it.starts_with(&start))
        .and_then(|it| Some(it.rsplit_once('[')?.1.trim_end_matches(']').to_owned())))
}

/// La ligne de la file, telle que `maild` la rend.
fn listed(daemon: &mut Daemon, id: OutboxId) -> Result<Value> {
    daemon
        .call("outbox.list", &Value::Null)?
        .as_array()
        .context("file")?
        .iter()
        .find(|it| it["id"] == id.0)
        .cloned()
        .with_context(|| format!("ligne {} absente", id.0))
}

fn sending(tools: &Tools, root: &Utf8Path, sabotage: Option<Sabotage>) -> Result<Verdict> {
    let mut verdict = Verdict::default();
    let sink = Sink::start()?;
    let relay = Relay::to(sink.address())?;
    let store = Store::open(root)?;
    let account = account(&store, ME, &relay, &relay)?;
    let subject = |cut: &Cut| format!("Subject: {}", cut.name);
    let mut lines = Vec::new();

    for cut in &SENDING {
        let wanted = match sabotage {
            Some(Sabotage::Rejouer) => cut.name == "point-final",
            Some(_) => cut.name == "avant-enveloppe",
            None => true,
        };
        if !wanted {
            continue;
        }
        let id = queue(&store, account, cut.name, 200_000)?;
        lines.push((cut, id));
        let role = if let Some(hold) = cut.hold {
            relay.arm(hold);
            Role::Envoi
        } else {
            Role::EnvoiAccorde
        };
        let mut porter = Porter::start(tools, root, role, None)?;
        if cut.hold.is_some() {
            ensure!(relay.wait_held(PATIENCE), "{} : rien de retenu", cut.name);
        } else {
            porter.wait_held()?;
        }

        // Un transfert vivant n'est pas un doute ; le même, son remettant mort, en est un.
        let mut daemon = None;
        if cut.name == "pendant-corps" {
            let mut started = Daemon::start(tools, &tools.maild, root, None)?;
            let line = listed(&mut started, id)?;
            verdict.same(
                "maild, pendant le transfert (en cours, douteux)",
                (line["in_flight"].as_bool(), line["doubtful"].as_bool()),
                (Some(true), Some(false)),
            );
            verdict.same(
                "mail outbox, pendant le transfert",
                shown(tools, root, id)?.as_deref(),
                Some("en cours d'envoi"),
            );
            daemon = Some(started);
        }
        porter
            .kill()
            .with_context(|| format!("coupure {}", cut.name))?;
        relay.release();
        verdict.same(
            &format!("{} : reçu à la coupure", cut.name),
            sink.count(&subject(cut)),
            cut.received,
        );
        verdict.same(
            &format!("{} : affiché après la coupure", cut.name),
            shown(tools, root, id)?.as_deref(),
            Some(cut.shown),
        );
        if let Some(mut daemon) = daemon {
            let line = listed(&mut daemon, id)?;
            verdict.same(
                "maild, remettant mort (en cours, douteux)",
                (line["in_flight"].as_bool(), line["doubtful"].as_bool()),
                (Some(false), Some(true)),
            );
            daemon.stop()?;
        }

        // La reprise, puis l'arrêt normal.
        Porter::start(tools, root, Role::Envoi, sabotage)?.through()?;
        let after = usize::from(cut.then == "envoyé").max(cut.received);
        verdict.same(
            &format!("{} : après reprise, remis au serveur", cut.name),
            sink.count(&subject(cut)),
            after,
        );
        match shown(tools, root, id)? {
            Some(state) => verdict.same(
                &format!("{} : affiché après la reprise", cut.name),
                state.as_str(),
                cut.then,
            ),
            None => verdict.expect(false, format!("{} : absent de la file", cut.name)),
        }
    }
    if sabotage.is_some() {
        return Ok(verdict);
    }

    // Les vrais `maild`, celui d'aujourd'hui puis celui d'avant : leur facteur tourne — le témoin le
    // prouve — et ne touche à aucun doute.
    let doubts = |store: &Store| -> Result<Vec<String>> {
        lines
            .iter()
            .filter(|(cut, _)| cut.then == DOUBT)
            .map(|(_, id)| Ok(format!("{:?}", store.outgoing(*id)?)))
            .collect()
    };
    let (before, reached) = (doubts(&store)?, relay.connections());
    for binary in [&tools.maild, &tools.former] {
        let witness = queue(&store, account, "temoin", 100)?;
        let mut daemon = Daemon::start(tools, binary, root, None)?;
        let until = Instant::now() + PATIENCE;
        while listed(&mut daemon, witness)?["last_error"].is_null() {
            ensure!(
                Instant::now() < until,
                "le facteur de {binary} ne passe pas"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        for (cut, id) in &lines {
            let line = listed(&mut daemon, *id)?;
            verdict.same(
                &format!("{} : douteux pour maild", cut.name),
                line["doubtful"].as_bool(),
                Some(cut.then == DOUBT),
            );
        }
        daemon.stop()?;
        verdict.expect(
            doubts(&store)? == before,
            format!("{binary} a changé une ligne douteuse"),
        );
        let (ok, said) = mail(tools, root, &["outbox", "--cancel", &witness.0.to_string()])?;
        ensure!(ok, "annulation du témoin : {said}");
    }
    verdict.same(
        "connexions du vrai maild au faux serveur",
        relay.connections() - reached,
        0,
    );

    // L'utilisateur tranche avec le vrai `mail` : chacun est remis une fois, et une seule.
    for (cut, id) in lines.iter().filter(|(cut, _)| cut.then == DOUBT) {
        let choice = if cut.received == 0 {
            "--resend"
        } else {
            "--accept"
        };
        let (ok, said) = mail(tools, root, &["outbox", choice, &id.0.to_string()])?;
        ensure!(ok, "mail outbox {choice} : {said}");
    }
    Porter::start(tools, root, Role::Envoi, None)?.through()?;
    for (cut, id) in &lines {
        verdict.same(
            &format!("{} : à la fin, remis au serveur", cut.name),
            sink.count(&subject(cut)),
            1,
        );
        verdict.same(
            &format!("{} : affiché à la fin", cut.name),
            shown(tools, root, *id)?.as_deref(),
            Some("envoyé"),
        );
    }
    Ok(verdict)
}

// --- déplacement ---------------------------------------------------------------------------------

struct Shift {
    name: &'static str,
    /// Chez le serveur qui sait `MOVE`, ou chez celui qui copie puis purge.
    by_move: bool,
    hold: Hold,
    /// Copies dans la source et dans la cible à la coupure.
    left: (usize, usize),
}

const fn hold(on: &'static str, after: After) -> Hold {
    Hold { on, nth: 1, after }
}

const MOVING: [Shift; 7] = [
    Shift {
        name: "avant-copie",
        by_move: false,
        hold: hold("UID COPY", After::Nothing),
        left: (1, 0),
    },
    Shift {
        name: "copie-sans-reponse",
        by_move: false,
        hold: hold("UID COPY", After::Reply(0)),
        left: (1, 1),
    },
    Shift {
        name: "copie-avant-marque",
        by_move: false,
        hold: hold("UID STORE", After::Nothing),
        left: (1, 1),
    },
    Shift {
        name: "copie-avant-purge",
        by_move: false,
        hold: hold("UID EXPUNGE", After::Nothing),
        left: (1, 1),
    },
    Shift {
        name: "purge-sans-reponse",
        by_move: false,
        hold: hold("UID EXPUNGE", After::Reply(0)),
        left: (0, 1),
    },
    Shift {
        name: "avant-move",
        by_move: true,
        hold: hold("UID MOVE", After::Nothing),
        left: (1, 0),
    },
    Shift {
        name: "move-sans-reponse",
        by_move: true,
        hold: hold("UID MOVE", After::Reply(0)),
        left: (0, 1),
    },
];

/// Le message d'un autre client, marqué supprimé et pas encore purgé : jamais à nous.
const FOREIGN: &str = "marque-ailleurs";

fn message(uid: usize, subject: &str, flags: &[&str]) -> Result<Message> {
    let uid = u32::try_from(uid)?;
    Ok(Message {
        uid,
        flags: flags.iter().map(|it| (*it).to_owned()).collect(),
        modseq: u64::from(uid),
        body: letter(uid as usize, subject),
    })
}

fn served(config: Config, login: &str, inbox: Vec<Message>) -> Result<Server> {
    let mut config = config.with_mailboxes(vec![
        Mailbox::new("INBOX", 1_000, inbox),
        Mailbox::new("Archives", 1_001, Vec::new()).with_attribute("\\Archive"),
        Mailbox::new("Sent", 1_002, Vec::new()).with_attribute("\\Sent"),
    ]);
    login.clone_into(&mut config.username);
    PASSWORD.clone_into(&mut config.password);
    Ok(Server::start(config)?)
}

/// Combien de copies d'un message le serveur garde dans cette boîte.
fn copies(server: &Server, mailbox: &str, subject: &str) -> Result<usize> {
    let words = format!("Subject: {subject}\r\n");
    Ok(server
        .mailbox(mailbox)
        .with_context(|| format!("{mailbox} absente"))?
        .messages
        .iter()
        .filter(|it| contains(&it.body, &words))
        .count())
}

fn moving(tools: &Tools, root: &Utf8Path, sabotage: Option<Sabotage>) -> Result<Verdict> {
    let mut verdict = Verdict::default();
    let store = Store::open(root)?;
    let mut homes = Vec::new();
    for by_move in [false, true] {
        let mut inbox = vec![message(1, FOREIGN, &["\\Deleted"])?];
        for (rank, cut) in MOVING.iter().filter(|it| it.by_move == by_move).enumerate() {
            inbox.push(message(rank + 2, cut.name, &[])?);
        }
        let config = Config::with_inbox();
        let config = if by_move { config.with_move() } else { config };
        let login = if by_move { "avec@move.invalid" } else { ME };
        let server = served(config, login, inbox)?;
        let relay = Relay::to(server.address())?;
        let id = account(&store, login, &relay, &relay)?;
        homes.push((id, server, relay));
    }
    Porter::start(tools, root, Role::Releve, None)?.through()?;

    for cut in &MOVING {
        let wanted = match sabotage {
            Some(Sabotage::Recopier) => cut.name == "copie-sans-reponse",
            Some(_) => cut.name == "avant-copie",
            None => true,
        };
        if !wanted {
            continue;
        }
        let (account, server, relay) = &homes[usize::from(cut.by_move)];
        let mut daemon = Daemon::start(tools, &tools.maild, root, None)?;
        let id = daemon
            .page(account.0, "INBOX")?
            .iter()
            .find(|it| it["subject"] == cut.name)
            .and_then(|it| it["id"].as_i64())
            .with_context(|| format!("{} absent de la liste", cut.name))?;
        daemon.stop()?;
        // Le vrai `mail` met en file, puis échoue à pousser : il n'a pas de mot de passe.
        let (pushed, said) = mail(
            tools,
            root,
            &[
                "move",
                "--account",
                &account.0.to_string(),
                "--from",
                "INBOX",
                "--to",
                "Archives",
                &id.to_string(),
            ],
        )?;
        ensure!(!pushed, "mail move a joint un serveur ? {said}");

        relay.arm(cut.hold);
        let porter = Porter::start(tools, root, Role::Releve, None)?;
        ensure!(relay.wait_held(PATIENCE), "{} : rien de retenu", cut.name);
        let left = || -> Result<(usize, usize)> {
            Ok((
                copies(server, "INBOX", cut.name)?,
                copies(server, "Archives", cut.name)?,
            ))
        };
        verdict.same(
            &format!("{} : copies à la coupure (source, cible)", cut.name),
            left()?,
            cut.left,
        );
        porter
            .kill()
            .with_context(|| format!("coupure {}", cut.name))?;
        relay.release();
        let (ok, said) = mail(tools, root, &["move", "--pending"])?;
        verdict.expect(
            ok && said.contains(cut.name),
            format!(
                "{} : déplacement coupé que rien n'affiche : {said}",
                cut.name
            ),
        );

        Porter::start(tools, root, Role::Releve, sabotage)?.through()?;
        let (source, target) = left()?;
        verdict.expect(
            source + target > 0,
            format!("{} : copies chez le serveur : 0", cut.name),
        );
        verdict.same(&format!("{} : copies dans la source", cut.name), source, 0);
        verdict.same(&format!("{} : copies dans la cible", cut.name), target, 1);
        let (_, said) = mail(tools, root, &["move", "--pending"])?;
        verdict.expect(
            said.contains("Aucun déplacement"),
            format!("{} : encore en attente : {said}", cut.name),
        );
    }
    if sabotage.is_some() {
        return Ok(verdict);
    }

    let mut daemon = Daemon::start(tools, &tools.maild, root, None)?;
    for (account, server, _) in &homes {
        for cut in MOVING
            .iter()
            .filter(|it| usize::from(it.by_move) == usize::from(account.0 == homes[1].0.0))
        {
            let mut seen = Vec::new();
            for path in ["INBOX", "Archives"] {
                let rows = daemon.page(account.0, path)?;
                seen.push(rows.iter().filter(|it| it["subject"] == cut.name).count());
            }
            verdict.same(
                &format!("{} : lignes affichées (source, cible)", cut.name),
                seen,
                vec![0, 1],
            );
        }
        verdict.same(
            "le message marqué par un autre client",
            copies(server, "INBOX", FOREIGN)?,
            1,
        );
        let purge = server.commands().into_iter().find(|it| {
            let it = it.to_ascii_uppercase();
            it.starts_with("EXPUNGE") || it.starts_with("CLOSE")
        });
        verdict.same("purge de boîte", purge, None);
    }
    daemon.stop()?;
    Ok(verdict)
}

// --- relève --------------------------------------------------------------------------------------

fn fetching(tools: &Tools, root: &Utf8Path, sabotage: Option<Sabotage>) -> Result<Verdict> {
    const MESSAGES: usize = 250;
    let mut verdict = Verdict::default();
    let inbox = (1..=MESSAGES)
        .map(|uid| message(uid, &format!("recu {uid}"), &[]))
        .collect::<Result<_>>()?;
    let server = served(Config::with_inbox(), ME, inbox)?;
    let relay = Relay::to(server.address())?;
    let store = Store::open(root)?;
    let account = account(&store, ME, &relay, &relay)?;

    // Trois lots de cent : le premier rangé, le deuxième coupé au milieu d'un message.
    relay.arm(Hold {
        on: "BODY[]",
        nth: 2,
        after: After::Reply(5_000),
    });
    let porter = Porter::start(tools, root, Role::Releve, None)?;
    ensure!(relay.wait_held(PATIENCE), "relève : rien de retenu");
    porter.kill().context("coupure de la relève")?;
    relay.release();

    let mut daemon = Daemon::start(tools, &tools.maild, root, None)?;
    let cut = daemon.page(account.0, "INBOX")?.len();
    verdict.expect(
        (100..MESSAGES).contains(&cut),
        format!("à la coupure, {cut} messages : elle n'est pas tombée au milieu"),
    );
    daemon.stop()?;
    println!("  relève coupée à {cut} messages sur {MESSAGES}");

    if sabotage.is_none() {
        Porter::start(tools, root, Role::Releve, None)?.through()?;
    }
    let mut daemon = Daemon::start(tools, &tools.maild, root, None)?;
    let rows = daemon.page(account.0, "INBOX")?;
    let subjects: std::collections::BTreeSet<_> =
        rows.iter().map(|it| it["subject"].to_string()).collect();
    verdict.same(
        "messages dans le dossier (lignes, distincts)",
        (rows.len(), subjects.len()),
        (MESSAGES, MESSAGES),
    );
    if sabotage.is_none() {
        verdict.same("messages trouvés", daemon.found("inventaire")?, MESSAGES);
    }
    daemon.stop()?;
    Ok(verdict)
}

// --- index ---------------------------------------------------------------------------------------

const IMPORTED: usize = 450;
const LATE: usize = 40;

/// Une boîte importée et indexée par le `maild` d'avant, faite une fois.
fn imported(tools: &Tools) -> Result<Utf8PathBuf> {
    let root = tools.work.join("importee");
    if root.is_dir() {
        return Ok(root);
    }
    let root = fresh(&root)?;
    profile(&tools.work.join("profil"), IMPORTED, 0)?;
    profile(&tools.work.join("profil-suite"), IMPORTED, LATE)?;
    let mut daemon = Daemon::start(
        tools,
        &tools.former,
        &root,
        Some(&tools.work.join("profil")),
    )?;
    daemon.work("import")?;
    daemon.work("index")?;
    let found = daemon.found("inventaire")?;
    ensure!(found == IMPORTED, "boîte de départ : {found} trouvés");
    // « inventaires » n'est écrit nulle part : seul l'index d'aujourd'hui le trouve.
    let tolerant = daemon.found("inventaires")?;
    ensure!(tolerant == 0, "l'ancien programme trouve déjà le pluriel");
    daemon.stop()?;
    Ok(root)
}

/// Un vrai `maild` démarre, cherche ce mot, et s'arrête normalement.
fn asked(tools: &Tools, binary: &Utf8Path, root: &Utf8Path, words: &str) -> Result<usize> {
    let mut daemon = Daemon::start(tools, binary, root, None)?;
    let found = daemon.found(words)?;
    daemon.stop()?;
    Ok(found)
}

fn indexing(tools: &Tools, root: &Utf8Path, sabotage: Option<Sabotage>) -> Result<Verdict> {
    let mut verdict = Verdict::default();
    let current = root.join("search-2");
    let mark = current.join("en-construction");
    let all = |verdict: &mut Verdict, when: &str, total: usize| -> Result<()> {
        verdict.same(
            &format!("messages trouvés {when}"),
            asked(tools, &tools.maild, root, "inventaire")?,
            total,
        );
        Ok(())
    };

    if sabotage.is_none() {
        // Le vrai `maild`, tué au milieu d'une réindexation demandée.
        Daemon::start(tools, &tools.maild, root, None)?.killed_while_indexing(100)?;
        verdict.expect(mark.is_file(), "maild tué : l'index neuf n'a pas de témoin");
        all(&mut verdict, "après maild tué en indexant", IMPORTED)?;
        // Le vrai `mail index`, tué au milieu aussi. Le délai se cherche : le PC est plus ou moins chargé.
        let mut delay = Duration::from_millis(800);
        while !mail_index_killed(tools, root, delay)? {
            delay /= 2;
            ensure!(!delay.is_zero(), "mail index finit toujours avant le coup");
        }
        all(&mut verdict, "après mail index tué", IMPORTED)?;
        // Le témoin peut déjà être levé si le coup est tombé tard : la suite repart de rien.
        std::fs::remove_dir_all(&current)?;
    }

    // La construction de fond, une partie validée et l'autre non.
    let mut porter = Porter::start(tools, root, Role::IndexConstruction, None)?;
    porter.wait_held()?;
    porter.kill()?;
    verdict.expect(mark.is_file(), "construction tuée : pas de témoin");
    if sabotage.is_some() {
        Porter::start(tools, root, Role::Index, sabotage)?.through()?;
        all(&mut verdict, "après une bascule trop tôt", IMPORTED)?;
        return Ok(verdict);
    }
    all(&mut verdict, "après la construction tuée", IMPORTED)?;

    // La bascule. La même est rejouée depuis une copie prise juste avant, et tuée de plus en plus tard.
    let mut porter = Porter::start(tools, root, Role::IndexConstruit, None)?;
    porter.wait_held()?;
    porter.kill()?;
    // Du courrier arrive avant la bascule, qui a donc quelque chose à reprendre.
    let mut daemon = Daemon::start(
        tools,
        &tools.former,
        root,
        Some(&tools.work.join("profil-suite")),
    )?;
    daemon.work("import")?;
    daemon.work("index")?;
    daemon.stop()?;
    let total = IMPORTED + LATE;
    let ready = root.join("avant-bascule");
    copy_dir(&current, &ready)?;
    let restore = || -> Result<()> {
        std::fs::remove_dir_all(&current)?;
        copy_dir(&ready, &current)
    };
    let mut porter = Porter::start(tools, root, Role::Index, None)?;
    porter.wait_held()?;
    let began = Instant::now();
    porter.through()?;
    let whole = began.elapsed();

    let before = std::fs::read(ready.join("meta.json"))?;
    // À la coupure : pas validé ; validé, témoin encore là ; en service.
    let mut reached = [0_usize; 3];
    for step in 0..16_u32 {
        restore()?;
        let mut porter = Porter::start(tools, root, Role::Index, None)?;
        porter.wait_held()?;
        if step < 8 {
            std::thread::sleep(whole * step / 8);
        } else {
            // Juste après la validation, avant que le témoin ne soit levé.
            let until = Instant::now() + PATIENCE;
            while std::fs::read(current.join("meta.json")).is_ok_and(|it| it == before) {
                ensure!(Instant::now() < until, "la bascule n'écrit rien");
            }
        }
        let running = porter.kill_if_running()?;
        let state = if !mark.is_file() {
            2
        } else {
            usize::from(std::fs::read(current.join("meta.json"))? != before)
        };
        if running {
            reached[state] += 1;
        }
        all(
            &mut verdict,
            &format!("après la bascule tuée ({state})"),
            total,
        )?;
    }
    println!(
        "  bascule de {} ms, tuée {} fois avant validation, {} entre validation et mise en service, {} après",
        whole.as_millis(),
        reached[0],
        reached[1],
        reached[2]
    );
    verdict.expect(reached[0] > 0, "aucun coup n'est tombé pendant la bascule");

    // Entre la validation et la levée du témoin, il n'y a qu'un instant, que les coups peuvent tous
    // manquer. Lever le témoin est la dernière écriture : le reposer rend l'état exact.
    restore()?;
    Porter::start(tools, root, Role::Index, None)?.through()?;
    std::fs::write(&mark, [])?;
    all(&mut verdict, "index validé, témoin encore là", total)?;
    Porter::start(tools, root, Role::Index, None)?.through()?;
    verdict.expect(!mark.exists(), "le témoin n'est jamais levé");

    restore()?;
    Porter::start(tools, root, Role::Index, None)?.through()?;
    verdict.same(
        "messages trouvés au pluriel, bascule finie",
        asked(tools, &tools.maild, root, "inventaires")?,
        total,
    );
    verdict.same(
        "messages trouvés par l'ancien maild",
        asked(tools, &tools.former, root, "inventaire")?,
        total,
    );
    Ok(verdict)
}

// --- mise à jour, puis retour --------------------------------------------------------------------

fn returning(tools: &Tools, root: &Utf8Path, sabotage: Option<Sabotage>) -> Result<Verdict> {
    let mut verdict = Verdict::default();
    // La mise à jour, tuée net une fois en service.
    Porter::start(tools, root, Role::Index, None)?.through()?;
    let mut daemon = Daemon::start(tools, &tools.maild, root, None)?;
    verdict.same(
        "trouvés au pluriel après la mise à jour",
        daemon.found("inventaires")?,
        IMPORTED,
    );
    daemon.kill()?;

    // Le retour : l'ancien cherche, reçoit, est tué en indexant, recommence, s'arrête.
    let mut daemon = Daemon::start(
        tools,
        &tools.former,
        root,
        Some(&tools.work.join("profil-suite")),
    )?;
    verdict.same(
        "trouvés par l'ancien au retour",
        daemon.found("inventaire")?,
        IMPORTED,
    );
    daemon.work("import")?;
    daemon.killed_while_indexing(100)?;
    let mut daemon = Daemon::start(tools, &tools.former, root, None)?;
    daemon.work("index")?;
    verdict.same(
        "trouvés par l'ancien après réception",
        (daemon.found("inventaire")?, daemon.found("arrivage")?),
        (IMPORTED + LATE, LATE),
    );
    daemon.stop()?;

    // De nouveau à jour. Le fil de fond de `maild` attend une journée dans un essai : le porteur fait
    // son rattrapage.
    let early = asked(tools, &tools.maild, root, "arrivage")?;
    if sabotage.is_none() {
        println!(
            "  avant le rattrapage de fond, le nouveau trouve {early} des {LATE} messages arrivés"
        );
        Porter::start(tools, root, Role::Index, None)?.through()?;
    }
    let mut daemon = Daemon::start(tools, &tools.maild, root, None)?;
    verdict.same(
        "arrivés sous l'ancien, trouvés par le nouveau",
        daemon.found("arrivage")?,
        LATE,
    );
    verdict.same(
        "trouvés au pluriel à la fin",
        daemon.found("inventaires")?,
        IMPORTED + LATE,
    );
    daemon.stop()?;
    verdict.same(
        "trouvés par l'ancien à la fin",
        asked(tools, &tools.former, root, "inventaire")?,
        IMPORTED + LATE,
    );
    Ok(verdict)
}
