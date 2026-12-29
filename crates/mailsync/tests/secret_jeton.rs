//! Le pendant de `secret.rs` pour `XOAUTH2` : le jeton d'accès n'est ni dans le store, ni dans le
//! journal, ni dans un temporaire. Un seul essai dans ce fichier, pour la raison dite là-bas.

#![allow(clippy::unwrap_used)]

use std::net::TcpStream;

use mailcore::Store;
use mailfake::sentinel::{Captured, assert_the_search_sees, leaks_in_system_temp, leaks_under};
use mailfake::{Config, Server};
use mailsync::client::Client;

const USER: &str = "marie@exemple.invalid";
const TOKEN: &str = "SENTINELLE-4c1d97e0b6f24a83-JETON";

fn connect(server: &Server) -> Client<TcpStream> {
    let stream = TcpStream::connect(server.address()).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(120)))
        .unwrap();
    Client::greet(stream).unwrap()
}

#[test]
fn an_access_token_never_reaches_the_store_the_logs_or_a_temporary_file() {
    let captured = Captured::install();
    let dir = tempfile::tempdir().unwrap();
    let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
    // Le jeton, et la réponse base64 qui le porte sur le fil.
    let response = mailsync::sasl::xoauth2(USER, TOKEN);
    let secrets = [TOKEN, response.as_str()];
    let store = Store::open(&root).unwrap();
    assert_the_search_sees(dir.path(), &secrets);
    let account = {
        let writer = store.writer().unwrap();
        let server = mailcore::Server {
            host: "127.0.0.1".to_owned(),
            port: 993,
            username: USER.to_owned(),
            auth: mailcore::AuthKind::OAuth2,
            security: mailcore::Security::Tls,
        };
        let account = writer.upsert_imap_account("Sentinelle", &server).unwrap();
        writer.commit().unwrap();
        account
    };

    // Les deux façons d'envoyer le jeton : avec la commande, et après une continuation.
    let config = Config {
        username: USER.to_owned(),
        ..Config::with_oauth(TOKEN)
    };
    for config in [config.clone(), config.without_sasl_ir()] {
        let server = Server::start(config).unwrap();
        let mut client = connect(&server);
        client.authenticate_xoauth2(USER, TOKEN).unwrap();
        for folder in mailsync::discover(&mut client, &store, account).unwrap() {
            mailsync::harvest(&mut client, &store, folder.folder, &folder.remote_name).unwrap();
        }
        client.logout();
    }
    assert_eq!(store.stats().unwrap().messages, 3, "rien n'a été moissonné");

    // Un jeton refusé : l'erreur va à l'écran et au journal.
    let server = Server::start(Config::with_oauth("un-autre-jeton")).unwrap();
    let refused = connect(&server).authenticate_xoauth2(USER, TOKEN);
    let refused = refused.err().unwrap();
    let said = format!("{refused} {refused:?} {}", refused.for_log());

    let logs = captured.text();
    assert!(
        logs.contains("moisson terminée"),
        "rien n'est capté :\n{logs}"
    );
    for secret in secrets {
        assert!(!logs.contains(secret), "le jeton est au journal");
        assert!(
            !said.contains(secret),
            "le jeton est dans l'erreur : {said}"
        );
    }
    let found = leaks_under(dir.path(), &secrets);
    assert!(found.is_empty(), "le jeton est dans le store : {found:?}");
    let temp = leaks_in_system_temp(&secrets);
    assert!(
        temp.is_empty(),
        "le jeton est dans un temporaire : {temp:?}"
    );
}
