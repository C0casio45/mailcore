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
//! le reste du projet garde `#![forbid(unsafe_code)]`.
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

#[cfg(target_os = "linux")]
mod linux {
    use rustix::process::{Pid, Resource, Rlimit, prlimit, setrlimit};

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
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod windows {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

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
}
