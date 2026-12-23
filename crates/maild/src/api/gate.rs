//! Le guichet : ce qu'une connexion a le droit de coûter avant d'avoir montré son jeton.
//!
//! Le jeton est vérifié une fois les en-têtes lus. Avant, n'importe qui peut ouvrir une connexion et
//! se taire — un processus de la machine, un voisin du réseau —, et chacune garde un descripteur :
//! une fois ceux du processus épuisés, le démon ne peut plus ouvrir ni connexion IMAP, ni SMTP, ni
//! fichier. Deux bornes, donc :
//!
//! - **un délai pour dire quelque chose** ([`Limits::head`]), sur les premiers en-têtes seulement.
//!   Le corps n'en a pas : à ce stade le jeton est vérifié, et une pièce de 25 Mo sur une liaison
//!   lente est honnête. Entre deux requêtes le délai est bien plus long ([`Limits::idle`]) : une
//!   coquille garde sa connexion pendant qu'on lit un message ;
//! - **un plafond de connexions simultanées** ([`Limits::connections`]). Au-delà, une connexion est
//!   refermée aussitôt : la faire attendre garderait le descripteur qu'il s'agit d'épargner.
//!
//! ## Pourquoi le délai est à deux endroits
//!
//! `hyper` n'a qu'une minuterie pour les en-têtes HTTP/1, et elle court aussi entre deux requêtes :
//! elle tient [`Limits::idle`]. Et avant lui, `hyper-util` lit jusqu'à vingt-quatre octets pour
//! savoir s'il a affaire à HTTP/2, **sans aucun délai** : une connexion muette, ou qui n'envoie que
//! `P`, n'atteint jamais celui de `hyper`. [`Timed`] tient donc [`Limits::head`], de l'ouverture à la
//! fin des premiers en-têtes.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use axum_server::accept::Accept;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Sleep;

/// Les bornes.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Pour envoyer ses premiers en-têtes complets, depuis l'ouverture.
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

/// Un accepteur qui prend une place avant d'accepter, et surveille le début de la connexion.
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
    type Service = A::Service;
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
            Ok((Timed::new(stream, head, place), service))
        })
    }
}

/// Ce par quoi commence une connexion HTTP/2 — RFC 9113 §3.4.
const PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// Une connexion qui doit se déclarer dans le délai, et qui rend sa place en se fermant.
///
/// Le délai tombe quand des en-têtes complets sont passés — une ligne vide — ou la préface HTTP/2
/// **entière**, qui contient elle aussi une ligne vide avant sa fin : `hyper` a alors choisi son
/// protocole, et ses propres délais prennent la suite.
#[derive(Debug)]
pub struct Timed<S> {
    stream: S,
    /// Combien d'octets de la préface sont déjà passés ; `None` si ce n'en est pas une.
    preface: Option<usize>,
    /// Fins de ligne de suite. `None` tant qu'il n'est passé que des lignes vides, qui ne sont pas
    /// une fin d'en-têtes.
    ends: Option<u8>,
    deadline: Option<Pin<Box<Sleep>>>,
    _place: OwnedSemaphorePermit,
}

impl<S> Timed<S> {
    fn new(stream: S, head: Duration, place: OwnedSemaphorePermit) -> Self {
        Self {
            stream,
            preface: Some(0),
            ends: None,
            deadline: Some(Box::pin(tokio::time::sleep(head))),
            _place: place,
        }
    }
}

impl<S> Timed<S> {
    /// Suit ce qui vient d'être lu. Vrai si la connexion s'est déclarée.
    fn declared(&mut self, new: &[u8]) -> bool {
        for &byte in new {
            self.preface = self
                .preface
                .filter(|&at| PREFACE.get(at) == Some(&byte))
                .map(|at| at + 1);
            self.ends = match (byte, self.ends) {
                (b'\r', ends) => ends,
                (b'\n', ends) => ends.map(|it| it + 1),
                _ => Some(0),
            };
            let declared = match self.preface {
                Some(at) => at == PREFACE.len(),
                None => self.ends >= Some(2),
            };
            if declared {
                return true;
            }
        }
        false
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Timed<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buffer.filled().len();
        let read = Pin::new(&mut this.stream).poll_read(cx, buffer);
        let Some(deadline) = this.deadline.as_mut() else {
            return read;
        };
        if read.is_pending() {
            if deadline.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
            }
        } else if this.declared(&buffer.filled()[before..]) {
            this.deadline = None;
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
    use axum::routing::post;
    use axum_server::accept::DefaultAcceptor;
    use std::net::SocketAddr;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    /// La borne d'un test qui échoue, jamais celle de ce qu'il mesure.
    const PATIENCE: Duration = Duration::from_secs(60);

    /// Un serveur monté comme `http::serve`, sur les bornes données. `/lent` répond après le double
    /// du délai des en-têtes.
    async fn server(limits: Limits) -> SocketAddr {
        let app = Router::new()
            .route("/echo", post(|body: String| async move { body }))
            .route(
                "/lent",
                post(move || async move {
                    tokio::time::sleep(limits.head * 2).await;
                    "enfin"
                }),
            );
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
            head: Duration::from_millis(300),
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

    const ECHO: &[u8] = b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\nok";

    #[tokio::test]
    async fn a_client_that_pauses_between_two_requests_keeps_its_connection() {
        let limits = quick();
        let address = server(limits).await;
        let mut stream = TcpStream::connect(address).await.unwrap();
        for _ in 0..2 {
            stream.write_all(ECHO).await.unwrap();
            assert_ne!(stream.read(&mut [0; 512]).await.unwrap(), 0, "refermée");
            // On lit un message pendant plus longtemps que le délai des premiers en-têtes.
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
            .write_all(b"POST /echo HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: 4\r\n\r\nle")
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
                b"POST /lent HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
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
            stream
                .write_all(b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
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
                let asked = stream
                    .write_all(b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\nok")
                    .await;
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
