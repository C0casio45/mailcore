//! La file d'envoi vue des clients, avec le vrai service. L'ordre est tenu par le disque, jamais par des pauses.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mailcore::store::blobs::slow::Stall;
use mailcore::{AuthKind, OutboxId, Outgoing, Recalled, Security, SendState, Server, Store};
use mailsmtp::Error;
use mailsmtp::queue::{Outcome, Transport, deliver_one};
use serde_json::{Value, json};

const FAR: i64 = 9_000_000_000;

fn account(root: &camino::Utf8Path) {
    let store = Store::open(root).unwrap();
    let server = |host: &str, port| Server {
        host: host.to_owned(),
        port,
        username: "marie@exemple.invalid".to_owned(),
        auth: AuthKind::Password,
        security: Security::StartTls,
    };
    let writer = store.writer().unwrap();
    let id = writer
        .upsert_imap_account("marie", &server("imap.exemple.invalid", 143))
        .unwrap();
    writer
        .set_submission(id, Some(&server("smtp.exemple.invalid", 587)))
        .unwrap();
    writer.commit().unwrap();
}

struct Bed {
    _dir: tempfile::TempDir,
    root: camino::Utf8PathBuf,
    service: maild::Service,
    store: Store,
    runtime: tokio::runtime::Runtime,
}

fn bed() -> Bed {
    let dir = tempfile::tempdir().unwrap();
    let root = camino::Utf8Path::from_path(dir.path())
        .unwrap()
        .join("store");
    account(&root);
    let service =
        maild::Service::open(&root, Vec::new(), maild::vectors::Launch::disabled()).unwrap();
    // L'essai joue le facteur ; et sans lui, rien ne lit le trousseau.
    service.postman.stop();
    let store = Store::open(&root).unwrap();
    Bed {
        _dir: dir,
        root,
        service,
        store,
        runtime: tokio::runtime::Runtime::new().unwrap(),
    }
}

async fn ask(api: &maild::api::jsonrpc::Api, method: &str, params: Value) -> Value {
    let text = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}).to_string();
    serde_json::from_str(&api.handle_message(&text).await.unwrap()).unwrap()
}

impl Bed {
    fn call(&self, method: &str, params: Value) -> Value {
        let out = self
            .runtime
            .block_on(ask(&self.service.api, method, params));
        assert!(out.get("error").is_none(), "{method} : {out}");
        out["result"].clone()
    }

    fn piece(&self, name: &str, bytes: &[u8]) -> Value {
        let put = self.store.blobs().put(bytes).unwrap();
        json!({"filename": name, "blob": put.hash.to_hex(), "size": bytes.len()})
    }
}

fn reached(disk: &Stall) {
    let started = Instant::now();
    while !disk.reached() {
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "rien au disque"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Accepte tout, et compte par ligne.
#[derive(Default, Clone)]
struct Counting(Arc<Mutex<HashMap<i64, usize>>>);

impl Transport for Counting {
    fn deliver(
        &mut self,
        job: &Outgoing,
        body: &mut dyn std::io::Read,
        frontier: &mut dyn FnMut() -> mailsmtp::Result<()>,
    ) -> mailsmtp::Result<()> {
        frontier()?;
        std::io::copy(body, &mut std::io::sink()).unwrap();
        *self.0.lock().unwrap().entry(job.id.0).or_default() += 1;
        Ok(())
    }
}

/// Une suppression ou un enregistrement en retard n'atteignent pas le message rendu par une annulation.
#[test]
fn a_late_client_never_reaches_the_draft_that_came_back() {
    for stale in ["drafts.delete", "drafts.save"] {
        let bed = bed();
        let draft = |id: Value, body: &str| {
            json!({"id":id,"account":1,"to":"jean@ailleurs.invalid","cc":"","bcc":"",
                "subject":"","body":body,"in_reply_to":null,"references":[],"sign":false,
                "attachments":[],"updated_at":0,"label":""})
        };
        let old = bed.call("drafts.save", draft(Value::Null, "premier"))["id"].clone();
        let sent = bed.call(
            "outbox.send",
            json!({"account":1,"to":["jean@ailleurs.invalid"],"text":"le message rendu"}),
        );
        bed.call("drafts.delete", json!({"id": old}));
        let back = bed.call("outbox.cancel", json!({"id": sent["id"]}));
        assert_ne!(back["draft"]["id"], old);
        // L'autre fenêtre, ou l'autre poste, tient encore l'ancien numéro.
        if stale == "drafts.delete" {
            assert_eq!(bed.call(stale, json!({"id": old}))["removed"], false);
        } else {
            bed.call(stale, draft(old.clone(), "tout autre chose"));
        }
        let left: Vec<String> = bed
            .store
            .drafts()
            .unwrap()
            .into_iter()
            .map(|it| it.body)
            .collect();
        assert!(
            left.iter().any(|it| it.contains("le message rendu")),
            "{stale} : {left:?}"
        );
    }
}

/// Un envoi relu en partie : annulé, rendu, et la réponse le dit.
#[test]
fn a_message_read_in_part_is_cancelled_and_said() {
    let bed = bed();
    let account = mailcore::AccountId(1);
    for (words, missing) in [(0, json!([])), (20_000, json!([mailapi::dto::PARTLY_READ]))] {
        let raw = format!(
            "To: jean@ailleurs.invalid\r\nSubject: devis{}\r\n\r\ntrois paragraphes\r\n",
            " =?aa?q?".repeat(words)
        );
        let blob = bed.store.blobs().put(raw.as_bytes()).unwrap().hash;
        let to = ["jean@ailleurs.invalid".to_owned()];
        let id = bed
            .store
            .enqueue(account, blob, "marie@exemple.invalid", &to, 1, 1, Some(FAR))
            .unwrap();
        let back = bed.call("outbox.cancel", json!({"id": id.0}));
        assert_eq!(back["cancelled"], true);
        assert_eq!(back["missing"], missing);
        assert_eq!(back["draft"]["body"], "trois paragraphes\n");
    }
}

/// Une pièce purgée que le disque refuse de ranger : le texte revient, et la réponse la nomme.
#[test]
fn a_text_comes_back_without_the_piece_that_cannot_be_stored() {
    for purged in [true, false] {
        let bed = bed();
        let bytes = b"piece inventee".repeat(50);
        let piece = bed.piece("devis.pdf", &bytes);
        let sent = bed.call(
            "outbox.send",
            json!({"account":1,"to":["jean@ailleurs.invalid"],"bcc":["cache@ailleurs.invalid"],
                "text":"trois paragraphes","attachments":[piece]}),
        );
        if purged {
            let hash = mailcore::BlobHash::of(&bytes);
            std::fs::remove_file(bed.root.join("blobs").join(hash.shard_path())).unwrap();
            std::fs::remove_dir_all(bed.root.join("tmp")).unwrap();
            std::fs::write(bed.root.join("tmp"), b"").unwrap();
        }
        let back = bed.call("outbox.cancel", json!({"id": sent["id"]}));
        assert_eq!(back["cancelled"], true);
        let draft = &back["draft"];
        assert_eq!(
            draft["body"].as_str().unwrap().trim_end(),
            "trois paragraphes"
        );
        assert_eq!(draft["bcc"], "cache@ailleurs.invalid");
        assert_eq!(
            draft["attachments"].as_array().unwrap().len(),
            usize::from(!purged)
        );
        let missing = if purged {
            json!(["devis.pdf"])
        } else {
            json!([])
        };
        assert_eq!(back["missing"], missing);
        assert_eq!(bed.store.drafts().unwrap().len(), 1);
        assert!(bed.store.outbox().unwrap().is_empty());
    }
}

/// L'annulation posée à chaque instant de la remise, par une autre connexion.
#[test]
fn a_cancel_at_each_step_of_the_delivery() {
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum When {
        BeforeFrontier,
        AfterFrontier,
        RereadBefore,
    }
    struct Hooked<'a>(
        &'a Store,
        When,
        Option<mailcore::store::recall::Reread>,
        Vec<Recalled>,
    );
    impl Transport for Hooked<'_> {
        fn deliver(
            &mut self,
            job: &Outgoing,
            _: &mut dyn std::io::Read,
            frontier: &mut dyn FnMut() -> mailsmtp::Result<()>,
        ) -> mailsmtp::Result<()> {
            if self.1 == When::BeforeFrontier {
                self.3.push(self.0.recall_outgoing(job.id, 1).unwrap());
            }
            frontier()?;
            if self.1 == When::AfterFrontier {
                self.3.push(self.0.recall_outgoing(job.id, 1).unwrap());
                // Un renvoi et un oubli non plus.
                assert!(!self.0.retry_outgoing(job.id).unwrap());
                assert!(!self.0.forget_outgoing(job.id).unwrap());
                let resend = mailcore::store::outbox::Decision::Resend;
                assert!(!self.0.resolve_doubt(job.id, resend).unwrap());
            }
            if let Some(reread) = self.2.take() {
                self.3.push(self.0.finish_recall(reread, 1).unwrap());
            }
            Ok(())
        }
    }
    for when in [
        When::BeforeFrontier,
        When::AfterFrontier,
        When::RereadBefore,
    ] {
        let bed = bed();
        let id = bed.call(
            "outbox.send",
            json!({"account":1,"to":["jean@ailleurs.invalid"],"text":"x"}),
        )["id"]
            .as_i64()
            .unwrap();
        let other = Store::open(&bed.root).unwrap();
        let reread = (when == When::RereadBefore)
            .then(|| other.start_recall(OutboxId(id)).unwrap().unwrap().reread());
        let job = bed.store.outgoing(OutboxId(id)).unwrap().unwrap();
        let mut wire = Hooked(&other, when, reread, Vec::new());
        let outcome = deliver_one(&bed.store, &mut wire, &job, FAR).unwrap();
        assert_eq!(outcome, Outcome::Sent);
        assert_eq!(wire.3, [Recalled::TooLate]);
        assert!(bed.store.drafts().unwrap().is_empty());
        // Et une ligne douteuse ne repart pas seule.
        bed.store
            .commit_outgoing(OutboxId(id), SendState::Committing)
            .unwrap();
        assert!(bed.store.deliverable(FAR, 10).unwrap().is_empty());
        let mut wire = Counting::default();
        let outcome = deliver_one(&bed.store, &mut wire, &job, FAR).unwrap();
        assert_eq!(outcome, Outcome::NoLongerDue);
        assert!(wire.0.lock().unwrap().is_empty());
    }
}

/// Le client s'en va pendant que le contenu s'écrit : la file le dit, jusqu'à ce que la ligne y soit.
#[test]
fn a_send_whose_client_left_is_never_missing_from_the_queue() {
    let bed = bed();
    let revision = |bed: &Bed| bed.call("store.revision", Value::Null)["revision"].clone();
    let moved = |bed: &Bed, since: &Value| {
        let waited = bed.call(
            "store.wait",
            json!({"revision": since, "timeout_ms": 60_000}),
        );
        assert_eq!(waited["changed"], true);
    };
    let before = revision(&bed);
    let disk = Stall::new(&bed.root);
    let api = bed.service.api.clone();
    let send = bed.runtime.spawn(async move {
        let params = json!({"account":1,"to":["Jean <jean@ailleurs.invalid>"],
            "bcc":["cache@ailleurs.invalid"],"subject":"devis","text":"une seule fois"});
        ask(&api, "outbox.send", params).await
    });
    reached(&disk);
    // Le tunnel tombe : la demande est abandonnée, le travail continue.
    send.abort();
    assert!(bed.runtime.block_on(send).unwrap_err().is_cancelled());
    moved(&bed, &before);
    let seen = bed.call("outbox.list", Value::Null);
    assert_eq!(seen.as_array().unwrap().len(), 1, "{seen}");
    let line = &seen[0];
    assert_eq!(line["state"], mailapi::dto::PREPARING);
    assert_eq!(line["subject"], "devis");
    let people = json!(["jean@ailleurs.invalid", "cache@ailleurs.invalid"]);
    assert_eq!(line["recipients"], people);
    assert!(
        line["last_error"]
            .as_str()
            .unwrap()
            .contains("Attendez avant de le renvoyer")
    );
    // Aucun geste ne la prend pour une ligne de la file.
    let id = line["id"].clone();
    assert!(id.as_i64().unwrap() < 0);
    let refused = bed.call("outbox.cancel", json!({"id": id}));
    assert_eq!(refused["cancelled"], false);
    // Il arrive : ce n'est pas un message retiré de la file.
    assert!(refused.get("gone").is_none(), "{refused}");
    assert!(bed.store.outbox().unwrap().is_empty());

    drop(disk);
    // À chaque lecture, une ligne et une seule.
    loop {
        let since = revision(&bed);
        let seen = bed.call("outbox.list", Value::Null);
        assert_eq!(seen.as_array().unwrap().len(), 1, "{seen}");
        if seen[0]["state"] == "queued" {
            break;
        }
        moved(&bed, &since);
    }
    assert_eq!(bed.store.outbox().unwrap().len(), 1);
}

/// Le compte est mis en pause pendant que le contenu s'écrit : refusé, rien en file, et l'écran, réveillé,
/// ne le montre plus en préparation.
#[test]
fn the_account_paused_while_the_content_is_written() {
    let bed = bed();
    let disk = Stall::new(&bed.root);
    let api = bed.service.api.clone();
    let send = bed.runtime.spawn(async move {
        let params = json!({"account":1,"to":["jean@ailleurs.invalid"],"text":"x"});
        ask(&api, "outbox.send", params).await
    });
    reached(&disk);
    let writer = bed.store.writer().unwrap();
    writer
        .set_account_enabled(mailcore::AccountId(1), false)
        .unwrap();
    writer.commit().unwrap();
    let seen = bed.call("outbox.list", Value::Null);
    assert_eq!(seen.as_array().unwrap().len(), 1);
    // Rien n'est encore accepté, et ceci ne le sera pas : la phrase ne promet rien.
    let said = seen[0]["last_error"].as_str().unwrap();
    assert!(said.contains("S'il est accepté"), "{said}");
    assert!(!said.contains("Il partira"), "{said}");
    let since = bed.call("store.revision", Value::Null)["revision"].clone();
    drop(disk);
    let answer = bed.runtime.block_on(send).unwrap();
    assert!(answer["error"].is_object());
    assert!(bed.store.outbox().unwrap().is_empty());
    assert_eq!(bed.call("outbox.list", Value::Null), json!([]));
    let waited = bed.call("store.wait", json!({"revision": since, "timeout_ms": 0}));
    assert_eq!(waited["changed"], true);
}

/// Coupé après le point final : un doute, jamais repris seul. Avant : réessayé.
#[test]
fn a_connection_cut_after_the_dot_is_a_doubt() {
    struct Cut(bool);
    impl Transport for Cut {
        fn deliver(
            &mut self,
            _: &Outgoing,
            _: &mut dyn std::io::Read,
            frontier: &mut dyn FnMut() -> mailsmtp::Result<()>,
        ) -> mailsmtp::Result<()> {
            frontier()?;
            let stage = if self.0 {
                mailsmtp::client::Stage::Committing
            } else {
                mailsmtp::client::Stage::Data
            };
            Err(Error::Network {
                stage,
                source: std::io::ErrorKind::ConnectionReset.into(),
            })
        }
    }
    for after_the_dot in [true, false] {
        let bed = bed();
        let id = OutboxId(
            bed.call(
                "outbox.send",
                json!({"account":1,"to":["jean@ailleurs.invalid"],"text":"x"}),
            )["id"]
                .as_i64()
                .unwrap(),
        );
        let job = bed.store.outgoing(id).unwrap().unwrap();
        deliver_one(&bed.store, &mut Cut(after_the_dot), &job, FAR).unwrap();
        let line = bed.store.outgoing(id).unwrap().unwrap();
        assert_eq!(line.state.is_doubtful(), after_the_dot);
        let again = bed.store.deliverable(FAR + 100_000, 10).unwrap().len();
        assert_eq!(again, usize::from(!after_the_dot));
    }
}

/// Deux postes : le second « Annuler » ne trouve plus la ligne, et ce n'est pas qu'elle est partie.
#[test]
fn a_line_that_is_gone_is_not_a_line_that_is_leaving() {
    let bed = bed();
    let message = json!({"account":1,"to":["jean@ailleurs.invalid"],"text":"x"});
    let sent = bed.call("outbox.send", message.clone());
    let cancel = json!({"id": sent["id"]});
    let first = bed.call("outbox.cancel", cancel.clone());
    assert_eq!(first["cancelled"], true);
    assert!(first.get("gone").is_none(), "{first}");
    let second = bed.call("outbox.cancel", cancel);
    assert_eq!(second["cancelled"], false);
    assert_eq!(second["gone"], true);
    // Le contrôle : prise par le facteur, elle est bien là, et c'est trop tard.
    let sent = bed.call("outbox.send", message);
    let id = OutboxId(sent["id"].as_i64().unwrap());
    assert!(bed.store.claim_outgoing(id, SendState::Queued).unwrap());
    let late = bed.call("outbox.cancel", json!({"id": id.0}));
    assert_eq!(late["cancelled"], false);
    assert!(late.get("gone").is_none(), "{late}");
}
