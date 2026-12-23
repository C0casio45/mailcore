//! « Annuler l'envoi » quand le contenu du message ne se relit pas : rien ne part, quoi qu'il arrive.
//!
//! La file conseille « annulez-le et réécrivez-le » pour ces messages-là. Une annulation qui commence
//! par relire le message pour en refaire un brouillon échouait précisément sur eux, et dans le
//! troisième cas ci-dessous le message partait.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::Read;

use camino::{Utf8Path, Utf8PathBuf};
use mailcore::store::blobs::FsBlobStore;
use mailcore::{AccountId, AccountKind, BlobHash, OutboxId, Outgoing, Recalled, SendState, Store};
use mailsmtp::compose::{Address, Attachment, Draft};
use mailsmtp::queue::{Outcome, Transport, deliver_one, stage};

/// Un serveur qui prend tout, et compte.
struct Sink(usize);

impl Transport for Sink {
    fn deliver(
        &mut self,
        _: &Outgoing,
        body: &mut dyn Read,
        frontier: &mut dyn FnMut() -> mailsmtp::Result<()>,
    ) -> mailsmtp::Result<()> {
        frontier()?;
        std::io::copy(body, &mut std::io::sink()).unwrap();
        self.0 += 1;
        Ok(())
    }
}

/// L'heure de la mise en file ; la retenue est de dix secondes.
const QUEUED: i64 = 1_000;

struct World {
    _dir: tempfile::TempDir,
    root: Utf8PathBuf,
    store: Store,
    account: AccountId,
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        let store = Store::open(&root).unwrap();
        let writer = store.writer().unwrap();
        let account = writer
            .upsert_account(AccountKind::Imap.as_str(), "compte")
            .unwrap();
        writer.commit().unwrap();
        Self {
            _dir: dir,
            root,
            store,
            account,
        }
    }

    fn stage(&self, draft: &Draft) -> Outgoing {
        let (id, _) = stage(&self.store, self.account, draft, QUEUED, 10).unwrap();
        self.store.outgoing(id).unwrap().unwrap()
    }

    /// Annule, et vérifie que le message ne peut plus partir : ni de la file, ni par un facteur qui
    /// en tenait déjà la ligne.
    fn cancelled_for_good(&self, line: &Outgoing) {
        let recalled = self.store.recall_outgoing(line.id, QUEUED + 1);
        assert_eq!(recalled.unwrap(), Recalled::Unreadable);
        assert!(self.store.drafts().unwrap().is_empty());
        self.gone_for_good(line);
    }

    fn gone_for_good(&self, line: &Outgoing) {
        assert!(self.store.outbox().unwrap().is_empty());
        let mut sink = Sink(0);
        let outcome = deliver_one(&self.store, &mut sink, line, QUEUED + 60).unwrap();
        assert_eq!((outcome, sink.0), (Outcome::NoLongerDue, 0));
    }
}

fn blob(root: &Utf8Path, hash: BlobHash) -> Utf8PathBuf {
    FsBlobStore::open_reader(root).path_of(hash)
}

fn draft() -> Draft {
    Draft::new(
        Address::parse("marie@exemple.invalid", None).unwrap(),
        vec![Address::parse("jean@ailleurs.invalid", None).unwrap()],
        "Essai",
        "Bonjour.",
    )
}

#[test]
fn a_damaged_message_is_cancelled() {
    let world = World::new();
    let line = world.stage(&draft());
    std::fs::write(blob(&world.root, line.blob), b"abime").unwrap();
    world.cancelled_for_good(&line);
}

/// Un répertoire à la place du contenu : refusé à l'ouverture sous Windows, à la lecture ailleurs.
#[test]
fn a_message_the_system_refuses_to_open_is_cancelled() {
    let world = World::new();
    let line = world.stage(&draft());
    let path = blob(&world.root, line.blob);
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    world.cancelled_for_good(&line);
}

/// Le message se lit et partirait : c'est une de ses pièces qui ne se range plus. L'annulation échouait,
/// et **le message partait**. Puis elle rendait un message sans rien : le texte et l'autre pièce, eux, se
/// lisaient.
#[test]
fn a_message_whose_piece_cannot_be_kept_does_not_leave_once_cancelled() {
    let world = World::new();
    let piece = world.store.blobs().put(b"contenu").unwrap().hash;
    let other = world.store.blobs().put(b"present").unwrap().hash;
    let mut draft = draft();
    for (filename, blob) in [("a.bin", piece), ("b.bin", other)] {
        draft.attachments.push(Attachment {
            filename: filename.to_owned(),
            mime: "application/octet-stream".to_owned(),
            blob,
            size: 7,
        });
    }
    let (line, witness) = (world.stage(&draft), world.stage(&draft));
    std::fs::remove_file(blob(&world.root, piece)).unwrap();
    std::fs::remove_dir_all(world.root.join("tmp")).unwrap();
    std::fs::write(world.root.join("tmp"), b"").unwrap();

    // Le témoin : dans ce store-là, un message pas annulé part bel et bien.
    let mut sink = Sink(0);
    let outcome = deliver_one(&world.store, &mut sink, &witness, QUEUED + 60).unwrap();
    assert_eq!((outcome, sink.0), (Outcome::Sent, 1));
    assert!(world.store.forget_outgoing(witness.id).unwrap());

    let reread = world.store.start_recall(line.id).unwrap().unwrap().reread();
    assert_eq!(reread.missing(), ["a.bin"]);
    let recalled = world.store.finish_recall(reread, QUEUED + 1).unwrap();
    let Recalled::Draft(id) = recalled else {
        panic!("{recalled:?}");
    };
    world.gone_for_good(&line);
    let back = world.store.draft(id).unwrap().unwrap();
    assert_eq!(back.body.trim_end(), "Bonjour.");
    let kept: Vec<_> = back.attachments.iter().map(|it| it.blob).collect();
    assert_eq!(kept, [other]);
}

/// L'enveloppe distingue `jean@` de `Jean@` : deux boîtes, donc deux destinataires. Le brouillon rendu
/// en perdait un sans le dire.
#[test]
fn a_hidden_copy_that_differs_only_by_its_case_comes_back_and_only_hidden() {
    let world = World::new();
    let mut it = draft();
    it.cc
        .push(Address::parse("paul@ailleurs.invalid", None).unwrap());
    for hidden in [
        "Jean@ailleurs.invalid",
        "PAUL@AILLEURS.invalid",
        "cache@ailleurs.invalid",
        // La même boîte que « À », au domaine près : l'enveloppe ne la porte qu'une fois.
        "jean@AILLEURS.invalid",
    ] {
        it.bcc.push(Address::parse(hidden, None).unwrap());
    }
    let line = world.stage(&it);
    assert_eq!(line.recipients.len(), 5);

    // Dans aucun en-tête de ce qui serait parti.
    let raw = world.store.blobs().read(line.blob).unwrap();
    let raw = String::from_utf8(raw).unwrap();
    let headers = raw.split("\r\n\r\n").next().unwrap();
    assert!(headers.contains("jean@ailleurs.invalid"), "{headers}");
    for hidden in ["Jean@", "PAUL@", "cache@"] {
        assert!(!headers.contains(hidden), "{headers}");
    }

    let recalled = world.store.recall_outgoing(line.id, QUEUED + 1).unwrap();
    let Recalled::Draft(id) = recalled else {
        panic!("{recalled:?}");
    };
    let back = world.store.draft(id).unwrap().unwrap();
    assert_eq!(back.to, "jean@ailleurs.invalid");
    assert_eq!(back.cc, "paul@ailleurs.invalid");
    assert_eq!(
        back.bcc,
        "Jean@ailleurs.invalid, PAUL@AILLEURS.invalid, cache@ailleurs.invalid"
    );
}

/// Le contrôle : illisible ou pas, une ligne déjà prise n'est pas annulée, et rien n'est rendu.
#[test]
fn an_unreadable_message_already_taken_is_not_said_cancelled() {
    for state in [
        SendState::Sending,
        SendState::Committing,
        SendState::Sent,
        SendState::Failed,
    ] {
        let world = World::new();
        let line = world.stage(&draft());
        std::fs::write(blob(&world.root, line.blob), b"abime").unwrap();
        world
            .store
            .record_attempt(line.id, state, QUEUED, None, None, false)
            .unwrap();
        let recalled = world.store.recall_outgoing(line.id, QUEUED + 1).unwrap();
        assert_eq!(recalled, Recalled::TooLate, "{state:?}");
        let kept = world.store.outgoing(line.id).unwrap().unwrap();
        assert_eq!(kept.state, state);
        assert!(world.store.drafts().unwrap().is_empty());
    }
    let nowhere = World::new().store.recall_outgoing(OutboxId(9), QUEUED);
    assert_eq!(nowhere.unwrap(), Recalled::TooLate);
}
