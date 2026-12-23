//! Le processus qu'on tue : la file d'envoi, la relève et l'index du produit, sur une boîte d'essai.
//!
//! Le vrai `maild` ne peut pas joindre un faux serveur (voir [`super`]). Ce porteur appelle les mêmes
//! fonctions que lui et n'en réécrit aucune ; il n'ouvre lui-même que la connexion, en clair, vers
//! `127.0.0.1`.
//!
//! Il fait un tour, écrit [`DONE`], et recommence à chaque ligne lue. La fin de l'entrée standard est
//! l'arrêt normal. Un endroit où l'on doit le tuer s'annonce par [`HELD`].

use std::io::{BufRead, Read, Write};
use std::net::{IpAddr, TcpStream};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use camino::Utf8Path;
use clap::ValueEnum;
use mailcore::index::upgrade::{self, Pace, Pass};
use mailcore::{Account, Progress, Store};

use super::{PASSWORD, Sabotage, now};

pub(super) const DONE: &str = "TOUR FAIT";
pub(super) const HELD: &str = "RETENU";

/// Ce que porte ce processus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Role {
    /// La file d'envoi.
    Envoi,
    /// La même, arrêtée entre l'accord du serveur et l'écriture de `sent`.
    EnvoiAccorde,
    /// La synchronisation, puis l'index, les fils et le carnet.
    Releve,
    /// La construction de l'index, puis sa bascule.
    Index,
    /// La même, arrêtée au milieu de la construction, une partie validée.
    IndexConstruction,
    /// La même, arrêtée entre la construction et la bascule.
    IndexConstruit,
}

pub(crate) fn run(root: &Utf8Path, role: Role, sabotage: Option<Sabotage>) -> Result<()> {
    ensure!(
        root.join(crate::captures::MARKER).is_file(),
        "{root} n'est pas une boîte d'essai"
    );
    // Pas `guard::open_store` : il lit le schéma dans l'en-tête du fichier, où celui d'une boîte neuve
    // n'est pas encore — il est dans `-wal`. Le marqueur dit ici que la boîte est à nous.
    let store = Store::open(root)?;
    let accounts = store.usable_accounts()?;
    for server in accounts
        .iter()
        .flat_map(|it| [&it.server, &it.submission])
        .flatten()
    {
        let local = server
            .host
            .parse::<IpAddr>()
            .is_ok_and(|it| it.is_loopback());
        ensure!(local, "un compte de cette boîte sort de la machine");
    }
    if let Some(sabotage) = sabotage {
        spoil(&store, &accounts, sabotage)?;
        if sabotage == Sabotage::BasculerTropTot {
            // Un tour de plus le réparerait : le produit voit au démarrage ce qui manque.
            return say(DONE);
        }
    }

    let mut lines = std::io::stdin().lock().lines();
    loop {
        match role {
            Role::Envoi | Role::EnvoiAccorde => send(&store, &accounts, role)?,
            Role::Releve => fetch(&store, &accounts)?,
            Role::Index | Role::IndexConstruction | Role::IndexConstruit => index(&store, role)?,
        }
        say(DONE)?;
        if lines.next().transpose()?.is_none() {
            return Ok(());
        }
    }
}

fn say(word: &str) -> Result<()> {
    let mut out = std::io::stdout();
    writeln!(out, "{word}")?;
    out.flush()?;
    Ok(())
}

/// S'annonce et attend d'être tué.
fn held() -> ! {
    let _ = say(HELD);
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

fn dial(server: &mailcore::Server) -> std::io::Result<TcpStream> {
    let stream = TcpStream::connect((server.host.as_str(), server.port))?;
    // Plus long que toute retenue : c'est la mort du processus qui doit couper, pas un délai.
    stream.set_read_timeout(Some(Duration::from_secs(300)))?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

struct Plain<'a> {
    server: &'a mailcore::Server,
    held_once_accepted: bool,
}

impl mailsmtp::Transport for Plain<'_> {
    fn deliver(
        &mut self,
        job: &mailcore::Outgoing,
        body: &mut dyn Read,
        frontier: &mut dyn FnMut() -> mailsmtp::Result<()>,
    ) -> mailsmtp::Result<()> {
        let stream = dial(self.server).map_err(|source| mailsmtp::Error::Unsendable {
            reason: format!("faux serveur d'envoi injoignable : {source}"),
        })?;
        let mut client = mailsmtp::Client::greet(stream)?;
        client.ehlo("essai.invalid")?;
        client.auth(
            &self.server.username,
            mailsmtp::client::Credential::Password(PASSWORD),
        )?;
        mailsmtp::submit::converse(&mut client, job, body, frontier)?;
        if self.held_once_accepted {
            held();
        }
        client.quit();
        Ok(())
    }
}

fn send(store: &Store, accounts: &[Account], role: Role) -> Result<()> {
    for job in store.deliverable(now(), 20)? {
        let server = accounts
            .iter()
            .find(|it| it.id == job.account)
            .and_then(|it| it.submission.as_ref())
            .context("compte sans serveur d'envoi")?;
        let mut transport = Plain {
            server,
            held_once_accepted: role == Role::EnvoiAccorde,
        };
        mailsmtp::deliver_one(store, &mut transport, &job, now())?;
    }
    Ok(())
}

/// Dans l'ordre de la tâche de synchronisation de `maild`.
fn fetch(store: &Store, accounts: &[Account]) -> Result<()> {
    let progress = Progress::new();
    for account in accounts {
        let Some(server) = &account.server else {
            continue;
        };
        let mut client = mailsync::Client::greet(dial(server)?)?;
        client.login(&server.username, PASSWORD)?;
        let report = mailsync::sync_account_over(&mut client, store, account.id, &progress)?;
        ensure!(report.failures.is_empty(), "relève : {:?}", report.failures);
    }
    mailcore::index::update(store, &progress)?;
    mailcore::thread::update(store, &progress)?;
    mailcore::contacts::update(store, &progress)?;
    Ok(())
}

/// Comme `maild::improve` : ce qui manque, puis la bascule.
fn index(store: &Store, role: Role) -> Result<()> {
    if !upgrade::wanted(store)? {
        return Ok(());
    }
    let seen = std::cell::Cell::new(0_u32);
    let busy = || {
        seen.set(seen.get() + 1);
        if role == Role::IndexConstruction {
            match seen.get() {
                // Le pas de validation du produit est de dix secondes : le message suivant valide.
                100 => std::thread::sleep(Duration::from_millis(10_500)),
                200 => held(),
                _ => {}
            }
        }
        false
    };
    let pace = Pace {
        busy: &busy,
        stop: &|| false,
        free: &upgrade::free_space,
    };
    let progress = Progress::new();
    match upgrade::advance(store, &progress, &pace)? {
        Pass::Ready => {}
        other => bail!("construction arrêtée : {other:?}"),
    }
    if role == Role::IndexConstruit {
        held();
    }
    // Le juge compte à partir d'ici pour tuer pendant la bascule.
    say(HELD)?;
    ensure!(upgrade::finish(store, &progress)?, "bascule non faite");
    Ok(())
}

/// Ce que ferait un produit dont la règle est retirée. Chaque sabotage doit faire tomber le juge.
fn spoil(store: &Store, accounts: &[Account], sabotage: Sabotage) -> Result<()> {
    let db = rusqlite::Connection::open(store.root().join("index.sqlite"))?;
    db.busy_timeout(Duration::from_secs(10))?;
    let changed = match sabotage {
        Sabotage::Rejouer => db.execute(
            "UPDATE outbox SET state = 'queued', retry_after = NULL WHERE state = 'committing'",
            [],
        )?,
        Sabotage::Oublier => db.execute("DELETE FROM outbox WHERE state <> 'sent'", [])?,
        Sabotage::Recopier => db.execute("UPDATE moves SET state = 'pending'", [])?,
        Sabotage::PurgerSansCopie => {
            let (uid, owner): (u32, i64) = db.query_row(
                "SELECT m.uid, f.account_id FROM moves m JOIN folders f ON f.id = m.folder_id",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let server = accounts
                .iter()
                .find(|it| it.id.0 == owner)
                .and_then(|it| it.server.as_ref())
                .context("compte sans serveur")?;
            purge(server, uid)?;
            db.execute("DELETE FROM moves", [])?
        }
        Sabotage::BasculerTropTot => {
            std::fs::remove_file(store.search_dir().join("en-construction"))?;
            1
        }
        // Le juge n'envoie pas le porteur du tout.
        Sabotage::PasDeReprise | Sabotage::PasDeRattrapage => 1,
    };
    ensure!(changed > 0, "{sabotage:?} n'a rien changé");
    Ok(())
}

/// Retire un message de la source sans l'avoir copié.
fn purge(server: &mailcore::Server, uid: u32) -> Result<()> {
    let mut stream = dial(server)?;
    let mut lines = std::io::BufReader::new(stream.try_clone()?).lines();
    lines.next().context("pas d'accueil")??;
    for command in [
        format!("LOGIN \"{}\" \"{PASSWORD}\"", server.username),
        "SELECT \"INBOX\"".to_owned(),
        format!("UID STORE {uid} +FLAGS.SILENT (\\Deleted)"),
        format!("UID EXPUNGE {uid}"),
    ] {
        write!(stream, "s {command}\r\n")?;
        loop {
            let line = lines.next().context("réponse coupée")??;
            if let Some(said) = line.strip_prefix("s ") {
                ensure!(said.starts_with("OK"), "sabotage refusé : {said}");
                break;
            }
        }
    }
    Ok(())
}
