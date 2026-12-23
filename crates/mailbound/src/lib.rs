//! La borne de mémoire que le système pose à un processus enfant — `docs/PHASE-4.md`, entrée du
//! 2026-10-20.
//!
//! ## Pourquoi une borne posée par le système
//!
//! L'enfant extracteur lit des PDF écrits par des inconnus. La bibliothèque ne borne la
//! décompression qu'au chargement du fichier — flux d'objets et de références croisées : une bombe
//! placée dans une police ou dans sa table ToUnicode passe outre (relu dans pdf-inspector 1.25.2 et
//! lopdf 0.45). Un relevé périodique de la mémoire de l'enfant arrive trop tard : à quelques Gio/s
//! de décompression, l'enfant engage un gigaoctet entre deux relevés, sur la machine de quelqu'un
//! qui s'en sert. La seule borne qui tienne est celle que le système impose : une allocation
//! au-delà **échoue**, l'enfant avorte — comme pour toute panne qui ne se rattrape pas —, et le
//! parent le lit sur sa sortie d'erreur (« memory allocation of … failed »).
//!
//! ## Pourquoi ce crate porte le seul `unsafe` de mailcore
//!
//! Sous Linux, `prlimit(RLIMIT_DATA)` sur le processus de l'enfant, par rustix : une API sûre.
//! Sous Windows, une limite de mémoire par processus n'existe qu'au travers d'un **objet de
//! travail**, et l'API Win32 n'existe qu'en `unsafe`. Aucun crate ne l'enveloppe pour la mémoire
//! *engagée*. Ces quatre appels sont donc ici, isolés dans un module, chacun avec son contrat, et
//! le reste du projet garde `#![forbid(unsafe_code)]`. Un cinquième s'y est joint le 2026-12-23, pour
//! les tests et la borne de lecture de `mailhtml` : le temps processeur d'un fil, [`ThreadClock`].
//!
//! Un effet de plus, voulu : l'objet de travail porte `KILL_ON_JOB_CLOSE`. Si le parent meurt, le
//! système ferme sa poignée et tue l'enfant — un extracteur orphelin ne survit pas à la coquille.
//!
//! ## Quand la poser
//!
//! **Entre le lancement et le travail** : l'enfant attend sa requête sur son entrée standard, et le
//! parent pose la borne avant de l'écrire. Ce qui précède — le démarrage de l'exécutable — est sans
//! entrée hostile.

//! ## Ce que l'enfant ne peut pas faire d'autre
//!
//! Il ne lance aucun processus : un enfant détourné par une entrée piégée garde les droits de
//! l'utilisateur, fichiers compris, et il ne faut pas lui laisser en plus un interpréteur. Sous
//! Windows, la limite est dans l'objet de travail, donc posée par [`bound`] sur tout enfant. Sous
//! Linux, elle interdit aussi les fils : c'est l'enfant qui la pose, une fois les siens créés
//! ([`forbid_new_processes`]). Ce n'est pas un bac à sable : rien ici ne ferme les fichiers ni le
//! réseau.

#![deny(unsafe_code)]

/// La borne posée sur un enfant. **À garder en vie** tant que l'enfant travaille : sous Windows,
/// la lâcher ferme l'objet de travail, ce qui tue l'enfant.
#[derive(Debug)]
pub struct Bound {
    #[cfg(windows)]
    _job: windows::Job,
}

/// Pose sur `child` une borne de `bytes` octets de mémoire.
///
/// # Errors
///
/// Si le système refuse — un objet de travail qui ne s'imbrique pas, un `prlimit` refusé —, ou
/// sur un système où la borne n'existe pas : **l'appelant ne doit pas lancer le travail sans elle**.
pub fn bound(child: &std::process::Child, bytes: usize) -> std::io::Result<Bound> {
    #[cfg(windows)]
    {
        Ok(Bound {
            _job: windows::bound(child, bytes)?,
        })
    }
    #[cfg(target_os = "linux")]
    {
        linux::bound(child, bytes)?;
        Ok(Bound {})
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (child, bytes);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "aucune borne de mémoire par processus sur ce système",
        ))
    }
}

/// Appelée **par l'enfant**, ses fils créés et avant de lire quoi que ce soit : il ne pourra plus
/// lancer ni processus ni fil. Sous Windows, ne fait rien : [`bound`] l'a déjà interdit.
///
/// Sous Linux, `RLIMIT_NPROC` compte tous les processus de l'utilisateur, donc un plafond utile
/// n'existe pas — sauf zéro, qui refuse toute création quel que soit le compte, et à cet enfant
/// seulement. Deux limites, écrites : le superutilisateur en est exempté, et `execve` reste permis —
/// l'enfant peut se remplacer par un autre programme, sans en ajouter un.
///
/// # Errors
///
/// Si le système refuse : **l'enfant ne doit alors rien lire**.
pub fn forbid_new_processes() -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    linux::forbid_new_processes()?;
    Ok(())
}

/// Appelée **par l'enfant** : il meurt dès que son parent disparaît, même en plein calcul. Son
/// entrée standard doit être un tube que le parent garde ouvert. Sous Windows, ne fait rien : la
/// fermeture de l'objet de travail s'en charge.
///
/// Sous Linux, un fil attend la fermeture du tube, et non `PR_SET_PDEATHSIG` : celui-ci suit le
/// **fil** qui a lancé l'enfant, donc tuerait un enfant gardé chaud dès que ce fil se termine, et ne
/// dit rien d'un parent mort avant l'appel. Le tube, lui, appartient au processus, et sa fermeture
/// se voit même si elle a déjà eu lieu ou si des octets y restent à lire.
///
/// # Errors
///
/// Si le fil ne démarre pas.
pub fn die_with_parent() -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    linux::die_with_parent()?;
    Ok(())
}

/// Le temps **processeur** consommé par le fil courant depuis [`ThreadClock::start`].
///
/// Pour ce qui borne un coût, et les tests dont c'est le sujet : une borne en temps mural accuse
/// le code quand c'est la machine qui est chargée. Il ne compte ni l'attente ni le travail d'un autre fil. Il vit ici parce
/// que Windows ne le donne que par un appel Win32, et que ce crate est le seul à avoir le droit d'en
/// faire. Ailleurs que sous Windows et Linux, c'est l'horloge murale.
#[derive(Debug, Clone, Copy)]
pub struct ThreadClock(Option<std::time::Duration>);

impl ThreadClock {
    /// Démarre le relevé. À lire **sur le même fil**.
    #[must_use]
    pub fn start() -> Self {
        Self(thread_time())
    }

    /// Le temps consommé depuis. Un système qui ne le donne pas rend le plus grand : une borne qu'on ne
    /// peut pas mesurer n'est pas tenue.
    #[must_use]
    pub fn elapsed(&self) -> std::time::Duration {
        self.0
            .zip(thread_time())
            .map_or(std::time::Duration::MAX, |(from, to)| {
                to.saturating_sub(from)
            })
    }
}

fn thread_time() -> Option<std::time::Duration> {
    #[cfg(windows)]
    {
        windows::thread_time()
    }
    #[cfg(target_os = "linux")]
    {
        let it = rustix::time::clock_gettime(rustix::time::ClockId::ThreadCPUTime);
        std::time::Duration::try_from(it).ok()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        static ORIGIN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        Some(ORIGIN.get_or_init(std::time::Instant::now).elapsed())
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use rustix::event::{PollFd, PollFlags, poll};
    use rustix::process::{
        Pid, Resource, Rlimit, Signal, getpid, kill_process, prlimit, setrlimit,
    };

    pub(super) fn forbid_new_processes() -> std::io::Result<()> {
        setrlimit(
            Resource::Nproc,
            Rlimit {
                current: Some(0),
                maximum: Some(0),
            },
        )?;
        Ok(())
    }

    pub(super) fn die_with_parent() -> std::io::Result<()> {
        std::thread::Builder::new()
            .name("mailbound-parent".to_owned())
            // La pile d'un fil compte dans la borne de mémoire, et celui-ci n'en a pas l'usage.
            .stack_size(64 * 1024)
            .spawn(|| {
                let stdin = std::io::stdin();
                loop {
                    // Aucun événement demandé : seules la fermeture et l'erreur se signalent, et
                    // les octets de la demande ne réveillent pas ce fil.
                    let mut watched = [PollFd::new(&stdin, PollFlags::empty())];
                    match poll(&mut watched, None) {
                        Ok(_) if watched[0].revents().is_empty() => {}
                        Err(rustix::io::Errno::INTR) => {}
                        _ => break,
                    }
                }
                // Pas `exit`, qui attendrait des verrous que le calcul en cours peut tenir.
                let _ = kill_process(getpid(), Signal::KILL);
                std::process::abort();
            })
            .map(drop)
    }

    /// `RLIMIT_DATA` et non `RLIMIT_AS` : depuis Linux 4.7, il compte le tas et les projections
    /// privées en écriture — ce qu'alloue un décompresseur —, sans compter les arènes réservées
    /// jamais touchées, qui feraient échouer un enfant sain sous `RLIMIT_AS`. **La pile d'un fil
    /// compte, et en entier dès sa création**, touchée ou non : un enfant qui en demande une grande
    /// l'ajoute à sa borne. Seule celle du fil principal n'est pas comptée.
    pub(super) fn bound(child: &std::process::Child, bytes: usize) -> std::io::Result<()> {
        let pid = i32::try_from(child.id())
            .ok()
            .and_then(Pid::from_raw)
            .ok_or_else(|| std::io::Error::other("identifiant de processus hors bornes"))?;
        let limit = u64::try_from(bytes).unwrap_or(u64::MAX);
        prlimit(
            Some(pid),
            Resource::Data,
            Rlimit {
                current: Some(limit),
                maximum: Some(limit),
            },
        )?;
        Ok(())
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod windows {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};

    pub(super) fn thread_time() -> Option<std::time::Duration> {
        let zero = FILETIME::default();
        let [mut created, mut exited, mut kernel, mut user] = [zero; 4];
        // SAFETY: `GetCurrentThread` rend une pseudo-poignée toujours valide sur ce fil, qui ne se
        // ferme pas ; les quatre pointeurs désignent des structures vivantes et distinctes, que
        // Windows écrit pendant l'appel et ne garde pas.
        let read = unsafe {
            GetThreadTimes(
                GetCurrentThread(),
                &raw mut created,
                &raw mut exited,
                &raw mut kernel,
                &raw mut user,
            )
        };
        if read == 0 {
            return None;
        }
        // Des centaines de nanosecondes, en deux moitiés.
        let ticks =
            |it: FILETIME| (u64::from(it.dwHighDateTime) << 32) | u64::from(it.dwLowDateTime);
        Some(std::time::Duration::from_nanos(
            ticks(kernel)
                .saturating_add(ticks(user))
                .saturating_mul(100),
        ))
    }

    /// Un objet de travail, dont la poignée se ferme une fois — par `OwnedHandle`, qui se confie
    /// aussi à un autre fil : l'enfant de rendu est gardé chaud entre deux demandes, et n'est pas
    /// forcément congédié par le fil qui l'a lancé.
    #[derive(Debug)]
    pub(super) struct Job(OwnedHandle);

    pub(super) fn bound(child: &std::process::Child, bytes: usize) -> std::io::Result<Job> {
        // SAFETY: des attributs de sécurité nuls et un nom nul sont documentés comme valides —
        // un objet anonyme, à la sécurité par défaut, que personne d'autre ne peut ouvrir.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `handle` vient d'être rendue non nulle par `CreateJobObjectW`, n'est copiée nulle
        // part ailleurs, et se ferme par `CloseHandle` — ce que fait `OwnedHandle`, une fois.
        let job = Job(unsafe { OwnedHandle::from_raw_handle(handle) });

        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_PROCESS_MEMORY
            | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        // L'enfant, et personne d'autre.
        info.BasicLimitInformation.ActiveProcessLimit = 1;
        info.ProcessMemoryLimit = bytes;
        let size = u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
            .map_err(|_| std::io::Error::other("taille de structure hors bornes"))?;
        // SAFETY: la poignée est vivante ; le pointeur désigne une structure vivante, de la taille
        // annoncée, du type que cette classe d'information attend ; Windows la lit et ne la garde
        // pas au-delà de l'appel.
        let set = unsafe {
            SetInformationJobObject(
                job.0.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size,
            )
        };
        if set == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: la poignée de l'enfant est celle que `std::process::Child` possède, valide tant
        // que `child` vit — il est emprunté pendant l'appel ; Windows n'en prend pas la propriété.
        let assigned =
            unsafe { AssignProcessToJobObject(job.0.as_raw_handle(), child.as_raw_handle()) };
        if assigned == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(job)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::io::{BufRead, Write};
    use std::process::{Command, Stdio};

    /// Attendre ne compte pas, calculer compte, et le travail d'un autre fil non plus.
    #[test]
    fn the_thread_clock_counts_work_and_not_waiting() {
        let work = |clock: super::ThreadClock| {
            let patience = std::time::Instant::now() + std::time::Duration::from_secs(300);
            while clock.elapsed().as_millis() < 200 && std::time::Instant::now() < patience {
                std::hint::black_box((0..10_000_u64).sum::<u64>());
            }
            clock.elapsed().as_millis()
        };
        let clock = super::ThreadClock::start();
        std::thread::sleep(std::time::Duration::from_millis(500));
        let elsewhere = std::thread::spawn(move || work(super::ThreadClock::start()));
        assert!(elsewhere.join().unwrap() >= 200);
        assert!(clock.elapsed().as_millis() < 150, "{:?}", clock.elapsed());
        assert!(work(clock) >= 200);
    }

    /// Le rôle d'enfant de ce binaire de test : attendre la consigne, puis allouer et toucher
    /// `MAILBOUND_ALLOCATE` octets. Sans la variable, ce test ne fait rien.
    #[test]
    fn allocating_child() {
        let Some(bytes) = std::env::var("MAILBOUND_ALLOCATE")
            .ok()
            .and_then(|it| it.parse::<usize>().ok())
        else {
            return;
        };
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line).unwrap();
        let mut block = vec![0u8; bytes];
        for page in block.chunks_mut(4096) {
            page[0] = 1;
        }
        assert!(block.iter().step_by(4096).all(|&b| b == 1));
    }

    /// Lance ce même binaire en enfant qui alloue `bytes`, borné à `limit` s'il en a une.
    fn child_allocating(bytes: usize, limit: Option<usize>) -> bool {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "tests::allocating_child",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("MAILBOUND_ALLOCATE", bytes.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // Tenue jusqu'à la fin de la fonction, donc au-delà de la sortie de l'enfant. Pas de
        // `drop` explicite : sous Linux, la borne ne porte rien.
        let _bound = limit.map(|limit| super::bound(&child, limit).unwrap());
        child.stdin.take().unwrap().write_all(b"go\n").unwrap();
        child.wait().unwrap().success()
    }

    /// Au-delà de la borne, l'allocation échoue et l'enfant meurt.
    #[test]
    fn a_child_past_its_bound_dies() {
        assert!(
            !child_allocating(512 * 1024 * 1024, Some(128 * 1024 * 1024)),
            "l'enfant a alloué 512 Mio sous une borne de 128 Mio"
        );
    }

    /// Le contrôle inverse : la même allocation, sans borne ou sous une borne assez haute, passe —
    /// sans lui, « l'enfant meurt » pourrait vouloir dire « l'enfant ne marche pas ».
    #[test]
    fn the_same_child_lives_without_a_bound_or_under_a_high_one() {
        assert!(child_allocating(512 * 1024 * 1024, None));
        assert!(child_allocating(64 * 1024 * 1024, Some(512 * 1024 * 1024)));
    }

    /// Ce binaire dans l'un de ses rôles, l'entrée standard tenue par l'appelant.
    fn role(test: &str, value: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                format!("tests::{test}").as_str(),
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("MAILBOUND_ROLE", value)
            .stdin(Stdio::piped())
            .stderr(Stdio::null());
        command
    }

    /// Le rôle qui lance un processus une fois la consigne reçue. Sort en échec si le système le
    /// lui refuse.
    #[test]
    fn launching_child() {
        let Ok(role) = std::env::var("MAILBOUND_ROLE") else {
            return;
        };
        if role == "quitte" {
            return;
        }
        if role == "interdit" {
            super::forbid_new_processes().unwrap();
        }
        std::io::stdin()
            .lock()
            .read_line(&mut String::new())
            .unwrap();
        let ran = self::role("launching_child", "quitte")
            .stdout(Stdio::null())
            .status();
        assert!(ran.is_ok_and(|status| status.success()));
    }

    fn can_launch(value: &str, bounded: bool) -> bool {
        let mut child = role("launching_child", value)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let _bound = bounded.then(|| super::bound(&child, 512 * 1024 * 1024).unwrap());
        child.stdin.take().unwrap().write_all(b"go\n").unwrap();
        child.wait().unwrap().success()
    }

    #[test]
    fn a_child_cannot_launch_a_process() {
        // Le contrôle d'abord : le même enfant, sans la limite, y arrive.
        assert!(can_launch("libre", false));
        #[cfg(target_os = "linux")]
        if rustix::process::getuid().is_root() {
            println!("superutilisateur : exempté de la limite, rien à vérifier");
            return;
        }
        assert!(!can_launch("interdit", true));
    }

    /// Les rôles de la mort du parent : un parent qui lance un enfant occupé, dit son numéro, et
    /// attend d'être tué.
    #[cfg(target_os = "linux")]
    #[test]
    fn parent_and_busy_child() {
        let Ok(value) = std::env::var("MAILBOUND_ROLE") else {
            return;
        };
        match value.as_str() {
            "parent-suivi" | "parent-oublie" => {
                let busy = if value == "parent-suivi" {
                    "suit"
                } else {
                    "oublie"
                };
                // Lancé par un fil qui se termine aussitôt : l'enfant doit y survivre.
                let mut child = std::thread::spawn(move || {
                    role("parent_and_busy_child", busy)
                        .stdout(Stdio::null())
                        .spawn()
                        .unwrap()
                })
                .join()
                .unwrap();
                // Des octets que l'enfant ne lit pas : ils ne doivent pas cacher la fermeture.
                child.stdin.as_mut().unwrap().write_all(b"go\n").unwrap();
                println!("enfant={}", child.id());
                std::thread::sleep(std::time::Duration::from_secs(60));
                // Jamais atteint quand le test va au bout : il tue ce parent avant.
                let _ = child.kill();
                let _ = child.wait();
            }
            other => {
                if other == "suit" {
                    super::die_with_parent().unwrap();
                }
                let started = std::time::Instant::now();
                while started.elapsed().as_secs() < 30 {
                    std::hint::black_box(0);
                }
            }
        }
    }

    /// Vrai si ce processus tourne encore ; un mort que personne n'a relevé n'en est pas un.
    #[cfg(target_os = "linux")]
    fn runs(pid: &str) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|stat| !stat.rsplit(')').next().unwrap().trim().starts_with('Z'))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_busy_child_dies_with_its_parent() {
        let outlives = |value: &str| {
            let mut parent = role("parent_and_busy_child", value)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let pid = std::io::BufReader::new(parent.stdout.take().unwrap())
                .lines()
                .find_map(|line| Some(line.unwrap().split_once("enfant=")?.1.to_owned()))
                .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(700));
            assert!(runs(&pid), "l'enfant est mort avant son parent");
            parent.kill().unwrap();
            parent.wait().unwrap();
            // Celui qui doit survivre est regardé un peu plus tard ; celui qui doit mourir a tout le
            // temps de le faire, sous les trente secondes de son calcul.
            let patience =
                std::time::Duration::from_millis(if value == "suit" { 20_000 } else { 700 });
            let killed = std::time::Instant::now();
            while runs(&pid) && killed.elapsed() < patience {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let alive = runs(&pid);
            if alive {
                let pid = rustix::process::Pid::from_raw(pid.parse().unwrap()).unwrap();
                rustix::process::kill_process(pid, rustix::process::Signal::KILL).unwrap();
            }
            alive
        };
        assert!(!outlives("parent-suivi"));
        // Le contrôle : sans la surveillance, le même enfant calcule toujours.
        assert!(outlives("parent-oublie"));
    }
}
