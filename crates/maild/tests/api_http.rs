//! L'API JSON-RPC servie en HTTP, vérifiée sur une socket réelle.
//!
//! Ce que les tests unitaires ne peuvent pas dire : que la couche de jeton est bien **devant**
//! `/api` et pas seulement devant `/mcp`, et qu'un client sans jeton se fait refuser avant
//! que le moindre octet de courrier soit lu. C'est le genre de chose qu'on ne découvre qu'en
//! faisant tourner le serveur — l'étape 6 l'a déjà appris avec le conteneur.
//!
//! Le client HTTP est écrit à la main, sur une `TcpStream`. Pas de `reqwest` : ajouter un
//! arbre de dépendances complet pour poster trois requêtes à notre propre serveur coûterait
//! plus que les quarante lignes que ça prend, et un client minimal ne masque rien de ce qui
//! est réellement envoyé sur le fil.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};

use mailcore::{FolderKind, MessageFlags, NewMessage, Store};

/// Une réponse HTTP, réduite à ce qu'on vérifie.
struct HttpResponse {
    status: u16,
    body: String,
}

/// Poste un corps sur un chemin, avec ou sans jeton.
fn post(address: SocketAddr, path: &str, token: Option<&str>, body: &str) -> HttpResponse {
    try_post(address, path, token, body, None).expect("échange avec le démon")
}

/// Comme [`post`], mais une connexion refusée, coupée ou muette au-delà de `patience` est une
/// erreur rendue, pas une panique ni une attente sans fin : c'est ce dont l'attente du démon
/// a besoin.
fn try_post(
    address: SocketAddr,
    path: &str,
    token: Option<&str>,
    body: &str,
    patience: Option<std::time::Duration>,
) -> std::io::Result<HttpResponse> {
    let mut stream = TcpStream::connect(address)?;
    stream.set_read_timeout(patience)?;
    let auth = token.map_or_else(String::new, |t| format!("Authorization: Bearer {t}\r\n"));
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         {auth}Content-Length: {len}\r\nConnection: close\r\n\r\n{body}",
        len = body.len()
    );
    stream.write_all(request.as_bytes())?;
    stream.flush()?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let raw = String::from_utf8_lossy(&raw).into_owned();

    let status = raw
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    // Le corps commence après la ligne vide qui clôt les en-têtes. `Connection: close` évite
    // d'avoir à interpréter un encodage par morceaux.
    let body = raw
        .split_once("\r\n\r\n")
        .map_or(String::new(), |(_, rest)| {
            // Une réponse en morceaux commence par la taille du premier morceau en hexadécimal.
            rest.lines()
                .find(|line| line.starts_with('{') || line.starts_with('['))
                .unwrap_or("")
                .to_owned()
        });

    Ok(HttpResponse { status, body })
}

/// Un appel JSON-RPC, tel qu'un client l'écrirait.
fn rpc(method: &str, params: &str) -> String {
    format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":{params}}}"#)
}

/// Monte un store minimal et démarre le démon dessus, sur un port libre.
///
/// Le processus fils est rendu enveloppé dans [`Daemon`] : il est donc tué et attendu à la
/// fin du test, y compris si celui-ci panique — sans quoi un `maild` orphelin resterait
/// accroché à son port et ferait échouer l'exécution suivante.
fn daemon() -> (tempfile::TempDir, SocketAddr, String, Daemon) {
    daemon_with_ui(false)
}

/// Comme [`daemon`], mais en servant en plus un front minimal si `ui` est vrai.
///
/// Le « front » est un `index.html` d'une ligne : ce qu'on teste est le comportement du
/// serveur de fichiers, pas le contenu de l'application.
fn daemon_with_ui(ui: bool) -> (tempfile::TempDir, SocketAddr, String, Daemon) {
    daemon_with(ui, None)
}

/// Comme [`daemon_with_ui`], avec un second jeton pour `/mcp` s'il est donné.
fn daemon_with(ui: bool, mcp: Option<&str>) -> (tempfile::TempDir, SocketAddr, String, Daemon) {
    let dir = tempfile::tempdir().unwrap();
    let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();

    // Un message RFC 5322 réel, écrit dans le store de blobs : sans lui, `messages.get`
    // rendrait `null` — le cœur traite un blob absent comme un message absent — et le test
    // ne dirait rien du chemin de lecture complet.
    const RAW: &[u8] = b"Message-ID: <un@exemple.fr>\r\n\
        From: \"Expediteur\" <expediteur@exemple.fr>\r\n\
        To: destinataire@exemple.fr\r\n\
        Subject: sujet de test\r\n\
        Content-Type: text/plain; charset=utf-8\r\n\
        \r\n\
        Le corps du message.\r\n";

    let store = Store::open(&root).unwrap();
    let blob = store.blobs().put(RAW).unwrap().hash;
    let writer = store.writer().unwrap();
    let account = writer.upsert_account("imap", "compte").unwrap();
    let folder = writer
        .upsert_folder(account, "INBOX", FolderKind::Inbox)
        .unwrap();
    let (id, _) = writer
        .insert_message(&NewMessage {
            blob,
            rfc822_id: Some("<un@exemple.fr>"),
            date: 1_700_000_000,
            from_addr: "expediteur@exemple.fr",
            from_name: Some("Expéditeur"),
            subject: "sujet de test",
            size: RAW.len() as u64,
            has_attachments: false,
        })
        .unwrap();
    writer
        .insert_ref(id, folder, 1_700_000_000, MessageFlags::empty())
        .unwrap();

    // Un deuxième message, piégé et en HTML, daté plus ancien pour qu'il arrive en second
    // dans la liste et ne déplace pas le premier. Il sert au test du rendu confiné.
    const TRAPPED: &[u8] = b"From: pisteur@exemple.fr\r\n\
        To: destinataire@exemple.fr\r\n\
        Subject: message piege\r\n\
        Content-Type: text/html; charset=utf-8\r\n\
        \r\n\
        <p>Votre facture</p>\
        <script>alert(document.cookie)</script>\
        <img src=\"https://click.list-manage.com/o.gif?email=destinataire%40exemple.fr\" \
        width=\"1\" height=\"1\">\
        <a href=\"https://exemple.fr/facture\">la facture</a>\r\n";

    let trapped_blob = store.blobs().put(TRAPPED).unwrap().hash;
    let (trapped_id, _) = writer
        .insert_message(&NewMessage {
            blob: trapped_blob,
            rfc822_id: None,
            date: 1_600_000_000,
            from_addr: "pisteur@exemple.fr",
            from_name: None,
            subject: "message piege",
            size: TRAPPED.len() as u64,
            has_attachments: false,
        })
        .unwrap();
    writer
        .insert_ref(trapped_id, folder, 1_600_000_000, MessageFlags::empty())
        .unwrap();

    writer.commit().unwrap();
    drop(store);

    // Un front minimal, dans un sous-répertoire du store : si le serveur de fichiers servait
    // un cran trop haut, le test verrait `index.sqlite` sortir par HTTP.
    let ui_dir = root.join("ui");
    if ui {
        std::fs::create_dir_all(ui_dir.as_std_path()).unwrap();
        std::fs::write(
            ui_dir.join("index.html").as_std_path(),
            "<!doctype html>FRONT",
        )
        .unwrap();
        std::fs::write(ui_dir.join("app.js").as_std_path(), "// js du front").unwrap();
    }

    // ## Un port choisi, relâché, puis pris : un autre test peut le prendre avant
    //
    // Lier `:0` dans le démon lui-même ne nous dirait pas quel port il a obtenu, donc le port
    // est demandé au système puis relâché. La fenêtre de course n'est **pas** théorique : les
    // tests de ce fichier lancent leurs démons en parallèle, et le système peut redonner le
    // même port à deux sondes. Vu le 2026-12-09 sur la CI Linux : un test a trouvé « son »
    // port ouvert — c'était le démon d'un autre test, le sien n'avait pas pu s'y lier — puis
    // s'est vu refuser la connexion quand l'autre test a fini.
    //
    // Le démon n'est donc tenu pour prêt que s'il répond **avec son propre jeton**, unique à
    // chaque démarrage : celui d'un autre test le refuse. Et s'il meurt avant — le port était
    // pris — on recommence sur un autre port.
    static STARTED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    for _ in 0..5 {
        let address = {
            let probe = TcpListener::bind("127.0.0.1:0").unwrap();
            probe.local_addr().unwrap()
        };
        let token = format!(
            "jeton-de-test-{}-{}-suffisamment-long",
            std::process::id(),
            STARTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let mut arguments: Vec<String> = vec![
            "--store".to_owned(),
            root.to_string(),
            "http".to_owned(),
            "--listen".to_owned(),
            address.to_string(),
        ];
        if ui {
            arguments.insert(2, "--ui-dir".to_owned());
            arguments.insert(3, ui_dir.to_string());
        }

        // Enveloppé tout de suite : entre le `spawn` et le premier `?` il ne doit exister aucun
        // chemin de code qui abandonne le processus.
        let mut child = Daemon(
            std::process::Command::new(env!("CARGO_BIN_EXE_maild"))
                .args(&arguments)
                .env("MAILCORE_TOKEN", &token)
                .env("MAILCORE_MCP_TOKEN", mcp.unwrap_or_default())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("démarrage de maild"),
        );

        // Attendre que le démon réponde, plutôt qu'un délai fixe qui serait soit trop court
        // sur une machine chargée, soit du temps perdu à chaque exécution.
        //
        // **Le budget est monté de 5 s à 20 s le 2026-09-09**, après un échec unique de
        // `without_a_front_directory_nothing_is_served_at_the_root` pendant un `cargo test
        // --workspace` : seize démons se lancent en parallèle, et l'un d'eux n'avait pas ouvert
        // sa socket en cinq secondes. La suite repassait seule et en bloc, ce qui dit que c'est
        // le budget et non le démon. Un test qui échoue une fois sur vingt selon la charge
        // coûte plus cher à diagnostiquer que les quinze secondes qu'il n'utilisera jamais. Cinq minutes
        // depuis le 2026-12-23, pour la même raison : seul un démon mort, vu tout de suite, les épuise.
        for _ in 0..6_000 {
            if child.0.try_wait().ok().flatten().is_some() {
                // Mort avant d'être prêt : le port était pris. Un autre.
                break;
            }
            let hello = try_post(
                address,
                "/api",
                Some(&token),
                &rpc("server.hello", "null"),
                Some(std::time::Duration::from_secs(60)),
            );
            if hello.is_ok_and(|it| it.status == 200) {
                return (dir, address, token, child);
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    panic!("le démon n'a pas ouvert sa socket");
}

/// Tue le démon à la fin du test, quoi qu'il arrive.
struct Daemon(std::process::Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn the_api_refuses_a_client_without_a_token() {
    let (_dir, address, token, _daemon) = daemon();

    // Sans jeton.
    let response = post(address, "/api", None, &rpc("folders.list", "null"));
    assert_eq!(response.status, 401, "servi sans jeton");
    assert!(
        !response.body.contains("INBOX"),
        "un dossier a fuité dans une réponse refusée"
    );

    // Avec un mauvais jeton.
    let response = post(
        address,
        "/api",
        Some("pas-le-bon-jeton-mais-la-bonne-longue"),
        &rpc("folders.list", "null"),
    );
    assert_eq!(response.status, 401, "servi avec un mauvais jeton");

    // Avec le bon.
    let response = post(address, "/api", Some(&token), &rpc("folders.list", "null"));
    assert_eq!(response.status, 200);
    assert!(response.body.contains("INBOX"), "corps : {}", response.body);
}

#[test]
fn both_surfaces_answer_on_the_same_port() {
    // Le point du montage : `/mcp` et `/api` cohabitent, et le même jeton ouvre les deux.
    let (_dir, address, token, _daemon) = daemon();

    let api = post(address, "/api", Some(&token), &rpc("server.hello", "null"));
    assert_eq!(api.status, 200);
    assert!(api.body.contains("mailcore"), "corps : {}", api.body);

    let mcp = post(
        address,
        "/mcp",
        Some(&token),
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
    );
    // `rmcp` exige une session négociée avant de répondre à `tools/list` : le code exact
    // dépend de sa version, ce qui compte ici est que la requête ait dépassé la couche de
    // jeton — donc tout sauf 401.
    assert_ne!(mcp.status, 401, "/mcp a refusé un jeton valide");
    assert_ne!(mcp.status, 404, "/mcp n'est pas monté");
}

/// Le second jeton lit par `/mcp`, et n'ouvre rien d'autre : ni l'API, ni un dépôt, ni une pièce.
#[test]
fn the_token_of_mcp_opens_mcp_and_nothing_else() {
    const READER: &str = "un-second-jeton-pour-le-modele-et-lui-seul";
    let (dir, address, token, _daemon) = daemon_with(true, Some(READER));
    let id = message_with_parts(dir.path());
    let hello = rpc("server.hello", "null");
    let tools = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;

    // `rmcp` refuse ce qui n'ouvre pas de session, mais c'est lui qui répond : la couche est passée.
    for bearer in [READER, &token] {
        let status = post(address, "/mcp", Some(bearer), tools).status;
        assert!(status != 401 && status != 404, "{status}");
    }
    assert_eq!(post(address, "/mcp", None, tools).status, 401);
    let wrong = "un-second-jeton-pour-le-modele-et-lui-sexl";
    assert_eq!(post(address, "/mcp", Some(wrong), tools).status, 401);

    for path in ["/api", "/api/", "//api", "/mcp/../api", "/mcp/%2e%2e/api"] {
        let answer = post(address, path, Some(READER), &hello);
        assert_ne!(answer.status, 200, "{path}");
        assert!(
            !answer.body.contains("mailcore"),
            "{path} : {}",
            answer.body
        );
    }
    assert_eq!(post(address, "/api", Some(READER), &hello).status, 401);
    assert_eq!(deposit(address, Some(READER), 3, b"abc").status, 401);
    let part = mailapi::part_path(id, 1);
    let (head, _) = get_raw(address, &part, Some(READER));
    assert!(head.starts_with("http/1.1 401"), "{head}");
    // Le contrôle : le jeton du démon, lui, ouvre les trois.
    assert_eq!(post(address, "/api", Some(&token), &hello).status, 200);
    assert_eq!(deposit(address, Some(&token), 3, b"abc").status, 200);
    let (head, _) = get_raw(address, &part, Some(&token));
    assert!(head.starts_with("http/1.1 200"), "{head}");

    // Une connexion qui a montré le jeton du modèle n'en sait pas plus à la requête suivante.
    // Une vraie session, et chaque réponse lue jusqu'au bout avant la demande suivante : une demande
    // refusée sans que son corps soit lu fermerait la connexion.
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(20)))
        .unwrap();
    let mut ask = |path: &str, bearer: &str, body: &str| {
        write!(
            stream,
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {bearer}\r\n\
             Accept: application/json, text/event-stream\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        read_one_answer(&mut stream)
    };
    let start = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"essai","version":"1"}}}"#;
    let session = ask("/mcp", READER, start);
    assert!(session.starts_with("HTTP/1.1 200"), "{session}");
    // Sans corps : refusée avant d'avoir lu le sien, la demande ferait fermer la connexion, et Windows
    // la coupe alors sous la suivante.
    let refused = ask("/api", READER, "");
    assert!(refused.starts_with("HTTP/1.1 401"), "{refused}");
    // Le contrôle : la même connexion, avec le jeton du démon.
    let served = ask("/api", &token, &hello);
    assert!(served.starts_with("HTTP/1.1 200"), "{served}");
}

/// Le même jeton, sur chaque méthode et sur des chemins faits pour tromper le routage ; puis des en-têtes
/// qui le mêlent à celui du démon.
#[test]
fn the_token_of_mcp_is_refused_by_every_method_and_header() {
    const READER: &str = "un-second-jeton-pour-le-modele-et-lui-seul";
    let (_dir, address, token, _daemon) = daemon_with(false, Some(READER));
    let status = |request: String| {
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(20)))
            .unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut raw = Vec::new();
        let _ = stream.read_to_end(&mut raw);
        let raw = String::from_utf8_lossy(&raw);
        raw.split_whitespace().nth(1).unwrap_or("rien").to_owned()
    };
    let mut open = Vec::new();
    for method in [
        "GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS", "TRACE",
    ] {
        for path in [
            "/api",
            "/api/",
            "/attachments",
            "/messages/1/parts/0",
            "/",
            "/mcpx",
            "/MCP",
            "/mcp%2f..%2fapi",
            "/mcp;/api",
            "/api?x=/mcp",
            "/%6dcp/../api",
            "http://localhost/api",
            "/inconnu",
        ] {
            let found = status(format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {READER}\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            ));
            if found != "401" {
                open.push(format!("{method} {path} : {found}"));
            }
        }
    }
    assert!(open.is_empty(), "{open:?}");
    let hello = rpc("server.hello", "null");
    let ask = |head: String| {
        status(format!(
            "POST /api HTTP/1.1\r\nHost: localhost\r\n{head}\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{hello}",
            hello.len()
        ))
    };
    for head in [
        format!("Authorization: bearer {READER}"),
        format!("Authorization: Bearer  {READER}"),
        format!("Authorization: Bearer {READER} "),
        format!("Authorization: Bearer {READER}\r\nAuthorization: Bearer {token}"),
        format!("Authorization: Bearer {READER},{token}"),
    ] {
        assert_eq!(ask(head.clone()), "401", "{head}");
    }
    assert_eq!(ask(format!("Authorization: Bearer {token}")), "200");
}

/// Lit une réponse HTTP, et elle seule : la connexion reste ouverte.
fn read_one_answer(stream: &mut TcpStream) -> String {
    let mut raw = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let text = String::from_utf8_lossy(&raw);
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let head = head.to_ascii_lowercase();
            let announced = head
                .lines()
                .find_map(|it| it.strip_prefix("content-length:"))
                .and_then(|it| it.trim().parse::<usize>().ok());
            let whole = match announced {
                Some(length) => body.len() >= length,
                None if head.contains("transfer-encoding: chunked") => {
                    body == "0\r\n\r\n" || body.ends_with("\r\n0\r\n\r\n")
                }
                None => true,
            };
            if whole {
                return text.into_owned();
            }
        }
        let read = stream.read(&mut byte).unwrap();
        assert_eq!(read, 1, "connexion fermée au milieu : {text}");
        raw.push(byte[0]);
    }
}

/// Sans second jeton — absent, ou vide comme dans un `compose.yaml` —, rien ne change.
#[test]
fn without_a_second_token_only_the_daemon_token_opens_mcp() {
    let (_dir, address, token, _daemon) = daemon();
    let tools = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
    assert_ne!(post(address, "/mcp", Some(&token), tools).status, 401);
    for bearer in [
        None,
        Some(""),
        Some("autre-jeton-de-la-bonne-longueur-ou-pas"),
    ] {
        assert_eq!(
            post(address, "/mcp", bearer, tools).status,
            401,
            "{bearer:?}"
        );
    }
    assert_eq!(post(address, "/inconnu", None, tools).status, 401);
}

#[test]
fn the_api_answers_the_calls_a_client_actually_makes() {
    let (_dir, address, token, _daemon) = daemon();

    // La séquence d'ouverture d'un client : se présenter, lister, paginer, ouvrir.
    let hello = post(address, "/api", Some(&token), &rpc("server.hello", "null"));
    let hello: serde_json::Value = serde_json::from_str(&hello.body).expect(&hello.body);
    assert_eq!(hello["result"]["protocol"], 1);
    assert_eq!(hello["result"]["messages"], 2);

    let folders = post(address, "/api", Some(&token), &rpc("folders.list", "null"));
    let folders: serde_json::Value = serde_json::from_str(&folders.body).expect(&folders.body);
    let folder = folders["result"][0]["id"].as_i64().expect("un dossier");

    let page = post(
        address,
        "/api",
        Some(&token),
        &rpc("messages.page", &format!(r#"{{"folder":{folder}}}"#)),
    );
    let page: serde_json::Value = serde_json::from_str(&page.body).expect(&page.body);
    let rows = page["result"]["rows"].as_array().expect("des lignes");
    assert_eq!(rows.len(), 2, "les deux messages du store");
    assert_eq!(rows[0]["subject"], "sujet de test");
    assert_eq!(rows[0]["unread"], true);
    // La date sort en secondes Unix, pas en chaîne : c'est le client qui la formate.
    assert_eq!(rows[0]["date"], 1_700_000_000_i64);
    assert!(page["result"]["next"].is_null(), "une seule page");

    let id = rows[0]["id"].as_i64().expect("un identifiant");
    let message = post(
        address,
        "/api",
        Some(&token),
        &rpc("messages.get", &format!(r#"{{"id":{id}}}"#)),
    );
    let message: serde_json::Value = serde_json::from_str(&message.body).expect(&message.body);
    let result = &message["result"];
    assert_eq!(result["row"]["id"], id);
    // `mail-parser` rend le `Message-ID` sans ses chevrons : c'est le décodage qui fait foi,
    // pas les octets de l'en-tête.
    assert_eq!(result["message_id"], "un@exemple.fr");
    assert_eq!(result["to"][0], "destinataire@exemple.fr");
    assert!(
        result["body"]
            .as_str()
            .unwrap_or_default()
            .contains("corps"),
        "corps absent : {result}"
    );
    // Les dossiers sortent avec leur état lu/non-lu : les drapeaux appartiennent à la
    // référence, pas au contenu.
    assert_eq!(result["folders"][0]["path"], "INBOX");
    assert_eq!(result["folders"][0]["unread"], true);
}

#[test]
fn a_trapped_message_crosses_the_api_already_sanitised() {
    // Le point du test : l'assainissement est **du côté du démon**. Un client qui demande le
    // HTML ne reçoit jamais de balisage brut, quelle que soit sa prudence — la barrière est
    // par défaut, pas à la charge de l'appelant.
    let (_dir, address, token, _daemon) = daemon();

    let folders = post(address, "/api", Some(&token), &rpc("folders.list", "null"));
    let folders: serde_json::Value = serde_json::from_str(&folders.body).expect(&folders.body);
    let folder = folders["result"][0]["id"].as_i64().expect("un dossier");

    let page = post(
        address,
        "/api",
        Some(&token),
        &rpc("messages.page", &format!(r#"{{"folder":{folder}}}"#)),
    );
    let page: serde_json::Value = serde_json::from_str(&page.body).expect(&page.body);
    let rows = page["result"]["rows"].as_array().expect("des lignes");
    let trapped = rows
        .iter()
        .find(|row| row["subject"] == "message piege")
        .expect("le message piégé");
    let id = trapped["id"].as_i64().expect("un identifiant");

    let response = post(
        address,
        "/api",
        Some(&token),
        &rpc("messages.get", &format!(r#"{{"id":{id},"body":"html"}}"#)),
    );
    let message: serde_json::Value = serde_json::from_str(&response.body).expect(&response.body);
    let html = &message["result"]["html"];

    let body = html["html"].as_str().expect("un corps HTML");
    assert!(body.contains("Votre facture"), "{body}");
    assert!(!body.contains("<script"), "script servi au client : {body}");
    assert!(!body.contains("alert("), "charge servie au client : {body}");
    assert!(
        !body.contains("list-manage.com"),
        "traceur servi au client : {body}"
    );
    // Le lien survit : sa cible doit être lisible avant le clic (`docs/PRIVACY.md` §6).
    assert!(body.contains("exemple.fr/facture"), "{body}");

    // La CSP et le `sandbox` voyagent avec le corps : le front n'en garde pas de copie qui
    // pourrait diverger de la source unique.
    assert!(
        html["csp"]
            .as_str()
            .is_some_and(|csp| csp.contains("connect-src 'none'")),
        "{html}"
    );
    assert!(
        html["sandbox"]
            .as_str()
            .is_some_and(|sandbox| !sandbox.contains("allow-scripts")),
        "{html}"
    );

    // De quoi afficher « Contenu distant bloqué — 1 image, 3 raisons de s'en méfier ».
    // Le pixel coche les trois signaux à la fois : il est de 1×1, il vient d'un domaine de
    // traçage connu, et il porte l'adresse du destinataire. L'ordre du tableau est stable
    // mais ce n'est pas un contrat — on vérifie l'ensemble, pas la première case.
    assert_eq!(html["blocked_images"], 1);
    let trackers = html["trackers"].as_array().expect("des traceurs");
    let kinds: Vec<&str> = trackers.iter().filter_map(|t| t["kind"].as_str()).collect();
    for attendu in ["pixel", "known_domain", "correlated_id"] {
        assert!(
            kinds.contains(&attendu),
            "signal manquant : {attendu} — {html}"
        );
    }
    assert!(
        trackers
            .iter()
            .all(|t| t["host"] == "click.list-manage.com"),
        "{html}"
    );

    // L'adresse du destinataire, que le traceur transportait, ne traverse pas le réseau.
    assert!(
        !response.body.contains("destinataire%40"),
        "l'URL du traceur a fuité"
    );
}

#[test]
fn the_html_body_is_not_served_unless_it_is_asked_for() {
    let (_dir, address, token, _daemon) = daemon();
    let folders = post(address, "/api", Some(&token), &rpc("folders.list", "null"));
    let folders: serde_json::Value = serde_json::from_str(&folders.body).expect(&folders.body);
    let folder = folders["result"][0]["id"].as_i64().expect("un dossier");

    let page = post(
        address,
        "/api",
        Some(&token),
        &rpc("messages.page", &format!(r#"{{"folder":{folder}}}"#)),
    );
    let page: serde_json::Value = serde_json::from_str(&page.body).expect(&page.body);
    let id = page["result"]["rows"][0]["id"].as_i64().expect("un id");

    let response = post(
        address,
        "/api",
        Some(&token),
        &rpc("messages.get", &format!(r#"{{"id":{id}}}"#)),
    );
    let message: serde_json::Value = serde_json::from_str(&response.body).expect(&response.body);
    assert!(
        message["result"]["html"].is_null(),
        "le HTML est servi sans qu'on l'ait demandé"
    );
}

/// Récupère un chemin en GET, sans jeton, et rend le statut et le corps.
fn get(address: SocketAddr, path: &str) -> HttpResponse {
    let mut stream = TcpStream::connect(address).expect("connexion au démon");
    // Le chemin est écrit **tel quel** dans la requête, sans normalisation : c'est le point
    // d'un test de traversée, et un client qui nettoierait le chemin testerait le client.
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).expect("envoi");
    stream.flush().expect("vidage");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("lecture");
    let raw = String::from_utf8_lossy(&raw).into_owned();

    let status = raw
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let body = raw
        .split_once("\r\n\r\n")
        .map_or(String::new(), |(_, rest)| rest.to_owned());
    HttpResponse { status, body }
}

#[test]
fn the_front_is_served_without_a_token_but_the_data_is_not() {
    // **Le front doit être servi sans authentification** : un navigateur qui ouvre un onglet
    // ne peut pas poser d'en-tête `Authorization` sur sa première requête. Ce qui sort par là
    // est notre propre JavaScript — les données restent derrière `/api`.
    let (_dir, address, _token, _daemon) = daemon_with_ui(true);

    let index = get(address, "/");
    assert_eq!(index.status, 200);
    assert!(index.body.contains("FRONT"), "corps : {}", index.body);

    let asset = get(address, "/app.js");
    assert_eq!(asset.status, 200);
    assert!(asset.body.contains("js du front"));

    // Et l'API n'a pas bougé d'un pouce.
    let refused = post(address, "/api", None, &rpc("folders.list", "null"));
    assert_eq!(refused.status, 401, "l'API a été ouverte avec le front");
}

#[test]
fn no_path_escapes_the_front_directory() {
    // Servir des fichiers statiques veut dire répondre de la traversée de chemin. Le code
    // vient de `tower-http`, mais la configuration est à nous : c'est elle qu'on teste.
    let (_dir, address, _token, _daemon) = daemon_with_ui(true);

    for hostile in [
        "/../index.sqlite",
        "/../../index.sqlite",
        "/..%2findex.sqlite",
        "/%2e%2e%2findex.sqlite",
        "/%2e%2e/%2e%2e/Cargo.toml",
        "/....//index.sqlite",
        "/ui/../../index.sqlite",
        "/..\\index.sqlite",
    ] {
        let response = get(address, hostile);
        // Le repli SPA rend `index.html` pour tout chemin inconnu, donc un `200` est normal.
        // Ce qui compte est que le **contenu** ne vienne jamais d'en dehors du répertoire du
        // front : la seule réponse acceptable est le front lui-même, ou un refus.
        assert!(
            response.body.contains("FRONT") || response.status >= 400,
            "chemin {hostile:?} a rendu autre chose que le front : {} — {}",
            response.status,
            &response.body[..response.body.len().min(200)]
        );
        assert!(
            !response.body.contains("SQLite") && !response.body.contains("[workspace]"),
            "fuite de fichier par {hostile:?}"
        );
    }
}

#[test]
fn without_a_front_directory_nothing_is_served_at_the_root() {
    // Pas de service de fichiers par accident : sans `--ui-dir`, la racine ne rend rien.
    //
    // Le statut est `401` et non `404`, et c'est une conséquence de la structure : la couche
    // de jeton est posée devant **tout** le routeur protégé, donc un chemin inconnu est
    // refusé avant d'avoir pu être déclaré introuvable. C'est aussi le meilleur des deux
    // comportements — quelqu'un qui sonde le port apprend seulement qu'il y a un jeton, pas
    // quels chemins existent.
    let (_dir, address, _token, _daemon) = daemon();
    let index = get(address, "/");
    assert_eq!(
        index.status, 401,
        "réponse inattendue à la racine sans --ui-dir"
    );
    assert!(
        !index.body.contains("<!doctype"),
        "un front est servi alors qu'aucun n'est configuré"
    );
}

#[test]
fn a_client_cannot_name_a_path_to_import() {
    // **La garantie qui rend `jobs.start` acceptable.** Le démon de ce test est démarré sans
    // `--profile` : aucun import n'est possible, quoi que le client demande. Sans ce
    // fail closed, quiconque détient le jeton ferait lire n'importe quel fichier de la
    // machine du démon, rangé dans le store puis relisible par `search.query`.
    let (_dir, address, token, _daemon) = daemon();

    let sources = post(address, "/api", Some(&token), &rpc("jobs.sources", "null"));
    let sources: serde_json::Value = serde_json::from_str(&sources.body).expect(&sources.body);
    assert_eq!(
        sources["result"].as_array().map(Vec::len),
        Some(0),
        "des profils sont exposés alors qu'aucun n'est déclaré"
    );

    let refused = post(
        address,
        "/api",
        Some(&token),
        &rpc("jobs.start", r#"{"kind":"import","source":0}"#),
    );
    let refused: serde_json::Value = serde_json::from_str(&refused.body).expect(&refused.body);
    assert_eq!(refused["error"]["code"], -32_602, "{refused}");
    assert!(
        refused["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("--profile")),
        "le refus ne dit pas quoi faire : {refused}"
    );

    // Et un chemin passé de force est ignoré : le paramètre n'existe pas dans le contrat.
    let forged = post(
        address,
        "/api",
        Some(&token),
        &rpc(
            "jobs.start",
            r#"{"kind":"import","path":"C:/Windows/System32/config/SAM"}"#,
        ),
    );
    let forged: serde_json::Value = serde_json::from_str(&forged.body).expect(&forged.body);
    assert!(forged.get("error").is_some(), "import accepté : {forged}");
}

#[test]
fn a_background_job_runs_and_can_be_followed() {
    let (_dir, address, token, _daemon) = daemon();

    let started = post(
        address,
        "/api",
        Some(&token),
        &rpc("jobs.start", r#"{"kind":"index"}"#),
    );
    let started: serde_json::Value = serde_json::from_str(&started.body).expect(&started.body);
    let id = started["result"]["id"].as_u64().expect("un identifiant");
    assert_eq!(started["result"]["kind"], "index");

    // Suivre jusqu'à la fin, comme le ferait une barre de progression.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
    let job = loop {
        let response = post(
            address,
            "/api",
            Some(&token),
            &rpc("jobs.get", &format!(r#"{{"id":{id}}}"#)),
        );
        let job: serde_json::Value = serde_json::from_str(&response.body).expect(&response.body);
        let state = job["result"]["state"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if matches!(state.as_str(), "done" | "failed" | "cancelled") {
            break job;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "la tâche n'a jamais fini"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };

    assert_eq!(job["result"]["state"], "done", "{job}");
    assert!(job["result"]["finished_at"].is_i64());
    assert!(
        job["result"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("indexés")),
        "{job}"
    );

    // Et elle apparaît dans la liste.
    let listed = post(address, "/api", Some(&token), &rpc("jobs.list", "null"));
    let listed: serde_json::Value = serde_json::from_str(&listed.body).expect(&listed.body);
    assert_eq!(listed["result"][0]["id"], id);
}

#[test]
fn an_unknown_job_kind_is_refused_rather_than_guessed() {
    let (_dir, address, token, _daemon) = daemon();
    let response = post(
        address,
        "/api",
        Some(&token),
        &rpc("jobs.start", r#"{"kind":"supprime-tout"}"#),
    );
    let value: serde_json::Value = serde_json::from_str(&response.body).expect(&response.body);
    assert_eq!(value["error"]["code"], -32_602, "{value}");
}

#[test]
fn indexing_through_the_api_makes_search_work_without_a_restart() {
    // Le démon a ouvert sa boîte sur un store sans index. Après une tâche d'indexation, la
    // recherche doit répondre — sinon le démon annoncerait « indexation terminée » puis
    // continuerait de chercher dans un index qui n'existe pas.
    let (_dir, address, token, _daemon) = daemon();

    let hello = post(address, "/api", Some(&token), &rpc("server.hello", "null"));
    let hello: serde_json::Value = serde_json::from_str(&hello.body).expect(&hello.body);
    let before = hello["result"]["search_available"].as_bool();

    let started = post(
        address,
        "/api",
        Some(&token),
        &rpc("jobs.start", r#"{"kind":"index"}"#),
    );
    let started: serde_json::Value = serde_json::from_str(&started.body).expect(&started.body);
    let id = started["result"]["id"].as_u64().expect("un identifiant");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
    loop {
        let response = post(
            address,
            "/api",
            Some(&token),
            &rpc("jobs.get", &format!(r#"{{"id":{id}}}"#)),
        );
        let job: serde_json::Value = serde_json::from_str(&response.body).expect(&response.body);
        if job["result"]["state"] == "done" {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "indexation sans fin");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let found = post(
        address,
        "/api",
        Some(&token),
        &rpc("search.query", r#"{"query":"sujet"}"#),
    );
    let found: serde_json::Value = serde_json::from_str(&found.body).expect(&found.body);
    assert_eq!(
        found["result"]["search_available"], true,
        "recherche indisponible après indexation (avant : {before:?}) — {found}"
    );
    assert!(
        found["result"]["rows"]
            .as_array()
            .is_some_and(|r| !r.is_empty()),
        "l'index construit ne trouve rien : {found}"
    );
}

/// Ce que `store.wait` répond, pour une révision et un délai.
fn wait_for_change(address: SocketAddr, token: &str, revision: &str, timeout_ms: u32) -> bool {
    let waited = post(
        address,
        "/api",
        Some(token),
        &rpc(
            "store.wait",
            &format!(r#"{{"revision":"{revision}","timeout_ms":{timeout_ms}}}"#),
        ),
    );
    let waited: serde_json::Value = serde_json::from_str(&waited.body).expect(&waited.body);
    waited["result"]["changed"]
        .as_bool()
        .unwrap_or_else(|| panic!("{waited}"))
}

/// Une révision qui **tient** : rien ne la change pendant une seconde et demie.
///
/// Au démarrage elle bouge seule, quand l'index a fini de s'ouvrir dans son fil. Un essai parti
/// d'avant ce moment verrait un changement quoi que fasse la tâche.
fn settled_revision(address: SocketAddr, token: &str) -> String {
    for _ in 0..20 {
        let said = post(address, "/api", Some(token), &rpc("store.revision", "null"));
        let said: serde_json::Value = serde_json::from_str(&said.body).expect(&said.body);
        let revision = said["result"]["revision"].as_str().expect("une révision");
        if !wait_for_change(address, token, revision, 1_500) {
            return revision.to_owned();
        }
    }
    panic!("la révision ne se pose pas : l'essai ne dirait rien de la tâche");
}

#[test]
fn a_job_changes_the_revision_so_waiting_clients_wake_up() {
    // Le mécanisme d'abonnement de l'étape 7 doit marcher pour les tâches de fond sans qu'on
    // ait rien ajouté : la tâche écrit depuis sa propre connexion SQLite, donc la révision
    // que voient les lecteurs change.
    let (_dir, address, token, _daemon) = daemon();

    let revision = settled_revision(address, &token);

    let started = post(
        address,
        "/api",
        Some(&token),
        &rpc("jobs.start", r#"{"kind":"thread"}"#),
    );
    let started: serde_json::Value = serde_json::from_str(&started.body).expect(&started.body);
    assert!(started["result"]["id"].is_u64(), "{started}");

    // Un long-poll court : si la révision ne bougeait pas, il expirerait avec `changed:false`.
    assert!(
        wait_for_change(address, &token, &revision, 20_000),
        "la tâche n'a pas réveillé le client"
    );
}

#[test]
fn a_stale_message_id_is_null_and_not_a_failure() {
    // Le cas d'un client qui rouvre une page mise en cache après un `mail import` : un
    // identifiant peut avoir disparu. Ça ne doit pas ressembler à une panne du store.
    let (_dir, address, token, _daemon) = daemon();

    let response = post(
        address,
        "/api",
        Some(&token),
        &rpc("messages.get", r#"{"id":999999}"#),
    );
    assert_eq!(response.status, 200);
    let value: serde_json::Value = serde_json::from_str(&response.body).expect(&response.body);
    assert!(value["result"].is_null());
    assert!(value.get("error").is_none());
}

#[test]
fn an_unknown_method_is_a_protocol_error_not_a_dead_connection() {
    let (_dir, address, token, _daemon) = daemon();

    let response = post(
        address,
        "/api",
        Some(&token),
        &rpc("folders.delete", "null"),
    );
    // Le protocole a répondu : c'est un `200` qui porte une erreur JSON-RPC, pas un `500`.
    assert_eq!(response.status, 200);
    let value: serde_json::Value = serde_json::from_str(&response.body).expect(&response.body);
    assert_eq!(value["error"]["code"], -32_601);
}

#[test]
fn a_notification_gets_no_content_rather_than_an_empty_body() {
    let (_dir, address, token, _daemon) = daemon();

    let response = post(
        address,
        "/api",
        Some(&token),
        r#"{"jsonrpc":"2.0","method":"folders.list"}"#,
    );
    assert_eq!(response.status, 204);
}

/// Envoie des octets bruts sur le chemin des dépôts, en annonçant la taille qu'on veut, et rend le
/// statut — zéro si le démon n'a rien répondu.
fn deposit(address: SocketAddr, token: Option<&str>, announced: u64, bytes: &[u8]) -> HttpResponse {
    let mut stream = TcpStream::connect(address).expect("connexion au démon");
    let auth = token.map_or_else(String::new, |t| format!("Authorization: Bearer {t}\r\n"));
    write!(
        stream,
        "POST {} HTTP/1.1\r\nHost: localhost\r\n{auth}Content-Length: {announced}\r\n\
         Connection: close\r\n\r\n",
        mailapi::ATTACHMENTS_PATH
    )
    .expect("en-têtes");
    let _ = stream.write_all(bytes);
    // Un dépôt plus court qu'annoncé est coupé, pas seulement lent. Un dépôt complet garde sa
    // connexion : `hyper` prend une demi-fermeture pour un départ, et ne répondrait pas.
    if (bytes.len() as u64) < announced && !bytes.is_empty() {
        let _ = stream.shutdown(std::net::Shutdown::Write);
    }
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let raw = String::from_utf8_lossy(&raw).into_owned();
    HttpResponse {
        status: raw
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0),
        body: raw
            .split_once("\r\n\r\n")
            .map_or(String::new(), |(_, body)| body.to_owned()),
    }
}

/// Les fichiers sous un répertoire du store.
fn files(root: &std::path::Path) -> usize {
    std::fs::read_dir(root).map_or(0, |entries| {
        entries
            .flatten()
            .map(|it| {
                if it.path().is_dir() {
                    files(&it.path())
                } else {
                    1
                }
            })
            .sum()
    })
}

#[test]
fn a_deposited_file_is_stored_byte_for_byte_and_only_with_the_token() {
    let (dir, address, token, _daemon) = daemon();
    let before = files(&dir.path().join("blobs"));
    // Plus gros que le plafond de `/api`, et pas compressible en une ligne.
    let content: Vec<u8> = (0..3_000_000_u32).map(|it| (it * 31 % 251) as u8).collect();

    let refused = deposit(address, None, content.len() as u64, &content);
    assert!(
        refused.status == 401 || refused.status == 0,
        "{}",
        refused.status
    );
    assert_eq!(files(&dir.path().join("blobs")), before, "rangé sans jeton");

    let accepted = deposit(address, Some(&token), content.len() as u64, &content);
    assert_eq!(accepted.status, 200, "{}", accepted.body);
    let said: mailapi::dto::Deposited = serde_json::from_str(&accepted.body).unwrap();
    assert_eq!(said.size, content.len() as u64);

    let root = camino::Utf8Path::from_path(dir.path()).unwrap();
    let store = Store::open(root).unwrap();
    let hash = mailcore::BlobHash::from_hex(&said.blob).unwrap();
    assert!(
        store.blobs().read(hash).unwrap() == content,
        "contenu altéré"
    );
}

#[test]
fn a_cut_or_oversized_deposit_leaves_nothing_behind() {
    let (dir, address, token, _daemon) = daemon();
    let before = files(&dir.path().join("blobs"));

    let cut = deposit(address, Some(&token), 200_000, &[7; 100_000]);
    assert_ne!(cut.status, 200, "un fichier tronqué a été accepté");
    let huge = deposit(address, Some(&token), mailapi::MAX_ATTACHMENT + 1, &[]);
    assert_eq!(huge.status, 413);

    // Le temporaire part avec l'écriture, qui finit juste après la réponse.
    for _ in 0..6_000 {
        if files(&dir.path().join("tmp")) == 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(files(&dir.path().join("tmp")), 0, "temporaire laissé");
    assert_eq!(
        files(&dir.path().join("blobs")),
        before,
        "blob tronqué rangé"
    );
}

#[test]
fn a_long_reply_fits_in_one_request() {
    // Le plafond était de 64 Kio, sous la taille d'une réponse qui cite un long fil : un client
    // distant ne pouvait ni l'envoyer ni l'enregistrer en brouillon.
    let (_dir, address, token, _daemon) = daemon();
    let draft = serde_json::json!({
        "account": 1, "to": "", "cc": "", "bcc": "", "subject": "long",
        "body": "> une ligne citée\n".repeat(20_000), "references": [], "sign": false,
        "attachments": [],
    });
    let saved = post(
        address,
        "/api",
        Some(&token),
        &rpc("drafts.save", &draft.to_string()),
    );
    assert_eq!(saved.status, 200);
    let saved: serde_json::Value = serde_json::from_str(&saved.body).expect("réponse");
    assert!(saved["result"]["id"].is_i64(), "{}", saved["error"]);
}

/// Range un message à pièces dans le store d'un démon qui tourne, et rend son identifiant.
fn message_with_parts(root: &std::path::Path) -> i64 {
    // Un message joint d'abord : c'est ce qui décale les rangs de qui parcourrait autrement. Puis
    // un nom qui essaie d'écrire des en-têtes.
    const RAW: &[u8] = b"From: a@exemple.invalid\r\nMIME-Version: 1.0\r\n\
        Content-Type: multipart/mixed; boundary=\"f\"\r\n\r\n\
        --f\r\nContent-Type: text/plain\r\n\r\nLe corps.\r\n\
        --f\r\nContent-Type: message/rfc822\r\n\r\n\
        From: b@exemple.invalid\r\nContent-Type: multipart/mixed; boundary=\"g\"\r\n\r\n\
        --g\r\nContent-Type: application/pdf; name=\"interne.pdf\"\r\n\r\ninterne\r\n--g--\r\n\
        --f\r\nContent-Type: text/html; name=\"page.html\"\r\n\
        Content-Disposition: attachment; filename=\"page.html\"\r\n\r\n<script>x()</script>\r\n\
        --f\r\nContent-Type: image/svg+xml\r\n\
        Content-Disposition: attachment; filename*=utf-8''piege%0D%0AX-Injecte%3A%20oui.svg\r\n\
        Content-Transfer-Encoding: base64\r\n\r\nPHN2Zy8+\r\n--f--\r\n";
    store_message(root, RAW, "<pieces@exemple.invalid>")
}

/// Range un message dans la boîte de réception, et rend son identifiant.
fn store_message(root: &std::path::Path, raw: &[u8], rfc822_id: &str) -> i64 {
    let store = Store::open(camino::Utf8Path::from_path(root).unwrap()).unwrap();
    let blob = store.blobs().put(raw).unwrap().hash;
    let writer = store.writer().unwrap();
    let account = writer.upsert_account("imap", "compte").unwrap();
    let folder = writer
        .upsert_folder(account, "INBOX", FolderKind::Inbox)
        .unwrap();
    let (id, _) = writer
        .insert_message(&NewMessage {
            blob,
            rfc822_id: Some(rfc822_id),
            date: 1_600_000_000,
            from_addr: "a@exemple.invalid",
            from_name: None,
            subject: "pieces",
            size: raw.len() as u64,
            has_attachments: true,
        })
        .unwrap();
    writer
        .insert_ref(id, folder, 1_600_000_000, MessageFlags::empty())
        .unwrap();
    writer.commit().unwrap();
    id.0
}

/// Lit un chemin, et rend le bloc d'en-têtes en minuscules puis le corps.
fn get_raw(address: SocketAddr, path: &str, token: Option<&str>) -> (String, Vec<u8>) {
    let mut stream = TcpStream::connect(address).expect("connexion au démon");
    let auth = token.map_or_else(String::new, |t| format!("Authorization: Bearer {t}\r\n"));
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\n{auth}Connection: close\r\n\r\n"
    )
    .expect("en-têtes");
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let at = raw
        .windows(4)
        .position(|it| it == b"\r\n\r\n")
        .expect("une réponse HTTP");
    let head = String::from_utf8_lossy(&raw[..at]).to_ascii_lowercase();
    (head, raw[at + 4..].to_vec())
}

#[test]
fn a_part_is_served_under_the_rank_it_is_listed_at() {
    let (dir, address, token, _daemon) = daemon();
    let id = message_with_parts(dir.path());

    let detail = post(
        address,
        "/api",
        Some(&token),
        &rpc("messages.get", &format!(r#"{{"id":{id}}}"#)),
    );
    let detail: serde_json::Value = serde_json::from_str(&detail.body).unwrap();
    let listed = detail["result"]["attachments"].as_array().unwrap();
    assert_eq!(listed.len(), 3, "{listed:?}");
    assert_eq!(listed[1]["name"], "page.html");

    for (part, expected) in [(1, &b"<script>x()</script>"[..]), (2, b"<svg/>")] {
        let (head, body) = get_raw(address, &mailapi::part_path(id, part), Some(&token));
        assert!(head.starts_with("http/1.1 200"), "{head}");
        assert_eq!(body, expected, "rang {part}");
        assert_eq!(listed[part]["size"].as_u64(), Some(body.len() as u64));
    }
    // Le message joint, à son rang : ses propres pièces n'en prennent aucun.
    let (_, body) = get_raw(address, &mailapi::part_path(id, 0), Some(&token));
    assert!(body.starts_with(b"From: b@exemple.invalid"));
}

#[test]
fn a_part_leaves_as_an_inert_file_that_says_nothing_of_its_sender() {
    let (dir, address, token, _daemon) = daemon();
    let id = message_with_parts(dir.path());
    let (head, body) = get_raw(address, &mailapi::part_path(id, 2), Some(&token));

    for expected in [
        "content-type: application/octet-stream",
        "x-content-type-options: nosniff",
        "content-disposition: attachment",
        "content-security-policy: default-src 'none'; sandbox",
        "cache-control: no-store",
        &format!("content-length: {}", body.len()),
        &format!("{}: 1", mailapi::PART_HEADER),
    ] {
        // Ligne entière : `attachment; filename=…` ne passerait pas.
        assert!(
            head.lines().any(|line| line == expected),
            "{expected}\n{head}"
        );
    }
    assert!(!head.contains("injecte") && !head.contains("svg"), "{head}");
}

#[test]
fn a_part_needs_the_token_and_a_missing_one_is_not_mistaken_for_an_old_daemon() {
    let (dir, address, token, _daemon) = daemon();
    let id = message_with_parts(dir.path());

    let path = mailapi::part_path(id, 1);
    for wrong in [None, Some("pas-le-bon-jeton")] {
        let (head, body) = get_raw(address, &path, wrong);
        assert!(head.starts_with("http/1.1 401"), "{head}");
        assert!(body.is_empty(), "un octet est sorti sans jeton");
    }

    for absent in [mailapi::part_path(id, 9), mailapi::part_path(999_999, 0)] {
        let (head, body) = get_raw(address, &absent, Some(&token));
        assert!(head.starts_with("http/1.1 404"), "{head}");
        assert!(head.contains(mailapi::PART_HEADER), "{head}");
        assert!(body.is_empty());
    }
    // Une route qui n'existe pas n'est pas marquée : c'est ce qu'un vieux démon répondrait.
    let (head, _) = get_raw(address, "/messages/1/inconnu/0", Some(&token));
    assert!(head.starts_with("http/1.1 404"), "{head}");
    assert!(!head.contains(mailapi::PART_HEADER), "{head}");
}

/// Une pièce au-delà de la limite, dans un message qui, lui, se relit : refusée sans un octet, et
/// avec la marque, pour que le client ne la prenne pas pour un refus d'un autre genre.
#[test]
fn a_part_over_the_limit_is_refused_and_marked() {
    let (dir, address, token, _daemon) = daemon();
    let head = b"From: a@exemple.invalid\r\nMIME-Version: 1.0\r\n\
        Content-Type: application/octet-stream; name=\"gros.bin\"\r\n\
        Content-Transfer-Encoding: binary\r\n\r\n";
    let limit = usize::try_from(mailapi::MAX_ATTACHMENT).unwrap();
    for (size, expected) in [(limit, "http/1.1 200"), (limit + 1, "http/1.1 413")] {
        let mut raw = head.to_vec();
        raw.resize(head.len() + size, b'x');
        let id = store_message(dir.path(), &raw, &format!("<{size}@exemple.invalid>"));
        let (head, body) = get_raw(address, &mailapi::part_path(id, 0), Some(&token));
        assert!(head.starts_with(expected), "{size} : {head}");
        assert!(head.contains(mailapi::PART_HEADER), "{head}");
        assert_eq!(body.len(), if size == limit { limit } else { 0 });
    }
}

/// Un corps qui fait relire du JSON dans du JSON, cent fois, ne tue pas le démon, par aucune des deux
/// surfaces : `/mcp` est lu par `rmcp`, pas par nous.
#[test]
fn json_nested_through_raw_values_does_not_kill_the_daemon() {
    let mut nested = String::from("1");
    for _ in 0..200 {
        let text = format!("{}{nested}{}", "[".repeat(120), "]".repeat(120))
            .replace('\\', "\\u005c")
            .replace('"', "\\u0022");
        nested = format!(r#"{{"$serde_json::private::RawValue":"{text}"}}"#);
        if nested.len() > 1_000_000 {
            break;
        }
    }
    // Un démon par surface, et le verdict à la fin : la première qui meurt ne cache pas l'autre.
    let mut dead = Vec::new();
    for (path, method) in [("/api", "server.hello"), ("/mcp", "tools/call")] {
        let (_dir, address, token, mut daemon) = daemon();
        let body = rpc(method, &nested);
        let mut stream = TcpStream::connect(address).unwrap();
        write!(
            stream,
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\n\
             Connection: close\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let _ = stream.read_to_end(&mut Vec::new());
        std::thread::sleep(std::time::Duration::from_millis(200));
        if daemon.0.try_wait().unwrap().is_some() {
            dead.push(path);
            continue;
        }
        let after = post(address, "/api", Some(&token), &rpc("server.hello", "{}"));
        assert_eq!(after.status, 200);
    }
    assert!(dead.is_empty(), "le démon est mort par {dead:?}");
}
