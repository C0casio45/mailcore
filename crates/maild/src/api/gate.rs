//! Le guichet : ce qu'une connexion a le droit de coûter avant d'avoir montré son jeton.
//!
//! Le jeton est vérifié une fois les en-têtes lus. Avant, n'importe qui peut ouvrir une connexion et
//! se taire — un processus de la machine, un voisin du réseau —, et chacune garde un descripteur :
//! une fois ceux du processus épuisés, le démon ne peut plus ouvrir ni connexion IMAP, ni SMTP, ni
//! fichier. Deux bornes, donc :
//!
//! - **un délai pour montrer le jeton** ([`Limits::head`]), depuis l'ouverture. Une requête refusée,
//!   ou un fichier du front servi sans jeton, ne l'arrête pas : sinon un inconnu garderait sa place
//!   une heure pour un seul `401`. Une fois le jeton vu, il ne court plus — ni sur un corps, une
//!   pièce de 25 Mo sur une liaison lente étant honnête, ni entre deux requêtes, où le délai est
//!   bien plus long ([`Limits::idle`]) : une coquille garde sa connexion pendant qu'on lit ;
//! - **un plafond de connexions simultanées** ([`Limits::connections`]). Au-delà, une connexion est
//!   refermée aussitôt : la faire attendre garderait le descripteur qu'il s'agit d'épargner.
//!
//! ## Pourquoi le délai est à deux endroits
//!
//! `hyper` n'a qu'une minuterie pour les en-têtes HTTP/1, et elle court aussi entre deux requêtes :
//! elle tient [`Limits::idle`]. Il n'en a aucune pour les vingt-quatre premiers octets, où
//! `hyper-util` cherche HTTP/2, ni pour une connexion HTTP/2 qui répond aux pings sans rien demander.
//! [`Timed`] tient donc [`Limits::head`] sous le protocole, quel qu'il soit, jusqu'à ce que
//! [`Shown`] dise que le jeton est passé.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Extension;
use axum::middleware::AddExtension;
use axum_server::accept::Accept;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Sleep;
use tower_layer::Layer as _;

/// Les bornes.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Pour envoyer une première requête avec le bon jeton, depuis l'ouverture.
    pub head: Duration,
    /// Pour envoyer les suivants, depuis la réponse précédente.
    pub idle: Duration,
    /// Connexions tenues en même temps.
    pub connections: usize,
}

impl Default for Limits {
    /// Trente secondes : une requête tient dans un paquet ou deux, et le client le plus lent du
    /// monde les envoie en moins que ça. Une heure de repos : `mailapi::client` rouvre une connexion
    /// refermée, mais pas les clients d'avant le 2026-12-23. Deux cent cinquante-six connexions : une coquille en tient
    /// une poignée, et un processus a mille vingt-quatre descripteurs sur un Linux ordinaire.
    fn default() -> Self {
        Self {
            head: Duration::from_secs(30),
            idle: Duration::from_secs(3_600),
            connections: 256,
        }
    }
}

/// Pose le délai entre deux requêtes, et le ping d'une connexion HTTP/2 au repos.
pub fn hold_headers_to(builder: &mut Builder<TokioExecutor>, limits: Limits) {
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(limits.idle);
    builder
        .http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(limits.head)
        .keep_alive_timeout(limits.head);
}

/// Un accepteur qui prend une place avant d'accepter, et surveille la connexion jusqu'à son jeton.
#[derive(Debug, Clone)]
pub struct Gate<A> {
    inner: A,
    places: Arc<Semaphore>,
    /// Vrai depuis le premier refus d'une saturation : le journal la dit une fois, pas une fois par
    /// connexion refusée — sinon c'est le journal qu'on remplit de l'extérieur.
    full: Arc<AtomicBool>,
    head: Duration,
}

impl<A> Gate<A> {
    /// Enveloppe `inner`.
    pub fn new(inner: A, limits: Limits) -> Self {
        Self {
            inner,
            places: Arc::new(Semaphore::new(limits.connections)),
            full: Arc::default(),
            head: limits.head,
        }
    }
}

impl<A, I, S> Accept<I, S> for Gate<A>
where
    A: Accept<I, S>,
    A::Future: Send + 'static,
{
    type Stream = Timed<A::Stream>;
    type Service = AddExtension<A::Service, Shown>;
    type Future = Pin<Box<dyn Future<Output = io::Result<(Self::Stream, Self::Service)>> + Send>>;

    fn accept(&self, stream: I, service: S) -> Self::Future {
        let Ok(place) = Arc::clone(&self.places).try_acquire_owned() else {
            if !self.full.swap(true, Ordering::Relaxed) {
                tracing::warn!("trop de connexions ouvertes : les nouvelles sont refermées");
            }
            // `stream` est lâché ici : la connexion est refermée.
            return Box::pin(async {
                Err(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    "trop de connexions",
                ))
            });
        };
        self.full.store(false, Ordering::Relaxed);
        let accepting = self.inner.accept(stream, service);
        let head = self.head;
        Box::pin(async move {
            let (stream, service) = accepting.await?;
            let shown = Shown::default();
            let service = Extension(shown.clone()).layer(service);
            Ok((Timed::new(stream, head, shown, place), service))
        })
    }
}

/// Le jeton a-t-il été vu sur cette connexion ? Posé dans chaque requête, confirmé par
/// `http::require_token`.
#[derive(Debug, Clone, Default)]
pub struct Shown(Arc<AtomicBool>);

impl Shown {
    /// Cette connexion a présenté le bon jeton.
    pub fn confirm(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    fn is_confirmed(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Une connexion qui doit montrer son jeton dans le délai, et qui rend sa place en se fermant.
#[derive(Debug)]
pub struct Timed<S> {
    stream: S,
    shown: Shown,
    /// `None` une fois le jeton vu.
    deadline: Option<Pin<Box<Sleep>>>,
    _place: OwnedSemaphorePermit,
}

impl<S> Timed<S> {
    fn new(stream: S, head: Duration, shown: Shown, place: OwnedSemaphorePermit) -> Self {
        Self {
            stream,
            shown,
            deadline: Some(Box::pin(tokio::time::sleep(head))),
            _place: place,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Timed<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let read = Pin::new(&mut this.stream).poll_read(cx, buffer);
        if this.shown.is_confirmed() {
            this.deadline = None;
        }
        if let Some(deadline) = this.deadline.as_mut()
            && read.is_pending()
            && deadline.as_mut().poll(cx).is_ready()
        {
            return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        read
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Timed<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write(cx, bytes)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write_vectored(cx, bytes)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{Gate, Limits, hold_headers_to};
    use axum::Router;
    use axum::routing::{get, post};
    use axum_server::accept::DefaultAcceptor;
    use std::net::SocketAddr;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    /// Les autres essais posent leurs propres limites ; celles-ci sont celles du démon.
    #[test]
    fn the_delivered_limits_really_limit() {
        let limits = Limits::default();
        assert!((16..=256).contains(&limits.connections), "{limits:?}");
        assert!((5..=30).contains(&limits.head.as_secs()), "{limits:?}");
        assert!((60..=3_600).contains(&limits.idle.as_secs()), "{limits:?}");
    }

    /// La borne d'un test qui échoue, jamais celle de ce qu'il mesure.
    const PATIENCE: Duration = Duration::from_secs(300);

    /// Un serveur monté comme `http::serve`, sur les bornes données et derrière le même contrôle du
    /// jeton. `/lent` répond après le double du délai ; `/ouvert` ne demande pas de jeton, comme les
    /// fichiers du front.
    async fn server(limits: Limits) -> SocketAddr {
        let app = Router::new()
            .route("/echo", post(|body: String| async move { body }))
            .route(
                "/lent",
                post(move || async move {
                    tokio::time::sleep(limits.head * 2).await;
                    "enfin"
                }),
            )
            .layer(axum::middleware::from_fn_with_state(
                crate::api::http::Accepted::new([Some("jeton".to_owned())]),
                crate::api::http::require_token,
            ))
            .route("/ouvert", get(|| async { "ouvert" }));
        let handle = axum_server::Handle::new();
        let mut server = axum_server::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .map(|plain: DefaultAcceptor| Gate::new(plain, limits))
            .handle(handle.clone());
        hold_headers_to(server.http_builder(), limits);
        tokio::spawn(server.serve(app.into_make_service()));
        handle.listening().await.unwrap()
    }

    fn quick() -> Limits {
        Limits {
            head: Duration::from_secs(1),
            idle: PATIENCE * 10,
            connections: 64,
        }
    }

    /// Vrai si le serveur a refermé. Une réponse d'erreur avant la fermeture compte aussi.
    async fn closed(stream: &mut TcpStream) -> bool {
        let mut said = Vec::new();
        // Une réinitialisation est une fermeture.
        tokio::time::timeout(PATIENCE, stream.read_to_end(&mut said))
            .await
            .is_ok()
    }

    #[tokio::test]
    async fn a_connection_that_does_not_say_what_it_wants_is_closed() {
        let address = server(quick()).await;
        // Muette ; à moitié HTTP/2, avant et après sa ligne vide ; un en-tête commencé ; des lignes
        // vides.
        for start in [
            "",
            "P",
            "PRI * HTTP/2.0\r\n",
            "PRI * HTTP/2.0\r\n\r\n",
            "POST /echo HTTP/1.1\r\n",
            "\r\n\r\n",
        ] {
            let mut stream = TcpStream::connect(address).await.unwrap();
            stream.write_all(start.as_bytes()).await.unwrap();
            assert!(closed(&mut stream).await, "jamais refermée après {start:?}");
        }
    }

    const ECHO: &[u8] = b"POST /echo HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer jeton\r\nContent-Length: 2\r\n\r\nok";

    #[tokio::test]
    async fn a_connection_that_never_shows_the_token_does_not_keep_its_place() {
        // Servie ou refusée, elle se tait ensuite. `hyper` la garderait une heure.
        let address = server(quick()).await;
        for (request, status) in [
            (
                "POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n",
                "401",
            ),
            (
                "POST /echo HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer faux\r\nContent-Length: 0\r\n\r\n",
                "401",
            ),
            ("GET /ouvert HTTP/1.1\r\nHost: x\r\n\r\n", "200"),
        ] {
            let mut stream = TcpStream::connect(address).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut said = [0; 512];
            let read = stream.read(&mut said).await.unwrap();
            let said = String::from_utf8_lossy(&said[..read]);
            assert!(said.starts_with(&format!("HTTP/1.1 {status}")), "{said}");
            assert!(closed(&mut stream).await, "gardée après {request:?}");
        }
    }

    #[tokio::test]
    async fn an_http2_connection_that_only_answers_pings_does_not_keep_its_place() {
        let address = server(quick()).await;
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream
            .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0")
            .await
            .unwrap();
        // Lit des trames et acquitte chaque ping, jusqu'à la fermeture.
        let answering = async {
            let mut head = [0; 9];
            while stream.read_exact(&mut head).await.is_ok() {
                let length = u32::from_be_bytes([0, head[0], head[1], head[2]]);
                let mut payload = vec![0; usize::try_from(length).unwrap()];
                if stream.read_exact(&mut payload).await.is_err() {
                    return;
                }
                if head[3] == 6 && head[4] == 0 {
                    let mut pong = vec![0, 0, 8, 6, 1, 0, 0, 0, 0];
                    pong.extend_from_slice(&payload);
                    if stream.write_all(&pong).await.is_err() {
                        return;
                    }
                }
            }
        };
        assert!(
            tokio::time::timeout(PATIENCE, answering).await.is_ok(),
            "gardée tant qu'elle répond aux pings"
        );
    }

    #[tokio::test]
    async fn a_client_that_pauses_between_two_requests_keeps_its_connection() {
        let limits = quick();
        let address = server(limits).await;
        let mut stream = TcpStream::connect(address).await.unwrap();
        for _ in 0..2 {
            stream.write_all(ECHO).await.unwrap();
            assert_ne!(stream.read(&mut [0; 512]).await.unwrap(), 0, "refermée");
            // On lit un message pendant plus longtemps que le délai du jeton.
            tokio::time::sleep(limits.head * 3).await;
        }

        // Le contrôle inverse : le repos a une fin.
        let address = server(Limits {
            head: PATIENCE * 10,
            idle: Duration::from_millis(300),
            connections: 64,
        })
        .await;
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream.write_all(ECHO).await.unwrap();
        assert!(closed(&mut stream).await, "une connexion au repos reste");
    }

    #[tokio::test]
    async fn a_slow_honest_client_is_served() {
        let limits = quick();
        let address = server(limits).await;
        // Des en-têtes complets, puis un corps qui se fait attendre plus que le délai.
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream
            .write_all(b"POST /echo HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer jeton\r\nConnection: close\r\nContent-Length: 4\r\n\r\nle")
            .await
            .unwrap();
        tokio::time::sleep(limits.head * 3).await;
        stream.write_all(b"nt").await.unwrap();
        let mut said = String::new();
        tokio::time::timeout(PATIENCE, stream.read_to_string(&mut said))
            .await
            .unwrap()
            .unwrap();
        assert!(said.contains("200 OK") && said.ends_with("lent"), "{said}");

        // Et une réponse qui se fait attendre — un `store.wait` — n'est pas coupée non plus.
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream
            .write_all(
                b"POST /lent HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer jeton\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .unwrap();
        let mut said = String::new();
        tokio::time::timeout(PATIENCE, stream.read_to_string(&mut said))
            .await
            .unwrap()
            .unwrap();
        assert!(said.ends_with("enfin"), "{said}");
    }

    #[tokio::test]
    async fn past_the_ceiling_a_connection_is_closed_and_a_freed_place_serves_again() {
        // Le délai est long exprès : ce qui referme la troisième est le plafond, pas l'horloge.
        let address = server(Limits {
            head: PATIENCE * 10,
            idle: PATIENCE * 10,
            connections: 2,
        })
        .await;
        let mut held = Vec::new();
        for _ in 0..2 {
            let mut stream = TcpStream::connect(address).await.unwrap();
            // Servie une fois : la place est bien prise, pas seulement demandée.
            stream.write_all(ECHO).await.unwrap();
            assert_ne!(stream.read(&mut [0; 512]).await.unwrap(), 0);
            held.push(stream);
        }
        let mut refused = TcpStream::connect(address).await.unwrap();
        assert!(
            closed(&mut refused).await,
            "la troisième est restée ouverte"
        );

        held.pop();
        // La place se rend quand le serveur a vu la fermeture : on redemande jusque-là.
        let served = tokio::time::timeout(PATIENCE, async {
            loop {
                let mut stream = TcpStream::connect(address).await.unwrap();
                let asked = stream.write_all(ECHO).await;
                let mut said = [0; 512];
                if asked.is_ok() && stream.read(&mut said).await.is_ok_and(|it| it > 0) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(served.is_ok(), "une place rendue ne sert plus personne");
    }
}
