//! Transport HTTP : les clients sont ailleurs sur le réseau.
//!
//! ## Les deux surfaces, servies ensemble
//!
//! | Chemin | Protocole | Public |
//! |---|---|---|
//! | `/mcp` | MCP streamable, par `rmcp` | un modèle de langage |
//! | `/api` | JSON-RPC 2.0, par [`crate::api::jsonrpc`] | l'UI, la CLI |
//!
//! Servies en même temps, contrairement à stdio où il faut choisir : deux chemins d'URL
//! suffisent à les distinguer, et un seul port à ouvrir est un seul port à protéger. Les
//! deux passent par **la même** couche de jeton — une surface d'authentification unique,
//! parce que deux en divergeraient.
//!
//! ## Ce que ce module applique
//!
//! - **Jeton porteur obligatoire.** Vérifié avant que la requête atteigne le moindre code
//!   qui lit du courrier, par une couche `axum` placée devant les deux services.
//!   Comparaison en temps constant.
//! - **TLS hors bouclage.** Exigé par [`crate::config::Config::validate`], monté ici.
//! - **Aucun contenu dans les journaux.** Ni jeton, ni sujet, ni adresse — voir
//!   `docs/PRIVACY.md`, section 8.
//!
//! La validation qui décide de tout ça vit dans `config`, pas ici : un contrôle de sécurité
//! doit être vérifiable sans monter un serveur, et il l'est par des tests unitaires.

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use mailmcp::MailServer;
use rmcp::transport::StreamableHttpService;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;

use crate::api::gate::{self, Gate, Shown};
use crate::api::jsonrpc::Api;
use crate::config::Config;

/// Le chemin sur lequel le service MCP répond.
const MCP_PATH: &str = "/mcp";

/// Le chemin sur lequel l'API des clients non-MCP répond.
const API_PATH: &str = "/api";

/// La route de [`mailapi::part_path`], telle qu'`axum` l'écrit.
const PART_ROUTE: &str = "/messages/{message}/attachments/{part}";

/// Combien de pièces se décodent en même temps. Chacune tient son message en mémoire : une rafale
/// de demandes attend son tour au lieu de s'additionner.
static DECODING: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

/// Taille maximale d'une requête JSON-RPC acceptée sur `/api`.
///
/// 2 Mio : la plus grosse requête légitime est l'envoi d'une réponse qui cite un long message — le
/// corps affiché va jusqu'à 256 Kio (`mailcore::query::MAX_BODY_TEXT`), la citation et
/// l'échappement JSON le doublent au pire deux fois. Le plafond existe pour qu'un client — ou
/// quelqu'un qui a le jeton — ne puisse pas faire allouer un gigaoctet au démon avec un seul POST.
///
/// **64 Kio jusqu'au 2026-12-08**, écrits quand la plus grosse requête était une recherche. L'envoi
/// est venu après, et un client distant ne pouvait pas répondre à un long fil : le brouillon non
/// plus ne s'enregistrait pas.
const MAX_BODY: usize = 2 * 1024 * 1024;

/// Le serveur MCP d'un service : les mêmes cinq outils de lecture, sur la même boîte.
#[must_use]
pub fn mcp(service: &crate::Service) -> MailServer {
    MailServer::from_shared(Arc::clone(&service.mailbox))
}

/// Ce qui demande l'arrêt du service HTTP, depuis un autre fil ou une autre tâche.
pub type Handle = axum_server::Handle<SocketAddr>;

/// Combien de temps une requête en cours garde sa connexion une fois l'arrêt demandé.
///
/// Deux secondes : assez pour répondre à un clic, et un `store.wait` — qui attend jusqu'à deux
/// minutes par construction — ne retient pas l'arrêt. Son client se reconnecte.
pub const CLOSING: std::time::Duration = std::time::Duration::from_secs(2);

/// Sert MCP et l'API JSON-RPC en HTTP, sur le même port, jusqu'à ce que `handle` demande l'arrêt.
///
/// Le jeton du démon ouvre tout. Celui de `/mcp`, s'il y en a un, n'ouvre que `/mcp`.
///
/// # Errors
///
/// Si la socket ne peut pas être ouverte, ou si le certificat TLS est illisible.
pub async fn serve(
    server: MailServer,
    api: Api,
    address: SocketAddr,
    config: &Config,
    handle: Handle,
) -> Result<()> {
    let service = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(LocalSessionManager::default()),
        rmcp::transport::streamable_http_server::tower::StreamableHttpServerConfig::default(),
    );

    let token = config
        .token
        .clone()
        .context("jeton absent : la validation aurait dû refuser ce démarrage")?;

    // Chaque jeton a son routeur, avec sa propre couche : ce qu'un jeton ouvre se lit dans le
    // montage, jamais dans une comparaison de chemins. Une route ajoutée à `protected` exige donc
    // le jeton entier.
    let readers = Accepted::new([Some(token.clone()), config.mcp_token.clone()]);
    let mcp = Router::new()
        .nest_service(MCP_PATH, service)
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY))
        .layer(middleware::from_fn_with_state(readers, require_token));

    let protected = Router::new()
        .route(API_PATH, post(handle_api))
        .route(mailapi::ATTACHMENTS_PATH, post(handle_deposit))
        .route(PART_ROUTE, get(handle_part))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY))
        .with_state(api)
        // Posée en dernier, donc exécutée en premier : une requête non authentifiée
        // n'atteint ni `/mcp` ni `/api`.
        .layer(middleware::from_fn_with_state(
            Accepted::new([Some(token)]),
            require_token,
        ));
    // Dans cet ordre : le repli gardé est celui de `protected`, donc un chemin inconnu exige le
    // jeton entier.
    let protected = mcp.merge(protected);

    // Le front, s'il est fourni. **Hors de la couche de jeton, et c'est nécessaire** : un
    // navigateur qui ouvre un onglet ne peut pas poser d'en-tête `Authorization` sur la
    // requête initiale. Ce qui est servi ici est notre propre JavaScript et notre propre CSS,
    // aucun octet de courrier — les données restent derrière `/api`, qui exige le jeton.
    //
    // `ServeDir` en repli plutôt qu'une route : n'importe quel chemin inconnu rend
    // `index.html`, ce qui laisse le front router côté client sans que le démon connaisse ses
    // URL. Et l'implémentation vient de `tower-http`, pas de nous : la protection contre la
    // traversée de chemin n'est pas un exercice.
    let app = match &config.ui_dir {
        Some(dir) => {
            tracing::info!(ui = %dir, "front servi depuis le disque");
            let index = dir.join("index.html");
            if !index.exists() {
                tracing::warn!(
                    "aucun index.html dans {dir} : le front répondra 404 tant qu'il n'est pas \
                     construit (npm run build dans crates/mail-ui/web)"
                );
            }
            // Le service de fichiers est enveloppé dans son propre `Router` pour pouvoir y
            // poser la couche de cache : c'est le seul endroit du montage où une couche doit
            // s'appliquer au repli et pas aux routes protégées.
            let files = Router::new()
                .fallback_service(
                    tower_http::services::ServeDir::new(dir.as_std_path())
                        .fallback(tower_http::services::ServeFile::new(index.as_std_path())),
                )
                .layer(middleware::from_fn(cache_headers));
            protected.fallback_service(files)
        }
        None => protected,
    };

    tracing::info!(%address, tls = config.tls().is_some(), "service HTTP");
    tracing::info!("points d'entrée : {MCP_PATH} (MCP), {API_PATH} (JSON-RPC)");
    if config.ui_dir.is_some() {
        tracing::info!(
            "front : http{}://{address}/",
            if config.tls().is_some() { "s" } else { "" }
        );
    }

    // **Les deux bornes de ce qui n'a pas encore montré son jeton** : voir `gate`.
    let limits = gate::Limits::default();
    match config.tls() {
        Some((cert, key)) => {
            // Fournisseur cryptographique explicite : `rustls` refuse de démarrer si
            // plusieurs sont compilés et qu'aucun n'est désigné, et le message d'erreur
            // arrive alors au moment de la première connexion, pas au démarrage.
            rustls::crypto::ring::default_provider()
                .install_default()
                .ok();
            let tls = axum_server::tls_rustls::RustlsConfig::from_pem_file(
                cert.as_std_path(),
                key.as_std_path(),
            )
            .await
            .with_context(|| format!("lecture du certificat {cert} et de la clé {key}"))?;

            // Le guichet est **autour** de TLS : la place est prise avant la poignée de main, et
            // le délai court sur ce qui est lu une fois déchiffré.
            let mut server = axum_server::bind_rustls(address, tls)
                .map(|tls| Gate::new(tls, limits))
                .handle(handle);
            gate::hold_headers_to(server.http_builder(), limits);
            server
                .serve(app.into_make_service())
                .await
                .context("service HTTPS")
        }
        None => {
            let mut server = axum_server::bind(address)
                .map(|plain| Gate::new(plain, limits))
                .handle(handle);
            gate::hold_headers_to(server.http_builder(), limits);
            server
                .serve(app.into_make_service())
                .await
                .context("service HTTP")
        }
    }
}

/// Le préfixe des fichiers dont le nom porte une empreinte de contenu.
///
/// Vite les écrit sous `assets/index-<hash>.js`. Un nom qui change avec le contenu peut être
/// mis en cache indéfiniment, parce qu'un contenu différent porte un autre nom.
const HASHED_ASSETS: &str = "/assets/";

/// Pose la politique de cache du front.
///
/// **Deux régimes opposés, et c'est le point.**
///
/// - `index.html` en `no-cache` : le navigateur doit revalider avant de s'en servir. C'est
///   lui qui nomme les fichiers d'assets, donc un `index.html` périmé fait charger l'ancien
///   JavaScript — et une page rafraîchie continue d'afficher la version précédente.
/// - Les assets hachés en `immutable` pour un an : leur nom change avec leur contenu, donc
///   il n'y a jamais rien à revalider.
///
/// Écrit après avoir vu le problème en vrai : `ServeDir` ne pose aucun `Cache-Control`, ce qui
/// laisse le navigateur appliquer sa propre heuristique de fraîcheur. Sur un simple `Ctrl+R`,
/// il servait l'`index.html` du cache et donc l'ancien bundle. `no-cache` ne veut pas dire
/// « ne pas garder » mais « revalider », donc les `304` continuent de fonctionner et on ne
/// paie rien quand rien n'a changé.
async fn cache_headers(request: axum::extract::Request, next: Next) -> Response {
    let hashed = request.uri().path().starts_with(HASHED_ASSETS);
    let mut response = next.run(request).await;

    let value = if hashed {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    if let Ok(header) = axum::http::HeaderValue::from_str(value) {
        response
            .headers_mut()
            .insert(axum::http::header::CACHE_CONTROL, header);
    }
    response
}

/// Reçoit les octets d'une pièce jointe, et rend leur empreinte.
///
/// La taille annoncée est exigée : c'est elle qui permet de refuser avant le premier octet, et de
/// reconnaître un dépôt coupé. Le corps n'est jamais assemblé en mémoire, donc `MAX_BODY` ne s'y
/// applique pas ; [`mailapi::MAX_ATTACHMENT`] si.
async fn handle_deposit(
    State(api): State<Api>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    use crate::api::jsonrpc::DepositError;

    let announced = headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    let Some(size) = announced else {
        return StatusCode::LENGTH_REQUIRED.into_response();
    };
    if size > mailapi::MAX_ATTACHMENT {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    match api.deposit(size, body).await {
        Ok(deposited) => axum::Json(deposited).into_response(),
        Err(DepositError::Interrupted) => StatusCode::BAD_REQUEST.into_response(),
        Err(DepositError::Store) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// Rend les octets d'une pièce jointe d'un message reçu.
///
/// **Toujours un fichier inerte** : `application/octet-stream`, `nosniff`, `attachment`, une
/// politique de contenu fermée, et aucun cache. Ni le type déclaré par l'expéditeur, ni le nom
/// qu'il a choisi ne sont recopiés dans un en-tête — un navigateur qui afficherait ces octets les
/// exécuterait sous l'origine du front. Le client a déjà le nom, par `messages.get`.
async fn handle_part(
    State(api): State<Api>,
    Path((message, part)): Path<(i64, usize)>,
) -> Response {
    use crate::api::jsonrpc::PartError;
    use axum::http::{HeaderName, HeaderValue, header};

    let read = match DECODING.acquire().await {
        // La place part avec le décodage, pas avec la requête : un client qui raccroche fait lâcher
        // celle-ci, et le décodage, lui, va au bout.
        Ok(permit) => tokio::task::spawn_blocking(move || {
            let _permit = permit;
            api.read_part(message, part)
        })
        .await
        .unwrap_or(Err(PartError::Store)),
        Err(_) => Err(PartError::Store),
    };
    let mut response = match read {
        // `Content-Length` vient de la taille du tampon, posé par `hyper`.
        Ok(bytes) => bytes.into_response(),
        Err(PartError::Missing) => StatusCode::NOT_FOUND.into_response(),
        Err(PartError::TooLarge) => StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        Err(PartError::Store) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    for (name, value) in [
        (header::CONTENT_TYPE, "application/octet-stream"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::CONTENT_DISPOSITION, "attachment"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; sandbox",
        ),
        (header::CACHE_CONTROL, "no-store"),
        (HeaderName::from_static(mailapi::PART_HEADER), "1"),
    ] {
        response
            .headers_mut()
            .insert(name, HeaderValue::from_static(value));
    }
    response
}

/// Sert un message JSON-RPC posté sur `/api`.
///
/// Un message par requête, le corps est le message. Pas de session à établir et rien à
/// négocier : un `curl` avec le jeton et un objet JSON suffit à interroger le store, ce qui
/// rend la surface aussi facile à déboguer qu'à écrire un client pour.
///
/// **`204` pour une notification.** Un message sans `id` n'attend pas de réponse ; renvoyer
/// un corps vide avec un `200` laisserait un client croire qu'il a reçu une réponse
/// illisible.
async fn handle_api(State(api): State<Api>, body: String) -> Response {
    match api.handle_message(&body).await {
        Some(text) => (
            StatusCode::OK,
            [(
                axum::http::header::CONTENT_TYPE,
                "application/json; charset=utf-8",
            )],
            text,
        )
            .into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

/// Les jetons qu'une couche accepte.
///
/// Sans `Debug` : rien ne doit pouvoir les écrire.
#[derive(Clone)]
pub(super) struct Accepted(Arc<[String]>);

impl Accepted {
    pub(super) fn new(tokens: impl IntoIterator<Item = Option<String>>) -> Self {
        // Un jeton vide serait celui d'une requête qui n'en montre aucun.
        Self(
            tokens
                .into_iter()
                .flatten()
                .filter(|it| !it.is_empty())
                .collect(),
        )
    }

    /// Tous sont comparés, même après avoir trouvé : le temps ne dit pas lequel a servi.
    fn holds(&self, presented: &str) -> bool {
        self.0.iter().fold(false, |found, it| {
            constant_time_eq(presented.as_bytes(), it.as_bytes()) | found
        })
    }
}

/// Refuse toute requête qui ne porte pas le bon jeton.
///
/// Placée devant les deux services : une requête non authentifiée n'atteint jamais le code
/// qui lit du courrier. Le bon jeton vaut pour la connexion : voir [`Shown`].
pub(super) async fn require_token(
    State(accepted): State<Accepted>,
    headers: HeaderMap,
    request: axum::extract::Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let presented = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or_default();

    if !accepted.holds(presented) {
        // Ni le jeton présenté, ni le corps de la requête, ni l'adresse du client : un
        // journal d'échecs ne doit pas devenir un journal de secrets.
        tracing::warn!("requête refusée : jeton absent ou invalide");
        return Err(StatusCode::UNAUTHORIZED);
    }
    if let Some(shown) = request.extensions().get::<Shown>() {
        shown.confirm();
    }
    Ok(next.run(request).await)
}

/// Compare deux secrets en temps constant.
///
/// Un `==` sur des chaînes s'arrête au premier octet différent, ce qui laisse mesurer la
/// longueur du préfixe commun et reconstruire le jeton octet par octet. La différence de
/// longueur reste observable — elle ne révèle rien ici, le jeton ayant une taille fixe.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        difference |= a ^ b;
    }
    difference == 0
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_comparison_agrees_with_equality() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secrez"));
        assert!(!constant_time_eq(b"secret", b"secre"));
        assert!(!constant_time_eq(b"", b"x"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn only_the_given_tokens_are_accepted_and_never_an_empty_one() {
        let both = Accepted::new([Some("un".to_owned()), Some("deux".to_owned())]);
        assert!(both.holds("un") && both.holds("deux"));
        assert!(!both.holds("trois") && !both.holds(""));
        assert!(!Accepted::new([Some(String::new()), None]).holds(""));
    }

    #[test]
    fn a_common_prefix_does_not_shortcut_the_comparison() {
        // Le point du temps constant : ces deux cas doivent parcourir le même nombre
        // d'octets, et tous les deux rendre faux.
        assert!(!constant_time_eq(b"AAAAAAAA", b"BBBBBBBB"));
        assert!(!constant_time_eq(b"AAAAAAAA", b"AAAAAAAB"));
    }

    /// Un client qui raccroche ne libère pas la place d'un décodage qui tourne encore : sinon des
    /// demandes abandonnées s'additionneraient en mémoire, au-delà de la borne.
    #[tokio::test]
    // Tenir ce verrou pendant l'attente est le sujet du test.
    #[allow(clippy::await_holding_lock)]
    async fn an_abandoned_request_keeps_its_place_until_the_decoding_ends() {
        use std::sync::Mutex;
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        drop(mailcore::Store::open(&root).unwrap());
        let mailbox = Arc::new(Mutex::new(mailcore::Mailbox::open(&root).unwrap()));
        let jobs =
            crate::jobs::Jobs::start(Arc::clone(&mailbox), root, crate::jobs::Sources::default());
        let api = Api::new(Arc::clone(&mailbox), jobs);

        let all = DECODING.available_permits();
        // La boîte tenue retient le décodage sur son fil.
        let held = mailbox.lock().unwrap();
        let request = handle_part(State(api), Path((1, 0)));
        let waited = tokio::time::timeout(std::time::Duration::from_millis(300), request).await;
        assert!(waited.is_err(), "le décodage devait attendre");
        assert_eq!(DECODING.available_permits(), all - 1);

        drop(held);
        for _ in 0..200 {
            if DECODING.available_permits() == all {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("la place n'est jamais rendue");
    }
}
