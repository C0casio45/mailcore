//! Un relais TCP qui retient le dialogue à un endroit choisi, et un faux serveur d'envoi qui compte.
//!
//! Regarder le journal d'un faux serveur puis tuer le client serait une course : il a déjà avancé.
//! Le relais garde l'octet, prévient, et ne rend rien tant que le client n'est pas mort.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

/// Ce qui passe encore une fois la commande visée vue.
#[derive(Debug, Clone, Copy)]
pub(super) enum After {
    /// Rien : le serveur ne reçoit pas la commande.
    Nothing,
    /// La commande, puis ce nombre d'octets de plus du client.
    Request(usize),
    /// La commande, puis ce nombre d'octets de la réponse. Zéro : le serveur a exécuté, le client
    /// n'en sait rien.
    Reply(usize),
}

/// Où retenir.
#[derive(Debug, Clone, Copy)]
pub(super) struct Hold {
    /// Ce que le client écrit.
    pub on: &'static str,
    /// À quelle occurrence, à partir de un.
    pub nth: usize,
    pub after: After,
}

#[derive(Default)]
struct State {
    hold: Option<Hold>,
    seen: usize,
    /// Les octets que la réponse a encore le droit de rendre, une fois la commande passée.
    reply_left: Option<usize>,
    held: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    connections: AtomicUsize,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Garde la connexion telle quelle jusqu'à [`Relay::release`].
    fn park(&self) {
        let mut state = self.state();
        state.held = true;
        self.changed.notify_all();
        while state.held {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

pub(super) struct Relay {
    address: SocketAddr,
    shared: Arc<Shared>,
}

impl Relay {
    pub(super) fn to(upstream: SocketAddr) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).context("relais")?;
        let address = listener.local_addr()?;
        let shared = Arc::new(Shared::default());
        let kept = Arc::clone(&shared);
        // Le fil finit avec le programme : l'essai est un processus court.
        std::thread::spawn(move || {
            for client in listener.incoming().flatten() {
                kept.connections.fetch_add(1, Ordering::SeqCst);
                let Ok(server) = TcpStream::connect(upstream) else {
                    continue;
                };
                let (Ok(from), Ok(to)) = (client.try_clone(), server.try_clone()) else {
                    continue;
                };
                let (one, two) = (Arc::clone(&kept), Arc::clone(&kept));
                std::thread::spawn(move || requests(&one, from, to));
                std::thread::spawn(move || replies(&two, server, client));
            }
        });
        Ok(Self { address, shared })
    }

    pub(super) const fn address(&self) -> SocketAddr {
        self.address
    }

    pub(super) fn connections(&self) -> usize {
        self.shared.connections.load(Ordering::SeqCst)
    }

    pub(super) fn arm(&self, hold: Hold) {
        *self.shared.state() = State {
            hold: Some(hold),
            ..State::default()
        };
    }

    /// Vrai si un dialogue est retenu avant `limit`.
    pub(super) fn wait_held(&self, limit: Duration) -> bool {
        let until = Instant::now() + limit;
        let mut state = self.shared.state();
        while !state.held {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }

    /// Laisse tomber ce qui était retenu, et tout passe de nouveau.
    pub(super) fn release(&self) {
        *self.shared.state() = State::default();
        self.shared.changed.notify_all();
    }
}

fn close(one: &TcpStream, two: &TcpStream) {
    let _ = one.shutdown(Shutdown::Both);
    let _ = two.shutdown(Shutdown::Both);
}

fn requests(shared: &Shared, mut client: TcpStream, mut server: TcpStream) {
    let mut buffer = vec![0; 16 * 1024];
    // La fin du morceau précédent : une commande peut être coupée en deux lectures.
    let mut tail: Vec<u8> = Vec::new();
    // Ce que `After::Request` laisse encore passer.
    let mut left: Option<usize> = None;
    while let Ok(read) = client.read(&mut buffer) {
        if read == 0 {
            break;
        }
        let chunk = &buffer[..read];
        let mut pass = read;
        if left.is_none() {
            let mut state = shared.state();
            if let Some(hold) = state.hold {
                let kept = tail.len();
                tail.extend_from_slice(chunk);
                let on = hold.on.as_bytes();
                let mut from = 0;
                while let Some(at) = tail[from..].windows(on.len()).position(|it| it == on) {
                    let (start, end) = (from + at, from + at + on.len());
                    from = end;
                    state.seen += 1;
                    if state.seen < hold.nth {
                        continue;
                    }
                    state.hold = None;
                    match hold.after {
                        After::Nothing => {
                            pass = start.saturating_sub(kept);
                            left = Some(0);
                        }
                        After::Request(more) => {
                            let already = tail.len() - end;
                            pass = read - already.saturating_sub(more);
                            left = Some(more.saturating_sub(already));
                        }
                        // Écrit avant que la commande ne parte : la réponse ne peut pas doubler.
                        After::Reply(more) => state.reply_left = Some(more),
                    }
                    break;
                }
                let keep = tail
                    .len()
                    .saturating_sub((on.len() - 1).min(tail.len() - from));
                tail.drain(..keep);
            }
        } else if let Some(more) = &mut left {
            pass = read.min(*more);
            *more -= pass;
        }
        if server.write_all(&chunk[..pass]).is_err() {
            break;
        }
        if left == Some(0) {
            shared.park();
            break;
        }
    }
    close(&client, &server);
}

fn replies(shared: &Shared, mut server: TcpStream, mut client: TcpStream) {
    let mut buffer = vec![0; 16 * 1024];
    while let Ok(read) = server.read(&mut buffer) {
        if read == 0 {
            break;
        }
        let (pass, stop) = {
            let mut state = shared.state();
            match &mut state.reply_left {
                None => (read, false),
                Some(left) => {
                    let pass = read.min(*left);
                    *left -= pass;
                    (pass, pass < read)
                }
            }
        };
        if client.write_all(&buffer[..pass]).is_err() {
            break;
        }
        if stop {
            shared.park();
            break;
        }
    }
    close(&client, &server);
}

/// Le faux serveur d'envoi : un message n'y est reçu que si son point final est arrivé.
pub(super) struct Sink {
    address: SocketAddr,
    received: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl Sink {
    pub(super) fn start() -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).context("faux serveur d'envoi")?;
        let address = listener.local_addr()?;
        let received = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&received);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let kept = Arc::clone(&kept);
                // Une coupure est ce que l'essai provoque : la session s'arrête, c'est tout.
                std::thread::spawn(move || drop(converse(stream, &kept)));
            }
        });
        Ok(Self { address, received })
    }

    pub(super) const fn address(&self) -> SocketAddr {
        self.address
    }

    /// Combien de fois un message portant ces mots a été reçu en entier.
    pub(super) fn count(&self, words: &str) -> usize {
        self.received
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|body| super::contains(body, words))
            .count()
    }
}

fn converse(stream: TcpStream, received: &Mutex<Vec<Vec<u8>>>) -> std::io::Result<()> {
    let mut out = stream.try_clone()?;
    let mut lines = BufReader::new(stream);
    let mut line = Vec::new();
    out.write_all(b"220 essai.invalid\r\n")?;
    loop {
        line.clear();
        if lines.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        let verb = String::from_utf8_lossy(&line)
            .trim_end()
            .to_ascii_uppercase();
        let said: &[u8] = if verb.starts_with("EHLO") {
            b"250-essai.invalid\r\n250-8BITMIME\r\n250 AUTH PLAIN\r\n"
        } else if verb.starts_with("AUTH") {
            b"235 2.7.0 accepte\r\n"
        } else if verb == "DATA" {
            out.write_all(b"354 le message, puis un point\r\n")?;
            let mut body = Vec::new();
            loop {
                line.clear();
                if lines.read_until(b'\n', &mut line)? == 0 {
                    return Ok(());
                }
                if line == b".\r\n" {
                    break;
                }
                body.extend_from_slice(line.strip_prefix(b".").unwrap_or(&line));
            }
            received
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(body);
            b"250 2.0.0 garde ici, envoye nulle part\r\n"
        } else if verb == "QUIT" {
            return out.write_all(b"221 2.0.0 au revoir\r\n");
        } else {
            b"250 2.0.0 note\r\n"
        };
        out.write_all(said)?;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// Un serveur qui rend tout ce qu'il reçoit. Son fil finit avec la connexion.
    fn echo() -> (SocketAddr, Arc<Mutex<Vec<u8>>>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let got = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&got);
        let serving = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0; 64];
            while let Ok(read) = stream.read(&mut buffer) {
                if read == 0 {
                    break;
                }
                kept.lock().unwrap().extend_from_slice(&buffer[..read]);
                if stream.write_all(&buffer[..read]).is_err() {
                    break;
                }
            }
        });
        (address, got, serving)
    }

    /// Ne borne qu'un blocage : rien ici ne se juge au temps.
    const PATIENCE: Duration = Duration::from_secs(120);

    /// Envoie des morceaux à travers un relais armé ; rend ce que le client a lu une fois tout lâché.
    ///
    /// Chaque morceau vient avec la réponse à lire avant le suivant : c'est elle, et pas une pause, qui
    /// dit que le serveur l'a eu. `wanted` est tout ce que le serveur doit recevoir, ni plus ni moins.
    fn through(hold: Hold, parts: &[(&str, &str)], wanted: &str) -> String {
        let (address, got, serving) = echo();
        let relay = Relay::to(address).unwrap();
        relay.arm(hold);
        let mut client = TcpStream::connect(relay.address()).unwrap();
        client.set_nodelay(true).unwrap();
        client.set_read_timeout(Some(PATIENCE)).unwrap();
        for (part, reply) in parts {
            client.write_all(part.as_bytes()).unwrap();
            let mut read = vec![0; reply.len()];
            client.read_exact(&mut read).unwrap();
            assert_eq!(String::from_utf8(read).unwrap(), *reply);
        }
        assert!(relay.wait_held(PATIENCE), "rien de retenu");
        let began = Instant::now();
        while got.lock().unwrap().len() < wanted.len() {
            assert!(began.elapsed() < PATIENCE, "le serveur attend la suite");
            std::thread::sleep(Duration::from_millis(2));
        }
        // Lâcher ferme : le serveur a alors tout lu, un octet de trop compris.
        relay.release();
        serving.join().unwrap();
        let received = String::from_utf8(got.lock().unwrap().clone()).unwrap();
        assert_eq!(received, wanted);
        let mut read = Vec::new();
        let _ = client.read_to_end(&mut read);
        String::from_utf8(read).unwrap()
    }

    #[test]
    fn a_command_is_held_before_the_server_sees_it_even_split_in_two() {
        let hold = Hold {
            on: "COPY",
            nth: 2,
            after: After::Nothing,
        };
        let split = [
            ("a COPY\r\n", "a COPY\r\n"),
            ("b CO", "b CO"),
            ("PY\r\n", ""),
        ];
        through(hold, &split, "a COPY\r\nb CO");
        through(hold, &[("a COPY\r\nb COPY\r\n", "")], "a COPY\r\nb ");
    }

    #[test]
    fn a_reply_is_held_after_the_server_acted() {
        let hold = Hold {
            on: "COPY",
            nth: 1,
            after: After::Reply(0),
        };
        let parts = [("x\r\n", "x\r\n"), ("a COPY\r\n", "")];
        assert_eq!(through(hold, &parts, "x\r\na COPY\r\n"), "");
    }

    #[test]
    fn a_body_is_held_after_the_bytes_asked_for() {
        let hold = Hold {
            on: "DATA\r\n",
            nth: 1,
            after: After::Request(5),
        };
        let split = [("DATA\r\n12", "DATA\r\n12"), ("3456789", "")];
        through(hold, &split, "DATA\r\n12345");
        through(hold, &[("DATA\r\n123456789", "")], "DATA\r\n12345");
    }
}
