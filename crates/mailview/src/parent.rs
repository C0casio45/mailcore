//! Le parent : lance l'enfant, le borne, lui parle, et le tue.

use std::io::{BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::wire::{self, Ask};
use crate::{
    CHILD_FLAG, Failure, ImageRequest, MAX_SIDE, MAX_WIDTH, Picture, RenderRequest, Rendered,
};

/// Ce qu'un enfant peut consommer.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Sa mémoire, posée par le système, pile du fil de rendu non comprise tant qu'elle ne sert pas.
    pub memory: usize,
    /// Son temps processeur par demande : une machine chargée n'accuse pas le message.
    pub cpu: Duration,
    /// Le temps d'une demande à l'horloge. L'utilisateur attend devant l'écran.
    pub wall: Duration,
    /// Au bout de ce temps sans demande, l'enfant est congédié.
    pub idle: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            memory: 1024 * 1024 * 1024,
            cpu: Duration::from_secs(8),
            wall: Duration::from_secs(20),
            idle: Duration::from_secs(60),
        }
    }
}

/// Ce que la borne compte sans que l'enfant s'en serve : sous Linux, `RLIMIT_DATA` retient la pile
/// d'un fil en entier dès sa création, là où Windows ne compte que les pages engagées. Sans cet
/// ajout, une même borne laissait 256 Mio de moins sous Linux, et une borne plus basse que la pile
/// tuait tout enfant au démarrage.
const RESERVED: usize = if cfg!(target_os = "linux") {
    crate::child::STACK
} else {
    0
};

/// L'intervalle entre deux relevés du temps processeur.
const WATCH: Duration = Duration::from_millis(200);

/// Au bout de tant de demandes, un enfant neuf : ce qu'un message aurait laissé derrière lui ne
/// s'accumule pas.
const SERVED_AT_MOST: u32 = 200;

/// Ce que l'enfant reçoit de l'environnement : de quoi trouver les polices du système, et rien
/// d'autre — donc pas le jeton du démon, ni ce qu'on ajouterait un jour à côté.
const ENVIRONMENT: &[&str] = &[
    "SystemRoot",
    "SystemDrive",
    "windir",
    "USERPROFILE",
    "LOCALAPPDATA",
    "APPDATA",
    "HOME",
    "LANG",
    "LC_ALL",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_CONFIG_DIRS",
    "XDG_DATA_HOME",
    "XDG_DATA_DIRS",
    "FONTCONFIG_FILE",
    "FONTCONFIG_PATH",
];

/// Un enfant vivant. L'ordre des champs est celui de leur chute : l'entrée se ferme, puis la borne
/// — qui, sous Windows, tue l'enfant.
struct Warm {
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    child: Arc<Mutex<Child>>,
    pid: sysinfo::Pid,
    _bound: mailbound::Bound,
    served: u32,
    since: Instant,
}

impl Drop for Warm {
    fn drop(&mut self) {
        let mut child = lock(&self.child);
        let _ = child.kill();
        let _ = child.wait();
    }
}

struct State {
    warm: Option<Warm>,
    closing: bool,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

/// Rend des messages et décode des images, dans un enfant gardé chaud entre deux demandes.
///
/// Se partage entre fils ; les demandes passent une à une. **Bloquant** : jamais depuis le fil de
/// l'interface.
pub struct Viewer {
    program: PathBuf,
    limits: Limits,
    shared: Arc<Shared>,
}

impl std::fmt::Debug for Viewer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Viewer")
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

/// Un verrou empoisonné protège un enfant qu'on tuera de toute façon à la première erreur.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Viewer {
    /// `program` : l'exécutable à relancer, dont `main` appelle [`crate::dispatch`] — en pratique
    /// `std::env::current_exe()`. Ne lance rien.
    #[must_use]
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self::with_limits(program, Limits::default())
    }

    /// Avec d'autres bornes, pour les tests et les mesures.
    #[must_use]
    pub fn with_limits(program: impl Into<PathBuf>, limits: Limits) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                warm: None,
                closing: false,
            }),
            changed: Condvar::new(),
        });
        let watched = Arc::clone(&shared);
        // Sans ce fil, l'enfant resterait chaud plus longtemps que voulu ; rien d'autre.
        let _ = std::thread::Builder::new()
            .name("mailview-repos".to_owned())
            .spawn(move || dismiss_when_idle(&watched, limits.idle));
        Self {
            program: program.into(),
            limits,
            shared,
        }
    }

    /// Lance l'enfant d'avance, pour que le premier message n'attende pas son démarrage.
    pub fn warm_up(&self) {
        let mut state = lock(&self.shared.state);
        if state.warm.is_none() {
            state.warm = self.launch().ok();
            self.shared.changed.notify_all();
        }
    }

    /// Rend un corps HTML.
    ///
    /// # Errors
    ///
    /// Toute [`Failure`] : l'appelant montre alors sa vue texte.
    pub fn render_html(&self, request: &RenderRequest) -> Result<Rendered, Failure> {
        let total: usize = request.parts.iter().map(|part| part.bytes.len()).sum();
        if request.html.len() > wire::HTML_CAP
            || request.parts.len() > wire::PARTS_CAP
            || total > wire::BYTES_CAP
        {
            return Err(Failure::TooLarge);
        }
        let width = request.width.clamp(1, MAX_WIDTH);
        let scale = if request.scale.is_finite() {
            request.scale.clamp(0.5, 4.0)
        } else {
            1.0
        };
        let mut payload = vec![request.html.as_bytes()];
        payload.extend(request.parts.iter().map(|part| part.bytes.as_slice()));
        self.converse(
            |seq| Ask::Render {
                seq,
                html: request.html.len(),
                parts: request
                    .parts
                    .iter()
                    .map(|part| (part.cid.clone(), part.bytes.len()))
                    .collect(),
                width,
                scale,
            },
            &payload,
            |stdout, seq| wire::read_rendered(stdout, seq, width, scale),
        )
    }

    /// Décode une image jointe.
    ///
    /// # Errors
    ///
    /// Toute [`Failure`] ; [`Failure::Format`] pour ce qui n'est pas une image lue.
    pub fn decode_image(&self, request: &ImageRequest) -> Result<Picture, Failure> {
        if request.bytes.len() > wire::BYTES_CAP {
            return Err(Failure::TooLarge);
        }
        let max_side = request.max_side.clamp(1, MAX_SIDE);
        self.converse(
            |seq| Ask::Decode {
                seq,
                bytes: request.bytes.len(),
                max_side,
            },
            &[&request.bytes],
            |stdout, seq| wire::read_picture(stdout, seq, max_side),
        )
    }

    /// Une demande et sa réponse. Après toute erreur, l'enfant est tué.
    fn converse<T>(
        &self,
        ask: impl FnOnce(u64) -> Ask,
        payload: &[&[u8]],
        read: impl FnOnce(&mut BufReader<ChildStdout>, u64) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let mut state = lock(&self.shared.state);
        // Imprévisible : un enfant abîmé ne peut pas écrire d'avance la réponse au message suivant.
        let seq = getrandom::u64().map_err(|_| Failure::Spawn)?;
        // Un enfant chaud peut être mort entre-temps, sans que cette demande y soit pour rien.
        let alive = state.warm.take().filter(|warm| {
            warm.served < SERVED_AT_MOST && matches!(lock(&warm.child).try_wait(), Ok(None))
        });
        let mut warm = match alive {
            Some(warm) => warm,
            None => self.launch()?,
        };

        let watchdog = Watchdog::start(&warm, self.limits)?;
        let header = ask(seq);
        // Une écriture refusée ne conclut rien : l'enfant est mort ou a répondu sans tout lire, et
        // c'est la lecture qui dira lequel.
        let sent = wire::write_header(&mut warm.stdin, &header)
            .and_then(|()| {
                payload
                    .iter()
                    .try_for_each(|bytes| warm.stdin.write_all(bytes))
            })
            .and_then(|()| warm.stdin.flush());
        let result = match read(&mut warm.stdout, seq) {
            // Une réponse à une demande qui n'est pas partie entière n'en est pas une.
            Ok(_) if sent.is_err() => Err(Failure::Died),
            result => result,
        };
        let timed_out = watchdog.stop();
        let result = if timed_out && result.is_err() {
            Err(Failure::Timeout)
        } else {
            result
        };

        // Après toute erreur, même motivée, un enfant neuf : celui-ci vient de lire de quoi en
        // produire une. De même s'il a écrit plus que sa réponse : l'enfant honnête ne dit rien
        // qu'on ne lui ait demandé.
        let silent = warm.stdout.buffer().is_empty();
        if !silent {
            tracing::warn!("enfant de rendu bavard, remplacé");
        }
        if !timed_out && silent && result.is_ok() {
            warm.served += 1;
            warm.since = Instant::now();
            state.warm = Some(warm);
            self.shared.changed.notify_all();
        }
        if let Err(failure) = &result {
            tracing::info!(raison = failure.code(), "contenu non affiché");
        }
        result
    }

    /// Lance un enfant et le borne, **avant** de lui écrire quoi que ce soit.
    fn launch(&self) -> Result<Warm, Failure> {
        let mut command = Command::new(&self.program);
        command.arg(CHILD_FLAG).env_clear();
        for name in ENVIRONMENT {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            /// `CREATE_NO_WINDOW` : pas de console à côté de la coquille.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Ce que le moteur dirait sur sa sortie d'erreur peut citer le message.
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| {
                tracing::warn!(genre = ?error.kind(), "enfant de rendu non lancé");
                Failure::Spawn
            })?;
        let pipes = child.stdin.take().zip(child.stdout.take());
        let bound = mailbound::bound(&child, self.limits.memory.saturating_add(RESERVED));
        let (Some((stdin, stdout)), Ok(bound)) = (pipes, bound) else {
            let _ = child.kill();
            let _ = child.wait();
            tracing::warn!("borne de mémoire refusée à l'enfant de rendu");
            return Err(Failure::Bound);
        };
        Ok(Warm {
            stdin,
            stdout: BufReader::with_capacity(256 * 1024, stdout),
            pid: sysinfo::Pid::from_u32(child.id()),
            child: Arc::new(Mutex::new(child)),
            _bound: bound,
            served: 0,
            since: Instant::now(),
        })
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        let mut state = lock(&self.shared.state);
        state.closing = true;
        state.warm = None;
        drop(state);
        self.shared.changed.notify_all();
    }
}

/// Congédie l'enfant après `idle` sans demande. Dort sans se réveiller quand il n'y en a pas.
fn dismiss_when_idle(shared: &Shared, idle: Duration) {
    let mut state = lock(&shared.state);
    while !state.closing {
        let rested = state.warm.as_ref().map(|warm| warm.since.elapsed());
        state = match rested {
            None => shared
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner),
            Some(rested) if rested >= idle => {
                state.warm = None;
                state
            }
            Some(rested) => {
                shared
                    .changed
                    .wait_timeout(state, idle.saturating_sub(rested))
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
        };
    }
}

/// Le fil qui tue un enfant trop long pendant que l'appelant attend sa réponse.
struct Watchdog {
    done: Arc<(Mutex<bool>, Condvar)>,
    thread: std::thread::JoinHandle<bool>,
}

impl Watchdog {
    fn start(warm: &Warm, limits: Limits) -> Result<Self, Failure> {
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let (seen, child, pid) = (Arc::clone(&done), Arc::clone(&warm.child), warm.pid);
        let thread = std::thread::Builder::new()
            .name("mailview-garde".to_owned())
            .spawn(move || watch(&seen, &child, pid, limits))
            // Un enfant que personne ne surveille ne reçoit rien.
            .map_err(|_| Failure::Spawn)?;
        Ok(Self { done, thread })
    }

    /// Arrête la surveillance. Vrai si l'enfant a été tué pour son temps.
    fn stop(self) -> bool {
        *lock(&self.done.0) = true;
        self.done.1.notify_all();
        self.thread.join().unwrap_or(true)
    }
}

fn watch(
    done: &(Mutex<bool>, Condvar),
    child: &Mutex<Child>,
    pid: sysinfo::Pid,
    limits: Limits,
) -> bool {
    let started = Instant::now();
    let mut system = None;
    let mut mark = None;
    let mut finished = lock(&done.0);
    loop {
        finished = done
            .1
            .wait_timeout_while(finished, WATCH, |finished| !*finished)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
        if *finished {
            return false;
        }
        // La première marque se prend au premier relevé : un rendu ordinaire finit avant, et ne
        // paie donc aucun parcours de la table des processus.
        let system = system.get_or_insert_with(sysinfo::System::new);
        let now = cpu(system, pid);
        // Un relevé manqué ne pose pas de marque : à zéro, elle compterait toute la vie de l'enfant.
        mark = mark.or(now);
        let spent = now
            .zip(mark)
            .map_or(0, |(now, mark): (u64, u64)| now.saturating_sub(mark));
        if started.elapsed() > limits.wall || u128::from(spent) > limits.cpu.as_millis() {
            let _ = lock(child).kill();
            return true;
        }
    }
}

/// Le temps processeur de l'enfant, en millisecondes.
fn cpu(system: &mut sysinfo::System, pid: sysinfo::Pid) -> Option<u64> {
    system.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&[pid]),
        true,
        sysinfo::ProcessRefreshKind::nothing().with_cpu(),
    );
    system
        .process(pid)
        .map(sysinfo::Process::accumulated_cpu_time)
}

#[cfg(test)]
mod tests {
    use super::Viewer;

    /// Les essais de `tests/enfant.rs` posent leurs propres bornes ; celles-ci sont celles du produit.
    #[test]
    fn the_delivered_bounds_really_bound() {
        const MIB: usize = 1024 * 1024;
        let limits = Viewer::new("programme").limits;
        assert!(
            (256 * MIB..=1024 * MIB).contains(&limits.memory),
            "{limits:?}"
        );
        assert!((2..=8).contains(&limits.cpu.as_secs()), "{limits:?}");
        assert!((5..=20).contains(&limits.wall.as_secs()), "{limits:?}");
        assert!((5..=60).contains(&limits.idle.as_secs()), "{limits:?}");
    }
}
