//! Ce que la relecture du 24 décembre a trouvé dans la synchronisation, et un monde tiré au hasard.
//!
//! Les ordres sont forcés par le flux ([`Hooked`]) : un geste tombe exactement quand une commande part,
//! jamais après une pause.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;

use mailcore::store::filing::{HOLD, Origin, Receipt, Role, Target};
use mailcore::{AccountId, FolderId, MessageFlags, MessageId, Progress, Store};
use mailfake::{Config, Fault, Mailbox, Message, Server};
use mailsync::client::Client;
use mailsync::{AccountReport, Result};

const USER: &str = "marie@perso.invalid";

// --- l'outillage ---------------------------------------------------------------------------------

fn empty_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = reopen(&dir);
    let writer = store.writer().unwrap();
    writer
        .upsert_imap_account(
            "Perso",
            &mailcore::Server {
                host: "imap.perso.invalid".to_owned(),
                port: 993,
                username: USER.to_owned(),
                auth: mailcore::AuthKind::Password,
                security: mailcore::Security::Tls,
            },
        )
        .unwrap();
    writer.commit().unwrap();
    (dir, store)
}

/// Une seconde poignée sur le même store : celle de l'interface pendant une moisson.
fn reopen(dir: &tempfile::TempDir) -> Store {
    Store::open(camino::Utf8Path::from_path(dir.path()).unwrap()).unwrap()
}

fn account(store: &Store) -> AccountId {
    store.full_accounts().unwrap()[0].id
}

/// Un flux qui appelle `act` une fois, juste avant que la première ligne qui contient `at` ne parte.
struct Hooked<'a> {
    inner: TcpStream,
    at: &'a str,
    act: Option<Box<dyn FnOnce() + 'a>>,
    line: Vec<u8>,
}

impl Read for Hooked<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buffer)
    }
}

impl Write for Hooked<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.line.extend_from_slice(bytes);
        if String::from_utf8_lossy(&self.line).contains(self.at)
            && let Some(act) = self.act.take()
        {
            act();
        }
        if self.line.ends_with(b"\r\n") {
            self.line.clear();
        }
        self.inner.write_all(bytes)?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn stream(server: &Server) -> TcpStream {
    let stream = TcpStream::connect(server.address()).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(120)))
        .unwrap();
    stream
}

fn run<S: Read + Write>(stream: S, limit: Option<usize>, store: &Store) -> Result<AccountReport> {
    let mut client = Client::greet(stream)?;
    if let Some(limit) = limit {
        client = client.with_message_limit(limit);
    }
    client.login(USER, "secret")?;
    mailsync::sync_account_over(&mut client, store, account(store), &Progress::new())
}

fn sync(server: &Server, store: &Store) -> AccountReport {
    run(stream(server), None, store).unwrap()
}

/// Un passage où `act` a lieu quand la commande `at` part. Échoue si elle n'est jamais partie.
fn sync_with(server: &Server, store: &Store, at: &str, act: impl FnOnce()) {
    let fired = std::cell::Cell::new(false);
    let hooked = Hooked {
        inner: stream(server),
        at,
        act: Some(Box::new(|| {
            fired.set(true);
            act();
        })),
        line: Vec::new(),
    };
    run(hooked, None, store).unwrap();
    assert!(fired.get(), "« {at} » n'est jamais parti");
}

/// Un message dont les octets ne dépendent **pas** de l'UID.
fn mail(uid: u32, subject: &str) -> Message {
    let body = format!(
        "From: Paul <paul@ailleurs.invalid>\r\nTo: <{USER}>\r\nSubject: {subject}\r\n\
         Date: Tue, 1 Sep 2026 10:00:00 +0200\r\nMessage-ID: <{subject}@ailleurs.invalid>\r\n\r\n\
         Bonjour {subject}.\r\n"
    );
    Message {
        uid,
        flags: Vec::new(),
        modseq: u64::from(uid),
        body: body.into_bytes(),
    }
}

fn numbered(count: u32, shift: u32) -> Vec<Message> {
    (1..=count)
        .map(|n| mail(n + shift, &format!("m{n:03}")))
        .collect()
}

fn with_user(mut config: Config) -> Config {
    USER.clone_into(&mut config.username);
    config
}

fn world(config: Config, validity: u32, inbox: Vec<Message>) -> Config {
    with_user(config).with_mailboxes(vec![
        Mailbox::new("INBOX", validity, inbox),
        Mailbox::new("Archives", 3_000, Vec::new()).with_attribute("\\Archive"),
    ])
}

fn folder(store: &Store, path: &str) -> FolderId {
    let all = store.folders().unwrap();
    all.into_iter().find(|it| it.path == path).unwrap().id
}

/// Ce que la liste montre : sujet, et lu ou non.
fn shown(store: &Store, path: &str) -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> = store
        .page(folder(store, path), None, 5_000)
        .unwrap()
        .into_iter()
        .map(|it| (it.subject, it.flags.contains(MessageFlags::SEEN)))
        .collect();
    out.sort();
    out
}

fn subjects(store: &Store, path: &str) -> Vec<String> {
    shown(store, path).into_iter().map(|it| it.0).collect()
}

fn id_of(store: &Store, path: &str, subject: &str) -> MessageId {
    let page = store.page(folder(store, path), None, 5_000).unwrap();
    page.into_iter()
        .find(|it| it.subject == subject)
        .unwrap()
        .id
}

fn subject_of(message: &Message) -> String {
    let text = String::from_utf8_lossy(&message.body).into_owned();
    let line = text.lines().find_map(|it| it.strip_prefix("Subject: "));
    line.unwrap().to_owned()
}

fn is_seen(message: &Message) -> bool {
    message.flags.iter().any(|it| it == "\\Seen")
}

/// La même vue, chez le serveur.
fn held(server: &Server, name: &str) -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> = server
        .mailbox(name)
        .unwrap()
        .messages
        .iter()
        .map(|it| (subject_of(it), is_seen(it)))
        .collect();
    out.sort();
    out
}

fn now() -> i64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    i64::try_from(since.unwrap().as_secs()).unwrap()
}

fn sent(server: &Server, prefix: &str) -> Vec<String> {
    let all = server.commands();
    all.into_iter()
        .filter(|it| it.starts_with(prefix))
        .collect()
}

/// Les refusés sont tous à redemander, comme si un jour avait passé.
fn all_due(store: &Store) {
    let Ok(text) = std::fs::read_to_string(list(store)) else {
        return;
    };
    let text: String = text
        .lines()
        .map(|it| match it.split(' ').count() {
            5 => format!("{} 0\n", it.rsplit_once(' ').unwrap().0),
            _ => format!("{it}\n"),
        })
        .collect();
    std::fs::write(list(store), text).unwrap();
}

/// Le fichier des refusés.
fn list(store: &Store) -> camino::Utf8PathBuf {
    store.root().join("refused.txt")
}

// --- des messages illisibles ---------------------------------------------------------------------

/// Une réception de `count` messages, dont ceux de `bad` sont refusés.
fn refusing(count: u32, bad: std::ops::RangeInclusive<u32>) -> Server {
    let config = bad.fold(
        world(Config::with_inbox(), 1_000, numbered(count, 0)),
        |config, uid| {
            config.with_fault(Fault::RefusesFetchOf {
                uid,
                text: "illisible".to_owned(),
            })
        },
    );
    Server::start(config).unwrap()
}

/// Les corps demandés.
fn bodies(server: &Server) -> usize {
    let asked = sent(server, "UID FETCH");
    asked.iter().filter(|it| it.contains(BODIES)).count()
}

#[test]
fn unreadable_messages_never_hold_back_an_arrival_and_every_pass_moves_on() {
    for bad in [1, 3, 18, 19, 40, 150] {
        let (_dir, store) = empty_store();
        sync(&refusing(200, 1..=bad), &store);
        // L'arrivée est là au premier passage, si longue que soit la série avant elle.
        let mut before = subjects(&store, "INBOX").len();
        let server = refusing(201, 1..=bad);
        sync(&server, &store);
        assert!(
            subjects(&store, "INBOX").contains(&"m201".to_owned()),
            "{bad} illisibles : l'arrivée attend"
        );
        let good = usize::try_from(201 - bad).unwrap();
        for pass in 0.. {
            let have = subjects(&store, "INBOX").len();
            if have == good {
                break;
            }
            assert!(pass < 12, "{bad} illisibles : {have} sur {good}");
            assert!(have >= before);
            before = have;
            let server = refusing(201, 1..=bad);
            sync(&server, &store);
            // La borne : une série de refus, et les refusés d'avant.
            assert!(bodies(&server) <= 2 + 40 + 20 + 1, "{}", bodies(&server));
        }
    }
}

/// La série au bout récent : c'est le début de la boîte qui attendait.
#[test]
fn every_pass_moves_on_even_when_nothing_readable_is_in_reach() {
    let (_dir, store) = empty_store();
    let mut left = usize::MAX;
    for pass in 0..12 {
        let server = refusing(100, 11..=100);
        sync(&server, &store);
        let refused = std::fs::read_to_string(list(&store)).unwrap();
        // Une ligne dit jusqu'où tout a été demandé ; les autres, un message chacune.
        let now_left = 101 - refused.lines().count() - subjects(&store, "INBOX").len();
        assert!(now_left < left, "passage {pass} : rien d'appris");
        left = now_left;
        if left == 0 {
            assert_eq!(subjects(&store, "INBOX").len(), 10);
            return;
        }
    }
    panic!("{left} messages jamais demandés seuls");
}

/// Un lot sain ne paie pas pour un autre, et ce qui manque est toujours dit.
#[test]
fn one_message_that_never_comes_costs_nothing_until_it_is_asked_again() {
    for big in [false, true] {
        let mut inbox = numbered(500, 0);
        if big {
            inbox[0].body.extend(std::iter::repeat_n(b'x', 5_000));
        }
        let config = |inbox: &[Message]| {
            let config = world(Config::with_inbox(), 1_000, inbox.to_vec());
            if big {
                config
            } else {
                config.with_fault(Fault::RefusesFetchOf {
                    uid: 1,
                    text: "illisible".to_owned(),
                })
            }
        };
        let (_dir, store) = empty_store();
        let pass = |server: &Server| run(stream(server), Some(2_000), &store).unwrap();
        // Refusé une fois, il est redemandé une fois au passage suivant ; puis plus rien.
        for _ in 0..2 {
            pass(&Server::start(config(&inbox)).unwrap());
        }
        for _ in 0..3 {
            let server = Server::start(config(&inbox)).unwrap();
            let report = pass(&server);
            assert_eq!(report.skipped, 2, "gros={big}");
            assert_eq!(report.missing, [("INBOX".to_owned(), 1)], "gros={big}");
            assert_eq!(sent(&server, "UID"), Vec::<String>::new(), "gros={big}");
        }
        // Une arrivée ne fait pas relire ce qui est en dessous.
        inbox.push(mail(501, "m501"));
        let server = Server::start(config(&inbox)).unwrap();
        pass(&server);
        assert_eq!(subjects(&store, "INBOX").len(), 500);
        let asked = sent(&server, "UID FETCH 1");
        assert!(
            !asked
                .iter()
                .any(|it| it.contains("SIZE") || it.contains("BODY")),
            "{asked:?}"
        );

        // Il n'est pas oublié : le jour venu, il est redemandé, lui seul, et il arrive s'il est guéri.
        all_due(&store);
        let server = Server::start(config(&inbox)).unwrap();
        assert_eq!(pass(&server).skipped, 1, "gros={big}");
        // Et un message connu, pour savoir si c'est lui ou le serveur qui ne répond pas.
        assert_eq!(bodies(&server), if big { 0 } else { 2 });
        all_due(&store);
        let healed = world(Config::with_inbox(), 1_000, numbered(501, 0));
        let healed = Server::start(healed).unwrap();
        assert!(pass(&healed).missing.is_empty());
        assert_eq!(bodies(&healed), 1, "gros={big}");
        assert_eq!(subjects(&store, "INBOX").len(), 501);
        assert_eq!(pass(&healed).skipped, 2, "gros={big}");
    }
}

/// Une autre validité : le même numéro est un autre message, et rien de l'ancienne liste ne vaut.
#[test]
fn a_renumbering_asks_the_refused_again_and_a_lost_list_costs_one_reading() {
    let (dir, store) = empty_store();
    for _ in 0..2 {
        sync(&refusing(5, 2..=2), &store);
    }
    assert_eq!(subjects(&store, "INBOX").len(), 4);
    let renumbered = world(Config::with_inbox(), 2_000, numbered(5, 0));
    sync(&Server::start(renumbered).unwrap(), &store);
    assert_eq!(subjects(&store, "INBOX").len(), 5);

    // Sans le fichier, le compte du serveur ne tombe plus juste : le message est retrouvé.
    let (other, store) = empty_store();
    for _ in 0..2 {
        sync(&refusing(5, 2..=2), &store);
    }
    std::fs::remove_file(other.path().join("refused.txt")).unwrap();
    let healed = Server::start(world(Config::with_inbox(), 1_000, numbered(5, 0))).unwrap();
    sync(&healed, &store);
    assert_eq!(subjects(&store, "INBOX").len(), 5);
    drop(dir);
}

// --- un geste pendant la remoisson ---------------------------------------------------------------

const BODIES: &str = "FLAGS BODY[]";

/// L'annulation tombe quand `at` part. `inbox` : depuis la réception, ou depuis un autre dossier, qui
/// n'a pas de filtre à prévenir.
fn undone_during_a_renumbering(at: &str, back: bool, inbox: bool) {
    let (dir, store) = empty_store();
    let source = if inbox { "INBOX" } else { "Zone" };
    let start = |validity, shift| {
        let mut config = world(Config::with_inbox().with_move(), 9, Vec::new());
        config.mailboxes.push(Mailbox::new("Zone", 8, Vec::new()));
        let found = config
            .mailboxes
            .iter_mut()
            .find(|it| it.name == source.as_bytes());
        *found.unwrap() = Mailbox::new(source, validity, numbered(150, shift));
        Server::start(config).unwrap()
    };
    sync(&start(1_000, 0), &store);
    let id = id_of(&store, source, "m002");
    let here = folder(&store, source);
    let file = |when| {
        let to = Target::Role(Role::Archive);
        let filed = store.file_messages(&[(id, Origin::Folder(here))], &to, when, HOLD);
        filed.unwrap()
    };
    let filed = file(now() + 30);
    assert_eq!(filed.receipt.len(), 1);
    let server = start(2_000, 500);
    let other = reopen(&dir);
    sync_with(&server, &store, at, || {
        let undone = other.undo_moves(&filed.receipt, now()).unwrap();
        // Rien ne peut encore être promis, et rien ne l'est.
        assert!(undone.restored.is_empty(), "{undone:?}");
        assert_eq!(
            (undone.busy.len(), undone.unseen.len()),
            if back { (1, 0) } else { (0, 1) }
        );
    });
    // Et l'annulation tient : la ligne n'est pas revenue, la même demande le dit.
    assert_eq!(store.all_moves().unwrap(), Vec::new(), "{source}, {at}");
    let undone = store.undo_moves(&filed.receipt, now()).unwrap();
    assert_eq!(undone.restored.len(), 1, "{undone:?}");
    sync(&server, &store);
    assert_eq!(held(&server, "Archives"), Vec::new());
    assert_eq!(held(&server, source).len(), 150);

    // Le contrôle : sans annulation, le geste survit à la renumérotation, et part.
    file(now() - HOLD);
    let server = start(3_000, 900);
    sync(&server, &store);
    sync(&server, &store);
    assert_eq!(held(&server, "Archives").len(), 1, "{source}");
}

#[test]
fn a_move_undone_during_a_renumbering_is_not_said_undone_and_does_not_leave() {
    for inbox in [true, false] {
        // Au premier lot, le message n'est pas revenu. Au second, qui commence à m101, il l'est.
        undone_during_a_renumbering("UID FETCH 501:600", false, inbox);
        undone_during_a_renumbering("UID FETCH 601", true, inbox);
    }
}

/// Le contrôle : la même annulation, sans renumérotation, est « rendue » tout de suite.
#[test]
fn a_move_undone_during_an_ordinary_pass_is_undone() {
    let (dir, store) = empty_store();
    let start = |count| {
        let config = Config::with_inbox().with_move();
        Server::start(world(config, 1_000, numbered(count, 0))).unwrap()
    };
    sync(&start(3), &store);
    let id = id_of(&store, "INBOX", "m002");
    let to = Target::Role(Role::Archive);
    let filed = store
        .file_messages(&[(id, Origin::Inboxes)], &to, now() + 30, HOLD)
        .unwrap();
    let other = reopen(&dir);
    sync_with(&start(4), &store, BODIES, || {
        let undone = other.undo_moves(&filed.receipt, now()).unwrap();
        assert_eq!(undone.restored.len(), 1, "{undone:?}");
    });
    assert_eq!(store.all_moves().unwrap(), Vec::new());
}

// --- une marque posée pendant la relecture des drapeaux ------------------------------------------

#[test]
fn a_mark_made_while_flags_are_read_again_stays() {
    for config in [
        Config::without_condstore as fn() -> Config,
        Config::with_inbox,
        Config::with_qresync,
    ] {
        for seen in [true, false] {
            let (dir, store) = empty_store();
            let start = |count| {
                let mut inbox = numbered(count, 0);
                // Lu ailleurs aussi, sur un autre message : lui doit suivre le serveur.
                if count == 4 {
                    inbox[2].flags.push("\\Seen".to_owned());
                    inbox[2].modseq = 9;
                }
                if !seen {
                    inbox[1].flags.push("\\Seen".to_owned());
                }
                Server::start(world(config(), 1_000, inbox)).unwrap()
            };
            sync(&start(3), &store);
            let inbox = folder(&store, "INBOX");
            let id = id_of(&store, "INBOX", "m002");
            let server = start(4);
            let other = reopen(&dir);
            // Les corps partent avant les drapeaux, et `QRESYNC` donne les siens encore avant.
            sync_with(&server, &store, "BODY[]", || {
                let marked = if seen {
                    other.mark_seen(id, inbox, now())
                } else {
                    other.mark_unseen(id, inbox, now())
                };
                assert_eq!(marked.unwrap(), 1);
            });
            let list = shown(&store, "INBOX");
            assert_eq!(list[1].1, seen, "le clic a été écrasé");
            assert!(list[2].1, "le serveur n'est plus écouté");
            sync(&server, &store);
            assert_eq!(held(&server, "INBOX")[1].1, seen);
            assert_eq!(shown(&store, "INBOX"), held(&server, "INBOX"));
        }
    }
}

// --- le monde tiré au hasard ---------------------------------------------------------------------

/// SplitMix64 : déterministe, une graine par monde.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        usize::try_from((z ^ (z >> 31)) % sides as u64).unwrap()
    }
}

const BOXES: [&str; 3] = ["INBOX", "Archives", "Corbeille"];

/// Ce qu'on attend d'un message encore chez le serveur.
#[derive(Debug, Clone, Default)]
struct Wish {
    /// Le dernier sens voulu, `None` quand deux clients se sont croisés sans ordre connu.
    seen: Option<bool>,
    /// Le dernier dossier voulu, `None` de même.
    place: Option<usize>,
    /// Un geste local pas encore poussé par un passage sain.
    pending: bool,
}

struct World {
    dice: Dice,
    boxes: Vec<Mailbox>,
    wishes: BTreeMap<String, Wish>,
    /// Marqués `\Deleted` par un autre client : ils doivent rester.
    condemned: Vec<String>,
    receipts: Vec<(String, usize, Vec<Receipt>)>,
    trace: Vec<String>,
    born: u32,
    validity: u32,
    shape: usize,
    /// Un filtre range dans les archives les arrivées dont le sujet porte un 1, un 6 ou un 8.
    filtered: bool,
    /// 0 : rien. 1 : des corps refusés au hasard. 2 : en plus, `refused.txt` perdu de temps en temps.
    odd: usize,
}

impl World {
    fn new(seed: u64, shape: usize) -> Self {
        let mut it = Self {
            dice: Dice(seed),
            boxes: vec![
                Mailbox::new("INBOX", 1_000, Vec::new()),
                Mailbox::new("Archives", 2_000, Vec::new()).with_attribute("\\Archive"),
                Mailbox::new("Corbeille", 3_000, Vec::new()).with_attribute("\\Trash"),
            ],
            wishes: BTreeMap::new(),
            condemned: Vec::new(),
            receipts: Vec::new(),
            trace: Vec::new(),
            born: 0,
            validity: 10_000,
            shape,
            filtered: false,
            odd: 0,
        };
        for _ in 0..5 {
            it.arrive();
        }
        it
    }

    /// Six formes de serveur : trois suivis de changements, avec et sans `MOVE`.
    fn config(&self) -> Config {
        let base = match self.shape % 3 {
            0 => Config::without_condstore(),
            1 => Config::with_inbox(),
            _ => Config::with_qresync(),
        };
        let base = if self.shape < 3 {
            base.with_move()
        } else {
            base
        };
        with_user(base).with_mailboxes(self.boxes.clone())
    }

    fn arrive(&mut self) {
        self.born += 1;
        let subject = format!("s{:03}", self.born);
        let kept = subject.contains(['1', '6', '8']);
        let inbox = &mut self.boxes[0];
        let mut message = mail(inbox.uidnext(), &subject);
        message.modseq = inbox.highest_modseq() + 1;
        inbox.messages.push(message);
        self.trace.push(format!("arrivée {subject}"));
        self.wishes.insert(
            subject,
            Wish {
                seen: Some(false),
                place: Some(usize::from(self.filtered && kept)),
                pending: false,
            },
        );
    }

    /// Un message au hasard chez le serveur : boîte, rang.
    fn pick(&mut self) -> Option<(usize, usize)> {
        let at = self.dice.roll(3);
        let count = self.boxes[at].messages.len();
        (count > 0).then(|| (at, self.dice.roll(count)))
    }

    /// Un autre client, ou le serveur lui-même.
    fn foreign(&mut self, renumbers: bool) {
        match self.dice.roll(if renumbers { 7 } else { 6 }) {
            0 | 1 => self.arrive(),
            2 | 3 => {
                let Some((at, rank)) = self.pick() else {
                    return;
                };
                let modseq = self.boxes[at].highest_modseq() + 1;
                let message = &mut self.boxes[at].messages[rank];
                let seen = !is_seen(message);
                message.flags.retain(|it| it != "\\Seen");
                if seen {
                    message.flags.push("\\Seen".to_owned());
                }
                message.modseq = modseq;
                let subject = subject_of(message);
                self.trace.push(format!("ailleurs : {subject} lu={seen}"));
                let wish = self.wishes.get_mut(&subject).unwrap();
                wish.seen = (!wish.pending).then_some(seen);
            }
            4 => {
                let Some((at, rank)) = self.pick() else {
                    return;
                };
                let (uid, subject) = {
                    let message = &self.boxes[at].messages[rank];
                    (message.uid, subject_of(message))
                };
                if self.condemned.contains(&subject) {
                    return;
                }
                self.boxes[at] = self.boxes[at].clone().expunge(uid);
                self.wishes.remove(&subject);
                self.trace.push(format!("ailleurs : {subject} supprimé"));
            }
            5 => {
                let Some((at, rank)) = self.pick() else {
                    return;
                };
                let modseq = self.boxes[at].highest_modseq() + 1;
                let message = &mut self.boxes[at].messages[rank];
                let subject = subject_of(message);
                if self.condemned.contains(&subject) {
                    return;
                }
                // Déjà marqué par une purge en cours : personne ne peut distinguer les deux marques.
                if message.flags.iter().any(|it| it == "\\Deleted") {
                    return;
                }
                message.flags.push("\\Deleted".to_owned());
                message.modseq = modseq;
                self.trace.push(format!("ailleurs : {subject} \\Deleted"));
                self.wishes.get_mut(&subject).unwrap().place = None;
                self.condemned.push(subject);
            }
            _ => {
                let at = self.dice.roll(3);
                self.validity += 1;
                let shift = u32::try_from(self.dice.roll(4)).unwrap();
                let turn = self.dice.roll(2) == 1;
                let mailbox = &mut self.boxes[at];
                mailbox.uidvalidity = self.validity;
                mailbox.expunged.clear();
                // Un ordre retourné : l'ancien UID désigne presque toujours un autre message.
                if turn {
                    mailbox.messages.reverse();
                }
                let base = mailbox.highest_modseq();
                mailbox.next_uid = 1;
                for (rank, message) in (1_u32..).zip(&mut mailbox.messages) {
                    message.uid = rank + shift;
                    message.modseq = base + u64::from(rank);
                }
                self.trace.push(format!("{} renumérotée", BOXES[at]));
            }
        }
    }

    /// Un geste dans l'application, sur ce que la liste montre.
    fn gesture(&mut self, store: &Store) {
        let at = self.dice.roll(3);
        let page = store.page(folder(store, BOXES[at]), None, 5_000).unwrap();
        if page.is_empty() {
            return;
        }
        let item = &page[self.dice.roll(page.len())];
        let (id, subject) = (item.id, item.subject.clone());
        let here = folder(store, BOXES[at]);
        match self.dice.roll(6) {
            0 | 1 => {
                let seen = self.dice.roll(2) == 1;
                let written = if seen {
                    store.mark_seen(id, here, now()).unwrap()
                } else {
                    store.mark_unseen(id, here, now()).unwrap()
                };
                self.trace
                    .push(format!("geste : {subject} lu={seen} ({written})"));
                if let Some(wish) = self.wishes.get_mut(&subject) {
                    if written > 0 {
                        wish.seen = Some(seen);
                        wish.pending = true;
                    } else if wish.seen != Some(seen) {
                        wish.seen = None;
                    }
                }
            }
            2..=4 => {
                let to = (at + 1 + self.dice.roll(2)) % 3;
                // Échu tout de suite, ou retenu une demi-minute (au-delà de `HOLD_BOUND`, le store tient l'heure pour fausse).
                let held = self.dice.roll(3) == 0;
                let when = if held { now() + 30 } else { now() - HOLD };
                let filed = store.file_messages(
                    &[(id, Origin::Folder(here))],
                    &Target::Folder(folder(store, BOXES[to])),
                    when,
                    HOLD,
                );
                let filed = filed.unwrap();
                self.trace.push(format!(
                    "geste : {subject} {} vers {} retenu={held} ({} ligne)",
                    BOXES[at],
                    BOXES[to],
                    filed.receipt.len()
                ));
                if filed.receipt.is_empty() {
                    return;
                }
                if let Some(wish) = self.wishes.get_mut(&subject) {
                    if wish.place.is_some() {
                        wish.place = if held { None } else { Some(to) };
                    }
                    wish.pending = true;
                }
                self.receipts.push((subject, at, filed.receipt));
            }
            _ => {
                let Some((subject, _, receipt)) = self.receipts.pop() else {
                    return;
                };
                let undone = store.undo_moves(&receipt, now() - HOLD).unwrap();
                self.trace.push(format!("annule : {subject} {undone:?}"));
                // Selon où en est la poussée, le retour est immédiat ou second : seule compte
                // ensuite la conservation, vérifiée à chaque passage.
                if let Some(wish) = self.wishes.get_mut(&subject) {
                    wish.place = None;
                    wish.pending = true;
                }
            }
        }
    }

    /// Un passage. `fault` : une panne au hasard. Reprend l'état du serveur ensuite.
    fn pass(&mut self, store: &Store, fault: bool) -> std::result::Result<bool, String> {
        let mut config = self.config();
        if fault {
            let command = ["UID COPY", "UID MOVE", "UID STORE", "UID EXPUNGE"][self.dice.roll(4)];
            let command = command.to_owned();
            let fault = match self.dice.roll(6) {
                0 | 1 => Fault::ClosesAfter {
                    after: 200 + self.dice.roll(6_000),
                },
                2 | 3 => Fault::CutAfterExecuting { command },
                // Ni un `NO` après une copie faite, ni un `OK` pour une copie ou une marque pas faite :
                // la RFC les interdit, et rien ne permet alors au client de le savoir.
                4 if command != "UID COPY" => Fault::RefusesAfterExecuting { command },
                5 if command == "UID MOVE" || command == "UID EXPUNGE" => {
                    Fault::AnswersOkWithoutExecuting { command }
                }
                _ => Fault::CutAfterExecuting { command },
            };
            self.trace.push(format!("passage avec {fault:?}"));
            config = config.with_fault(fault);
        } else {
            self.trace.push("passage".to_owned());
        }
        if self.odd > 0 {
            for _ in 0..self.dice.roll(4) {
                let uid = 1 + u32::try_from(self.dice.roll(30)).unwrap();
                self.trace.push(format!("corps refusé : {uid}"));
                let text = "illisible".to_owned();
                config = config.with_fault(Fault::RefusesFetchOf { uid, text });
            }
        }
        if self.odd == 2 && self.dice.roll(3) == 0 {
            let lost = std::fs::remove_file(list(store)).is_ok();
            self.trace.push(format!("refused.txt perdu={lost}"));
        }
        let fault = fault || self.odd > 0;
        let server = Server::start(config).unwrap();
        let outcome = run(stream(&server), None, store);
        for (at, name) in BOXES.iter().enumerate() {
            self.boxes[at] = server.mailbox(name).unwrap();
        }
        let healthy = outcome.as_ref().is_ok_and(|it| it.failures.is_empty());
        if !fault && !healthy {
            return Err(format!("passage sain en échec : {outcome:?}"));
        }
        if healthy && !fault {
            for wish in self.wishes.values_mut() {
                wish.pending = false;
            }
        }
        for command in server.commands() {
            let word = command.split_whitespace().next().unwrap_or("");
            if ["EXPUNGE", "CLOSE", "DELETE", "RENAME"].contains(&word) {
                return Err(format!("commande interdite : {command}"));
            }
        }
        self.conserved()?;
        if self.filtered && outcome.is_ok() {
            let stats = mailcore::filters::update(store, None, now()).unwrap();
            self.trace
                .push(format!("filtres : {} rangés", stats.staged));
        }
        Ok(outcome.is_ok_and(|it| it.skipped == BOXES.len()))
    }

    /// Rien de perdu chez le serveur, à **tout** instant. Un double n'est permis qu'au milieu d'une
    /// copie : il est jugé à la fin.
    fn conserved(&self) -> std::result::Result<(), String> {
        for subject in self.wishes.keys() {
            if self.places(subject).is_empty() {
                return Err(format!("{subject} a disparu du serveur"));
            }
        }
        Ok(())
    }

    fn places(&self, subject: &str) -> Vec<(usize, bool, bool)> {
        let mut out = Vec::new();
        for (at, mailbox) in self.boxes.iter().enumerate() {
            for it in mailbox
                .messages
                .iter()
                .filter(|it| subject_of(it) == subject)
            {
                let deleted = it.flags.iter().any(|it| it == "\\Deleted");
                out.push((at, is_seen(it), deleted));
            }
        }
        out
    }

    /// Une fois le calme revenu.
    fn settled(&self, store: &Store) -> Vec<String> {
        let mut wrong = Vec::new();
        for (subject, wish) in &self.wishes {
            let places = self.places(subject);
            let condemned = self.condemned.contains(subject);
            // Une copie qu'un autre client a condamnée pendant qu'on la vérifiait n'en est pas une : elle
            // est refaite, et la condamnée reste. Voulu — jamais purger la source sur sa foi.
            if condemned && places.iter().filter(|it| !it.2).count() == 1 && places.len() > 1 {
                continue;
            }
            if places.len() != 1 {
                wrong.push(format!("DOUBLE {subject} : {places:?}"));
                continue;
            }
            let (at, seen, deleted) = places[0];
            if deleted != condemned {
                wrong.push(format!(
                    "MARQUE {subject} \\Deleted={deleted} attendu={condemned}"
                ));
            }
            if wish.seen.is_some_and(|it| it != seen) {
                wrong.push(format!("LU {subject} lu={seen} voulu={:?}", wish.seen));
            }
            if wish.place.is_some_and(|it| it != at) {
                wrong.push(format!("PLACE {subject} dans {at} voulu={:?}", wish.place));
            }
        }
        // Ce que la liste montre, déplacements retenus mis à part.
        let leaving = store.all_moves().unwrap();
        for (at, name) in BOXES.iter().enumerate() {
            let mut server: Vec<(String, bool)> = self.boxes[at]
                .messages
                .iter()
                .map(|it| (subject_of(it), is_seen(it)))
                .collect();
            let here = folder(store, name);
            for row in leaving.iter().filter(|it| it.folder == here) {
                let subject = store.message(row.message).unwrap().unwrap().subject;
                let shows = shown(store, name).iter().any(|it| it.0 == subject);
                if !shows {
                    server.retain(|it| it.0 != subject);
                }
            }
            server.sort();
            server.dedup();
            let list = shown(store, name);
            if list != server {
                wrong.push(format!("LISTE {name} : {list:?} ; serveur {server:?}"));
            }
        }
        wrong
    }
}

/// Joue un monde. `lose` : contrôle — un message retiré du serveur dans le dos du modèle.
fn play(
    seed: u64,
    shape: usize,
    renumbers: bool,
    faults: bool,
    lose: bool,
) -> std::result::Result<(), String> {
    play_odd(seed, shape, renumbers, faults, lose, 0)
}

fn play_odd(
    seed: u64,
    shape: usize,
    renumbers: bool,
    faults: bool,
    lose: bool,
    odd: usize,
) -> std::result::Result<(), String> {
    let mut world = World::new(seed, shape);
    world.odd = odd;
    let (_dir, store) = empty_store();
    let mut go = || -> std::result::Result<(), String> {
        world.pass(&store, false)?;
        if odd == 0 && seed.is_multiple_of(2) {
            filter(&store);
            world.filtered = true;
            mailcore::filters::update(&store, None, now()).unwrap();
        }
        for _ in 0..14 {
            for _ in 0..=world.dice.roll(3) {
                if world.dice.roll(2) == 0 {
                    world.foreign(renumbers);
                } else {
                    world.gesture(&store);
                }
            }
            let fault = faults && world.dice.roll(3) == 0;
            world.pass(&store, fault)?;
        }
        if lose {
            let at = (0..3).find(|at| !world.boxes[*at].messages.is_empty());
            let mailbox = &mut world.boxes[at.unwrap()];
            let uid = mailbox.messages[0].uid;
            *mailbox = mailbox.clone().expunge(uid);
        }
        world.odd = 0;
        for _ in 0..4 {
            all_due(&store);
            world.pass(&store, false)?;
        }
        // Sans `CONDSTORE`, rien ne dit au client qu'un dossier n'a pas bougé : il relit toujours.
        if !world.pass(&store, false)? && !shape.is_multiple_of(3) {
            return Err("RELU un dossier n'est toujours pas à jour".to_owned());
        }
        let wrong = world.settled(&store);
        if wrong.is_empty() {
            Ok(())
        } else {
            Err(wrong.join("\n  "))
        }
    };
    go().map_err(|error| {
        format!(
            "graine {seed} forme {shape} : {error}\n    {}",
            world.trace.join("\n    ")
        )
    })
}

/// `RELECTURE_MONDES` : combien de graines par forme de serveur (défaut 3).
fn worlds(renumbers: bool, faults: bool) -> Vec<String> {
    let count = std::env::var("RELECTURE_MONDES").map_or(3, |it| it.parse().unwrap());
    let mut failed = Vec::new();
    for shape in 0..6 {
        for seed in 0..count {
            let outcome = play(seed * 977 + 13, shape, renumbers, faults, false);
            if let Err(error) = &outcome {
                println!("ÉCART renum={renumbers} pannes={faults} {error}");
            }
            failed.extend(outcome.err());
        }
    }
    println!(
        "renumérotations={renumbers} pannes={faults} : {} mondes, {} en écart",
        count * 6,
        failed.len()
    );
    failed
}

#[test]
fn random_worlds_calm() {
    assert!(worlds(false, false).is_empty());
}

#[test]
fn random_worlds_with_renumberings() {
    assert!(worlds(true, false).is_empty());
}

#[test]
fn random_worlds_with_faults() {
    assert!(worlds(false, true).is_empty());
}

#[test]
fn random_worlds_with_renumberings_and_faults() {
    assert!(worlds(true, true).is_empty());
}

#[test]
fn the_world_sees_a_message_lost_behind_its_back() {
    for shape in 0..6 {
        let error = play(13, shape, false, false, true).unwrap_err();
        assert!(error.contains("a disparu du serveur"), "{error}");
    }
}

fn filter(store: &Store) {
    use mailcore::store::filters::{Condition, Field, FilterSpec, Operator};
    let spec = FilterSpec {
        account: account(store),
        name: "chiffres".to_owned(),
        enabled: true,
        match_all: false,
        conditions: ["1", "6", "8"]
            .map(|value| Condition {
                field: Field::Subject,
                operator: Operator::Contains,
                value: value.to_owned(),
            })
            .to_vec(),
        target: folder(store, "Archives"),
    };
    store.save_filter(None, &spec, now()).unwrap();
}

// --- la liste des refusés, perdue, abîmée ou d'une autre sauvegarde -------------------------------

fn odd_worlds(odd: usize) -> usize {
    let count = std::env::var("RELECTURE_MONDES").map_or(3, |it| it.parse().unwrap());
    let mut wrong = 0;
    for shape in 0..6 {
        for seed in 0..count {
            // Sans renumérotation : une supprimée pendant celle-ci laisse un fantôme connu, sans rapport.
            let outcome = play_odd(seed * 977 + 13, shape, false, seed % 2 == 0, false, odd);
            if let Err(error) = outcome {
                println!("ÉCART refus={odd} {error}");
                wrong += 1;
            }
        }
    }
    println!("refus={odd} : {} mondes, {wrong} en écart", count * 6);
    wrong
}

#[test]
fn random_worlds_with_refused_bodies() {
    assert_eq!(odd_worlds(1), 0);
}

#[test]
fn random_worlds_with_a_lost_list() {
    assert_eq!(odd_worlds(2), 0);
}

/// Coupée n'importe où, avec des refusés : rien n'est oublié, sans attendre une échéance.
#[test]
fn a_cut_anywhere_with_refused_messages_forgets_nothing() {
    let bad = |config: Config| {
        (131..=150).fold(config, |config, uid| {
            let text = "illisible".to_owned();
            config.with_fault(Fault::RefusesFetchOf { uid, text })
        })
    };
    for first in [true, false] {
        for after in (2_000..90_000).step_by(9_000) {
            let (_dir, store) = empty_store();
            let start = |count| bad(world(Config::with_inbox(), 1_000, numbered(count, 0)));
            if !first {
                let small = world(Config::with_inbox(), 1_000, numbered(20, 0));
                sync(&Server::start(small).unwrap(), &store);
            }
            let cut = start(250).with_fault(Fault::ClosesAfter { after });
            let _ = run(stream(&Server::start(cut).unwrap()), None, &store);
            for _ in 0..4 {
                sync(&Server::start(start(250)).unwrap(), &store);
            }
            let have = subjects(&store, "INBOX").len();
            assert_eq!(have, 230, "première={first} coupée à {after}");
        }
    }
}

/// Une liste abîmée, ou héritée d'un autre dossier au même numéro et à la même validité.
#[test]
fn a_damaged_or_inherited_list() {
    let far = now() + 80_000;
    let inherited: String = (1..=10)
        .map(|uid| format!("F 1000 {uid} 6 {far}\n"))
        .collect();
    for (name, text) in [
        ("héritée", inherited.into_bytes()),
        ("octets", vec![0xff; 500]),
        ("coupée", b"F 1000 3".to_vec()),
        (
            "extrêmes",
            format!(
                "F 1000 3 {} {}\nF 1000 4 0 {}\nF 1000 4294967295 1 0\nF 1000 0 1 {far}\n",
                u32::MAX,
                i64::MAX,
                i64::MIN
            )
            .into_bytes(),
        ),
        (
            "doublons",
            format!("F 1000 3 1 {far}\r\nF 1000 3 1 {far}\nF 1000 3 1 {far}\n").into_bytes(),
        ),
        (
            "inconnus",
            format!("F 1000 700 1 {far}\nF 1000 701 1 {far}\n").into_bytes(),
        ),
    ] {
        for known in [false, true] {
            let (_model, model) = empty_store();
            let server =
                Server::start(world(Config::with_inbox(), 1_000, numbered(10, 0))).unwrap();
            sync(&server, &model);
            let id = folder(&model, "INBOX").0.to_string();
            let (_dir, store) = empty_store();
            if known {
                sync(&server, &store);
            }
            let bytes: Vec<u8> = text
                .iter()
                .flat_map(|it| {
                    if *it == b'F' {
                        id.clone().into_bytes()
                    } else {
                        vec![*it]
                    }
                })
                .collect();
            std::fs::write(store.root().join("refused.txt"), bytes).unwrap();
            sync(&server, &store);
            all_due(&store);
            sync(&server, &store);
            assert_eq!(subjects(&store, "INBOX").len(), 10, "{name}");
            assert_eq!(sync(&server, &store).skipped, 2, "{name}");
        }
    }
}

/// La réserve : un déplacement déjà commencé, puis un second geste annulé pendant la remoisson.
#[test]
fn an_older_move_and_a_second_gesture_undone_during_a_renumbering() {
    for started in [true, false] {
        let (dir, store) = empty_store();
        let zone = |mut it: Config| {
            it.mailboxes.push(Mailbox::new("Zone", 8, Vec::new()));
            it
        };
        let first = zone(world(Config::with_inbox(), 1_000, numbered(150, 0)));
        sync(&Server::start(first.clone()).unwrap(), &store);
        let id = id_of(&store, "INBOX", "m002");
        let inbox = folder(&store, "INBOX");
        let file = |store: &Store, to: Target, when| {
            let filed = store.file_messages(&[(id, Origin::Folder(inbox))], &to, when, HOLD);
            filed.unwrap()
        };
        let when = if started { now() - HOLD } else { now() + 30 };
        file(&store, Target::Role(Role::Archive), when);
        let mut second = zone(world(Config::with_inbox(), 2_000, numbered(150, 500)));
        if started {
            let command = "UID COPY".to_owned();
            let server =
                Server::start(first.with_fault(Fault::CutAfterExecuting { command })).unwrap();
            let _ = run(stream(&server), None, &store);
            second.mailboxes[1] = server.mailbox("Archives").unwrap();
        }
        let server = Server::start(second).unwrap();
        let other = reopen(&dir);
        sync_with(&server, &store, "UID FETCH 601", || {
            let filed = file(&other, Target::Folder(folder(&other, "Zone")), now() + 30);
            other.undo_moves(&filed.receipt, now()).unwrap();
        });
        for _ in 0..3 {
            sync(&server, &store);
        }
        let count = |name: &str| {
            let all = held(&server, name);
            all.iter().filter(|it| it.0 == "m002").count()
        };
        assert_eq!(count("INBOX") + count("Archives") + count("Zone"), 1);
    }
}

/// Un serveur qui refuse toutes les marques : l'état local tient, le reste suit, et tout se règle après.
#[test]
fn a_mark_never_accepted() {
    for config in [
        Config::without_condstore as fn() -> Config,
        Config::with_inbox,
        Config::with_qresync,
    ] {
        let (_dir, store) = empty_store();
        let mut state = world(config(), 1_000, numbered(3, 0));
        sync(&Server::start(state.clone()).unwrap(), &store);
        let inbox = folder(&store, "INBOX");
        let id = id_of(&store, "INBOX", "m002");
        store.mark_seen(id, inbox, now()).unwrap();
        // Ailleurs : lu, puis non lu, avec une étoile ; et un autre message lu.
        for seen in [true, false, false] {
            let box_ = &mut state.mailboxes[0];
            let modseq = box_.highest_modseq() + 1;
            box_.messages[1].flags = vec!["\\Flagged".to_owned()];
            if seen {
                box_.messages[1].flags.push("\\Seen".to_owned());
            }
            box_.messages[1].modseq = modseq;
            box_.messages[2].flags = vec!["\\Seen".to_owned()];
            box_.messages[2].modseq = modseq;
            let command = "UID STORE".to_owned();
            let server =
                Server::start(state.clone().with_fault(Fault::RefusesCommand { command })).unwrap();
            sync(&server, &store);
            let page = store.page(inbox, None, 10).unwrap();
            let it = page.iter().find(|it| it.id == id).unwrap();
            assert!(
                it.flags.contains(MessageFlags::FLAGGED) && it.flags.contains(MessageFlags::SEEN)
            );
            assert!(shown(&store, "INBOX")[2].1);
        }
        let server = Server::start(state).unwrap();
        sync(&server, &store);
        sync(&server, &store);
        assert_eq!(store.pending_seen_count().unwrap(), 0);
        assert_eq!(shown(&store, "INBOX"), held(&server, "INBOX"));
    }
}

/// Des façons d'avoir une liste qui ne dit pas l'état de la base.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lost {
    /// Rien de perdu : le contrôle.
    No,
    Removed,
    /// Elle ne peut plus s'écrire du tout.
    Unwritable,
    /// Un autre processus a réécrit la sienne par-dessus, plus ancienne.
    Older,
    /// La base est revenue d'une sauvegarde, pas la liste.
    BaseRestored,
}

fn copy_tree(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for it in std::fs::read_dir(from).unwrap() {
        let it = it.unwrap();
        let target = to.join(it.file_name());
        if it.file_type().unwrap().is_dir() {
            copy_tree(&it.path(), &target);
        } else {
            std::fs::copy(it.path(), target).unwrap();
        }
    }
}

/// Un autre client supprime un message dans le même intervalle : le compte du serveur tombe juste, et il
/// ne peut pas servir à trouver le manquant.
#[test]
fn a_lost_list_and_one_deletion_hide_nothing() {
    for (name, config) in [
        (
            "sans CONDSTORE",
            Config::without_condstore as fn() -> Config,
        ),
        ("CONDSTORE", Config::with_inbox),
        ("QRESYNC", Config::with_qresync),
    ] {
        for lost in [
            Lost::No,
            Lost::Removed,
            Lost::Unwritable,
            Lost::Older,
            Lost::BaseRestored,
        ] {
            for deleted in [true, false] {
                let case = format!("{name}, {lost:?}, suppression={deleted}");
                let start = |count, bad: &[u32]| {
                    let config = world(config(), 1_000, numbered(count, 0));
                    bad.iter().fold(config, |it, uid| {
                        let text = "illisible".to_owned();
                        it.with_fault(Fault::RefusesFetchOf { uid: *uid, text })
                    })
                };
                let pass = |store: &Store, config: Config| {
                    sync(&Server::start(config).unwrap(), store);
                };
                let (dir, store) = empty_store();
                // Le 2 manque ; puis il arrive, et le 8 manque.
                pass(&store, start(6, &[2]));
                let older = std::fs::read(list(&store)).unwrap();
                pass(&store, start(10, &[8]));
                assert_eq!(subjects(&store, "INBOX").len(), 9, "{case}");
                let (kept, store) = match lost {
                    Lost::No => (dir, store),
                    Lost::Removed => {
                        std::fs::remove_file(list(&store)).unwrap();
                        (dir, store)
                    }
                    Lost::Unwritable => {
                        std::fs::remove_file(list(&store)).unwrap();
                        std::fs::create_dir(list(&store)).unwrap();
                        (dir, store)
                    }
                    Lost::Older => {
                        std::fs::write(list(&store), older).unwrap();
                        (dir, store)
                    }
                    Lost::BaseRestored => {
                        drop(store);
                        let saved = tempfile::tempdir().unwrap();
                        copy_tree(dir.path(), saved.path());
                        // Ensuite, le 8 arrive, et le 11 manque.
                        let store = reopen(&dir);
                        pass(&store, start(11, &[11]));
                        assert_eq!(subjects(&store, "INBOX").len(), 10);
                        std::fs::copy(list(&store), saved.path().join("refused.txt")).unwrap();
                        let store = reopen(&saved);
                        (saved, store)
                    }
                };
                let count = if lost == Lost::BaseRestored { 11 } else { 10 };
                let mut healed = start(count, &[]);
                if deleted {
                    healed.mailboxes[0] = healed.mailboxes[0].clone().expunge(3);
                }
                all_due(&store);
                let server = Server::start(healed).unwrap();
                let report = sync(&server, &store);
                assert_eq!(shown(&store, "INBOX"), held(&server, "INBOX"), "{case}");
                assert!(report.missing.is_empty(), "{case}");
                // Une relecture, pas une par relève.
                if name != "sans CONDSTORE" {
                    assert_eq!(sync(&server, &store).skipped, 2, "{case}");
                }
                drop(kept);
            }
        }
    }
}

/// Le message manque toujours, et la liste s'est perdue : une relecture du dossier, puis plus rien.
#[test]
fn a_lost_list_costs_one_reading_and_one_that_cannot_be_written_hides_no_arrival() {
    let (_dir, store) = empty_store();
    for _ in 0..2 {
        sync(&refusing(10, 8..=8), &store);
    }
    assert_eq!(sync(&refusing(10, 8..=8), &store).skipped, 2);
    std::fs::remove_file(list(&store)).unwrap();
    let server = refusing(10, 8..=8);
    sync(&server, &store);
    // Depuis le manquant, pas depuis le début.
    assert_eq!(sent(&server, "UID FETCH 8:*").len(), 1);
    assert!(sent(&server, "UID FETCH 1:* (UID)").is_empty());
    sync(&refusing(10, 8..=8), &store);
    assert_eq!(sync(&refusing(10, 8..=8), &store).skipped, 2);

    std::fs::remove_file(list(&store)).unwrap();
    std::fs::create_dir(list(&store)).unwrap();
    for count in 11..15 {
        let report = sync(&refusing(count, 8..=8), &store);
        assert_eq!(report.missing, [("INBOX".to_owned(), 1)]);
        assert_eq!(subjects(&store, "INBOX").len(), count as usize - 1);
    }
    sync(&refusing(14, 99..=99), &store);
    assert_eq!(subjects(&store, "INBOX").len(), 14);
}

/// Un autre processus écrit la liste pendant ce passage-ci, sans les lignes de ce dossier : tout ce qu'il
/// peut faire perdre est du temps.
#[test]
fn a_list_overwritten_during_a_pass_hides_nothing() {
    for at in ["EXAMINE", BODIES, "LOGOUT"] {
        let (_dir, store) = empty_store();
        sync(&refusing(6, 2..=2), &store);
        let older = std::fs::read(list(&store)).unwrap();
        let path = list(&store);
        let hook = || std::fs::write(&path, &older).unwrap();
        if at == "LOGOUT" {
            sync(&refusing(10, 8..=8), &store);
            hook();
        } else {
            sync_with(&refusing(10, 8..=8), &store, at, hook);
        }
        let mut healed = world(Config::with_inbox(), 1_000, numbered(10, 0));
        healed.mailboxes[0] = healed.mailboxes[0].clone().expunge(3);
        let server = Server::start(healed).unwrap();
        all_due(&store);
        sync(&server, &store);
        assert_eq!(shown(&store, "INBOX"), held(&server, "INBOX"), "{at}");
    }
}

// --- une panne passagère -------------------------------------------------------------------------

/// Le serveur refuse tout pendant plusieurs relèves : au retour, l'arrivée est là tout de suite.
#[test]
fn an_outage_never_delays_an_arrival() {
    for passes in 0..6 {
        let (_dir, store) = empty_store();
        sync(&refusing(20, 99..=99), &store);
        for _ in 0..passes {
            sync(&refusing(21, 1..=21), &store);
        }
        sync(&refusing(21, 99..=99), &store);
        assert_eq!(subjects(&store, "INBOX").len(), 21, "{passes} relèves");
    }
}

/// Le contrôle : les autres arrivent, et lui non. C'est lui, et il se redemande de moins en moins.
#[test]
fn a_message_refused_while_others_come_waits_longer_each_time() {
    let (_dir, store) = empty_store();
    sync(&refusing(20, 5..=5), &store);
    sync(&refusing(21, 5..=5), &store);
    let server = refusing(22, 5..=5);
    sync(&server, &store);
    assert!(
        !sent(&server, "UID FETCH")
            .iter()
            .any(|it| it.starts_with("UID FETCH 5 ")),
        "redemandé trop tôt"
    );
    assert_eq!(subjects(&store, "INBOX").len(), 21);
}
