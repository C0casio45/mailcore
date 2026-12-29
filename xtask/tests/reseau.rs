//! **Critère 5 de `docs/PHASE-2.md`**, dans la seule forme que je peux vérifier honnêtement :
//! *notre code* n'ouvre de connexion sortante que là où c'est prévu.
//!
//! ## Ce que ce test ne prouve pas, et il faut le lire d'abord
//!
//! Le critère demande « aucune connexion sortante vers un hôte qui ne figure pas dans la
//! configuration des comptes ». **Il est faux tel qu'écrit, et c'est mesuré** : la
//! vérification de révocation de certificat du système ouvre une connexion vers l'autorité
//! de certification à chaque poignée de main TLS. Voir la correction du critère 5 dans
//! `docs/PHASE-2.md`.
//!
//! Observer *toutes* les connexions d'un processus demande une capture au niveau du système —
//! privilèges, pilote de filtrage, dépendance à la plateforme. Ce test fait autre chose, et
//! le dit : il vérifie **la surface de notre propre code**, qui est ce dont on répond.
//!
//! ## Pourquoi une analyse de source et pas une analyse du graphe de dépendances
//!
//! Le graphe contient `tokio`, `axum`, `rustls`, `keyring` : tous savent ouvrir un socket,
//! et aucun ne le fait de sa propre initiative. Un test qui les interdirait serait un test
//! qu'on désactive à la première dépendance légitime.
//!
//! Ce qui régresse vraiment, c'est **notre** code : quelqu'un ajoute un appel HTTP dans
//! `mailhtml` pour résoudre une image, ou une vérification de mise à jour dans la coquille.
//! C'est ça que ce test attrape, et il attrape aussi l'arrivée d'un client HTTP ou d'un SDK
//! de télémétrie dans un `Cargo.toml`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

/// Les crates **livrés**. Le critère porte sur eux.
///
/// `mailfake`, `mailprivacy`, les sondes et `xtask` sont de l'outillage de test : ils montent
/// des serveurs et des clients exprès, et c'est leur raison d'être. Les inclure rendrait le
/// test bruyant sans rien dire de ce qu'on installe.
const SHIPPED: &[&str] = &[
    "mailcore",
    "mailhtml",
    "mailimport",
    "mailapi",
    "mailmcp",
    "mailauth",
    "mailsync",
    "maild",
    "mail-cli",
    "mail-shell",
    // Livrés depuis la phase 3 — l'envoi et les invitations — et la phase 4 — les vecteurs. La
    // liste ne les portait pas : le test vérifiait la surface de la phase 2, plus celle du projet.
    // Trouvé le 2026-10-08 en l'étendant au critère 6 de `docs/PHASE-4.md`.
    "mailsmtp",
    "mailcal",
    "mailvec",
    // Le texte des PDF joints, depuis le 2026-10-20 : l'extracteur et la borne de mémoire de son
    // enfant. Le premier lit des octets choisis par un inconnu — c'est lui, plus que tout autre,
    // qui ne doit rien pouvoir ouvrir.
    "mailpdf",
    "mailbound",
    // Le rendu des mails HTML et le décodage des images jointes, depuis le 2026-12-22 : un moteur de
    // mise en page entier sur du contenu hostile, donc le premier à ne rien pouvoir demander.
    "mailview",
];

/// Les seuls fichiers livrés autorisés à ouvrir une connexion sortante.
///
/// Quatre, et chacun a une raison écrite dans son en-tête :
///
/// - `mailapi/src/client.rs` — le client JSON-RPC vers le démon. L'adresse vient de
///   `--daemon`, donc de l'utilisateur ;
/// - `mailauth/src/http.rs` — le point de terminaison de jeton OAuth2. L'adresse vient d'une
///   **constante du code**, pas d'une donnée : un point de terminaison configurable serait le
///   moyen le plus simple de faire envoyer un jeton de rafraîchissement ailleurs ;
/// - `mailsync/src/tls.rs` — le client IMAP. L'adresse vient de la configuration du compte ;
/// - `mailsmtp/src/tls.rs` — le client de soumission. L'adresse vient de la configuration de
///   soumission du compte, écrite par l'utilisateur et **jamais déduite** du serveur IMAP.
///
/// **Aucun des quatre ne choisit son hôte librement.** C'est la formulation exacte de ce que le
/// critère peut garantir sur notre code.
///
/// Le troisième a été ajouté le 2026-09-04, et **ce test a échoué d'abord** : la surface
/// réseau d'un crate livré ne grandit pas sans que quelqu'un l'écrive ici. Le quatrième aussi, le
/// 2026-10-08 — un mois après avoir été écrit, parce que `mailsmtp` n'était pas dans [`SHIPPED`].
const MAY_CONNECT: &[&str] = &[
    "mailapi/src/client.rs",
    "mailauth/src/http.rs",
    "mailsmtp/src/tls.rs",
    "mailsync/src/tls.rs",
];

/// Ce qui ouvre une connexion sortante, ou résout un nom pour en ouvrir une.
const OUTBOUND: &[&str] = &[
    "TcpStream::connect",
    "TcpSocket",
    "to_socket_addrs",
    "lookup_host",
    "UdpSocket::bind",
    "UnixStream::connect",
];

/// Des clients HTTP et des SDK de télémétrie qu'on ne veut pas voir arriver.
///
/// La liste n'est pas exhaustive et ne peut pas l'être. Elle couvre ce qu'on ajouterait sans
/// y penser — et l'analyse de source ci-dessus rattrape le reste, parce qu'un client HTTP
/// finit toujours par ouvrir un socket.
const UNWANTED: &[&str] = &[
    "reqwest",
    "ureq",
    "isahc",
    "curl",
    "attohttpc",
    "sentry",
    "opentelemetry",
    "posthog",
    "analytics",
    // Le téléchargeur de modèles de Hugging Face, que `tokenizers` et `candle` tirent par leurs
    // fonctions par défaut. Le modèle s'installe **sur commande**, à la main : `mail model install`.
    "hf-hub",
];

/// La racine du workspace.
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("racine du workspace")
        .to_path_buf()
}

/// Tous les fichiers `.rs` d'un répertoire, récursivement.
fn sources(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|it| it == "rs") {
                out.push(path);
            }
        }
    }
    out
}

/// Une ligne débarrassée de son commentaire.
///
/// Un `//` précédé de `:` est celui d'une adresse, dans une chaîne : la ligne n'est pas coupée là.
///
/// Sans ça, le test échouerait sur `//! Pas de reqwest : un client généreux en pool…` — une
/// phrase qui dit exactement le contraire de ce que le test chercherait. C'est arrivé au
/// premier jet.
fn code_only(line: &str) -> &str {
    line.match_indices("//")
        .find(|(at, _)| !line[..*at].ends_with(':'))
        .map_or(line, |(at, _)| &line[..at])
}

/// Le code **livré** d'un fichier : tout, sauf les éléments marqués `#[cfg(test)]`.
///
/// ## Pourquoi les tests sont retirés
///
/// `mailauth/src/consent.rs` écoute sur le bouclage et **ne se connecte nulle part** — mais ses
/// tests, eux, se connectent à l'écouteur pour le mettre à l'épreuve. Le déclarer dans
/// [`MAY_CONNECT`] rendrait la liste fausse ; ne pas lire ce qui ne s'installe pas garde son sens
/// au critère.
///
/// ## L'élément marqué, et lui seul
///
/// Jusqu'au 2026-12-22, le fichier était coupé à la **première** marque. `mail-shell/src/app.rs` en
/// porte une ligne 48, devant un `mod …;` : six mille lignes livrées n'étaient pas lues, et le
/// contrôle positif ne pouvait pas le voir, puisqu'il ne porte que sur les fichiers autorisés.
///
/// La fin de l'élément se lit sur la mise en page de `rustfmt`, que la CI impose : la première
/// ligne si elle finit par `;` ou `}`, sinon l'accolade fermante **en début de ligne**. Compter les
/// accolades se tromperait sur celles d'une chaîne, et cacherait ce qui suit.
///
/// **Toute erreur penche vers « lu »** : une marque indentée n'est pas retirée, un élément dont la
/// fin ne se trouve pas non plus.
fn shipped_code(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < lines.len() {
        if lines[at].starts_with("#[cfg(test)]")
            && let Some(end) = item_end(&lines, at)
        {
            at = end + 1;
            continue;
        }
        out.push_str(lines[at]);
        out.push('\n');
        at += 1;
    }
    out
}

/// La dernière ligne de l'élément dont `mark` est la marque, ou rien si elle ne se trouve pas.
fn item_end(lines: &[&str], mark: usize) -> Option<usize> {
    let mut first = mark + 1;
    // Les autres attributs et les commentaires de l'élément.
    while let Some(line) = lines.get(first) {
        if line.starts_with("#[") && !line.trim_end().ends_with(']') {
            first += lines[first..].iter().position(|it| *it == ")]")? + 1;
        } else if line.starts_with("#[") || line.starts_with("//") {
            first += 1;
        } else {
            break;
        }
    }
    if code_only(lines.get(first)?)
        .trim_end()
        .ends_with([';', '}'])
    {
        return Some(first);
    }
    // `) -> T {` est aussi en début de ligne : ce n'est pas une fin.
    let closes = |line: &str| matches!(code_only(line).trim_end(), "}" | "};" | "];" | ");");
    Some(first + 1 + lines[first + 1..].iter().position(|it| closes(it))?)
}

/// Vrai si ce fichier, tel qu'il est livré, ouvre une connexion ou résout un nom.
fn connects(text: &str) -> bool {
    shipped_code(text)
        .lines()
        .map(code_only)
        .any(|line| OUTBOUND.iter().any(|needle| line.contains(needle)))
}

/// Le chemin relatif à la racine, en `/`, pour comparer sur toutes les plateformes.
fn relative(path: &Path, root: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

#[test]
fn only_the_declared_shipped_files_open_an_outbound_connection() {
    let root = root();
    let mut found: Vec<String> = Vec::new();

    for crate_name in SHIPPED {
        let dir = root.join("crates").join(crate_name).join("src");
        for file in sources(&dir) {
            let text = std::fs::read_to_string(&file).expect("source lisible");
            if connects(&text) {
                found.push(relative(&file, &root));
            }
        }
    }
    found.sort();

    let expected: Vec<String> = MAY_CONNECT
        .iter()
        .map(|it| format!("crates/{it}"))
        .collect();

    // **Le contrôle positif.** Un chercheur qui ne trouve rien rendrait la liste vide, et le
    // test passerait en ne vérifiant rien. Les fichiers autorisés doivent tous être trouvés.
    assert_eq!(
        found, expected,
        "la surface réseau des crates livrés a changé.\n\
         Trouvé   : {found:?}\n\
         Attendu  : {expected:?}\n\
         Si c'est volontaire, ajouter le fichier à MAY_CONNECT **et** écrire dans son en-tête \
         d'où vient l'adresse qu'il contacte. Le critère 5 de docs/PHASE-2.md ne garantit rien \
         d'autre que ça."
    );
}

/// Les types qui ouvrent une connexion, quel que soit le nom sous lequel on les appelle ensuite.
const SOCKETS: &[&str] = &["TcpStream", "TcpSocket", "UdpSocket", "UnixStream"];

/// Les fichiers livrés qui nomment un de ces types sans se connecter : l'écouteur du consentement, et
/// le délai de lecture du client IMAP.
const MAY_NAME: &[&str] = &["mailauth/src/consent.rs", "mailsync/src/client.rs"];

/// Les fichiers livrés qui lancent un programme, ou confient une adresse au système : elle sort de la
/// machine sans que rien ici ne le voie. Un lien, après la demande qui montre où il va ; la page de
/// consentement du fournisseur ; et nos propres enfants.
const MAY_LAUNCH: &[&str] = &[
    "mail-shell/src/reading.rs",
    "mailauth/src/consent.rs",
    "maild/src/semantic.rs",
    "maild/src/vectors.rs",
    "mailview/src/parent.rs",
];

/// Les hôtes que notre code joint sans qu'un compte les nomme : `docs/PRIVACY.md` §7 les cite tous.
#[test]
fn every_host_written_in_the_code_is_declared_to_the_user() {
    let root = root();
    let page = std::fs::read_to_string(root.join("docs/PRIVACY.md")).expect("page lisible");
    let text =
        std::fs::read_to_string(root.join("crates/mailauth/src/oauth.rs")).expect("source lisible");
    let code = shipped_code(&text);
    let hosts: Vec<&str> = ["token_host: \"", "authorize: \"https://"]
        .iter()
        .flat_map(|field| code.split(field).skip(1))
        .filter_map(|it| it.split(['"', '/']).next())
        .collect();
    assert_eq!(
        hosts.len(),
        4,
        "deux fournisseurs, deux adresses chacun : {hosts:?}"
    );
    for host in hosts {
        assert!(page.contains(host), "{host} n'est pas dans docs/PRIVACY.md");
    }
}

/// Des fichiers qui ne se compilent que pour les essais : leur nom, qui les déclare, et la déclaration
/// marquée. L'essai vérifie qu'elle est toujours là.
const TESTS_ONLY: &[(&str, &str, &str)] = &[
    (
        "mail-shell/src/end_to_end.rs",
        "mail-shell/src/app.rs",
        "#[cfg(test)]\n#[path = \"end_to_end.rs\"]\n",
    ),
    (
        "mailcore/src/index/tests.rs",
        "mailcore/src/index/mod.rs",
        "#[cfg(test)]\nmod tests;\n",
    ),
];

/// Vrai si le code livré nomme un type de connexion. `connects` cherche `TcpStream::connect`, qu'un
/// `use … as` ou un `<T>::connect` contourne ; le nom du type, lui, est toujours écrit une fois.
fn names_a_socket(text: &str) -> bool {
    let code = shipped_code(text);
    code.lines()
        .map(code_only)
        .any(|line| SOCKETS.iter().any(|it| line.contains(it)))
}

/// Vrai si le code livré lance un programme, sous ce nom ou renommé, ou fait ouvrir une adresse.
fn launches(text: &str) -> bool {
    let code = shipped_code(text);
    let code: Vec<&str> = code.lines().map(code_only).collect();
    code.iter()
        .any(|line| line.contains("Command::new") || line.contains("open_url("))
        || code
            .join(" ")
            .split(';')
            .any(|it| it.contains("process::") && it.contains("Command"))
}

/// Les fichiers livrés pour lesquels `found` est vrai.
fn shipped_files(found: fn(&str) -> bool) -> Vec<String> {
    let root = root();
    let mut out = Vec::new();
    for crate_name in SHIPPED {
        for file in sources(&root.join("crates").join(crate_name).join("src")) {
            if found(&std::fs::read_to_string(&file).expect("source lisible")) {
                out.push(relative(&file, &root).replacen("crates/", "", 1));
            }
        }
    }
    out.sort();
    out
}

#[test]
fn no_other_shipped_file_even_names_a_socket() {
    let mut expected: Vec<&str> = MAY_CONNECT.iter().chain(MAY_NAME).copied().collect();
    expected.sort_unstable();
    assert_eq!(shipped_files(names_a_socket), expected);
}

#[test]
fn only_the_declared_shipped_files_launch_a_program() {
    let mut found = shipped_files(launches);
    for (file, declared_in, marked) in TESTS_ONLY {
        let text = std::fs::read_to_string(root().join("crates").join(declared_in)).unwrap();
        assert!(
            text.replace('\r', "").contains(marked),
            "{file} n'est plus réservé aux essais"
        );
        found.retain(|it| it != file);
    }
    assert_eq!(found, MAY_LAUNCH);
}

#[test]
fn another_name_does_not_hide_a_socket_nor_a_program() {
    for text in [
        "use std::net::TcpStream as Canal;\nfn f() {\n    Canal::connect(x)\n}\n",
        "use std::{\n    net::TcpStream as Canal,\n};\n",
        "fn f() {\n    <std::net::TcpStream>::connect(x)\n}\n",
    ] {
        // Ce que l'autre recherche ne voit pas.
        assert!(!connects(text) && names_a_socket(text), "{text}");
    }
    for text in [
        "use std::process::Command as Outil;\n",
        "use std::process::{\n    Child,\n    Command as Outil,\n};\n",
        "fn f() {\n    std::process::Command::new(\"curl\")\n}\n",
        "fn f() {\n    ctx.open_url(x)\n}\n",
    ] {
        assert!(launches(text), "{text}");
    }
    // Le contrôle inverse : ni un commentaire, ni un essai, ni une sortie de programme.
    for text in [
        "// TcpStream, Command::new\nfn f() {}\n",
        "#[cfg(test)]\nmod tests {\n    use std::process::Command;\n    use std::net::TcpStream;\n}\n",
        "use std::process::ExitCode;\nenum Command {\n    Serve,\n}\n",
    ] {
        assert!(!names_a_socket(text) && !launches(text), "{text}");
    }
}

#[test]
fn no_shipped_crate_depends_on_an_http_client_or_a_telemetry_sdk() {
    let root = root();
    let mut offenders: Vec<String> = Vec::new();

    for crate_name in SHIPPED {
        let manifest = root.join("crates").join(crate_name).join("Cargo.toml");
        let text = std::fs::read_to_string(&manifest).expect("manifeste lisible");
        for line in text
            .lines()
            .map(|it| it.split_once('#').map_or(it, |(a, _)| a))
        {
            for unwanted in UNWANTED {
                if line.contains(unwanted) {
                    offenders.push(format!("{crate_name} : {}", line.trim()));
                }
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "un client HTTP ou un SDK de télémétrie est arrivé dans un crate livré : {offenders:?}\n\
         Le critère 5 de docs/PHASE-2.md dit que l'application se connecte aux serveurs que \
         l'utilisateur a configurés et à rien d'autre."
    );
}

/// **Critère 6 de `docs/PHASE-4.md`, côté dépendances** : rien dans le graphe ne sait télécharger
/// un modèle.
///
/// `tokenizers` et `candle` savent aller chercher un modèle sur Hugging Face, par `hf-hub` et un
/// client HTTP — mais seulement par leurs fonctions par défaut. Les désactiver est ce qui rend vraie
/// la phrase « mailcore ne télécharge rien lui-même » de `mail model install` ; une ligne de
/// manifeste qui les rallumerait la rendrait fausse sans qu'aucun code ne change.
///
/// Le fichier de verrouillage et non le manifeste d'un crate : le téléchargeur arriverait par une
/// dépendance **transitive**, que l'analyse des manifestes ne voit pas. `reqwest`, lui, y est —
/// par `tauri`, dans `mail-ui`, la coquille gardée pour éprouver la CSP et qui n'est pas livrée —,
/// donc il ne peut pas être cherché ici ; l'analyse des manifestes le refuse dans tout crate livré.
#[test]
fn nothing_in_the_dependency_graph_can_download_anything() {
    let root = root();
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).expect("Cargo.lock lisible");
    let packages: Vec<&str> = lock
        .lines()
        .filter_map(|line| line.strip_prefix("name = \""))
        .filter_map(|rest| rest.strip_suffix('"'))
        .collect();
    // Le contrôle positif : un lecteur qui ne trouve aucun paquet ne trouverait aucun coupable.
    assert!(
        packages.contains(&"tokenizers"),
        "le lecteur du verrou ne voit rien"
    );
    // `blitz-net` est le seul crate du moteur de rendu qui sache parler au réseau.
    for downloader in ["hf-hub", "ureq", "blitz-net"] {
        assert!(
            !packages.contains(&downloader),
            "{downloader} est dans le graphe : quelque chose sait télécharger"
        );
    }

    let manifest =
        std::fs::read_to_string(root.join("Cargo.toml")).expect("manifeste du workspace lisible");
    let mut checked = 0;
    for line in manifest
        .lines()
        .map(|it| it.split_once('#').map_or(it, |(a, _)| a))
    {
        let name = line.split('=').next().unwrap_or_default().trim();
        if [
            "tokenizers",
            "candle-core",
            "candle-nn",
            "candle-transformers",
        ]
        .contains(&name)
        {
            checked += 1;
            assert!(
                line.contains("default-features = false"),
                "{name} est compilé avec ses fonctions par défaut, donc son téléchargeur : {line}"
            );
            assert!(
                !line.contains("http"),
                "{name} a une fonction réseau : {line}"
            );
        }
    }
    assert_eq!(
        checked, 4,
        "une des dépendances du modèle n'est plus déclarée dans le workspace"
    );
}

#[test]
fn the_manifest_scanner_actually_reads_the_manifests() {
    // **Le contrôle positif du test précédent.** Un lecteur cassé — mauvais chemin, mauvaise
    // extension — rendrait « aucun coupable » sur un workspace qui en serait plein.
    //
    // `rustls` est dans `mailsync` et ne partira pas : il n'y a pas de mode en clair.
    let root = root();
    let manifest = root.join("crates").join("mailsync").join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest).expect("le manifeste de mailsync est lisible");
    assert!(
        text.lines()
            .map(|it| it.split_once('#').map_or(it, |(a, _)| a))
            .any(|line| line.contains("rustls")),
        "le lecteur de manifeste ne voit pas une dépendance qui est là"
    );
}

/// Les crates livrés sont ceux que les trois exécutables tirent, et la liste se vérifie : un crate
/// oublié est un crate que personne ne lit — c'est arrivé à trois d'entre eux.
#[test]
fn the_list_of_shipped_crates_is_what_the_binaries_pull_in() {
    let root = root();
    let mut pending = vec!["maild".to_owned(), "mail-cli".into(), "mail-shell".into()];
    let mut reached = std::collections::BTreeSet::new();
    while let Some(name) = pending.pop() {
        if !reached.insert(name.clone()) {
            continue;
        }
        let manifest = root.join("crates").join(&name).join("Cargo.toml");
        let text = std::fs::read_to_string(manifest).expect("manifeste lisible");
        let mut shipped = false;
        for line in text.lines() {
            if line.starts_with('[') {
                shipped = line.contains("dependencies") && !line.contains("dev-dependencies");
                continue;
            }
            let dependency = line.split(['.', '=', ' ']).next().unwrap_or_default();
            if shipped && !dependency.is_empty() && root.join("crates").join(dependency).is_dir() {
                pending.push(dependency.to_owned());
            }
        }
    }
    let declared = SHIPPED.iter().map(|it| (*it).to_owned()).collect();
    assert_eq!(reached, declared, "SHIPPED n'est plus ce qui s'installe");
}

#[test]
fn the_tests_of_a_file_are_not_part_of_its_shipped_surface() {
    // Trouvé le 2026-09-04 : `consent.rs` signalé pour une connexion qui n'existe que dans ses
    // tests.
    let file = "fn open() {}\n\n#[cfg(test)]\n#[allow(\n    clippy::unwrap_used,\n)]\nmod tests {\n    \
                let s = TcpStream::connect(a);\n}\n";
    assert!(!connects(file));
    assert!(shipped_code(file).contains("fn open()"));

    // Une fonction marquée, dont la signature tient sur plusieurs lignes.
    let function = "#[cfg(test)]\npub fn f(\n    a: A,\n) -> B {\n    TcpStream::connect(a)\n}\n";
    assert!(!connects(function));
}

#[test]
fn shipped_code_after_a_test_item_is_read() {
    let connection = "fn f() {\n    TcpStream::connect(x)\n}\n";
    for before in [
        // Celui de `mail-shell/src/app.rs`.
        "#[cfg(test)]\nmod a;\n",
        "#[cfg(test)]\nmod a; // les essais\n",
        "#[cfg(test)]\n/// Un essai.\nmod a {}\n",
        "#[cfg(test)]\nuse a::{\n    b,\n};\n",
        // Une accolade dans une chaîne ne doit rien cacher.
        "#[cfg(test)]\nmod tests {\n    const A: &str = \"{\";\n}\n",
        // Une fin introuvable : lu, plutôt que sauté.
        "#[cfg(test)]\nmod tests {\n    }\n",
        // Une marque indentée n'est pas retirée.
        "mod inner {\n    #[cfg(test)]\n    mod t {}\n}\n",
    ] {
        let hidden_end = before.ends_with("    }\n");
        let text = if hidden_end {
            // Sans accolade en début de ligne nulle part derrière.
            format!("{before}    TcpStream::connect(x)\n")
        } else {
            format!("{before}{connection}")
        };
        assert!(connects(&text), "{text}");
    }
}

#[test]
fn the_source_scanner_ignores_comments_but_not_code() {
    // Le premier jet de ce fichier échouait sur une **phrase** qui disait « pas de reqwest ».
    // Un chercheur qui compte les commentaires trouve des coupables imaginaires ; un
    // chercheur qui saute les lignes entières en rate des vrais.
    assert_eq!(code_only("//! Pas de reqwest : trop généreux"), "");
    assert_eq!(code_only("    // TcpStream::connect ici un jour"), "    ");
    assert_eq!(
        code_only("    let s = TcpStream::connect(a)?; // le vrai"),
        "    let s = TcpStream::connect(a)?; "
    );
    assert!(code_only("    let s = TcpStream::connect(a)?;").contains("TcpStream::connect"));
    // Une adresse dans une chaîne ne cache pas la fin de sa ligne.
    assert!(code_only("g(\"https://a.fr\", TcpStream::connect(b))").contains("TcpStream"));
}
